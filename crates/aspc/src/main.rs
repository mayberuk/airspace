#![deny(unsafe_code)]

mod cli;
mod client;
mod control_cmd;
mod follow;
mod hook;
mod import_cmd;
mod interrupt;
mod layout;
mod lint_cmd;
mod local;
mod mcp;
mod output;
mod profile_cmd;
mod render;
mod report_cmd;
mod repro_cmd;
mod serial_cmd;
#[cfg(target_os = "linux")]
mod setup;
mod top;
#[cfg(target_os = "linux")]
mod upgrade;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, IsTerminal as _, Write as _};
use std::os::fd::{AsFd as _, BorrowedFd};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use airspace_decl::{RepoDecl, SerialFile, load_repo, names_gatedir};
use airspace_engine::{Block, BlockState, EngineError, block_state};
use airspace_host::{HostProbe as _, LinuxHost};
use airspace_model::{
    IdSource as _, RequestKind, ThreadRange, WallIds, parse_duration, parse_size,
};
use airspace_proto::{
    Amount, AskedLimits, ExitCode, GateResult, Guard, LedgerRecordRef, Message, Outcome,
    PARENT_JOB_OP, PROTOCOL, Request, RequestOptions, Response, RunResult, SerialProposal,
    Severity, Threads, TruncatedGateResult,
};
use airspace_store::{DaemonOwner, StoreError, read_owner};
use airspace_term::progress::render_guard_skip;
use airspace_term::{Level, render_guard, render_progress};
use clap::Parser as _;
use clap::error::ErrorKind;
use jiff::Timestamp;
use serde::Serialize;

use output::{print_err, print_following, print_out};

use crate::cli::{Cli, Command as Verb, GateArgs, GuardArg, HookCommand, PrintLogs, RunArgs};
use crate::client::{Conn, Connect, Recovery};
use crate::follow::Follower;
use crate::local::{Backend, LocalEvents, Paths};

/// How long to go on printing when the client gives up on a run that may still be writing.
const LOST_DRAIN: Duration = Duration::from_secs(1);
/// How often a submission that no daemon has taken is tried again.
const SUBMIT_AGAIN: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub struct Failure {
    pub code: ExitCode,
    pub message: String,
}

impl Failure {
    pub fn new(code: ExitCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(ExitCode::Usage, message)
    }
}

pub type Done = Result<ExitCode, Failure>;

pub struct Ctx {
    pub json: bool,
    pub no_local: bool,
    pub socket: PathBuf,
    pub paths: Paths,
    pub cwd: PathBuf,
    pub out_level: Level,
    pub err_level: Level,
    /// `--rejoin-for`: how long to go on looking for a daemon that went away.
    pub rejoin_for: Option<Duration>,
    /// Set once the caller has been told that an upgrade holds the submission up.
    told_of_upgrade: Cell<bool>,
    closing: RefCell<Closing>,
}

#[derive(Default)]
struct Closing {
    /// Unset until a request is known: there is nothing to name before.
    id: Option<String>,
    /// The job's status alone does not show that airspace stopped it for resources.
    stopped_for_resources: bool,
    gate: Option<GateClosing>,
}

impl Closing {
    fn of(result: &RunResult) -> Self {
        Self {
            id: Some(result.id.clone()),
            stopped_for_resources: result.outcome == Outcome::ResourceInterrupted
                || (result.outcome == Outcome::Error && result.exit_code == 71),
            gate: None,
        }
    }
}

enum GateClosing {
    Full(String),
    Abbreviated(LedgerRecordRef),
}

impl GateClosing {
    fn say(&self, status: i32) {
        match self {
            Self::Full(line) => print_err(format_args!("{line} · exit {status}")),
            Self::Abbreviated(record) => print_err(format_args!(
                "aspc: gate {} result abbreviated, exit {status}. See request_finished in {}",
                record.id, record.path,
            )),
        }
    }
}

fn boot_id() -> Option<String> {
    LinuxHost::new().ok()?.boot_id().ok()
}

/// The maintenance block in force, read from its file because no daemon may be there to ask.
fn block_in(state_dir: &Path) -> Option<Block> {
    let boot_id = boot_id()?;
    match block_state(state_dir, &boot_id, Timestamp::now()) {
        BlockState::Blocked(block) => Some(block),
        BlockState::Open | BlockState::Ended(_) => None,
    }
}

fn claimed_in_this_boot(state_dir: &Path) -> bool {
    match read_owner(state_dir) {
        Ok(Some(owner)) => boot_id().is_some_and(|boot_id| boot_id == owner.boot_id),
        Ok(None) => false,
        Err(error) => matches!(error, StoreError::Json(_)),
    }
}

