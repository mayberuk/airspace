use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread;

use airspace_engine::Engine;
use airspace_model::MachineConfig;
use airspace_proto::ServerFacts;
use airspace_store::token_path;
use rustix::fs::{FlockOperation, flock};
use rustix::process::getuid;

use crate::ServeError;
use crate::conn::{SUPPORTED_OPTIONS, serve};
use crate::dispatch::{EngineHandle, spawn_engine};

pub struct ServerConfig {
    pub socket: PathBuf,
    /// Read on every remote write check, so a rotation takes effect at once.
    pub token_file: PathBuf,
    /// The only uid a socket peer may have.
    pub peer_uid: u32,
    ledger_path: PathBuf,
    state_dir: PathBuf,
}

impl ServerConfig {
    /// Accepts peers with the daemon's own uid and checks tokens against the configured file.
    pub fn new(socket: PathBuf, config: &MachineConfig, state_dir: &Path) -> Self {
        Self {
            socket,
            token_file: token_path(&config.dashboard, state_dir),
            peer_uid: getuid().as_raw(),
            ledger_path: state_dir.join("ledger.jsonl"),
            // A client resolves what `hello` says against its own working folder.
            state_dir: std::path::absolute(state_dir).unwrap_or_else(|_| state_dir.to_path_buf()),
        }
    }
}

/// `$AIRSPACE_SOCKET`, else `$XDG_RUNTIME_DIR/airspace/aspc.sock`, else
/// `/run/user/<uid>/airspace/aspc.sock`; an empty variable counts as unset.
pub fn socket_path(env: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    let set = |name: &str| env(name).filter(|value| !value.is_empty());
    if let Some(path) = set("AIRSPACE_SOCKET") {
        return path.into();
    }
    set("XDG_RUNTIME_DIR")
        .map_or_else(
            || PathBuf::from(format!("/run/user/{}", getuid().as_raw())),
            PathBuf::from,
        )
        .join("airspace/aspc.sock")
}

pub struct Running {
    pub handle: EngineHandle,
    exits: Receiver<ServeError>,
}

impl Running {
    /// Blocks until the listener or the engine thread stops, returning why.
    pub fn wait(self) -> ServeError {
        self.exits.recv().unwrap_or(ServeError::EngineStopped)
    }
}

/// Starts the server, replacing a stale socket only if it refuses a connection.
pub fn start(config: ServerConfig, engine: Engine) -> Result<Running, ServeError> {
    let listener = bind(&config.socket)?;
    let (exits, exited) = mpsc::channel();
    let handle = spawn_engine(engine, config.token_file, exits.clone())?;
    let accepting = handle.clone();
    let peer_uid = config.peer_uid;
    let facts = Arc::new(ServerFacts {
        commit: Some(airspace_build::COMMIT.into()),
        state_dir: Some(config.state_dir.to_string_lossy().into_owned()),
        options: SUPPORTED_OPTIONS.iter().map(|&name| name.into()).collect(),
        status_pages: true,
        why_pages: true,
        why_tokens: true,
        maintenance: true,
    });
    thread::Builder::new()
        .name("airspace-accept".into())
        .spawn(move || {
            let _ = exits.send(accept_loop(
                &listener,
                &accepting,
                peer_uid,
                &config.ledger_path,
                &facts,
            ));
        })
        .map_err(|source| ServeError::io("start the accept thread", source))?;
    Ok(Running {
        handle,
        exits: exited,
    })
}

fn bind(socket: &Path) -> Result<UnixListener, ServeError> {
    let dir = socket
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    private_dir(dir)?;
    // Servers using different state directories can race to replace the same stale socket.
    let socket_dir = File::open(dir)
        .map_err(|source| ServeError::io(format!("open {}", dir.display()), source))?;
    flock(&socket_dir, FlockOperation::LockExclusive)
        .map_err(|source| ServeError::io(format!("lock {}", dir.display()), source.into()))?;
    match fs::symlink_metadata(socket) {
        Ok(metadata) if metadata.file_type().is_socket() => match UnixStream::connect(socket) {
            Ok(_) => return Err(ServeError::SocketInUse(socket.into())),
            Err(error) if error.kind() == ErrorKind::ConnectionRefused => {
                fs::remove_file(socket).map_err(|source| {
                    ServeError::io(format!("remove {}", socket.display()), source)
                })?;
            }
            Err(source) => {
                return Err(ServeError::io(
                    format!("connect to {}", socket.display()),
                    source,
                ));
            }
        },
        Ok(_) => return Err(ServeError::NotASocket(socket.into())),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(source) => {
            return Err(ServeError::io(
                format!("inspect {}", socket.display()),
                source,
            ));
        }
    }
    let listener = UnixListener::bind(socket)
        .map_err(|source| ServeError::io(format!("bind {}", socket.display()), source))?;
    fs::set_permissions(socket, Permissions::from_mode(0o600))
        .map_err(|source| ServeError::io(format!("chmod {}", socket.display()), source))?;
    Ok(listener)
}

fn private_dir(dir: &Path) -> Result<(), ServeError> {
    let io = |action: &'static str| {
        move |source| ServeError::io(format!("{action} {}", dir.display()), source)
    };
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(io("create"))?;
    let metadata = fs::symlink_metadata(dir).map_err(io("inspect"))?;
    if !metadata.is_dir() {
        return Err(ServeError::NotADirectory(dir.into()));
    }
    if metadata.uid() != getuid().as_raw() {
        return Err(ServeError::ForeignDirectory {
            path: dir.into(),
            owner: metadata.uid(),
        });
    }
    if metadata.mode() & 0o777 != 0o700 {
        fs::set_permissions(dir, Permissions::from_mode(0o700)).map_err(io("chmod"))?;
    }
    Ok(())
}

fn accept_loop(
    listener: &UnixListener,
    handle: &EngineHandle,
    peer_uid: u32,
    ledger: &Path,
    facts: &Arc<ServerFacts>,
) -> ServeError {
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                let handle = handle.clone();
                let ledger = ledger.to_path_buf();
                let facts = facts.clone();
                // A connection whose thread cannot start is closed when the closure drops.
                let _ = thread::Builder::new()
                    .name("airspace-conn".into())
                    .spawn(move || serve(stream, &handle, peer_uid, &ledger, &facts));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::Interrupted | ErrorKind::ConnectionAborted
                ) => {}
            Err(source) => return ServeError::io("accept a connection", source),
        }
    }
}
