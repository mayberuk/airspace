use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::{BorrowedFd, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use jiff::Timestamp;
use rustix::io::FdFlags;

use crate::LinuxHost;
use crate::capture::Sink;
use crate::held::{HELD_ARG, HELD_RUN_ARG, held_main};
use crate::procfs::{ProcFs, raise_oom_score};
use crate::traits::{ExitRecord, JOB_OOM_SCORE, Signal, Spawner as _};

const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
const EXIT_SPAWN_FAILED: i32 = 125;
const EXIT_USAGE: i32 = 64;
pub(crate) const EXIT_INTERNAL: i32 = 70;
/// Added to the error number of a failed move into the command's group. `spawn` passes the number on
/// from the child, and without this it could not be told from a failure to start `/bin/sh`.
const REFUSED_BY_GROUP: i32 = 1 << 16;
const GROUP_ARG: &str = "--group-fd=";
const USAGE: &str =
    "usage: __shim [--group-fd=N] EXIT_FILE COMMAND | __shim --held | __shim --held-run";

pub fn stop_marker(exit_file: &Path) -> PathBuf {
    exit_file.with_extension("stop")
}

/// Tells the shim which inherited descriptor is the `cgroup.procs` of its command's group.
pub(crate) fn group_arg(procs: RawFd) -> String {
    format!("{GROUP_ARG}{procs}")
}

/// Body of the hidden `__shim [--group-fd=N] EXIT_FILE COMMAND` subcommand; `args` follow `__shim`.
/// Runs `COMMAND` under `/bin/sh -c` in the group that descriptor `N` opens, waits for it, writes
/// its [`ExitRecord`] to `EXIT_FILE` and returns the status the shim process should exit with.
/// `__shim --held` instead gets what to run, and leave to run it, over a socket on descriptor 3.
pub fn shim_main<I>(args: I) -> i32
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = args.into_iter().peekable();
    if let Some(mode) = args.next_if(|arg| arg == HELD_ARG || arg == HELD_RUN_ARG) {
        if args.next().is_some() {
            eprintln!("{USAGE}");
            return EXIT_USAGE;
        }
        return held_main(mode == HELD_RUN_ARG);
    }
    let group = args
        .next_if(|arg| arg.as_bytes().starts_with(GROUP_ARG.as_bytes()))
        .map(|arg| {
            arg.to_str()
                .and_then(|arg| arg.strip_prefix(GROUP_ARG))
                .and_then(|number| number.parse::<RawFd>().ok())
                .filter(|number| *number > 2)
        });
    let (group, Some(exit_file), Some(command), None) =
        (group, args.next(), args.next(), args.next())
    else {
        eprintln!("{USAGE}");
        return EXIT_USAGE;
    };
    let exit_file = PathBuf::from(exit_file);
    let group = match group {
        None => None,
        Some(None) => {
            eprintln!("{USAGE}");
            return EXIT_USAGE;
        }
        Some(Some(number)) => match inherited(number) {
            Ok(procs) => Some(procs),
            Err(err) => {
                return not_launched(&exit_file, None, "cannot use the command's group", &err);
            }
        },
    };
    let mut shell = Command::new("/bin/sh");
    shell.arg("-c").arg(&command);
    run(shell, group, &exit_file, None, None)
}

