//! `aspc upgrade --when-safe` with the real binaries, under a stand-in for the user manager.

#[allow(dead_code)]
mod support;

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead as _, BufReader, Write as _};
use std::mem::ManuallyDrop;
use std::os::fd::{BorrowedFd, FromRawFd as _, OwnedFd};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use support::{Scope, wait_bounded};

const HANG: Duration = Duration::from_secs(30);
const UNIT: &str = "airspace.service";
const HOLDER: &str = "airspace-jobs.service";
const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEW: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// Both jobs end by themselves after 30 s, so a failed test cannot leave them running.
const RUN: &str = r#"echo $$ >>run.pid; i=0
while [ ! -e go ] && [ $i -lt 600 ]; do
i=$((i+1)); echo "out $i"; echo "err $i" >&2; sleep 0.05
done
echo $i >run.last; exit 7"#;
const GATE: &str = r#"version = 1
[steps.hold]
run = 'echo $$ >>gate.pid; echo "gate begins"; i=0; while [ ! -e go ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; echo "gate ends"; exit 3'
[gates]
holdg = ['hold']
"#;
const QUEUED: &str = r#"echo $$ >>queued.pid; echo "queued ran"; exit 5"#;

/// Hands its arguments to the test and gives back what the test answers.
const SYSTEMCTL: &str = r#"#!/bin/sh
echo "$*" >"${0%/*}/asked" || exit 1
{ read -r code; cat; } <"${0%/*}/answer"
exit "$code"
"#;

#[derive(Default)]
struct Unit {
    daemon: Option<Child>,
    failed: bool,
    changes: Vec<String>,
    refused: Vec<String>,
}

impl Unit {
    fn pid(&mut self) -> Option<u32> {
        let daemon = self.daemon.as_mut()?;
        if daemon.try_wait().unwrap().is_none() {
            return Some(daemon.id());
        }
        self.daemon = None;
        self.failed = true;
        None
    }

    fn stop(&mut self) {
        if let (Some(pid), Some(mut daemon)) = (self.pid(), self.daemon.take()) {
            let pid = Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
            kill_process(pid, Signal::TERM).unwrap();
            wait_bounded(&mut daemon);
        }
        self.failed = false;
    }
}

struct Host {
    scope: Scope,
    unit: Mutex<Unit>,
}

impl Host {
    fn unit(&self) -> MutexGuard<'_, Unit> {
        self.unit.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn serve(&self) {
        let bin = self.scope.path("bin");
        // Open for both, so that the end of one caller is not the end of the file.
        let asked = OpenOptions::new()
            .read(true)
            .write(true)
            .open(bin.join("asked"))
            .unwrap();
        for line in BufReader::new(asked).lines() {
            let line = line.unwrap();
            if line == "end" {
                return;
            }
            let (code, text) = self.answer(&line);
            let mut answer = File::options()
                .write(true)
                .open(bin.join("answer"))
                .unwrap();
            let _ = write!(answer, "{code}\n{text}");
        }
    }

    fn answer(&self, line: &str) -> (i32, String) {
        let mut unit = self.unit();
        let words: Vec<&str> = line.split(' ').collect();
        let text = match words[..] {
            ["--user", "show", "-p", property, "--value", "--", name] => match (name, property) {
                (UNIT, "ActiveState") => match (unit.pid(), unit.failed) {
                    (Some(_), _) => "active".into(),
                    (None, true) => "failed".into(),
                    (None, false) => "inactive".into(),
                },
                (UNIT, "MainPID") => unit.pid().unwrap_or(0).to_string(),
                (HOLDER, "ActiveState") => "active".into(),
                (UNIT | HOLDER, "ControlGroup") => format!("/airspace-test/none/{name}"),
                _ => return refuse(&mut unit, line),
            },
            ["--user", "daemon-reload"] | ["--user", "reset-failed", "--", UNIT] => String::new(),
            [
                "--user",
                change @ ("stop" | "start" | "restart"),
                "--",
                UNIT,
            ] => {
                unit.changes.push(change.to_owned());
                if change != "start" {
                    unit.stop();
                }
                if change != "stop" && unit.pid().is_none() && !self.start(&mut unit) {
                    return (1, "the daemon ended before it was ready\n".into());
                }
                String::new()
            }
            _ => return refuse(&mut unit, line),
        };
        (0, format!("{text}\n"))
    }