/// Sleeps in short steps, because a signal does not end a sleep.
fn nap(time: Duration) -> Result<(), Failure> {
    let started = Instant::now();
    loop {
        interrupt::check()?;
        let left = time.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Ok(());
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
}

fn env_var(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

impl Ctx {
    /// The same choices with the paths found anew, since an import can record another state folder.
    #[cfg(target_os = "linux")]
    fn again(&self) -> Result<Self, Failure> {
        Ok(Self {
            json: self.json,
            no_local: self.no_local,
            socket: self.socket.clone(),
            paths: Paths::from_env(env_var)
                .map_err(|error| Failure::new(ExitCode::DeclInvalid, error.to_string()))?,
            cwd: self.cwd.clone(),
            out_level: self.out_level,
            err_level: self.err_level,
            rejoin_for: self.rejoin_for,
            told_of_upgrade: Cell::new(false),
            closing: RefCell::default(),
        })
    }

    pub fn connect(&self) -> Result<Connect, Failure> {
        let connect = client::connect(&self.socket);
        interrupt::check()?;
        let connect = connect?;
        match &connect {
            Connect::Ready(conn) => conn.warn_version(),
            Connect::Absent if self.no_local => return Err(self.local_refused()),
            Connect::Absent => {}
        }
        Ok(connect)
    }

    fn rejoin_grace(&self) -> Duration {
        self.rejoin_for.unwrap_or_else(|| {
            self.config()
                .map_or(Duration::from_secs(30), |config| config.queue.client_grace)
        })
    }

    fn upgrade_limit(&self) -> Duration {
        self.rejoin_for.unwrap_or(client::LONGEST_BLOCK)
    }

    fn tell_of_upgrade(&self, goal: &str) {
        if !self.told_of_upgrade.replace(true) {
            print_err(format_args!(
                "aspc: airspace is being upgraded; waiting up to {} to {goal}",
                wait_text(self.upgrade_limit())
            ));
        }
    }

    /// As [`Ctx::connect`], for a request that was not sent yet. A daemon that is being replaced is
    /// waited for, so `Absent` means that none is coming.
    fn connect_or_wait(&self, goal: &str, fail_fast: bool) -> Result<Connect, Failure> {
        let mut since = Instant::now();
        let mut blocked = false;
        let mut told = false;
        loop {
            let answer = client::connect(&self.socket);
            interrupt::check()?;
            match &answer {
                Ok(Connect::Ready(conn)) => {
                    conn.warn_version();
                    return answer;
                }
                Err(failure) if failure.code != ExitCode::DaemonUnreachable => return answer,
                _ => {}
            }
            let block = block_in(&self.paths.state_dir);
            if blocked != block.is_some() {
                blocked = block.is_some();
                since = Instant::now();
            }
            let refused = block.map(|block| {
                let error = EngineError::Maintenance { until: block.until };
                Failure::new(ExitCode::Maintenance, error.to_string())
            });
            let limit = match (&refused, &answer) {
                (Some(_), _) if fail_fast => Duration::ZERO,
                (Some(_), _) => self.upgrade_limit(),
                (None, _) if claimed_in_this_boot(&self.paths.state_dir) => self.rejoin_grace(),
                (None, _) => Duration::ZERO,
            };
            let left = limit.saturating_sub(since.elapsed());
            if left.is_zero() {
                return match (refused, answer) {
                    (Some(refused), _) => Err(refused),
                    (None, Ok(Connect::Absent)) if self.no_local => Err(self.local_refused()),
                    (None, answer) => answer,
                };
            }
            if blocked {
                self.tell_of_upgrade(goal);
            } else if !told {
                told = true;
                print_err(format_args!(
                    "aspc: no daemon at {}, but one owns {}; waiting up to {} for it",
                    self.socket.display(),
                    self.paths.state_dir.display(),
                    wait_text(limit)
                ));
            }
            nap(left.min(SUBMIT_AGAIN))?;
        }
    }

    pub fn local_refused(&self) -> Failure {
        self.unreachable("--no-local refuses the in-process engine")
    }

    pub fn unreachable(&self, refusal: &str) -> Failure {
        Failure::new(
            ExitCode::DaemonUnreachable,
            format!("no daemon at {}; {refusal}", self.socket.display()),
        )
    }

    /// Answers a query or control request through the daemon, or through the in-process
    /// engine when no daemon answers; a write made in-process says so on stderr.
    pub fn request(&self, request: Request) -> Result<Response, Failure> {
        self.request_from(request).map(|(response, _)| response)
    }

    /// As [`Ctx::request`], also returning the daemon's version, or `None` when the
    /// in-process engine answered.
    pub fn request_from(&self, request: Request) -> Result<(Response, Option<String>), Failure> {
        let write = airspace_proto::is_write(&Message::Request(request.clone()));
        match local::backend(self)? {
            Backend::Daemon(mut conn) => {
                let response = client::check(client::round_trip(&mut conn, request)?)?;
                Ok((response, Some(conn.server_version)))
            }
            Backend::Local(mut engine) => {
                let response = client::check(local::control(&mut engine, request)?)?;
                if write {
                    print_err(format_args!(
                        "aspc: no daemon; applied in-process to {}",
                        self.paths.state_dir.display()
                    ));
                }
                Ok((response, None))
            }
        }
    }

    pub fn print_json(&self, value: &impl Serialize) -> Result<(), Failure> {
        print_out(&json_line(value)?)
    }

    /// The repository a verb acts on: `--repo`, else the nearest ancestor holding
    /// `airspace.toml`, else the git top level, else the working directory.
    pub fn repo(&self, explicit: Option<&Path>) -> Result<PathBuf, Failure> {
        if let Some(path) = explicit {
            return self.cwd.join(path).canonicalize().map_err(|error| {
                Failure::usage(format!("repository {}: {error}", path.display()))
            });
        }
        if let Some(found) = self
            .cwd
            .ancestors()
            .find(|dir| dir.join(airspace_decl::REPO_FILE).is_file())
        {
            return Ok(found.to_path_buf());
        }
        let toplevel = Command::new("git")
            .args(["rev-parse", "--show-toplevel"])
            .current_dir(&self.cwd)
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .map(|text| PathBuf::from(text.trim_end_matches('\n')));
        Ok(toplevel.unwrap_or_else(|| self.cwd.clone()))
    }

    pub fn config(&self) -> Result<airspace_model::MachineConfig, Failure> {
        local::load_config(&self.paths, &local::host_facts()?)
    }
}

fn main() {
    let args: Vec<OsString> = std::env::args_os().collect();
    if args.get(1).is_some_and(|arg| arg == "__tty_observer") {
        let _ = io::copy(&mut io::stdin(), &mut io::sink());
        return;
    }
    if args.get(1).is_some_and(|arg| arg == "__shim") {
        std::process::exit(airspace_host::shim_main(args.into_iter().skip(2)));
    }
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(error) => {
            let _ = error.print();
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                std::process::exit(0);
            }
            exit(ExitCode::Usage);
        }
    };
    if cli.no_local
        && matches!(
            cli.command,
            Verb::Check(_) | Verb::Lint(_) | Verb::Report { .. } | Verb::Hook(_)
        )
    {
        fail(&Failure::usage(
            "--no-local requires a daemon-backed command",
        ));
    }
    if let Verb::Hook(HookCommand::PreToolUse) = cli.command {
        hook::pre_tool_use();
        std::process::exit(0);
    }
    let level = |terminal: bool| airspace_term::detect(env_var, terminal);
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(_) if matches!(cli.command, Verb::Status { line: true, .. }) => PathBuf::new(),
        Err(error) => fail(&Failure::new(
            ExitCode::Internal,
            format!("working directory: {error}"),
        )),
    };
    let submission = match &cli.command {
        Verb::Run(args) => Some(&args.submission.token),
        Verb::Gate(args) => Some(&args.submission.token),
        Verb::Repro(args) => Some(&args.submission.token),
        Verb::Serial(cli::SerialCommand::Prove { submission, .. }) => Some(&submission.token),
        _ => None,
    };
    let submitting = submission.is_some();
    let rejoin_for = match &cli.command {
        Verb::Run(args) => args.rejoin.rejoin_for,
        Verb::Gate(args) => args.rejoin.rejoin_for,
        Verb::Repro(args) => args.rejoin.rejoin_for,
        Verb::Attach(args) => args.rejoin.rejoin_for,
        _ => None,
    };
    let ctx = Ctx {
        rejoin_for,
        told_of_upgrade: Cell::new(false),
        closing: RefCell::default(),
        json: cli.json,
        no_local: cli.no_local || submission.is_some_and(Option::is_some),
        socket: client::socket_path(cli.socket.as_deref(), env_var),
        paths: Paths::from_env(env_var)
            .unwrap_or_else(|error| fail(&Failure::new(ExitCode::DeclInvalid, error.to_string()))),
        cwd,
        out_level: level(io::stdout().is_terminal()),
        err_level: level(io::stderr().is_terminal()),
    };
    let changes_install = matches!(cli.command, Verb::Upgrade { .. } | Verb::Setup(_));
    if submitting || changes_install || matches!(cli.command, Verb::Attach(_)) {
        interrupt::install(changes_install).unwrap_or_else(|error| {
            let detail = format!("signal handler: {error}");
            fail(&Failure::new(ExitCode::Internal, detail))
        });
    }
    let closes = matches!(cli.command, Verb::Run(_) | Verb::Attach(_));
    let result = dispatch(&ctx, cli.command);
    conclude(&ctx, result, closes, submitting);
}

fn conclude(ctx: &Ctx, result: Done, closes: bool, submitting: bool) -> ! {
    let end = |code: ExitCode, why: Option<ExitCode>| -> ! {
        let status = code.code();
        let closing = ctx.closing.borrow();
        if let Some(gate) = &closing.gate {
            gate.say(status);
        }
        if closes {
            say_closing(&closing, status, why);
        }
        leave(code);
    };
    if let Some(signal) = interrupt::pending() {
        let code = ExitCode::Command(128 + signal.as_raw());
        match &result {
            Ok(ExitCode::Cancelled) => {
                print_err(format_args!("ERROR_CODE=cancelled"));
                end(code, Some(ExitCode::Cancelled));
            }
            Err(failure) if failure.code == ExitCode::Cancelled => {
                if submitting {
                    print_err(format_args!("ERROR_CODE=not_submitted"));
                }
                end(code, None);
            }
            _ => {}
        }
    }
    let code = match result {
        Ok(code) => {
            say_error_code(code);
            code
        }
        Err(failure) => {
            say_failure(&failure);
            failure.code
        }
    };
    end(code, Some(code));
}

/// The last line of `run` and `attach`, so that the tail of a log says how it ended. A reason is
/// given when the status is airspace's verdict rather than the job's own.
fn say_closing(closing: &Closing, status: i32, why: Option<ExitCode>) {
    let Some(id) = &closing.id else {
        return;
    };
    let why = if status == ExitCode::ResourceInterrupted.code() && closing.stopped_for_resources {
        ExitCode::ResourceInterrupted.slug()
    } else {
        why.filter(|code| *code != ExitCode::GateFailed)
            .and_then(ExitCode::slug)
    };
    let why = why.map_or_else(String::new, |why| format!(" ({why})"));
    print_err(format_args!("aspc: {id} exited {status}{why}"));
}

fn say_error_code(code: ExitCode) {
    if let Some(slug) = code.slug() {
        print_err(format_args!("ERROR_CODE={slug}"));
    }
}

fn say_failure(failure: &Failure) {
    if !failure.message.is_empty() {
        print_err(format_args!("aspc: {}", failure.message));
    }
    say_error_code(failure.code);
}

fn exit(code: ExitCode) -> ! {
    say_error_code(code);
    leave(code)
}

fn leave(code: ExitCode) -> ! {
    let _ = io::stdout().flush();
    std::process::exit(code.code());
}

fn fail(failure: &Failure) -> ! {
    say_failure(failure);
    leave(failure.code)
}

fn dispatch(ctx: &Ctx, command: Verb) -> Done {
    match command {
        Verb::Run(args) => run(ctx, args),
        Verb::Gate(args) => gate(ctx, args),
        Verb::Attach(args) => attach(ctx, args),
        Verb::Cancel { id, reason } => cancel(ctx, id, reason),
        Verb::Status { line: true, .. } => render::status_line(ctx),
        Verb::Status { full, section, .. } => render::status(ctx, full, section),
        Verb::Queue => render::queue(ctx),
        Verb::Mcp(args) => mcp::serve(ctx, &args),
        Verb::Why { id } => render::why(ctx, &id),
        Verb::Check(args) => render::check(ctx, args.repo.as_deref()),
        Verb::Lint(args) => lint_cmd::lint(ctx, &args),
        Verb::Serial(command) => serial_cmd::serial(ctx, command),
        Verb::Profile(args) => profile_cmd::profile(ctx, args.command),
        Verb::Hold(command) => control_cmd::hold(ctx, command),
        Verb::Release(command) => control_cmd::release(ctx, command),
        Verb::Limit {
            id,
            threads,
            reason,
        } => control_cmd::limit(ctx, id, &threads, reason),
        Verb::Config(cli::ConfigCommand::Set { key, value }) => {
            control_cmd::config_set(ctx, key, value)
        }
        Verb::Dashboard(cli::DashboardCommand::Token { rotate }) => {
            control_cmd::dashboard_token(ctx, rotate)
        }
        Verb::State(cli::StateCommand::PurgeLegacy { yes }) => local::purge_legacy(&ctx.paths, yes),
        Verb::Top { interval, once } => top::top(ctx, &interval, once),
        Verb::Report { days } => report_cmd::report(ctx, days),
        Verb::Repro(args) => repro_cmd::repro(ctx, args),
        Verb::Doctor => render::doctor(ctx),
        Verb::Setup(args) => setup(ctx, &args),
        Verb::Import { dir } => import_cmd::import(ctx, &dir),
        Verb::Upgrade {
            to, no_ci_fence, ..
        } => upgrade(ctx, to, no_ci_fence),
        Verb::Version => render::version(ctx),
        Verb::Hook(HookCommand::PreToolUse) => Ok(ExitCode::Success),
    }
}

