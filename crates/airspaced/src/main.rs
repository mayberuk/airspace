#![deny(unsafe_code)]

use std::ffi::OsString;
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
#[cfg(target_os = "linux")]
use std::{fs, io::ErrorKind, sync::Arc};

#[cfg(target_os = "linux")]
use airspace_decl::PreparedGoList;
#[cfg(target_os = "linux")]
use airspace_engine::{Engine, EngineDeps, EngineError, ServiceStore};
#[cfg(target_os = "linux")]
use airspace_host::{
    Cgroups, ExitRecord, FdStore, HeldRequest, HeldShim, HolderGroups, HostError, HostProbe as _,
    LinuxHost, Signal, SpawnRequest, Spawned, Spawner, SystemClock, Systemctl, own_service,
};
#[cfg(target_os = "linux")]
use airspace_model::{MachineConfig, WallIds, resolve_state_dir};
#[cfg(target_os = "linux")]
use airspace_server::{ServerConfig, socket_path, start};
#[cfg(target_os = "linux")]
use airspace_web::{WebConfig, WebError};
#[cfg(target_os = "linux")]
use jiff::tz::TimeZone;

const USAGE: &str =
    "usage: airspaced [--config PATH] [--state-dir DIR] [--socket PATH] [--print-config]";
const EXIT_USAGE: u8 = 64;
#[cfg(target_os = "linux")]
const EXIT_CONFIG: u8 = 65;
const EXIT_INTERNAL: u8 = 70;
/// One descriptor per stored request: above the 2,048 the service's file store holds, with room
/// for clients and jobs.
#[cfg(target_os = "linux")]
const FILE_LIMIT: u64 = 8192;

#[derive(Default)]
struct Flags {
    config: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    socket: Option<PathBuf>,
    print_config: bool,
}

struct Failure {
    code: u8,
    message: String,
}

impl Failure {
    fn new(code: u8, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1).peekable();
    if args.peek().is_some_and(|arg| arg == "__shim") {
        args.next();
        std::process::exit(airspace_host::shim_main(args));
    }
    let flags = match parse(args) {
        Ok(Some(flags)) => flags,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("airspaced: {message}\n{USAGE}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    #[cfg(target_os = "linux")]
    let result = {
        let passed = take_passed_descriptors();
        if let Err(error) = airspace_host::raise_file_limit(FILE_LIMIT) {
            eprintln!("airspaced: cannot raise the open file limit: {error}");
        }
        run(flags, passed)
    };
    #[cfg(not(target_os = "linux"))]
    let result = run(flags);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("airspaced: {}", failure.message);
            ExitCode::from(failure.code)
        }
    }
}

fn parse(args: impl Iterator<Item = OsString>) -> Result<Option<Flags>, String> {
    let mut flags = Flags::default();
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        let text = arg.to_string_lossy();
        let (name, inline) = match text.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name.to_owned(), Some(value)),
            _ => (text.to_string(), None),
        };
        let slot = match name.as_str() {
            "-h" | "--help" => return Ok(None),
            "--print-config" if inline.is_none() => {
                flags.print_config = true;
                continue;
            }
            "--config" => &mut flags.config,
            "--state-dir" => &mut flags.state_dir,
            "--socket" => &mut flags.socket,
            _ => return Err(format!("unknown argument {text:?}")),
        };
        let value = match inline {
            Some(value) => OsString::from(value),
            None => args
                .next()
                .ok_or_else(|| format!("{name} requires a value"))?,
        };
        if value.is_empty() || slot.is_some() {
            return Err(format!("{name} takes one non-empty value"));
        }
        *slot = Some(PathBuf::from(value));
    }
    Ok(Some(flags))
}

#[cfg(not(target_os = "linux"))]
fn run(_: Flags) -> Result<(), Failure> {
    Err(Failure::new(EXIT_INTERNAL, "airspaced requires Linux"))
}

