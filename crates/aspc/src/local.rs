use std::ffi::OsString;
use std::io::IsTerminal as _;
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
use airspace_proto::{ExitCode, Message, Request, RequestOptions, Response};
use airspace_store::StoreError;
use jiff::tz::TimeZone;

use crate::output::print_out;
use crate::{Conn, Connect, Ctx, Done, Failure};

const POLL: Duration = Duration::from_millis(20);
const BUSY_RETRY: Duration = Duration::from_millis(200);

pub struct Paths {
    pub state_dir: PathBuf,
    pub config: PathBuf,
}

fn quarantine_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("legacy-quarantine")
}

/// Says that ledger files still hold environment values, or that this cannot be told.
pub fn stored_values(state_dir: &Path) -> Option<String> {
    match airspace_store::stored_environments(state_dir) {
        Ok((0, _)) => None,
        Ok((records, files)) => Some(format!(
            "{records} records in {files} files hold environment values in plain text; \
             stop the daemon and run aspc state purge-legacy"
        )),
        Err(error) => Some(format!(
            "cannot look for environment values in every ledger file: {error}"
        )),
    }
}

/// Says that logs of old setup hooks are left. A folder that cannot be read counts as holding some.
pub fn quarantined_logs(state_dir: &Path) -> Option<String> {
    let folder = quarantine_dir(state_dir);
    let holds = match fs::read_dir(&folder) {
        Ok(mut entries) => entries.next().is_some(),
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    };
    holds.then(|| {
        format!(
            "logs of old setup hooks may hold environment values: {}; \
             read them, then stop the daemon and run aspc state purge-legacy",
            folder.display()
        )
    })
}

pub fn purge_legacy(paths: &Paths, yes: bool) -> Done {
    let state = &paths.state_dir;
    let quarantine = quarantine_dir(state);
    let terminal = io::stdin().is_terminal();
    let internal = |error: StoreError| Failure::new(ExitCode::Internal, error.to_string());
    if !yes && !terminal {
        let would = match airspace_store::stored_environments(state) {
            Ok((records, files)) => format!(
                "would delete {} and remove environment values from {records} records in {files} files",
                quarantine.display()
            ),
            Err(error) => format!("cannot count the stored environment values ({error})"),
        };
        return Err(Failure::usage(format!(
            "state purge-legacy {would}; nothing was changed; pass --yes to do it"
        )));
    }
    let _owner = airspace_store::lock_state_dir(state).map_err(|error| match error {
        StoreError::EngineBusy => Failure::new(
            ExitCode::DaemonOwned,
            format!(
                "the airspace daemon is using {}; stop it first with: \
                 systemctl --user stop airspace.service",
                state.display()
            ),
        ),
        error => internal(error),
    })?;
    if !yes && !confirmed(state, &quarantine)? {
        eprintln!("nothing was changed");
        return Ok(ExitCode::Success);
    }
    match fs::remove_dir_all(&quarantine) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(Failure::new(
                ExitCode::Internal,
                format!("purge {}: {error}", quarantine.display()),
            ));
        }
    }
    let (records, files) = airspace_store::clear_stored_environments(state).map_err(internal)?;
    print_out(&format!(
        "removed environment values from {records} records in {files} files"
    ))?;
    Ok(ExitCode::Success)
}

fn confirmed(state: &Path, quarantine: &Path) -> Result<bool, Failure> {
    let (records, files) = airspace_store::stored_environments(state).map_err(|error| {
        Failure::new(
            ExitCode::Internal,
            format!("{error}; --yes clears the files that can be read"),
        )
    })?;
    if quarantine.exists() {
        eprintln!(
            "This also deletes the quarantined logs in {}.",
            quarantine.display()
        );
    }
    eprint!(
        "Remove environment values from {records} records in {files} files? \
         This cannot be undone. [y/N] "
    );
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|error| Failure::new(ExitCode::Internal, format!("read the answer: {error}")))?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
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
    resolve_config(paths, facts, text.as_deref())
}

pub fn resolve_config(
    paths: &Paths,
    facts: &HostFacts,
    text: Option<&str>,
) -> Result<MachineConfig, Failure> {
    MachineConfig::resolve_with_state_dir(text, facts, &paths.state_dir).map_err(|error| {
        Failure::new(
            ExitCode::DeclInvalid,
            format!("{}: {error}", paths.config.display()),
        )
    })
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
            temp_root: std::env::temp_dir(),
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
                    crate::output::print_err(format_args!(
                        "aspc: waiting for engine_busy — another in-process engine holds {}",
                        paths.state_dir.display()
                    ));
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
pub fn submit<'a>(
    engine: &'a mut Engine,
    request: Request,
    options: &RequestOptions,
) -> Result<LocalEvents<'a>, Failure> {
    let id = match &request {
        Request::SubmitGate { .. } => engine.submit_gate_with(request, options),
        Request::SubmitRepro { .. } => engine.submit_repro_with(request, options),
        Request::SerialProve { .. } => {
            engine.submit_prove_as_with(request, options, CallerKind::Local)
        }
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