#[cfg(target_os = "linux")]
fn setup(ctx: &Ctx, args: &cli::SetupArgs) -> Done {
    setup::setup(ctx, args)
}

#[cfg(not(target_os = "linux"))]
fn setup(_: &Ctx, _: &cli::SetupArgs) -> Done {
    Err(Failure::usage("aspc setup needs Linux"))
}

#[cfg(not(target_os = "linux"))]
fn upgrade(_: &Ctx, _: Option<String>, _: bool) -> Done {
    Err(Failure::usage("aspc upgrade needs systemd"))
}

#[cfg(target_os = "linux")]
struct SystemTimer(airspace_host::SystemClock);

#[cfg(target_os = "linux")]
impl airspace_host::Clock for SystemTimer {
    fn now_ms(&self) -> u64 {
        self.0.now_ms()
    }

    fn wall(&self) -> std::time::SystemTime {
        self.0.wall()
    }
}

#[cfg(target_os = "linux")]
impl upgrade::Timer for SystemTimer {
    fn sleep(&self, time: Duration) {
        std::thread::sleep(time);
    }
}

#[cfg(target_os = "linux")]
fn upgrade(ctx: &Ctx, to: Option<String>, no_ci_fence: bool) -> Done {
    let ended = switch_version(ctx, to, no_ci_fence);
    if ctx.json {
        let (code, message) = match &ended.result {
            Ok(message) => (0, message),
            Err(failure) => {
                let signal = interrupt::pending().filter(|_| failure.code == ExitCode::Cancelled);
                let code = signal.map_or(failure.code.code(), |signal| 128 + signal.as_raw());
                (code, &failure.message)
            }
        };
        let outside = ended.outside.as_ref().map(|runs| {
            runs.iter()
                .map(|(pid, program)| serde_json::json!({ "pid": pid, "program": program }))
                .collect::<Vec<_>>()
        });
        print_following(
            &serde_json::json!({
                "type": "result",
                "exit_code": code,
                "message": message,
                "from": ended.from,
                "to": ended.to,
                "outside": outside,
            })
            .to_string(),
        );
    } else {
        say_outside(&ended);
        if let Ok(message) = &ended.result {
            print_following(message);
        }
    }
    ended.result.map(|_| ExitCode::Success)
}

#[cfg(target_os = "linux")]
fn say_outside(ended: &upgrade::Ended) {
    for (pid, program) in ended.outside.iter().flatten() {
        print_err(format_args!(
            "aspc: process {pid} runs {program} outside airspace, as it started while no daemon was there"
        ));
    }
}

/// Switches as `aspc upgrade --when-safe` does and says each step, but not how it ended.
#[cfg(target_os = "linux")]
fn switch_version(ctx: &Ctx, to: Option<String>, no_ci_fence: bool) -> upgrade::Ended {
    // A closed pipe or terminal must not end a switch half-way, as `println` would.
    let say = |text: &str| print_err(format_args!("aspc: {text}"));
    let tell = |event: upgrade::Event<'_>| match event {
        upgrade::Event::Note(text) => say(text),
        upgrade::Event::Step { done: true, .. } => {}
        upgrade::Event::Step { step, .. } if ctx.json => {
            print_following(&serde_json::json!({ "type": "step", "step": step }).to_string());
        }
        upgrade::Event::Step { step, .. } => say(step.describe()),
    };
    let layout = layout::Layout::from_env(env_var);
    upgrade::run(
        &upgrade::World {
            layout: &layout,
            state_dir: &ctx.paths.state_dir,
            socket: &ctx.socket,
            processes: upgrade::service::Processes {
                root: "/proc".into(),
            },
            service: &upgrade::service::Systemd {
                mount: "/sys/fs/cgroup".into(),
            },
            fence: &upgrade::fence::Programs {
                limit: Duration::from_secs(30),
            },
            timer: &SystemTimer(airspace_host::SystemClock::new()),
            interrupted: &|| interrupt::pending().is_some(),
            tell: &tell,
        },
        &upgrade::Wanted {
            to,
            no_ci_fence,
            in_a_job: env_var("AIRSPACE_JOB_ID").is_some_and(|id| !id.is_empty()),
        },
    )
}

fn cancel(ctx: &Ctx, id: String, reason: Option<String>) -> Done {
    control_cmd::check(reason.as_deref())?;
    let Connect::Ready(mut conn) = ctx.connect()? else {
        return Err(ctx.unreachable("cancel needs a running daemon"));
    };
    let request = Request::Cancel { id };
    let response = client::check(control_cmd::send_control(&mut conn, request, reason)?)?;
    if !matches!(&response, Response::Applied { op, .. } if op == "cancel") {
        return Err(Failure::new(
            ExitCode::OutcomeUnknown,
            "unexpected reply to cancel",
        ));
    }
    if ctx.json {
        ctx.print_json(&response)?;
    } else if let Response::Applied { detail, .. } = &response {
        print_out(detail)?;
    }
    Ok(ExitCode::Success)
}

pub struct StdHandles {
    stdin: io::Stdin,
    stdout: io::Stdout,
    stderr: io::Stderr,
}

impl StdHandles {
    fn new() -> Self {
        Self {
            stdin: io::stdin(),
            stdout: io::stdout(),
            stderr: io::stderr(),
        }
    }

    fn fds(&self) -> [BorrowedFd<'_>; 3] {
        [self.stdin.as_fd(), self.stdout.as_fd(), self.stderr.as_fd()]
    }
}

pub enum Stream<'a> {
    Daemon {
        conn: Box<Conn>,
        socket: PathBuf,
        grace: Duration,
        recovery: Box<Recovery>,
        stdio: Option<StdHandles>,
        /// Set instead of `stdio` when the daemon hands over the output files.
        follower: Option<Box<Follower>>,
        fingerprint: Option<String>,
        /// The attach the caller asked for; `None` when this client submitted the request.
        attach: Option<Box<Request>>,
        options: Box<RequestOptions>,
        /// When the connection went away before any daemon accepted the request.
        lost_unaccepted: Option<Instant>,
        /// The job this gate was submitted from inside, until the warning about it is printed.
        nested_in: Option<String>,
    },
    Local(LocalEvents<'a>),
}