#[cfg(target_os = "linux")]
fn run(flags: Flags, passed: Vec<(String, OwnedFd)>) -> Result<(), Failure> {
    let config_path = flags.config.unwrap_or_else(|| {
        env_path("AIRSPACE_CONFIG").unwrap_or_else(|| {
            env_path("XDG_CONFIG_HOME")
                .unwrap_or_else(|| home().join(".config"))
                .join("airspace/machine.toml")
        })
    });
    let state_dir = resolve_state_dir(flags.state_dir, |name| std::env::var_os(name))
        .map_err(|error| Failure::new(EXIT_CONFIG, error.to_string()))?;
    let internal = |error: &dyn std::fmt::Display| Failure::new(EXIT_INTERNAL, error.to_string());
    let host = Arc::new(LinuxHost::new().map_err(|error| internal(&error))?);
    let facts = host.facts().map_err(|error| internal(&error))?;
    let text = match fs::read_to_string(&config_path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => {
            return Err(Failure::new(
                EXIT_CONFIG,
                format!("{}: {error}", config_path.display()),
            ));
        }
    };
    let config = MachineConfig::resolve_with_state_dir(text.as_deref(), &facts, &state_dir)
        .map_err(|error| {
            Failure::new(EXIT_CONFIG, format!("{}: {error}", config_path.display()))
        })?;
    if flags.print_config {
        print!("{}", config.to_toml());
        return Ok(());
    }
    let socket = flags
        .socket
        .unwrap_or_else(|| socket_path(|name| std::env::var_os(name)));
    let server = ServerConfig::new(socket, &config, &state_dir);
    let dashboard = config.dashboard.clone();
    let web = WebConfig {
        listen: dashboard.listen,
        lan: dashboard.lan,
        session_absolute_timeout: dashboard.session_absolute_timeout,
        session_idle_timeout: dashboard.session_idle_timeout,
        config_path: config_path.clone(),
        zone: TimeZone::system(),
        hosts: dashboard.hosts.clone(),
    };
    let deps = EngineDeps {
        state_dir,
        config_path,
        temp_root: std::env::temp_dir(),
        config,
        clock: Arc::new(SystemClock::new()),
        host: host.clone(),
        cgroups: job_groups(),
        spawner: host.clone(),
        ports: host,
        ids: Arc::new(WallIds),
        go: Arc::new(PreparedGoList(airspace_host::prepare_helper)),
        in_process: false,
        zone: TimeZone::system(),
    };
    let engine = open_engine(deps, passed).map_err(|error| match error {
        EngineError::DeclInvalid(message) => Failure::new(EXIT_CONFIG, message),
        error => internal(&error),
    })?;
    let running = start(server, engine).map_err(|error| internal(&error))?;
    notify_ready();
    if dashboard.enabled {
        let retry = WebConfig::LAN_RETRY;
        let lan = move |lan| match lan {
            Ok(addr) => eprintln!("airspaced: dashboard http://{addr}"),
            Err(error) => eprintln!(
                "airspaced: dashboard LAN off, trying again every {} s — {error}",
                retry.as_secs()
            ),
        };
        match web.serve_reporting(running.handle.clone(), retry, lan) {
            Ok(web) => {
                if dashboard.lan.is_some() {
                    eprintln!(
                        "airspaced: warning: dashboard LAN listener uses plain HTTP; session cookies travel in cleartext"
                    );
                }
                for addr in web.bound {
                    eprintln!("airspaced: dashboard http://{addr}");
                }
            }
            Err(WebError::Bind { addr, source }) => {
                eprintln!("airspaced: dashboard off — {addr}: {source}");
            }
            Err(error) => eprintln!("airspaced: dashboard off — {error}"),
        }
    }
    Err(internal(&running.wait()))
}

/// Takes what the service manager passed, then removes the variables so that nothing this process
/// starts believes they are its own. Only for the start of `main`.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn take_passed_descriptors() -> Vec<(String, OwnedFd)> {
    let passed = airspace_host::take_listen_fds(std::process::id(), |name| std::env::var_os(name));
    for name in ["LISTEN_PID", "LISTEN_FDS", "LISTEN_FDNAMES"] {
        // SAFETY: called from `main` before any thread exists, so nothing reads the environment
        // while it changes.
        unsafe { std::env::remove_var(name) };
    }
    passed
}