    /// Starts what the binary link leads to and waits until it listens. False if it ends first.
    fn start(&self, unit: &mut Unit) -> bool {
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.scope.path("daemon.log"))
            .unwrap();
        let mut command = self.scope.command("/bin/sh");
        command
            .arg("-c")
            .arg(r#"if [ -n "$LISTEN_FDS" ]; then export LISTEN_PID=$$; fi; exec "$0""#)
            .arg(self.scope.path("prefix/bin/airspaced"))
            .env("FDSTORE", "2048")
            .stdout(Stdio::null())
            .stderr(log);
        hand_over(&self.scope, &mut command);
        unit.daemon = Some(command.spawn().unwrap());
        let started = Instant::now();
        while unit.pid().is_some() {
            if UnixStream::connect(self.scope.path("aspc.sock")).is_ok() {
                return true;
            }
            assert!(started.elapsed() < HANG, "the daemon does not listen");
            thread::sleep(Duration::from_millis(10));
        }
        false
    }
}

fn refuse(unit: &mut Unit, line: &str) -> (i32, String) {
    unit.refused.push(line.to_owned());
    (1, format!("stand-in systemctl: unexpected {line}\n"))
}

/// Gives `command` the notify socket and the descriptors the manager keeps, as 3 and up.
#[allow(unsafe_code)]
fn hand_over(scope: &Scope, command: &mut Command) {
    command.env("NOTIFY_SOCKET", scope.manager().socket());
    let stored = scope.manager().stored();
    if stored.is_empty() {
        return;
    }
    let names: Vec<&str> = stored.iter().map(|(name, _)| name.as_str()).collect();
    command
        .env("LISTEN_FDS", names.len().to_string())
        .env("LISTEN_FDNAMES", names.join(":"));
    // Numbers above every target, or `dup2` could close a source it still has to place.
    let above = 3 + i32::try_from(names.len()).unwrap();
    let sources: Vec<OwnedFd> = stored
        .iter()
        .map(|(name, inode)| {
            let found: Vec<i32> = fs::read_dir("/proc/self/fd")
                .unwrap()
                .flatten()
                .filter(|entry| fs::metadata(entry.path()).is_ok_and(|file| file.ino() == *inode))
                .map(|entry| entry.file_name().to_str().unwrap().parse().unwrap())
                .collect();
            assert_eq!(found.len(), 1, "descriptors of {name}");
            // SAFETY: the manager in this process keeps the descriptor open while no daemon runs
            // that could ask it to drop one.
            let kept = unsafe { BorrowedFd::borrow_raw(found[0]) };
            rustix::io::fcntl_dupfd_cloexec(kept, above).unwrap()
        })
        .collect();
    // SAFETY: the child calls nothing but dup2 before its exec, on sources that `sources` keeps
    // open. `ManuallyDrop` keeps the made-up owner of a target number from closing it.
    unsafe {
        command.pre_exec(move || {
            for (number, source) in (3..).zip(&sources) {
                let mut target = ManuallyDrop::new(OwnedFd::from_raw_fd(number));
                rustix::io::dup2(source, &mut target)?;
            }
            Ok(())
        });
    }
}

fn wait_for<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(started.elapsed() < HANG, "waited too long for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Tells a process from a later one with the same pid. `None` once it has exited.
fn start_time(pid: u32) -> Option<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, fields) = stat.rsplit_once(") ")?;
    (!fields.starts_with('Z')).then(|| fields.split(' ').nth(19).unwrap().to_owned())
}

struct Client(Child);