impl Stream<'_> {
    pub fn daemon(
        ctx: &Ctx,
        conn: Conn,
        stdio: Option<StdHandles>,
        fingerprint: Option<String>,
        follower: Option<Box<Follower>>,
        attach: Option<Request>,
        options: RequestOptions,
    ) -> Self {
        let grace = ctx.rejoin_grace();
        let state_dir = ctx.paths.state_dir.clone();
        let chosen = ctx.rejoin_for.is_some();
        let recovery = Recovery::new(grace)
            .unanswered_for(ctx.upgrade_limit())
            .longer_while(move || !chosen && block_in(&state_dir).is_some());
        Self::Daemon {
            conn: Box::new(conn),
            socket: ctx.socket.clone(),
            grace,
            recovery: Box::new(recovery),
            fingerprint,
            stdio,
            follower,
            attach: attach.map(Box::new),
            options: Box::new(options),
            lost_unaccepted: None,
            nested_in: None,
        }
    }

    /// Prints what the followed log holds now, giving up after `limit`.
    fn drain_output(&mut self, limit: Option<Duration>) {
        if let Self::Daemon {
            follower: Some(follower),
            ..
        } = self
        {
            follower.drain(limit);
        }
    }

    fn next(&mut self, id: Option<&str>, token: Option<&str>) -> Result<Option<Message>, Failure> {
        match self {
            Self::Local(events) => events.next(),
            Self::Daemon {
                conn,
                socket,
                recovery,
                fingerprint,
                stdio,
                follower,
                attach,
                options,
                lost_unaccepted,
                nested_in,
                ..
            } => {
                loop {
                    let received = match follower {
                        Some(follower) => follower.receive(conn),
                        None => conn.recv(),
                    };
                    let Ok(Some(message)) = received else { break };
                    if let Message::Response(response) = &message {
                        if let Some(follower) = follower
                            && follow_event(follower, conn, response)?
                        {
                            recovery.attached();
                            continue;
                        }
                        if stdio.is_some()
                            && !conn.accepted()
                            && let Some(request) = attach
                            && let Some(again) = client::attach_without_stdio(
                                response,
                                request,
                                socket,
                                Instant::now() + client::HELLO_TIMEOUT,
                                &mut client::sleep,
                            )
                        {
                            *stdio = None;
                            match again {
                                Ok(again) => **conn = again,
                                Err(_) => break,
                            }
                            continue;
                        }
                    }
                    warn_nested(nested_in, &message);
                    recovery.progressed();
                    return Ok(Some(message));
                }
                recovery.lost();
                if id.is_none() {
                    lost_unaccepted.get_or_insert_with(Instant::now);
                }
                recovery.unanswered(id.is_none() && attach.is_none());
                interrupt::check()?;
                let request = match (token, id) {
                    (Some(token), _) => Request::AttachSubmission {
                        submission_token: token.to_owned(),
                        fingerprint: fingerprint.clone(),
                    },
                    (None, Some(id)) => Request::Attach { id: id.to_owned() },
                    _ => {
                        return Err(Failure::new(
                            ExitCode::OutcomeUnknown,
                            "lost the daemon during attach",
                        ));
                    }
                };
                let name = id.unwrap_or("submission");
                print_err(format_args!("aspc: {name} lost the daemon; reattaching"));
                let awaiting_log = follower
                    .as_ref()
                    .is_some_and(|follower| !follower.has_log());
                let mut idle = |socket: Option<BorrowedFd<'_>>, until| match follower {
                    Some(follower) => follower.idle(socket, until),
                    None => client::sleep(socket, until),
                };
                let reply = client::recover(
                    conn,
                    socket,
                    &request,
                    recovery,
                    client::Rejoin {
                        stdio: stdio.as_ref().map(StdHandles::fds),
                        options: (**options).clone(),
                        unknown_is_final: id.is_none(),
                        awaiting_log,
                        idle: &mut idle,
                    },
                )?;
                if !matches!(&reply, Message::Response(Response::Error { .. })) {
                    print_err(format_args!("aspc: {name} reattached"));
                }
                Ok(Some(reply))
            }
        }
    }

    fn cancel(
        &mut self,
        id: Option<&str>,
        token: Option<&str>,
    ) -> Result<Option<Message>, Failure> {
        match self {
            Self::Local(events) => {
                let id =
                    id.ok_or_else(|| Failure::new(ExitCode::Internal, "missing local request id"))?;
                events.cancel(id.to_owned())?;
                while let Some(message) = events.next()? {
                    if matches!(message, Message::Response(Response::GateFinished { .. })) {
                        return Ok(Some(message));
                    }
                }
                Err(Failure::new(ExitCode::Internal, "missing local result"))
            }
            Self::Daemon {
                conn,
                socket,
                grace,
                fingerprint,
                ..
            } => {
                let token = token.ok_or_else(|| {
                    Failure::new(ExitCode::OutcomeUnknown, "missing submission token")
                })?;
                let request = Request::CancelSubmission {
                    submission_token: token.to_owned(),
                    fingerprint: fingerprint.clone().ok_or_else(|| {
                        Failure::new(ExitCode::OutcomeUnknown, "missing submission fingerprint")
                    })?,
                };
                let rejoin = client::Rejoin {
                    stdio: None,
                    options: RequestOptions::default(),
                    unknown_is_final: false,
                    awaiting_log: false,
                    idle: &mut client::sleep,
                };
                client::recover(conn, socket, &request, &mut Recovery::new(*grace), rejoin)
                    .map(Some)
            }
        }
    }

    fn query(&mut self, request: Request) -> Result<Response, Failure> {
        match self {
            Self::Local(events) => client::check(local::control(events.engine, request)?),
            Self::Daemon { socket, .. } => match client::connect(socket)? {
                Connect::Ready(mut conn) => client::check(client::round_trip(&mut conn, request)?),
                Connect::Absent => Err(Failure::new(
                    ExitCode::DaemonUnreachable,
                    "daemon stopped answering",
                )),
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SerialWrite {
    No,
    Yes,
    /// Re-attached: write only proposals the daemon is not keeping as pending for this gate.
    Unclaimed,
}

pub struct Follow {
    pub print_logs: PrintLogs,
    pub report: Option<PathBuf>,
    pub serial: SerialWrite,
    pub prove: Option<(u32, Option<u64>)>,
    /// `run` leaves stdout to the command, so its events are never printed as JSON.
    pub json_events: bool,
    pub limits: Option<AskedLimits>,
}

impl Follow {
    pub fn plain(print_logs: PrintLogs, report: Option<PathBuf>) -> Self {
        Self {
            print_logs,
            report,
            serial: SerialWrite::No,
            prove: None,
            json_events: true,
            limits: None,
        }
    }
}

fn json_line(value: &impl Serialize) -> Result<String, Failure> {
    serde_json::to_string(value)
        .map_err(|error| Failure::new(ExitCode::Internal, error.to_string()))
}

/// Follows one request's event stream to its terminal event, printing progress, and maps
/// the result to the exit code of the verb that submitted it.
fn follow(
    ctx: &Ctx,
    stream: &mut Stream<'_>,
    options: &Follow,
    observer: bool,
    token: Option<&str>,
) -> Done {
    let mut id: Option<String> = None;
    let mut json_events = options.json_events;
    loop {
        let mut next = stream.next(id.as_deref(), token);
        if let Some(signal) = interrupt::pending() {
            if observer {
                return Ok(ExitCode::Command(128 + signal.as_raw()));
            }
            match &next {
                Ok(Some(Message::Response(reply))) if reply.ends_follow() => {}
                Ok(Some(Message::Response(Response::Accepted { id: accepted, .. }))) => {
                    next = stream.cancel(Some(accepted), token);
                }
                _ => next = stream.cancel(id.as_deref(), token),
            }
        }
        let daemon = matches!(stream, Stream::Daemon { .. });
        let unconfirmed = |error: Failure| {
            if daemon
                && id.is_some()
                && matches!(error.code, ExitCode::Internal | ExitCode::UnknownId)
            {
                Failure::new(ExitCode::OutcomeUnknown, error.message)
            } else {
                error
            }
        };
        let Some(message) = next.map_err(unconfirmed)? else {
            return Err(Failure::new(
                ExitCode::Internal,
                "the request's event stream ended without a result",
            ));
        };
        let Message::Response(response) = message else {
            continue;
        };
        match response {
            Response::Accepted {
                id: accepted, run, ..
            } => {
                json_events &= !run;
                if id.is_none()
                    && let Some((runs, seed)) = options.prove
                {
                    announce_seeds(stream, &accepted, runs, seed);
                }
                id = Some(ctx.closing.borrow_mut().id.insert(accepted).clone());
            }
            Response::Error { code, message } => {
                let failure = unconfirmed(client::error_failure(&code, &message));
                match failure.code {
                    ExitCode::SubmissionConflict
                    | ExitCode::OutcomeUnknown
                    | ExitCode::ResultTruncated => return Err(failure),
                    ExitCode::Internal if observer && token.is_some() => {
                        return Err(Failure::new(ExitCode::OutcomeUnknown, message));
                    }
                    _ => interrupt::check()?,
                }
                return Err(failure);
            }
            Response::GateFinished { result, .. } => {
                return finish_gate(ctx, stream, *result, options);
            }
            Response::GateFinishedSummary(summary) => {
                return finish_gate_summary(ctx, &summary.result, options);
            }
            Response::RunFinished {
                id,
                reason,
                outcome,
                exit_code,
                waited_ms,
                wall_ms,
                peak_bytes,
            } => {
                let result = RunResult {
                    reason,
                    proto: PROTOCOL,
                    id,
                    outcome,
                    exit_code,
                    waited_ms,
                    wall_ms,
                    peak_bytes,
                    used: None,
                };
                stream.drain_output(None);
                return finish_run(ctx, stream, result, options.report.as_deref());
            }
            event => {
                if ctx.json && json_events && is_gate_event(&event) {
                    print_following(&json_line(&event).map_err(unconfirmed)?);
                }
                if let Some(line) = render_progress(&event, ctx.err_level) {
                    print_err(format_args!("{line}"));
                }
            }
        }
    }
}

fn is_gate_event(event: &Response) -> bool {
    matches!(
        event,
        Response::Queued { .. }
            | Response::Started { .. }
            | Response::Shard { .. }
            | Response::Preempted { .. }
    )
}

fn announce_seeds(stream: &mut Stream<'_>, id: &str, runs: u32, seed: Option<u64>) {
    let base = seed.or_else(
        || match stream.query(Request::GateDetail { id: id.into() }) {
            Ok(Response::GateDetail(detail)) => Some(detail.seed),
            _ => None,
        },
    );
    if let Some(base) = base {
        let seeds: Vec<String> = (0..runs)
            .map(|run| base.wrapping_add(u64::from(run)).to_string())
            .collect();
        print_err(format_args!("aspc: prove {id} seeds {}", seeds.join(", ")));
    }
}

#[derive(Serialize)]
struct GateReport<'a> {
    #[serde(flatten)]
    result: &'a GateResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    used: Option<airspace_proto::UseSummary>,
}

fn usage(stream: &mut Stream<'_>, id: &str) -> Option<airspace_proto::UseSummary> {
    if matches!(stream, Stream::Daemon { conn, .. } if !conn.server.why_pages) {
        return None;
    }
    let page = Request::WhyPage {
        id: id.into(),
        after: None,
        limit: 1,
    };
    match stream.query(page) {
        Ok(Response::WhyPage { finish, .. }) => finish?.used,
        _ => None,
    }
}

fn finish_run(
    ctx: &Ctx,
    stream: &mut Stream<'_>,
    mut result: RunResult,
    report: Option<&Path>,
) -> Done {
    *ctx.closing.borrow_mut() = Closing::of(&result);
    if let Some(reason) = &result.reason {
        print_err(format_args!("aspc: {reason}"));
    }
    if let Some(path) = report {
        result.used = usage(stream, &result.id);
        write_report(path, &result)?;
    } else if !ctx.json
        && result.wall_ms >= 5_000
        && let Some(used) = usage(stream, &result.id)
    {
        let average = used.cpu_seconds / Duration::from_millis(result.wall_ms).as_secs_f64();
        let limit = used
            .cpu_limit
            .map_or_else(String::new, |limit| format!(" of {limit}"));
        let waited = used.waited_ms.saturating_add(500) / 1000;
        print_err(format_args!(
            "used {average:.1}{limit} CPUs, peak {:.1}, waited {waited} s",
            used.cpu_peak
        ));
    }
    if result.outcome == Outcome::Queued {
        print_following(&result.id);
    }
    Ok(run_exit(result.outcome, result.exit_code))
}

pub fn run_exit(outcome: Outcome, exit_code: i32) -> ExitCode {
    match outcome {
        Outcome::Passed => ExitCode::Success,
        Outcome::Failed => ExitCode::Command(exit_code),
        Outcome::Queued => ExitCode::Queued,
        Outcome::Preempted => ExitCode::Preempted,
        Outcome::Cancelled => ExitCode::Cancelled,
        Outcome::Deadline => ExitCode::Deadline,
        _ => match exit_code {
            125 => ExitCode::SpawnFailed,
            126 => ExitCode::NotExecutable,
            127 => ExitCode::NotFound,
            0 | 70 if outcome == Outcome::Error => ExitCode::Internal,
            code => ExitCode::Command(code),
        },
    }
}

fn finish_gate(
    ctx: &Ctx,
    stream: &mut Stream<'_>,
    mut result: GateResult,
    options: &Follow,
) -> Done {
    let write = match options.serial {
        SerialWrite::No => false,
        SerialWrite::Yes => true,
        SerialWrite::Unclaimed => !left_to_the_daemon(stream, &result),
    };
    if write && !result.serial_written && !result.serial_proposals.is_empty() {
        let added = append_proposals(&result)?;
        result.serial_written = true;
        print_err(format_args!(
            "aspc: gate {} {added} serial proposal(s) written to {}",
            result.id,
            Path::new(&result.repo)
                .join(airspace_decl::SERIAL_FILE)
                .display()
        ));
    }
    for step in &result.steps {
        for guard in &step.guard {
            let proposed = result
                .serial_proposals
                .iter()
                .any(|item| item.step == step.step && item.unit == guard.unit);
            print_err(format_args!(
                "{}",
                render_guard(&result.id, guard, proposed, ctx.err_level)
            ));
        }
        for skip in &step.guard_skips {
            print_err(format_args!(
                "{}",
                render_guard_skip(&step.step, skip, ctx.err_level)
            ));
        }
    }
    if !result.serial_written {
        for proposal in &result.serial_proposals {
            print_err(format_args!(
                "aspc: gate {} proposes {} {} for the serial lane. To accept it:\n  {}",
                result.id,
                proposal.step,
                proposal.unit,
                accept_command(&result.repo, proposal)
            ));
        }
    }
    if let Some(missing) = result
        .resource_interruptions
        .iter()
        .find(|item| item.kind == "environment")
    {
        print_err(format_args!("aspc: {}", missing.detail));
    }
    for stopped in result.resource_interruptions.iter().filter(|item| {
        item.detail.starts_with("memory_cap:")
            || matches!(item.kind.as_str(), "deadline" | "profile")
    }) {
        // The deadline ends the gate as a whole, so its entry names no step.
        if stopped.step.is_empty() {
            print_err(format_args!("aspc: gate {}: {}", result.id, stopped.detail));
        } else {
            print_err(format_args!(
                "aspc: gate {} {} shard {}: {}",
                result.id, stopped.step, stopped.shard, stopped.detail
            ));
        }
    }
    print_logs(&result, options.print_logs);
    let code = gate_exit(&result, options.prove.is_some());
    let line = render_progress(
        &Response::GateFinished {
            id: result.id.clone(),
            result: Box::new(result.clone()),
        },
        ctx.err_level,
    );
    {
        let mut closing = ctx.closing.borrow_mut();
        closing.id = Some(result.id.clone());
        closing.gate = line.map(GateClosing::Full);
    }
    if ctx.json || options.report.is_some() {
        let report = GateReport {
            result: &result,
            used: usage(stream, &result.id),
        };
        if ctx.json {
            print_following(&json_line(&report)?);
        }
        if let Some(path) = &options.report {
            write_report(path, &report)?;
        }
    }
    if code == ExitCode::Queued && !ctx.json {
        print_following(&result.id);
    }
    Ok(code)
}

fn finish_gate_summary(ctx: &Ctx, result: &TruncatedGateResult, options: &Follow) -> Done {
    {
        let mut closing = ctx.closing.borrow_mut();
        closing.id = Some(result.summary.id.clone());
        closing.gate = Some(GateClosing::Abbreviated(result.ledger_record.clone()));
    }
    let code = gate_exit(&result.summary, options.prove.is_some());
    if ctx.json {
        print_following(&json_line(result)?);
    }
    if let Some(path) = &options.report {
        write_report(path, result)?;
    }
    if code == ExitCode::Queued && !ctx.json {
        print_following(&result.summary.id);
    }
    Ok(code)
}

fn accept_command(repo: &str, proposal: &SerialProposal) -> String {
    let mut command = String::from("aspc serial add");
    for (flag, value) in [
        ("repo", Some(repo)),
        ("step", Some(&*proposal.step)),
        ("unit", Some(&*proposal.unit)),
        ("reason", Some(&*proposal.reason)),
        ("evidence", Some(&*proposal.evidence)),
        ("note", proposal.note.as_deref()),
    ] {
        if let Some(value) = value {
            // Joined by `=`, so that a value with a leading dash is not taken for a flag.
            let _ = write!(command, " --{flag}={}", airspace_decl::shell_quote(value));
        }
    }
    command
}

/// Whether the proposals are not this client's to write: the daemon keeps them as pending, or the
/// gate was only to report them.
fn left_to_the_daemon(stream: &mut Stream<'_>, result: &GateResult) -> bool {
    match stream.query(Request::GateDetail {
        id: result.id.clone(),
    }) {
        Ok(Response::GateDetail(detail)) => {
            detail.guard.is_some_and(|guard| guard != Guard::Write)
                || result.serial_proposals.iter().any(|proposal| {
                    detail.proposals.iter().any(|pending| {
                        pending.step == proposal.step && pending.unit == proposal.unit
                    })
                })
        }
        _ => true,
    }
}

/// Appends the result's serial proposals to `airspace.serial.toml`, keeping every comment
/// and existing entry; returns how many were new.
pub fn append_proposals(result: &GateResult) -> Result<usize, Failure> {
    let repo = Path::new(&result.repo);
    let mut serial = SerialFile::load(repo).map_err(|error| decl_failure(&error))?;
    let mut text = String::from("version = 1\n");
    for proposal in &result.serial_proposals {
        let since = if is_local_date(&proposal.since) {
            proposal.since.clone()
        } else {
            jiff::ZonedDateTime::now().date().to_string()
        };
        text.push_str("[[serial]]\n");
        for (key, value) in [
            ("step", Some(&proposal.step)),
            ("unit", Some(&proposal.unit)),
            ("reason", Some(&proposal.reason)),
            ("evidence", Some(&proposal.evidence)),
            ("note", proposal.note.as_ref()),
        ] {
            if let Some(value) = value {
                let quoted = serde_json::to_string(value)
                    .map_err(|error| Failure::new(ExitCode::Internal, error.to_string()))?;
                let _ = writeln!(text, "{key} = {quoted}");
            }
        }
        let _ = writeln!(text, "since = {since}");
    }
    let proposals = SerialFile::parse(&text, serial.path())
        .map_err(|error| Failure::new(ExitCode::Internal, format!("serial proposal: {error}")))?;
    let added = serial
        .append(proposals.entries())
        .map_err(|error| decl_failure(&error))?;
    if added > 0 {
        serial.save().map_err(|error| decl_failure(&error))?;
    }
    Ok(added)
}

fn is_local_date(text: &str) -> bool {
    text.len() == 10 && text.parse::<jiff::civil::Date>().is_ok()
}

fn print_logs(result: &GateResult, mode: PrintLogs) {
    if mode == PrintLogs::None {
        return;
    }
    let mut stderr = io::stderr().lock();
    for step in &result.steps {
        for shard in &step.shards {
            let failed = matches!(
                shard.outcome,
                Outcome::Failed | Outcome::ResourceInterrupted
            );
            if (mode == PrintLogs::Failed && !failed) || shard.log.is_empty() {
                continue;
            }
            let _ = writeln!(
                stderr,
                "=== airspace {} shard {}/{} ({} units) ===",
                step.step,
                shard.shard,
                shard.of,
                shard.units.len()
            );
            match fs::read(&shard.log) {
                Ok(bytes) => {
                    let _ = stderr.write_all(&bytes);
                    if bytes.last().is_some_and(|byte| *byte != b'\n') {
                        let _ = writeln!(stderr);
                    }
                }
                Err(error) => {
                    let _ = writeln!(stderr, "aspc: {}: {error}", shard.log);
                }
            }
        }
    }
}

pub fn gate_exit(result: &GateResult, prove: bool) -> ExitCode {
    match result.outcome {
        Outcome::Passed => ExitCode::Success,
        Outcome::Failed | Outcome::Skipped if prove => ExitCode::ProveFailed,
        Outcome::Failed | Outcome::Skipped => {
            let step_failed = result
                .steps
                .iter()
                .any(|step| matches!(step.outcome, Outcome::Failed | Outcome::Skipped));
            let lint_error = result
                .lint
                .iter()
                .any(|finding| finding.severity == Severity::Error);
            if !step_failed && lint_error {
                ExitCode::LintFailed
            } else {
                ExitCode::GateFailed
            }
        }
        Outcome::ResourceInterrupted => ExitCode::ResourceInterrupted,
        Outcome::Cancelled => ExitCode::Cancelled,
        Outcome::Deadline => ExitCode::Deadline,
        Outcome::Queued => ExitCode::Queued,
        Outcome::Preempted => ExitCode::Preempted,
        Outcome::Error => ExitCode::Internal,
    }
}

/// Writes through a temporary sibling and a rename, so a reader never sees half a report.
pub fn write_report(path: &Path, value: &impl Serialize) -> Result<(), Failure> {
    let failure = |error: &dyn std::fmt::Display| {
        Failure::new(
            ExitCode::Internal,
            format!("report {}: {error}", path.display()),
        )
    };
    let mut bytes = serde_json::to_vec(value).map_err(|error| failure(&error))?;
    bytes.push(b'\n');
    let name = path
        .file_name()
        .ok_or_else(|| failure(&"not a file path"))?
        .to_string_lossy();
    let temporary = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let write = || -> io::Result<()> {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    };
    write().map_err(|error| {
        let _ = fs::remove_file(&temporary);
        failure(&error)
    })
}

pub fn decl_failure(error: &airspace_decl::DeclError) -> Failure {
    Failure::new(ExitCode::DeclInvalid, error.to_string())
}

fn submission_token(supplied: Option<String>) -> Result<String, Failure> {
    if let Some(token) = supplied {
        return Ok(token);
    }
    fs::read_to_string("/proc/sys/kernel/random/uuid")
        .map(|uuid| uuid.trim().to_owned())
        .map_err(|error| Failure::new(ExitCode::Internal, format!("submission token: {error}")))
}

fn gate(ctx: &Ctx, args: GateArgs) -> Done {
    let limits = exact_limits(args.limits.cpus, args.limits.memory.as_deref(), "--memory")?;
    let repo = ctx.repo(args.repo.as_deref())?;
    let decl = load_repo(&repo).map_err(|error| decl_failure(&error))?;
    let name = gate_name(args.name, decl.as_ref())?;
    let env = gate_env(&args.env, args.env_file.as_deref())?;
    let deadline_ms = args
        .deadline
        .as_deref()
        .map(|text| {
            parse_duration(text)
                .map(millis)
                .map_err(|error| Failure::usage(format!("--deadline {text}: {error}")))
        })
        .transpose()?;
    let guard = match args.guard {
        Some(GuardArg::Write) => Guard::Write,
        Some(GuardArg::Report) => Guard::Report,
        Some(GuardArg::Off) => Guard::Off,
        None => match decl
            .as_ref()
            .and_then(|decl| decl.defaults.guard)
            .map_or_else(|| ctx.config().map(|config| config.gate.guard), Ok)?
        {
            airspace_model::Guard::Write => Guard::Write,
            airspace_model::Guard::Report => Guard::Report,
            airspace_model::Guard::Off => Guard::Off,
        },
    };
    let request = Request::SubmitGate {
        submission_token: Some(submission_token(args.submission.token)?),
        id: None,
        repo: repo.to_string_lossy().into_owned(),
        gate: name,
        steps: args.steps,
        base: args.base,
        env,
        fallback_argv: (!args.command.is_empty()).then_some(args.command),
        fail_fast: args.fail_fast,
        deadline_ms,
        guard,
        label: args.label,
        client: args.client,
    };
    let options = Follow {
        print_logs: args.print_logs,
        report: args.report,
        serial: if guard == Guard::Write {
            SerialWrite::Yes
        } else {
            SerialWrite::No
        },
        prove: None,
        json_events: true,
        limits,
    };
    submit_streaming(ctx, request, &options)
}

pub fn submit_streaming(ctx: &Ctx, request: Request, options: &Follow) -> Done {
    let backend = match ctx
        .connect_or_wait("submit", fails_fast(&request))
        .map_err(|error| explain_limits_skew(error, options.limits.is_some()))?
    {
        Connect::Ready(conn) => Backend::Daemon(conn),
        Connect::Absent => local::backend(ctx)?,
    };
    match backend {
        Backend::Daemon(conn) => follow_daemon(ctx, conn, &request, options, false),
        Backend::Local(mut engine) => {
            interrupt::check()?;
            engine
                .refuse_during_maintenance()
                .and_then(|()| engine.refuse_pruned_repro(&request))
                .map_err(|error| local::engine_failure(&error))?;
            let mut beside = caller_options(ctx, |_| true, &request);
            beside.limits = options.limits;
            let mut stream = Stream::Local(local::submit(&mut engine, request, &beside)?);
            follow(ctx, &mut stream, options, false, None)
        }
    }
}

fn gate_name(name: Option<String>, decl: Option<&RepoDecl>) -> Result<String, Failure> {
    if let Some(name) = name {
        return Ok(name);
    }
    let Some(decl) = decl else {
        return Ok("default".into());
    };
    if decl.gates.contains_key("default") {
        return Ok("default".into());
    }
    let mut gates = decl.gates.keys();
    match (gates.next(), gates.next()) {
        (Some(only), None) => Ok(only.clone()),
        (None, _) => Err(Failure::usage(format!(
            "{} declares no gates",
            decl.file.display()
        ))),
        _ => Err(Failure::usage(format!(
            "{} declares several gates and none is named default; name one",
            decl.file.display()
        ))),
    }
}

fn gate_env(pairs: &[String], file: Option<&Path>) -> Result<BTreeMap<String, String>, Failure> {
    let mut env = BTreeMap::new();
    if let Some(file) = file {
        let text = fs::read_to_string(file)
            .map_err(|error| Failure::usage(format!("--env-file {}: {error}", file.display())))?;
        for (index, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line = line.strip_prefix("export ").unwrap_or(line);
            let (key, value) = split_pair(line).ok_or_else(|| {
                Failure::usage(format!(
                    "--env-file {}:{}: expected KEY=VALUE",
                    file.display(),
                    index + 1
                ))
            })?;
            env.insert(key, value);
        }
    }
    for pair in pairs {
        let (key, value) =
            split_pair(pair).ok_or_else(|| Failure::usage("--env expects KEY=VALUE"))?;
        env.insert(key, value);
    }
    Ok(env)
}

fn split_pair(text: &str) -> Option<(String, String)> {
    let (key, value) = text.split_once('=')?;
    let key = key.trim();
    (!key.is_empty() && !key.contains(char::is_whitespace))
        .then(|| (key.to_owned(), value.to_owned()))
}

pub fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// A quarter of a 32-thread host, so `hold-heavy` still counts an unsized job as heavy, while one
/// such job cannot reserve the whole machine.
const DEFAULT_RUN_MAX_THREADS: u32 = 8;

fn default_run_threads(available: u32) -> ThreadRange {
    ThreadRange {
        min: 1,
        max: available.min(DEFAULT_RUN_MAX_THREADS),
    }
}

fn names_gate_folder(command: &[String]) -> bool {
    command.iter().any(|word| names_gatedir(word))
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn exact_limits(
    cpus: Option<f64>,
    memory: Option<&str>,
    memory_flag: &str,
) -> Result<Option<AskedLimits>, Failure> {
    let memory = memory
        .map(|text| {
            let bytes = parse_size(text)
                .map_err(|error| Failure::usage(format!("{memory_flag} {text}: {error}")))?;
            let number = bytes as f64;
            if bytes == 0 || number as u128 != u128::from(bytes) {
                return Err(Failure::usage(format!(
                    "{memory_flag} {text}: expected an exactly representable size above 0"
                )));
            }
            Ok(Amount::Exact(number))
        })
        .transpose()?;
    Ok((cpus.is_some() || memory.is_some()).then_some(AskedLimits {
        cpu: cpus.map(Amount::Exact),
        memory,
    }))
}

fn enforceable_run_limit(args: &RunArgs) -> Option<&'static str> {
    if args.limits.cpus.is_some() {
        Some("--cpus")
    } else {
        args.limits.memory.as_ref().map(|_| "--memory")
    }
}

fn run(ctx: &Ctx, args: RunArgs) -> Done {
    // An instance can outlive a gate, so only a gate's own steps are given its folder.
    if names_gate_folder(&args.command) {
        return Err(Failure::usage("{gatedir} is only available to gate steps"));
    }
    let threads = match &args.threads {
        Some(text) => text
            .parse::<ThreadRange>()
            .map_err(|error| Failure::usage(format!("--threads {text}: {error}")))?,
        None => default_run_threads(
            std::thread::available_parallelism()
                .map_or(1, |count| u32::try_from(count.get()).unwrap_or(u32::MAX)),
        ),
    };
    let limits = exact_limits(
        args.limits.cpus,
        args.limits.memory.as_deref().or(args.mem.as_deref()),
        if args.mem.is_some() {
            "--mem"
        } else {
            "--memory"
        },
    )?;
    if env_var("AIRSPACE_JOB_ID").is_some_and(|value| !value.is_empty()) {
        if let Some(flag) = enforceable_run_limit(&args) {
            return Err(Failure::usage(format!(
                "cannot enforce {flag} for a command nested in an airspace job"
            )));
        }
        if ctx.no_local {
            ctx.connect()?;
        }
        if args.mem.is_some() {
            print_err(format_args!(
                "aspc: nested in an airspace job, so --mem sets no limit of its own"
            ));
        }
        return run_direct(ctx, &args.command, args.report.as_deref(), direct_id());
    }
    let required_flag = enforceable_run_limit(&args);
    let conn = match ctx
        .connect_or_wait("submit", args.fail_fast)
        .map_err(|error| explain_limits_skew(error, limits.is_some()))?
    {
        Connect::Ready(conn) => conn,
        Connect::Absent => {
            if let Some(flag) = required_flag {
                return Err(ctx.unreachable(&format!("cannot enforce {flag} without a daemon")));
            }
            if args.no_fallback {
                return Err(ctx.unreachable("--no-fallback refuses to run the command unmanaged"));
            }
            if args.threads.is_some()
                && let Ok(facts) = local::host_facts()
                && let Ok(config) = local::load_config(&ctx.paths, &facts)
            {
                airspace_engine::Engine::check_run_threads(&config, facts.threads, threads.min)
                    .map_err(|error| local::engine_failure(&error))?;
            }
            let unlimited = if args.mem.is_some() {
                " and without the --mem limit"
            } else {
                ""
            };
            print_err(format_args!(
                "aspc: no daemon at {} ({}); running the command directly, unmanaged{unlimited}",
                ctx.socket.display(),
                how_to_start(&ctx.paths.state_dir)
            ));
            let id = direct_id();
            ctx.closing.borrow_mut().id = Some(id.clone());
            return run_direct(ctx, &args.command, args.report.as_deref(), id);
        }
    };
    let cwd = ctx
        .cwd
        .to_str()
        .ok_or_else(|| Failure::usage("the working directory is not UTF-8"))?
        .to_owned();
    let request = Request::SubmitRun {
        argv: args.command,
        cwd,
        env: std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .collect(),
        threads: Threads {
            min: threads.min,
            max: threads.max,
        },
        mem_bytes: None,
        label: args.label,
        fail_fast: args.fail_fast,
        preemptible: !args.no_preempt,
        id: args.id,
        submission_token: Some(submission_token(args.submission.token)?),
    };
    let options = Follow {
        json_events: false,
        limits,
        ..Follow::plain(PrintLogs::Failed, args.report)
    };
    follow_daemon(ctx, conn, &request, &options, true)
}

/// Takes the events that are about a followed run's files; false for any other.
fn follow_event(
    follower: &mut Follower,
    conn: &mut Conn,
    response: &Response,
) -> Result<bool, Failure> {
    match response {
        Response::Output { input, .. } => {
            let mut fds = conn
                .take_fds(2 + usize::from(*input))
                .unwrap_or_default()
                .into_iter();
            let (Some(log), Some(index)) = (fds.next(), fds.next()) else {
                return Err(Failure::new(
                    ExitCode::OutcomeUnknown,
                    "the daemon named output files and sent none",
                ));
            };
            follower.attach(log, index, fds.next())?;
        }
        Response::OutputLost { job, .. } => {
            follower.incomplete(&format!("job {job} could not store all of it"));
        }
        _ => return Ok(false),
    }
    Ok(true)
}

fn fails_fast(request: &Request) -> bool {
    matches!(
        request,
        Request::SubmitRun {
            fail_fast: true,
            ..
        } | Request::SubmitGate {
            fail_fast: true,
            ..
        }
    )
}

fn how_to_start(state_dir: &Path) -> String {
    match read_owner(state_dir) {
        Ok(Some(DaemonOwner {
            unit: Some(unit), ..
        })) => format!("start it with: systemctl --user start {unit}"),
        _ => "start it with: airspaced".into(),
    }
}

fn wait_text(time: Duration) -> String {
    if time < Duration::from_secs(120) {
        format!("{} s", time.as_secs_f64().ceil())
    } else {
        format!("{} minutes", time.as_secs().div_ceil(60))
    }
}

/// Sends the submission until a daemon takes or refuses it. It never comes back to run the command
/// here: a daemon can record a submission and die before its answer arrives, and the next one runs
/// what was recorded.
fn submit(
    ctx: &Ctx,
    mut conn: Conn,
    request: &Request,
    options: &Follow,
    stdio: bool,
    token: Option<&str>,
) -> Done {
    let mut since = None;
    let mut lost = None;
    let mut unanswered = false;
    loop {
        let next = Instant::now() + SUBMIT_AGAIN;
        let sent = follow_once(ctx, conn, request, options, stdio, token, lost)?;
        match (&sent.result, sent.lost_unaccepted) {
            (Err(failure), None)
                if failure.code == ExitCode::Maintenance && !fails_fast(request) =>
            {
                lost = None;
                ctx.tell_of_upgrade("submit");
            }
            (Err(failure), Some(at)) if failure.code == ExitCode::UnknownId => {
                unanswered = true;
                lost = lost.or(Some(at));
            }
            // A refusal says nothing about the earlier send, which a daemon may have recorded. A token
            // conflict does: the token is another submission's, so this one was never recorded.
            (Err(failure), at)
                if (unanswered || at.is_some())
                    && !sent.accepted
                    && !matches!(
                        failure.code,
                        ExitCode::Cancelled
                            | ExitCode::ResultTruncated
                            | ExitCode::SubmissionConflict
                    ) =>
            {
                return Err(Failure::new(
                    ExitCode::OutcomeUnknown,
                    failure.message.clone(),
                ));
            }
            _ => return sent.result,
        }
        let since = *since.get_or_insert_with(|| lost.unwrap_or_else(Instant::now));
        conn = match connect_again(ctx, since, next, ctx.upgrade_limit()) {
            Ok(Some(conn)) => conn,
            Ok(None) if unanswered => {
                return Err(Failure::new(
                    ExitCode::OutcomeUnknown,
                    "the daemon went away before it answered, and none has taken the submission since",
                ));
            }
            Ok(None) => {
                return Err(Failure::new(
                    ExitCode::Maintenance,
                    "airspace is still being upgraded; nothing was accepted, so submit again later",
                ));
            }
            Err(failure) if unanswered && failure.code != ExitCode::Cancelled => {
                return Err(Failure::new(ExitCode::OutcomeUnknown, failure.message));
            }
            Err(failure) => return Err(failure),
        };
    }
}

/// None once `limit` has passed since `since`.
fn connect_again(
    ctx: &Ctx,
    since: Instant,
    mut next: Instant,
    limit: Duration,
) -> Result<Option<Conn>, Failure> {
    loop {
        let left = limit.saturating_sub(since.elapsed());
        nap(left.min(next.saturating_duration_since(Instant::now())))?;
        if since.elapsed() >= limit {
            return Ok(None);
        }
        next = Instant::now() + SUBMIT_AGAIN;
        match client::connect(&ctx.socket) {
            Ok(Connect::Ready(conn)) => return Ok(Some(conn)),
            Err(failure) if failure.code != ExitCode::DaemonUnreachable => return Err(failure),
            Ok(Connect::Absent) | Err(_) => {}
        }
    }
}

fn follow_daemon(ctx: &Ctx, conn: Conn, request: &Request, options: &Follow, stdio: bool) -> Done {
    let observer = is_attach(request);
    let token = match request {
        Request::AttachSubmission {
            submission_token, ..
        } => Some(submission_token.clone()),
        _ => request.submission_token().map(str::to_owned),
    };
    request.validate().map_err(Failure::usage)?;
    let result = if observer {
        follow_once(ctx, conn, request, options, stdio, token.as_deref(), None)
            .and_then(|sent| sent.result)
    } else {
        submit(ctx, conn, request, options, stdio, token.as_deref())
    };
    if let Err(error) = &result
        && error.code == ExitCode::OutcomeUnknown
        && let Some(token) = token
    {
        print_err(format_args!("SUBMISSION_TOKEN={token}"));
        if let Some(path) = &options.report {
            let unknown = serde_json::json!({
                "type": "outcome_unknown", "proto": PROTOCOL,
                "submission_token": token, "exit_code": ExitCode::OutcomeUnknown.code(),
            });
            if let Err(error) = write_report(path, &unknown) {
                print_err(format_args!("aspc: {}", error.message));
            }
        }
    }
    result
}

struct Sent {
    result: Done,
    accepted: bool,
    /// When the connection went away, if no daemon had accepted the request by then.
    lost_unaccepted: Option<Instant>,
}

fn is_attach(request: &Request) -> bool {
    matches!(
        request,
        Request::Attach { .. } | Request::AttachSubmission { .. }
    )
}

/// Sends the request on one connection and follows it. Fails only when nothing was sent.
fn follow_once(
    ctx: &Ctx,
    mut conn: Conn,
    request: &Request,
    options: &Follow,
    stdio: bool,
    token: Option<&str>,
    lost: Option<Instant>,
) -> Result<Sent, Failure> {
    let observer = is_attach(request);
    if options.limits.is_some() {
        if !conn.supports("limits") {
            return Err(limits_version(
                "the daemon does not support the limits option",
            ));
        }
        if stdio && !conn.supports("follow") {
            return Err(limits_version(
                "the daemon cannot follow a run submitted with limits",
            ));
        }
    }
    let stdio = stdio.then(StdHandles::new);
    let mut beside = caller_options(ctx, |option| conn.supports(option), request);
    beside.limits = options.limits;
    // Only a run or an attach comes with descriptors, and only those have output to follow.
    let follower = (stdio.is_some() && conn.supports("follow")).then(Box::<Follower>::default);
    let stdio = stdio.filter(|_| follower.is_none());
    beside.follow = follower.is_some();
    beside.rejoin_ms = ctx
        .rejoin_for
        .filter(|_| conn.supports("rejoin_ms"))
        .and_then(|duration| u64::try_from(duration.as_millis()).ok());
    let fingerprint = request.fingerprint_with(&beside);
    let attach = observer.then(|| request.clone());
    let rejoin = RequestOptions {
        follow: beside.follow,
        rejoin_ms: beside.rejoin_ms,
        ..RequestOptions::default()
    };
    interrupt::check()?;
    let sent = match &stdio {
        Some(handles) => conn.send_with_stdio(&Message::Request(request.clone()), handles.fds()),
        None => conn.send_request(request, &beside),
    };
    match sent {
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            return Err(Failure::usage(error.to_string()));
        }
        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
            return Err(client::lost(&error));
        }
        // A part of it may have arrived, so the reads that follow find the connection gone.
        Ok(()) | Err(_) => {}
    }
    let mut stream = Stream::daemon(ctx, conn, stdio, fingerprint, follower, attach, rejoin);
    if let Stream::Daemon {
        recovery,
        nested_in,
        ..
    } = &mut stream
    {
        recovery.lost_since(lost);
        *nested_in = beside.parent_job;
    }
    let result = follow(ctx, &mut stream, options, observer, token);
    stream.drain_output(Some(LOST_DRAIN));
    let (accepted, lost_unaccepted) = match stream {
        Stream::Daemon {
            conn,
            lost_unaccepted,
            ..
        } => (conn.accepted(), lost_unaccepted),
        Stream::Local(_) => (false, None),
    };
    Ok(Sent {
        result,
        accepted,
        lost_unaccepted,
    })
}

