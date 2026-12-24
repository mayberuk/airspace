#![deny(unsafe_code)]

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
#[cfg(target_os = "linux")]
use std::{fs, io::ErrorKind, sync::Arc};

#[cfg(target_os = "linux")]
use airspace_decl::GoList;
#[cfg(target_os = "linux")]
use airspace_engine::{Engine, EngineDeps, EngineError};
#[cfg(target_os = "linux")]
use airspace_host::{
    Cgroups, HolderGroups, HostProbe as _, LinuxHost, SystemClock, Systemctl, own_service,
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
    match run(flags) {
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
fn run(flags: Flags) -> Result<(), Failure> {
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
    };
    let engine = Engine::open(EngineDeps {
        state_dir,
        config_path,
        config,
        clock: Arc::new(SystemClock::new()),
        host: host.clone(),
        cgroups: job_groups(),
        spawner: host.clone(),
        ports: host,
        ids: Arc::new(WallIds),
        go: Arc::new(GoList),
        in_process: false,
        zone: TimeZone::system(),
    })
    .map_err(|error| match error {
        EngineError::DeclInvalid(message) => Failure::new(EXIT_CONFIG, message),
        error => internal(&error),
    })?;
    let running = start(server, engine).map_err(|error| internal(&error))?;
    if dashboard.enabled {
        match airspace_web::serve(web, running.handle.clone()) {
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