impl Client {
    fn finish(mut self) -> (Option<i32>, String, String) {
        let read = |pipe: Option<Box<dyn std::io::Read + Send>>| {
            let mut pipe = pipe.unwrap();
            thread::spawn(move || {
                let mut text = String::new();
                pipe.read_to_string(&mut text).unwrap();
                text
            })
        };
        let stdout = read(self.0.stdout.take().map(|pipe| Box::new(pipe) as _));
        let stderr = read(self.0.stderr.take().map(|pipe| Box::new(pipe) as _));
        let code = wait_bounded(&mut self.0).code();
        (code, stdout.join().unwrap(), stderr.join().unwrap())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// An account with two imported versions, the old one installed and running.
struct Machine {
    host: Arc<Host>,
    /// Each job's process and its shim, with their start times.
    jobs: Vec<(u32, String)>,
}

impl Machine {
    /// `airspaced` is the daemon program of the new version, or the real one for `None`.
    fn new(airspaced: Option<&str>) -> Self {
        let scope = Scope::new();
        let bin = scope.path("bin");
        write_program(&bin.join("systemctl"), SYSTEMCTL);
        let made = Command::new("mkfifo")
            .args([bin.join("asked"), bin.join("answer")])
            .status()
            .unwrap();
        assert!(made.success());
        fs::write(scope.repo().join("airspace.toml"), GATE).unwrap();

        let real = Path::new(env!("CARGO_BIN_EXE_airspaced"));
        for version in [OLD, NEW] {
            let dir = scope.path("lib").join(version);
            fs::create_dir_all(dir.join("bin")).unwrap();
            fs::create_dir_all(dir.join("units")).unwrap();
            fs::copy(real.with_file_name("aspc"), dir.join("bin/aspc")).unwrap();
            fs::copy(real, dir.join("bin/airspaced")).unwrap();
            for unit in [UNIT, HOLDER] {
                fs::write(dir.join("units").join(unit), format!("# {version}\n")).unwrap();
            }
        }
        if let Some(text) = airspaced {
            write_program(&scope.path("lib").join(NEW).join("bin/airspaced"), text);
        }
        for folder in ["prefix/bin", "units"] {
            fs::create_dir_all(scope.path(folder)).unwrap();
        }
        symlink(OLD, scope.path("lib/current")).unwrap();
        for name in ["aspc", "airspaced"] {
            let target = scope.path("lib/current/bin").join(name);
            symlink(target, scope.path("prefix/bin").join(name)).unwrap();
        }
        for unit in [UNIT, HOLDER] {
            fs::write(scope.path("units").join(unit), format!("# {OLD}\n")).unwrap();
        }

        let host = Arc::new(Host {
            scope,
            unit: Mutex::default(),
        });
        thread::spawn({
            let host = Arc::clone(&host);
            move || host.serve()
        });
        let machine = Self {
            host,
            jobs: Vec::new(),
        };
        assert!(
            machine.host.start(&mut machine.host.unit()),
            "the old version did not start"
        );
        machine.write_manifests();
        machine
    }

    /// Both versions are the same build, so both name the commit that its daemon reports.
    fn write_manifests(&self) {
        let mut stream = UnixStream::connect(self.path("aspc.sock")).unwrap();
        stream.set_read_timeout(Some(HANG)).unwrap();
        let hello = json!({"type": "hello", "proto": 1, "client": "t", "client_version": "0"});
        writeln!(stream, "{hello}").unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        let hello: Value = serde_json::from_str(&line).unwrap();
        for version in [OLD, NEW] {
            let dir = self.path("lib").join(version);
            let files: serde_json::Map<String, Value> = [
                "bin/aspc".to_owned(),
                "bin/airspaced".to_owned(),
                format!("units/{UNIT}"),
                format!("units/{HOLDER}"),
            ]
            .into_iter()
            .map(|name| {
                let sum = Command::new("sha256sum")
                    .stdin(File::open(dir.join(&name)).unwrap())
                    .output()
                    .unwrap();
                let sum = String::from_utf8(sum.stdout).unwrap()[..64].to_owned();
                (name, sum.into())
            })
            .collect();
            let manifest = json!({"format": 1, "commit": hello["server"]["commit"],
                "version": "0.1.0", "files": files, "restart_safe": true, "state_epoch": 1,
                "shim_proto": 1, "inputs_format": 1});
            fs::write(dir.join("MANIFEST.json"), manifest.to_string()).unwrap();
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.host.scope.path(name)
    }

    fn repo(&self, name: &str) -> PathBuf {
        self.host.scope.repo().join(name)
    }

    fn aspc(&self, args: &[&str]) -> Client {
        let program = Path::new(env!("CARGO_BIN_EXE_airspaced")).with_file_name("aspc");
        let mut command = self.host.scope.command(program);
        command.env_remove("AIRSPACE_UNIT");
        Client(
            command
                .args(args)
                .env("AIRSPACE_LIB_DIR", self.path("lib"))
                .env("PREFIX", self.path("prefix"))
                .env("SYSTEMD_USER_DIR", self.path("units"))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }

    fn succeed(&self, args: &[&str]) -> String {
        let (code, stdout, stderr) = self.aspc(args).finish();
        assert_eq!(code, Some(0), "{args:?}: {stdout}{stderr}");
        stdout
    }

    fn status(&self) -> Value {
        serde_json::from_str(&self.succeed(&["--json", "status"])).unwrap()
    }

    /// Waits for a job to write its pid, and remembers it and its shim.
    fn started(&mut self, file: &str) {
        let pid = wait_for(file, || {
            let text = fs::read_to_string(self.repo(file)).ok()?;
            text.strip_suffix('\n')?.parse().ok()
        });
        for pid in [pid, self.host.scope.record_session(pid)] {
            self.jobs.push((pid, start_time(pid).unwrap()));
        }
    }

    /// The folder of the version whose program the service runs.
    fn running_version(&self) -> PathBuf {
        let pid = self.host.unit().pid().expect("the service is down");
        let program = fs::read_link(format!("/proc/{pid}/exe")).unwrap();
        program.parent().unwrap().parent().unwrap().to_path_buf()
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        if let Some(mut daemon) = self.host.unit().daemon.take() {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
        // Lets the jobs end before their folder goes away under them.
        let _ = fs::write(self.repo("go"), "");
        let started = Instant::now();
        while started.elapsed() < HANG
            && self
                .jobs
                .iter()
                .any(|(pid, born)| start_time(*pid).as_ref() == Some(born))
        {
            thread::sleep(Duration::from_millis(10));
        }
        let asked = File::options().write(true).open(self.path("bin/asked"));
        let _ = asked.and_then(|mut asked| writeln!(asked, "end"));
    }
}

fn write_program(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn ids(status: &Value, list: &str) -> Vec<(String, String)> {
    let mut ids: Vec<_> = status[list]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let word = |key: &str| row[key].as_str().unwrap().to_owned();
            (word("id"), word("job"))
        })
        .collect();
    ids.sort();
    ids
}

/// Upgrades with a run, a gate shard and a queued run in progress, and checks that the command
/// ends with `code`, that `serving` runs then and that all three go on as if nothing happened.
fn upgrade_under_work(airspaced: Option<&str>, code: i32, serving: &str) -> Machine {
    let mut machine = Machine::new(airspaced);
    let run = machine.aspc(&["--no-local", "run", "--", "sh", "-c", RUN]);
    let report = machine.path("report.json");
    let gate = machine.aspc(&[
        "--no-local",
        "gate",
        "holdg",
        "--guard",
        "off",
        "--print-logs",
        "all",
        "--report",
        report.to_str().unwrap(),
    ]);
    machine.started("run.pid");
    machine.started("gate.pid");
    machine.succeed(&["hold", "starts", "--for", "1h"]);
    let queued = machine.aspc(&["--no-local", "run", "--", "sh", "-c", QUEUED]);
    let before = wait_for("the work", || {
        let status = machine.status();
        let counts = [&status["running"], &status["queued"]].map(|list| list.as_array());
        (counts.map(|list| list.unwrap().len()) == [2, 1]).then_some(status)
    });
    let old_pid = machine.host.unit().pid();

    let (ended, stdout, stderr) = machine
        .aspc(&[
            "--json",
            "upgrade",
            "--when-safe",
            "--to",
            NEW,
            "--no-ci-fence",
        ])
        .finish();

    assert_eq!(ended, Some(code), "{stdout}{stderr}");
    let result: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(result["type"], "result", "{stdout}");
    assert_eq!(result["exit_code"], code);
    assert_eq!([&result["from"], &result["to"]], [OLD, NEW]);
    let lib = machine.path("lib");
    assert_eq!(machine.running_version(), lib.join(serving));
    assert_eq!(
        fs::read_link(lib.join("current")).unwrap(),
        Path::new(serving)
    );
    assert_eq!(
        fs::read_to_string(machine.path("units").join(UNIT)).unwrap(),
        format!("# {serving}\n")
    );
    assert_ne!(machine.host.unit().pid(), old_pid);
    for left in ["switch.json", "maintenance.json"] {
        assert!(!machine.path("state").join(left).exists(), "{left} is left");
    }

    for (pid, born) in &machine.jobs {
        assert_eq!(start_time(*pid).as_ref(), Some(born), "process {pid}");
    }
    let after = machine.status();
    for list in ["running", "queued"] {
        assert_eq!(ids(&after, list), ids(&before, list), "{list}");
    }
    assert_eq!(after["holds"], before["holds"]);
    assert!(!after["holds"]["starts"].is_null());
    assert!(!machine.repo("queued.pid").exists());

    fs::write(machine.repo("go"), "").unwrap();
    machine.succeed(&["release", "starts"]);
    let (code, stdout, stderr) = run.finish();
    assert_eq!(code, Some(7), "{stderr}");
    let last = fs::read_to_string(machine.repo("run.last")).unwrap();
    let last: u32 = last.trim().parse().unwrap();
    let lines = |name: &str| -> Vec<String> {
        (1..=last)
            .map(|number| format!("{name} {number}"))
            .collect()
    };
    assert_eq!(stdout.lines().collect::<Vec<_>>(), lines("out"));
    let printed: Vec<_> = stderr.lines().filter(|l| l.starts_with("err ")).collect();
    assert_eq!(printed, lines("err"));

    let (code, stdout, stderr) = gate.finish();
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    let printed = format!("{stdout}{stderr}");
    for line in ["gate begins", "gate ends"] {
        assert_eq!(printed.matches(line).count(), 1, "{line} in {printed}");
    }
    let report: Value = serde_json::from_slice(&fs::read(report).unwrap()).unwrap();
    let shard = &report["steps"][0]["shards"][0];
    assert_eq!([&shard["exit_code"], &shard["attempts"]], [3, 1]);

    let (code, stdout, stderr) = queued.finish();
    assert_eq!(
        (code, stdout.as_str()),
        (Some(5), "queued ran\n"),
        "{stderr}"
    );
    for file in ["run.pid", "gate.pid", "queued.pid"] {
        let pids = fs::read_to_string(machine.repo(file)).unwrap();
        assert_eq!(pids.lines().count(), 1, "{file}: a job was started again");
    }
    assert_eq!(machine.host.unit().refused, Vec::<String>::new());
    machine
}

#[test]
fn a_switch_keeps_a_run_a_gate_shard_and_a_queued_run_with_their_output_and_codes() {
    let machine = upgrade_under_work(None, 0, NEW);

    assert_eq!(machine.host.unit().changes, ["restart"]);
    assert_eq!(
        fs::read_link(machine.path("lib/previous")).unwrap(),
        Path::new(OLD)
    );
}

#[test]
fn a_new_version_that_never_becomes_healthy_is_taken_back_under_the_same_work() {
    let machine = upgrade_under_work(Some("#!/bin/sh\nexit 1\n"), 1, OLD);

    assert_eq!(machine.host.unit().changes.last().unwrap(), "start");
    assert!(!machine.path("lib/previous").exists());
}