fn warn_nested(nested_in: &mut Option<String>, message: &Message) {
    if let Some(job) = take_confirmed_parent(nested_in, message) {
        print_err(format_args!(
            "aspc: this gate runs inside job {job}, which keeps its own threads until the gate ends"
        ));
    }
}

fn take_confirmed_parent(nested_in: &mut Option<String>, message: &Message) -> Option<String> {
    match message {
        Message::Response(Response::Applied { op, detail })
            if op == PARENT_JOB_OP && nested_in.as_ref() == Some(detail) =>
        {
            nested_in.take()
        }
        _ => None,
    }
}

fn limits_version(message: &str) -> Failure {
    Failure::new(
        ExitCode::VersionSkew,
        format!(
            "{message}. This requires airspace {} or newer with limits support. Upgrade airspace and restart airspaced",
            client::CLIENT_VERSION
        ),
    )
}

fn explain_limits_skew(error: Failure, limited: bool) -> Failure {
    if limited && error.code == ExitCode::VersionSkew {
        limits_version(&error.message)
    } else {
        error
    }
}

/// HOME, PATH and the machine's `client.pass_env` names for the submissions whose steps would
/// otherwise get the daemon's, and the job that a gate or repro is submitted from inside. Nothing
/// else of this environment is sent.
fn caller_options(ctx: &Ctx, supports: impl Fn(&str) -> bool, request: &Request) -> RequestOptions {
    let mut options = RequestOptions::default();
    if matches!(
        request,
        Request::SubmitGate { .. } | Request::SubmitRepro { .. }
    ) && supports("parent_job")
    {
        options.parent_job = env_var("AIRSPACE_JOB_ID")
            .and_then(|id| id.into_string().ok())
            .filter(|id| !id.is_empty());
    }
    let planned = matches!(
        request,
        Request::SubmitGate { .. } | Request::SubmitRepro { .. } | Request::SerialProve { .. }
    );
    if !planned || !supports("caller_env") {
        return options;
    }
    // A broken machine config must not stop a submission that needed nothing else from it.
    let passed = ctx.config().map_or_else(
        |failure| {
            print_err(format_args!(
                "aspc: client.pass_env cannot be read, so only HOME and PATH are sent: {}",
                failure.message
            ));
            Vec::new()
        },
        |config| config.client.pass_env,
    );
    let names: BTreeSet<&str> = ["HOME", "PATH"]
        .into_iter()
        .chain(passed.iter().map(String::as_str))
        .collect();
    for name in names {
        match env_var(name).map(OsString::into_string) {
            Some(Ok(value)) => {
                options.caller_env.insert(name.into(), value);
            }
            Some(Err(_)) => print_err(format_args!(
                "aspc: {name} is not UTF-8, so it is not sent to the daemon"
            )),
            None => {}
        }
    }
    options
}