/// Queued work is kept safe only with a file store, a way to confirm what it holds, and secret
/// memory; without any of them the engine works as it does in-process and says why.
#[cfg(target_os = "linux")]
fn open_engine(
    mut deps: EngineDeps,
    passed: Vec<(String, OwnedFd)>,
) -> Result<Engine, EngineError> {
    let fds = FdStore::from_env(|name| std::env::var_os(name))
        .ok_or_else(|| "the service has no file descriptor store".to_owned())
        .and_then(|fds| match fds.missing_tool() {
            Some(tool) => Err(format!("{tool} is not on PATH")),
            None => Ok(fds),
        })
        .and_then(|fds| match airspace_host::protected_memory() {
            Ok(()) => Ok(fds),
            Err(error) => Err(format!("secret memory is unavailable: {error}")),
        });
    match fds {
        Ok(fds) => {
            deps.spawner = Arc::new(HeldLaunches(deps.spawner));
            Engine::open_with_inputs(deps, Arc::new(ServiceStore::new(fds, passed)))
        }
        Err(reason) => {
            // With no store to read them, what the manager passed is not this process's to close.
            std::mem::forget(passed);
            let mut engine = Engine::open(deps)?;
            engine.queued_work_is_not_kept(reason);
            Ok(engine)
        }
    }
}

/// Launches everything through a held shim, which gets its environment over a socket. A plain
/// launch, as used for hooks, would leave it readable as the shim's own.
#[cfg(target_os = "linux")]
struct HeldLaunches(Arc<dyn Spawner>);

#[cfg(target_os = "linux")]
impl Spawner for HeldLaunches {
    fn spawn(&self, request: SpawnRequest) -> Result<Spawned, HostError> {
        let held = self.0.hold(HeldRequest {
            spawn: request,
            capture: None,
            extra: Vec::new(),
        })?;
        let spawned = held.spawned.clone();
        held.release(None)?;
        Ok(spawned)
    }

    fn hold(&self, request: HeldRequest) -> Result<HeldShim, HostError> {
        self.0.hold(request)
    }

    fn signal_session(&self, sid: u32, signal: Signal) -> Result<usize, HostError> {
        self.0.signal_session(sid, signal)
    }

    fn read_exit(&self, exit_file: &Path) -> Result<Option<ExitRecord>, HostError> {
        self.0.read_exit(exit_file)
    }

    fn end_signal(&self, pid: u32) -> Option<OwnedFd> {
        self.0.end_signal(pid)
    }
}

/// A `Type=notify` unit needs this whether or not it has a file store, and `FdStore` is the only
/// sender, so it is told there is one.
#[cfg(target_os = "linux")]
fn notify_ready() {
    let manager = FdStore::from_env(|name| match name {
        "FDSTORE" => Some("1".into()),
        _ => std::env::var_os(name),
    });
    if let Some(manager) = manager
        && let Err(error) = manager.notify_ready()
    {
        eprintln!("airspaced: cannot tell the service manager it is ready: {error}");
    }
}

#[cfg(target_os = "linux")]
fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

#[cfg(target_os = "linux")]
fn home() -> PathBuf {
    env_path("HOME").unwrap_or_default()
}

/// The groups for jobs in the holder unit beside this service, never in the service's own group:
/// systemd cannot start a unit again while its own group has controllers enabled for children.
#[cfg(target_os = "linux")]
fn job_groups() -> Option<Arc<dyn Cgroups>> {
    let unit = own_service(&fs::read_to_string("/proc/self/cgroup").ok()?)?;
    let runtime = env_path("XDG_RUNTIME_DIR")
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", airspace_host::user_id())));
    Some(Arc::new(HolderGroups::for_service(
        &unit,
        std::process::id(),
        &runtime,
        Arc::new(Systemctl::default()),
    )))
}