/// Runs the command to its end and writes its [`ExitRecord`], keeping its output if there is a `sink`.
pub(crate) fn run(
    mut command: Command,
    group: Option<OwnedFd>,
    exit_file: &Path,
    mut sink: Option<Sink>,
    program: Option<&str>,
) -> i32 {
    // The command gets its own process group so a signal sent to the session's job groups
    // spares the shim, which must outlive the command to record how it ended.
    command.process_group(0);
    if group.is_some() || program.is_some() {
        // Direct runs need fork/execvp's shell fallback for executable scripts without a shebang.
        place(&mut command, group, REFUSED_BY_GROUP);
    }
    if let Some(Err(err)) = sink.as_mut().map(|sink| sink.connect(&mut command)) {
        let what = "cannot connect the command's input and output";
        return not_started(exit_file, sink, what, &err, program.is_some());
    }
    // The command inherits it. It is only a preference, so a failure does not stop the job.
    let _ = raise_oom_score("self", JOB_OOM_SCORE);
    let spawned = command.spawn();
    // Holds the shim's last copy of the group's descriptor and of the command's ends of the pipes.
    drop(command);
    let mut child = match spawned {
        Ok(child) => child,
        Err(err) => {
            let refusal = err.raw_os_error().unwrap_or_default() - REFUSED_BY_GROUP;
            if refusal > 0 {
                let err = io::Error::from_raw_os_error(refusal);
                let what = if program.is_some() {
                    "cannot start the command in its group"
                } else {
                    "cannot start /bin/sh in the command's group"
                };
                return not_launched(exit_file, sink, what, &err);
            }
            if let Some(program) = program {
                let code = match err.kind() {
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => 127,
                    io::ErrorKind::PermissionDenied => 126,
                    _ => EXIT_SPAWN_FAILED,
                };
                return launch_failed(
                    exit_file,
                    sink,
                    code,
                    format!("cannot start \"{}\": {err}", program.escape_debug()),
                );
            }
            return not_started(exit_file, sink, "cannot start /bin/sh", &err, false);
        }
    };

    let sampler = PeakSampler::start();
    let status = match &mut sink {
        Some(sink) => sink.wait(&mut child),
        None => child.wait(),
    };
    let max_rss_kib = sampler.finish();
    let status = match status {
        Ok(status) => status,
        Err(err) => {
            eprintln!("airspace shim: cannot wait for the command: {err}");
            return EXIT_INTERNAL;
        }
    };
    // The scheduler can verify session ownership only while the shim lives.
    if rustix::process::getsid(None) == Ok(rustix::process::getpid())
        && (fs::remove_file(stop_marker(exit_file)).is_ok() || status.signal().is_some())
        && let Ok(host) = LinuxHost::new()
    {
        let _ = host.signal_session(std::process::id(), Signal::KILL);
    }
    let exports = matches!(sink, Some(Sink::Slot(_)));
    let output_lost = sink.is_some_and(|sink| sink.finish(status.success()));
    // Whoever reads a success goes on to read the exports.
    let exit_code = if exports && output_lost {
        Some(EXIT_INTERNAL)
    } else {
        status.code()
    };
    let record = ExitRecord {
        exit_code,
        signal: if exit_code.is_some() {
            None
        } else {
            status.signal()
        },
        ended_at: Timestamp::now(),
        max_rss_kib,
        launch_error: None,
        not_launched: false,
        output_lost,
    };
    let code = record
        .exit_code
        .or(record.signal.map(|signal| 128 + signal))
        .unwrap_or(EXIT_INTERNAL);
    finish(exit_file, &record, code)
}

/// Takes over a descriptor the spawner left open for this process, and keeps it from the command.
#[allow(unsafe_code)]
pub(crate) fn inherited(number: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: borrowed only to ask the kernel whether the number is open.
    let borrowed = unsafe { BorrowedFd::borrow_raw(number) };
    rustix::io::fcntl_setfd(borrowed, FdFlags::CLOEXEC)?;
    // SAFETY: the call above proved it open, and the spawner passed it for the shim alone to own.
    Ok(unsafe { OwnedFd::from_raw_fd(number) })
}

pub(crate) fn place_in_group(command: &mut Command, procs: OwnedFd) {
    place(command, Some(procs), 0);
}

/// Moves the child into the group before it becomes `command`. A refusal fails the spawn with the
/// kernel's error number plus `mark`.
#[allow(unsafe_code)]
fn place(command: &mut Command, procs: Option<OwnedFd>, mark: i32) {
    // SAFETY: the closure runs in the forked child before exec and makes one raw write to a
    // descriptor opened before the fork; it never allocates.
    unsafe {
        command.pre_exec(move || {
            if let Some(procs) = &procs {
                rustix::io::write(procs, b"0")
                    .map_err(|err| io::Error::from_raw_os_error(err.raw_os_error() + mark))?;
            }
            Ok(())
        });
    }
}

pub(crate) fn not_started(
    exit_file: &Path,
    sink: Option<Sink>,
    what: &str,
    err: &io::Error,
    run: bool,
) -> i32 {
    if run {
        return launch_failed(exit_file, sink, EXIT_SPAWN_FAILED, format!("{what}: {err}"));
    }
    let output_lost = report(sink, what, err);
    let record = ExitRecord {
        exit_code: Some(EXIT_SPAWN_FAILED),
        not_launched: false,
        output_lost,
        ..never_ran()
    };
    finish(exit_file, &record, EXIT_SPAWN_FAILED)
}