fn direct_id() -> String {
    WallIds.request_id(RequestKind::Run).to_string()
}

fn run_direct(ctx: &Ctx, command: &[String], report: Option<&Path>, id: String) -> Done {
    // A broken machine config must not stop a command that runs without the daemon.
    let grace = ctx
        .config()
        .map_or(Duration::from_secs(10), |config| config.stop.grace);
    let (program, args) = command
        .split_first()
        .ok_or_else(|| Failure::usage("run needs a command after --"))?;
    let mut child = Command::new(program);
    child.args(args).process_group(0);
    let started = Instant::now();
    interrupt::check()?;
    let status = child
        .spawn()
        .and_then(|mut child| interrupt::wait_direct(&mut child, grace))
        .map_err(|error| spawn_failure(program, &error))?;
    let interrupted = interrupt::pending();
    let exit_code = interrupted
        .map(|signal| 128 + signal.as_raw())
        .or_else(|| status.code())
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1);
    let result = RunResult {
        reason: None,
        proto: PROTOCOL,
        id,
        outcome: if interrupted.is_some() {
            Outcome::Cancelled
        } else if exit_code == 0 {
            Outcome::Passed
        } else {
            Outcome::Failed
        },
        exit_code,
        waited_ms: 0,
        wall_ms: millis(started.elapsed()),
        peak_bytes: 0,
        used: None,
    };
    if let Some(report) = report {
        write_report(report, &result)?;
    }
    Ok(if interrupted.is_some() {
        ExitCode::Cancelled
    } else if exit_code == 0 {
        ExitCode::Success
    } else {
        ExitCode::Command(exit_code)
    })
}

