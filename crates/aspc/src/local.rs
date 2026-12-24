use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Duration;
use std::{fs, io};

use airspace_decl::GoList;
use airspace_engine::{CallerKind, Engine, EngineDeps, EngineError};
use airspace_host::{HostProbe as _, LinuxHost};
use airspace_model::{
    EnforcementMode, HostFacts, MachineConfig, RequestId, StateDirError, WallIds, resolve_state_dir,
};
use airspace_proto::{ExitCode, Message, Request, Response};
use jiff::tz::TimeZone;

use crate::{Conn, Connect, Ctx, Done, Failure};

const POLL: Duration = Duration::from_millis(20);
const BUSY_RETRY: Duration = Duration::from_millis(200);

pub struct Paths {
    pub state_dir: PathBuf,
    pub config: PathBuf,
}

pub fn purge_legacy(paths: &Paths, yes: bool) -> Done {
    if !yes {
        return Err(Failure::usage("state purge-legacy requires --yes"));
    }
    let path = paths.state_dir.join("legacy-quarantine");
    match fs::remove_dir_all(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(Failure::new(
                ExitCode::Internal,
                format!("purge {}: {error}", path.display()),
            ));
        }
    }
    Ok(ExitCode::Success)
}

impl Paths {
    pub fn from_env(get: impl Fn(&str) -> Option<OsString>) -> Result<Self, StateDirError> {
        Ok(Self {
            state_dir: resolve_state_dir(None, &get)?,
            config: config_path(get),
        })
    }
}

pub fn config_path(get: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    let set = |name: &str| {
        get(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    set("AIRSPACE_CONFIG").unwrap_or_else(|| {
        set("XDG_CONFIG_HOME")
            .unwrap_or_else(|| set("HOME").unwrap_or_default().join(".config"))
            .join("airspace/machine.toml")
    })
}

pub fn host_facts() -> Result<HostFacts, Failure> {
    LinuxHost::new()
        .map_err(|error| Failure::new(ExitCode::Internal, format!("host: {error}")))?
        .facts()
        .map_err(|error| Failure::new(ExitCode::Internal, format!("host: {error}")))
}

pub fn read_config_text(path: &Path) -> Result<Option<String>, Failure> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Failure::new(
            ExitCode::DeclInvalid,
            format!("{}: {error}", path.display()),
        )),
    }
}

pub fn load_config(paths: &Paths, facts: &HostFacts) -> Result<MachineConfig, Failure> {
    let text = read_config_text(&paths.config)?;
    MachineConfig::resolve_with_state_dir(text.as_deref(), facts, &paths.state_dir).map_err(
        |error| {
            Failure::new(
                ExitCode::DeclInvalid,
                format!("{}: {error}", paths.config.display()),
            )
        },
    )
}

pub enum Backend {
    Local(Box<Engine>),
    Daemon(Conn),
}

pub fn backend(ctx: &Ctx) -> Result<Backend, Failure> {
    if let Connect::Ready(conn) = ctx.connect()? {
        return Ok(Backend::Daemon(conn));
    }
    let paths = &ctx.paths;
    let host = Arc::new(
        LinuxHost::new()
            .map_err(|error| Failure::new(ExitCode::Internal, format!("host: {error}")))?,
    );
    let facts = host
        .facts()
        .map_err(|error| Failure::new(ExitCode::Internal, format!("host: {error}")))?;
    let mut config = load_config(paths, &facts)?;
    config.enforcement.mode = EnforcementMode::Advisory;
    let mut announced = false;
    loop {
        if crate::interrupt::pending().is_some() {
            return Err(Failure::new(ExitCode::Cancelled, "interrupted"));
        }
        let deps = EngineDeps {
            state_dir: paths.state_dir.clone(),
            config_path: paths.config.clone(),
            config: config.clone(),
            clock: Arc::new(airspace_host::SystemClock::new()),
            host: host.clone(),
            cgroups: None,
            spawner: host.clone(),
            ports: host.clone(),
            ids: Arc::new(WallIds),
            go: Arc::new(GoList),
            in_process: true,
            zone: TimeZone::system(),
        };
        match Engine::open(deps) {
            Ok(engine) => return Ok(Backend::Local(Box::new(engine))),
            Err(EngineError::EngineBusy) => {
                if !announced {
                    eprintln!(
                        "aspc: waiting for engine_busy — another in-process engine holds {}",
                        paths.state_dir.display()
                    );
                    announced = true;
                }
                std::thread::sleep(BUSY_RETRY);
                if let Connect::Ready(conn) = ctx.connect()? {
                    return Ok(Backend::Daemon(conn));
                }
            }
            Err(error) => return Err(engine_failure(&error)),
        }
    }
}

pub fn engine_failure(error: &EngineError) -> Failure {
    Failure::new(ExitCode::for_error_code(error.code()), error.to_string())
}

/// Answers a non-streaming request through the in-process engine, as the daemon would.
pub fn control(engine: &mut Engine, request: Request) -> Result<Response, Failure> {
    match engine.control(Message::Request(request), CallerKind::Local) {
        Ok(Message::Response(response)) => Ok(response),
        Ok(Message::Request(_)) => Err(Failure::new(
            ExitCode::Internal,
            "engine answered with a request",
        )),
        Err(error) => Err(engine_failure(&error)),
    }
}

/// Submits a streaming gate-like request in-process and returns its event stream.
pub fn submit(engine: &mut Engine, request: Request) -> Result<LocalEvents<'_>, Failure> {
    let id = match &request {
        Request::SubmitGate { .. } => engine.submit_gate(request),
        Request::SubmitRepro { .. } => engine.submit_repro(request),
        Request::SerialProve { .. } => engine.submit_prove(request),
        _ => {
            return Err(Failure::new(
                ExitCode::Internal,
                "not a streaming gate request",
            ));
        }
    }
    .map_err(|error| engine_failure(&error))?;
    let events = engine
        .attach(id, None)
        .map_err(|error| engine_failure(&error))?;
    Ok(LocalEvents { engine, events })
}

pub struct LocalEvents<'a> {
    pub engine: &'a mut Engine,
    events: Receiver<Message>,
}

impl LocalEvents<'_> {
    pub fn cancel(&mut self, id: String) -> Result<(), Failure> {
        let id = RequestId(id);
        match self.engine.cancel(&id) {
            Ok(()) | Err(EngineError::TooLate(_)) => {}
            Err(error) => return Err(engine_failure(&error)),
        }
        while self.engine.cancelling(&id) {
            self.engine.tick().map_err(|error| engine_failure(&error))?;
            std::thread::sleep(POLL);
        }
        Ok(())
    }

    /// Drives the engine until it emits the next event; `None` once the stream has ended.
    pub fn next(&mut self) -> Result<Option<Message>, Failure> {
        loop {
            match self.events.try_recv() {
                Ok(message) => return Ok(Some(message)),
                Err(TryRecvError::Disconnected) => return Ok(None),
                Err(TryRecvError::Empty) if crate::interrupt::pending().is_some() => {
                    return Ok(None);
                }
                Err(TryRecvError::Empty) => {
                    self.engine.tick().map_err(|error| engine_failure(&error))?;
                    if let Ok(message) = self.events.try_recv() {
                        return Ok(Some(message));
                    }
                    std::thread::sleep(POLL);
                }
            }
        }
    }
}