fn launch_failed(exit_file: &Path, sink: Option<Sink>, code: i32, reason: String) -> i32 {
    let record = ExitRecord {
        exit_code: Some(code),
        launch_error: Some(reason),
        not_launched: false,
        output_lost: sink.is_some_and(|sink| sink.finish(false)),
        ..never_ran()
    };
    finish(exit_file, &record, code)
}

fn not_launched(exit_file: &Path, sink: Option<Sink>, what: &str, err: &io::Error) -> i32 {
    let output_lost = report(sink, what, err);
    let record = ExitRecord {
        output_lost,
        ..never_ran()
    };
    finish(exit_file, &record, EXIT_SPAWN_FAILED)
}

/// Records a launch that was never released. It is an ordinary end for a held shim, so it leaves
/// no message in the job's log.
pub(crate) fn unreleased(exit_file: &Path) -> i32 {
    finish(exit_file, &never_ran(), 0)
}

fn never_ran() -> ExitRecord {
    ExitRecord {
        exit_code: None,
        signal: None,
        ended_at: Timestamp::now(),
        max_rss_kib: 0,
        launch_error: None,
        not_launched: true,
        output_lost: false,
    }
}

/// Puts the failure where the command's stderr would have gone, and returns whether it was lost.
fn report(sink: Option<Sink>, what: &str, err: &io::Error) -> bool {
    let message = format!("airspace shim: {what}: {err}");
    let Some(mut sink) = sink else {
        eprintln!("{message}");
        return false;
    };
    sink.note(&message);
    sink.finish(false)
}

fn finish(exit_file: &Path, record: &ExitRecord, code: i32) -> i32 {
    match write_atomically(exit_file, record) {
        Ok(()) => code,
        Err(err) => {
            eprintln!("airspace shim: cannot write {}: {err}", exit_file.display());
            EXIT_INTERNAL
        }
    }
}

/// A reader polling for the exit file must see either no file or a complete record, so the
/// record goes to a temporary name in the same directory and is renamed into place.
fn write_atomically(path: &Path, record: &ExitRecord) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "exit file has no name"))?;
    let mut temporary_name = OsString::from(".");
    temporary_name.push(name);
    temporary_name.push(format!(".{}.tmp", std::process::id()));
    let temporary = path.with_file_name(temporary_name);
    let mut file = File::create(&temporary)?;
    serde_json::to_writer(&mut file, record)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    fs::rename(&temporary, path)
}

/// Rejected: `getrusage(RUSAGE_CHILDREN)`, which needs libc or a rustix feature this crate does
/// not have. The peak is sampled from `/proc` instead, over every process of the shim's session.
struct PeakSampler {
    stop: mpsc::Sender<()>,
    worker: thread::JoinHandle<u64>,
}

impl PeakSampler {
    fn start() -> Self {
        let (stop, stopped) = mpsc::channel::<()>();
        let worker = thread::spawn(move || {
            let procfs = ProcFs::new("/proc", "/sys");
            let own = std::process::id();
            let Some(sid) = rustix::process::getsid(None)
                .ok()
                .and_then(|sid| u32::try_from(sid.as_raw_nonzero().get()).ok())
            else {
                return 0;
            };
            let mut peak = 0;
            loop {
                peak = peak.max(session_rss_kib(&procfs, sid, own));
                match stopped.recv_timeout(SAMPLE_INTERVAL) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    _ => return peak,
                }
            }
        });
        Self { stop, worker }
    }

    fn finish(self) -> u64 {
        let _ = self.stop.send(());
        self.worker.join().unwrap_or(0)
    }
}

/// The larger of the summed resident set and the biggest single high-water mark, so a short
/// spike in one process between samples still counts.
fn session_rss_kib(procfs: &ProcFs, sid: u32, own: u32) -> u64 {
    let Ok(members) = procfs.session_members(sid) else {
        return 0;
    };
    let mut sum = 0;
    let mut single = 0;
    for (pid, _) in members.into_iter().filter(|(pid, _)| *pid != own) {
        if let Some(memory) = procfs.pid_memory(pid) {
            sum += memory.rss_kib;
            single = single.max(memory.hwm_kib);
        }
    }
    sum.max(single)
}