fn spawn_failure(program: &str, error: &io::Error) -> Failure {
    let code = match error.kind() {
        io::ErrorKind::NotFound => ExitCode::NotFound,
        io::ErrorKind::PermissionDenied => ExitCode::NotExecutable,
        _ => ExitCode::SpawnFailed,
    };
    Failure::new(code, format!("{program}: {error}"))
}

fn attach(ctx: &Ctx, args: cli::AttachArgs) -> Done {
    ctx.closing.borrow_mut().id.clone_from(&args.id);
    let absent = || ctx.unreachable("attach needs a running daemon");
    let conn = match ctx.connect_or_wait("attach", false) {
        Ok(Connect::Ready(conn)) => conn,
        Ok(Connect::Absent) => return Err(absent()),
        // The code says that nothing was accepted, but this request may have been.
        Err(failure) if failure.code == ExitCode::Maintenance => return Err(absent()),
        Err(failure) => return Err(failure),
    };
    let request = if let Some(submission_token) = args.submission_token {
        Request::AttachSubmission {
            submission_token,
            fingerprint: None,
        }
    } else {
        let id = args.id.unwrap();
        Request::Attach { id }
    };
    let options = Follow {
        serial: SerialWrite::Unclaimed,
        ..Follow::plain(PrintLogs::Failed, args.report)
    };
    // A run can have any id, even one like a gate's, so the daemon decides whether stdio is used.
    follow_daemon(ctx, conn, &request, &options, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_warning_requires_parent_confirmation() {
        let mut parent = Some("s-1".to_owned());
        let accepted = Message::Response(Response::Accepted {
            id: "g-1".into(),
            state: airspace_proto::AcceptedState::Queued,
            run: false,
        });
        let confirmation = Message::Response(Response::Applied {
            op: PARENT_JOB_OP.into(),
            detail: "s-1".into(),
        });

        assert_eq!(take_confirmed_parent(&mut parent, &accepted), None);
        assert_eq!(
            take_confirmed_parent(&mut parent, &confirmation).as_deref(),
            Some("s-1")
        );
        assert_eq!(take_confirmed_parent(&mut parent, &confirmation), None);
    }

    #[test]
    fn a_run_may_use_the_shell_variable_and_the_escaped_gate_folder() {
        assert!(names_gate_folder(&["--out={gatedir}".to_owned()]));
        assert!(!names_gate_folder(&[
            "${gatedir}".to_owned(),
            "{{gatedir}}".to_owned()
        ]));
    }

    #[test]
    fn unsized_run_asks_for_at_most_eight_threads() {
        for (available, max) in [(32, 8), (8, 8), (4, 4)] {
            let threads = default_run_threads(available);
            assert_eq!((threads.min, threads.max), (1, max), "{available} CPUs");
        }
    }
}
