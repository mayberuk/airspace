//! `aspc upgrade` against a scripted service manager, process table and clock. The daemon is a
//! thread on a real socket, and the fence programs are real shell scripts.
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead as _, BufReader, ErrorKind, Read as _, Write as _};
use std::net::Shutdown;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use airspace_host::Clock;
use airspace_host::fake::FakeClock;
use airspace_proto::{ExitCode, MAX_BLOCK_MS};
use airspace_store::{StateDirLock, lock_state_dir};
use serde_json::{Value, json};

/// The crate has no library, so the modules are compiled in here with what they use of it.
#[path = "../src/layout.rs"]
#[allow(dead_code)]
mod layout;
#[path = "../src/local.rs"]
#[allow(dead_code)]
mod local;
#[path = "../src/upgrade/mod.rs"]
#[allow(dead_code)]
mod upgrade;

mod output {
    pub fn print_out(text: &str) -> Result<(), super::Failure> {
        panic!("an upgrade printed {text:?} itself");
    }

    pub fn print_err(text: std::fmt::Arguments<'_>) {
        panic!("an upgrade printed {text} itself");
    }
}

mod interrupt {
    pub fn pending() -> Option<rustix::process::Signal> {
        panic!("an upgrade looked for a signal itself");
    }
}

pub type Done = Result<ExitCode, Failure>;

pub struct Conn;

#[allow(dead_code)]
pub enum Connect {
    Ready(Conn),
    Absent,
}

pub struct Ctx {
    pub paths: local::Paths,
}

impl Ctx {
    #[allow(clippy::unused_self)]
    pub fn connect(&self) -> Result<Connect, Failure> {
        panic!("an upgrade asked for an engine of its own");
    }
}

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

use layout::{Layout, Link};
use upgrade::fence::{Action, Answer, Fence, Programs};
use upgrade::journal::Step;
use upgrade::service::{Processes, Service, Systemd};
use upgrade::{Ended, Event, Timer, Wanted, World};

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BUNDLE_UNIT: &str = "units/airspace.service";
const UNIT: &str = "airspace-test.service";
const HOLDER: &str = "airspace-test-jobs.service";
const OWN_GROUP: &str = "/slice/airspace-test.service";
const HOLDER_GROUP: &str = "/slice/airspace-test-jobs.service";
const START: u64 = 1_800_000_000;
const SECOND: u64 = 1_000;
const MINUTE: u64 = 60 * SECOND;
const HANG: Duration = Duration::from_secs(30);
const LEGACY_UNIT: &str = "[Service]\nExecStart=%h/.local/bin/airspaced\nDelegate=yes\n";
const LEDGER: &str = "ledger.jsonl";
const ARCHIVE: &str = "ledger.20260101T000000.000000000.0000000000.jsonl";
const VARIABLE: &str = "OLD_TOKEN";
const SECRET: &str = "s3cret-value";
const REMOVED: &str = "removed environment values that an older version saved in plain text: \
                       3 records in 2 files";

/// Unwinds out of the command as a kill would end it. Nothing of the scripted machine acts for a
/// dead command, so the clean-up that runs on the way out changes nothing.
struct Killed;

#[derive(Clone, Debug, PartialEq)]
struct Work {
    id: String,
    /// More than one makes it a gate.
    steps: u32,
    step_ms: u64,
}

struct Running {
    work: Work,
    ends_ms: u64,
}

type Hook = Box<dyn FnOnce(&Machine) + Send>;

fn wait_until_refused(socket: &Path) {
    // A child forked by another test thread holds the closed listener open until it execs.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match UnixStream::connect(socket) {
            Err(error) => {
                assert_eq!(error.kind(), ErrorKind::ConnectionRefused);
                return;
            }
            Ok(_) => assert!(
                Instant::now() < deadline,
                "the old listener on {} still accepts after 5 s",
                socket.display()
            ),
        }
        thread::sleep(Duration::from_millis(1));
    }
}

struct Daemon {
    pid: u32,
    /// The words of its program file, which script how it behaves.
    program: String,
    stopping: Arc<Mutex<bool>>,
    accepting: JoinHandle<()>,
    _owner: StateDirLock,
}

/// What the daemon's end or start found in the ledger files.
#[derive(Debug, PartialEq)]
struct Seen {
    at: &'static str,
    values: usize,
    ms: u64,
}

#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct State {
    daemon: Option<Daemon>,
    failed: bool,
    holder_active: bool,
    loaded_unit: String,
    next_pid: u32,
    running: Vec<Running>,
    queued: Vec<Work>,
    open_gates: Vec<&'static str>,
    /// Starts are held by a person.
    hold: Option<String>,
    own_group: Vec<(u32, String)>,
    holder_group: Vec<(u32, String)>,
    leave_on_stop: Vec<(u32, String)>,
    refuse_stop: bool,
    /// Fails the next stop only.
    refuse_next_stop: bool,
    /// The next stop reports success and ends nothing.
    ignore_next_stop: bool,
    refuse_next_pid: bool,
    /// Another process takes the state folder as the daemon ends, and keeps it until the next
    /// daemon starts.
    take_over: bool,
    other_owner: Option<StateDirLock>,
    seen: Vec<Seen>,
    panic_on_reload: bool,
    /// Fails the next reload only.
    refuse_reload: bool,
    after_reload: Option<Hook>,
    /// Runs this file at the next start in place of the installed one.
    start_instead: Option<PathBuf>,
    log: Vec<String>,
    requests: Vec<String>,
    lost: Vec<String>,
    /// Jobs that ended in an error of airspace's own.
    errors: Vec<String>,
    at: Vec<(u64, Hook)>,
    on_step: Vec<(Step, bool, Hook)>,
    steps: Vec<(Step, bool)>,
    notes: Vec<String>,
    events: u32,
    kill_at: Option<u32>,
    dead: bool,
    interrupted: bool,
    clock_jump: Duration,
    /// Open connections with their time of arrival, by number.
    open: BTreeMap<u32, (UnixStream, u64)>,
    /// How many clients keep a connection open on purpose.
    held: usize,
}

struct Machine {
    dir: tempfile::TempDir,
    layout: Layout,
    clock: FakeClock,
    state: Mutex<State>,
    settled: Condvar,
}

struct Fixture(Arc<Machine>);

impl std::ops::Deref for Fixture {
    type Target = Arc<Machine>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.0.end_daemon();
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn script(path: &Path, text: &str) {
    write(path, text);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn sha(path: &Path) -> String {
    let file = File::open(path).unwrap();
    let output = Command::new("sha256sum").stdin(file).output().unwrap();
    String::from_utf8(output.stdout).unwrap()[..64].to_owned()
}

fn word<'a>(program: &'a str, name: &str) -> Option<&'a str> {
    program
        .split_whitespace()
        .find_map(|word| word.strip_prefix(name)?.strip_prefix('='))
}

impl Machine {
    fn new() -> Arc<Self> {
        // The temporary folder of the account can be too long for a socket's name.
        let dir = tempfile::Builder::new()
            .prefix("asp-")
            .tempdir_in("/tmp")
            .unwrap();
        let root = dir.path().to_path_buf();
        let layout = Layout::from_env(|name| {
            if name == "AIRSPACE_UNIT" {
                return Some(UNIT.into());
            }
            let path = match name {
                "HOME" => "home",
                "AIRSPACE_LIB_DIR" => "lib",
                "PREFIX" => "prefix",
                "SYSTEMD_USER_DIR" => "units",
                "XDG_CONFIG_HOME" => "config",
                "XDG_STATE_HOME" => "xdg-state",
                "AIRSPACE_CONFIG" => "machine.toml",
                _ => return None,
            };
            Some(root.join(path).into())
        });
        for folder in ["state", "run", "lib", "proc/sys/kernel/random"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        write(&root.join("machine.toml"), "# settings\n");
        write(&root.join("proc/sys/kernel/random/boot_id"), "boot-1\n");
        symlink("/proc/self/net", root.join("proc/net")).unwrap();
        // `runner` holds the exit code of `status`, and `fenced` exists while the fence is up.
        script(
            &layout.fence_dir.join("ci"),
            &format!(
                "#!/bin/sh\ncd '{}' || exit 9\n\
                 echo \"$1 $AIRSPACE_UPGRADE_ID $AIRSPACE_UPGRADE_UNTIL\" >>fence.log\n\
                 if [ -e slow-$1 ]; then sleep 20; fi\n\
                 if [ -e fail-$1 ]; then exit 3; fi\n\
                 case $1 in\n\
                 fence) echo up >fenced ;;\n\
                 status) if [ -e runner ]; then exit \"$(cat runner)\"; fi ;;\n\
                 release) rm -f fenced ;;\n\
                 *) exit 9 ;;\n\
                 esac\n",
                root.display()
            ),
        );
        Arc::new(Self {
            dir,
            layout,
            clock: FakeClock::new(UNIX_EPOCH + Duration::from_secs(START)),
            state: Mutex::new(State {
                next_pid: 1_000,
                ..State::default()
            }),
            settled: Condvar::new(),
        })
    }

    /// A machine as it is before the first switch: plain files, and a daemon of the old kind.
    fn legacy() -> Fixture {
        let machine = Self::new();
        write(
            &machine.layout.bin.join("airspaced"),
            "legacy limits=cgroup\n",
        );
        write(&machine.layout.bin.join("aspc"), "old aspc\n");
        write(&machine.layout.units.join(UNIT), LEGACY_UNIT);
        write(
            &machine.layout.units.join(format!("{UNIT}.d/10.conf")),
            "[Service]\nNice=5\n",
        );
        machine.layout.capture_legacy().unwrap().unwrap();
        machine.boot();
        Fixture(machine)
    }

    /// A machine that already runs version A.
    fn versioned() -> Fixture {
        Self::versioned_with("")
    }

    fn versioned_with(traits: &str) -> Fixture {
        let machine = Self::new();
        machine.import(A, traits);
        let version = machine.layout.version(A).unwrap();
        machine.layout.install_units(&version).unwrap();
        machine.layout.activate(A, None).unwrap();
        machine.state().holder_active = true;
        machine.boot();
        Fixture(machine)
    }

    fn boot(self: &Arc<Self>) {
        self.reload();
        self.start(UNIT).unwrap();
        self.state().log.clear();
    }

    /// Makes an imported version. `traits` go into its daemon's program file.
    fn import(&self, commit: &str, traits: &str) {
        self.import_with(commit, traits, 1);
    }

    fn import_with(&self, commit: &str, traits: &str, epoch: u32) {
        let dir = self.layout.lib.join(commit);
        let mut files = serde_json::Map::new();
        for (name, text) in [
            (
                "bin/airspaced",
                format!("new commit={commit} epoch={epoch} {traits}\n"),
            ),
            ("bin/aspc", format!("aspc {commit}\n")),
            (
                BUNDLE_UNIT,
                format!("[Unit]\nWants=airspace-jobs.service\n# {commit}\n"),
            ),
            (
                "units/airspace-jobs.service",
                format!("# holder {commit}\n"),
            ),
            ("install.sh", "install\n".to_owned()),
            ("uninstall.sh", "uninstall\n".to_owned()),
        ] {
            write(&dir.join(name), &text);
            files.insert(name.to_owned(), sha(&dir.join(name)).into());
        }
        let manifest = json!({"format": 1, "commit": commit, "version": "0.1.0", "files": files,
            "restart_safe": true, "state_epoch": epoch, "shim_proto": 1, "inputs_format": 1});
        write(&dir.join("MANIFEST.json"), &manifest.to_string());
        let order = u64::from(commit.as_bytes()[0]);
        File::options()
            .write(true)
            .open(dir.join("MANIFEST.json"))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(START + order))
            .unwrap();
    }

    fn legacy_name(&self) -> String {
        fs::read_dir(&self.layout.lib)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .find(|name| name.starts_with("legacy-"))
            .unwrap()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn socket(&self) -> PathBuf {
        self.path("run/aspc.sock")
    }

    fn log(&self, entry: impl Into<String>) {
        self.state().log.push(entry.into());
    }

    fn after(&self, ms: u64, hook: impl FnOnce(&Machine) + Send + 'static) {
        let at = self.clock.now_ms() + ms;
        self.state().at.push((at, Box::new(hook)));
    }

    fn on_step(&self, step: Step, done: bool, hook: impl FnOnce(&Machine) + Send + 'static) {
        self.state().on_step.push((step, done, Box::new(hook)));
    }

    /// One more moment at which the command can be killed.
    fn event(&self) {
        let mut state = self.state();
        state.events += 1;
        if state.kill_at == Some(state.events) {
            state.dead = true;
            drop(state);
            resume_unwind(Box::new(Killed));
        }
    }

    fn proc_entry(&self, pid: u32, parent: u32, args: &[&str], name: &str, group: &str) {
        let dir = self.path("proc").join(pid.to_string());
        write(
            &dir.join("stat"),
            &format!("{pid} ({name}) S {parent} 1 1\n"),
        );
        write(&dir.join("cmdline"), &format!("{}\0", args.join("\0")));
        write(&dir.join("comm"), &format!("{name}\n"));
        write(&dir.join("cgroup"), &format!("0::{group}\n"));
    }

    fn end_process(&self, pid: u32) {
        let _ = fs::remove_dir_all(self.path("proc").join(pid.to_string()));
    }

    /// Starts what the binary link leads to, as the service manager would.
    fn start_daemon(self: &Arc<Self>) -> Result<(), String> {
        let instead = self.state().start_instead.take();
        let file = instead.unwrap_or_else(|| self.layout.bin.join("airspaced"));
        let exe = file.canonicalize().map_err(|error| error.to_string())?;
        let program = read(&exe).trim().to_owned();
        let mut state = self.state();
        assert_eq!(
            state.loaded_unit,
            self.layout.active_unit_text(),
            "the unit was started without a reload after its file changed"
        );
        let legacy = program.starts_with("legacy");
        if !legacy {
            state.holder_active = true;
        }
        let occupied = legacy && !(state.own_group.is_empty() && state.holder_group.is_empty());
        if program.contains("broken") || occupied {
            state.failed = true;
            return Err("the job failed".into());
        }
        state.failed = false;
        let epoch = word(&program, "epoch").map(str::to_owned);
        let mut kept = Vec::new();
        for work in std::mem::take(&mut state.queued) {
            // A queued request outlives a restart only in a store of the same format.
            if legacy
                || !work
                    .id
                    .ends_with(&format!("@{}", epoch.as_deref().unwrap_or("")))
            {
                state.lost.push(work.id);
            } else {
                kept.push(work);
            }
        }
        state.queued = kept;
        for Running { work, .. } in std::mem::take(&mut state.running) {
            let epoch = epoch.as_deref().unwrap_or("");
            if work.id.ends_with(&format!("@{epoch}")) {
                let ends_ms = self.clock.now_ms() + work.step_ms;
                state.running.push(Running { work, ends_ms });
            } else {
                state.lost.push(work.id);
            }
        }
        state.next_pid += 1;
        let pid = state.next_pid;
        state.other_owner = None;
        drop(state);
        let owner = lock_state_dir(&self.path("state")).map_err(|error| error.to_string())?;
        self.look("start");

        let socket = self.socket();
        if socket.exists() {
            wait_until_refused(&socket);
            fs::remove_file(&socket).unwrap();
        }
        let listener = UnixListener::bind(&socket).unwrap();
        self.proc_entry(pid, 1, &["airspaced"], "airspaced", OWN_GROUP);
        symlink(&exe, self.path("proc").join(format!("{pid}/exe"))).unwrap();
        let stopping = Arc::new(Mutex::new(false));
        let accepting = thread::spawn({
            let machine = Arc::clone(self);
            let stopping = Arc::clone(&stopping);
            let program = program.clone();
            move || {
                for (number, stream) in listener.incoming().enumerate() {
                    if *stopping.lock().unwrap() {
                        return;
                    }
                    let stream = stream.unwrap();
                    let key = pid * 1_000_000 + u32::try_from(number).unwrap();
                    let now = machine.clock.now_ms();
                    let copy = stream.try_clone().unwrap();
                    machine.state().open.insert(key, (copy, now));
                    let machine = Arc::clone(&machine);
                    let program = program.clone();
                    thread::spawn(move || {
                        machine.serve(stream, pid, &program);
                        machine.state().open.remove(&key);
                        machine.settled.notify_all();
                    });
                }
            }
        });
        self.state().daemon = Some(Daemon {
            pid,
            program,
            stopping,
            accepting,
            _owner: owner,
        });
        Ok(())
    }

    fn look(&self, at: &'static str) {
        let values = [LEDGER, ARCHIVE]
            .iter()
            .filter_map(|name| fs::read_to_string(self.path("state").join(name)).ok())
            .map(|text| text.matches(SECRET).count())
            .sum();
        let ms = self.clock.now_ms();
        self.state().seen.push(Seen { at, values, ms });
    }

    fn values_seen(&self) -> Vec<(&'static str, usize)> {
        let state = self.state();
        state
            .seen
            .iter()
            .map(|seen| (seen.at, seen.values))
            .collect()
    }

    /// Writes the ledger files with `env` in the three records that older versions saved it in.
    fn write_ledger(&self, env: &Value) {
        for (name, rows) in ledger(env) {
            write(&self.path("state").join(name), &lines(&rows));
        }
        self.state().seen.clear();
    }

    #[track_caller]
    fn assert_ledger(&self, env: &Value) {
        for (name, rows) in ledger(env) {
            assert_eq!(self.ledger_rows(name), rows, "{name}");
        }
    }

    fn ledger_rows(&self, name: &str) -> Vec<Value> {
        read(&self.path("state").join(name))
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn break_archive(&self) -> String {
        let path = self.path("state").join(ARCHIVE);
        let text = read(&path) + &format!("{{\"v\":1,\"rec\":\"{SECRET}\"}}\n");
        write(&path, &text);
        text
    }

    fn quarantine(&self) -> PathBuf {
        let log = self.path("state/legacy-quarantine/2026-12-13T00:00:00Z/hooks/s-old.log");
        write(&log, &format!("export {VARIABLE}={SECRET}\n"));
        log
    }

    fn submit_running_and_queued(&self) {
        self.submit("run@1", 1, 60 * MINUTE);
        self.submit("wait@1", 1, SECOND);
        self.state().holder_group.push((77, "make".to_owned()));
    }

    #[track_caller]
    fn assert_work_kept(&self) {
        let state = self.state();
        let running: Vec<_> = state
            .running
            .iter()
            .map(|job| job.work.id.as_str())
            .collect();
        let queued: Vec<_> = state.queued.iter().map(|work| work.id.as_str()).collect();
        assert_eq!((running, queued), (vec!["run@1"], vec!["wait@1"]));
        assert_eq!(state.holder_group, [(77, "make".to_owned())]);
    }

    /// Ends the daemon as SIGTERM would: at once, with its socket file left behind.
    fn end_daemon(&self) {
        let Some(daemon) = self.state().daemon.take() else {
            return;
        };
        *daemon.stopping.lock().unwrap() = true;
        let run = fs::read_dir(self.path("run")).unwrap();
        for file in run {
            let _ = UnixStream::connect(file.unwrap().path());
        }
        daemon.accepting.join().unwrap();
        for (stream, _) in self.state().open.values() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        self.end_process(daemon.pid);
    }

    fn serve(&self, stream: UnixStream, pid: u32, program: &str) {
        let mut replies = stream.try_clone().unwrap();
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { return };
            let request: Value = serde_json::from_str(&line).unwrap();
            let reply = self.answer(&request, pid, program);
            if writeln!(replies, "{reply}").is_err() {
                return;
            }
        }
    }

    fn answer(&self, request: &Value, pid: u32, program: &str) -> Value {
        let fault = word(program, "fault").unwrap_or("none");
        let legacy = program.starts_with("legacy");
        let kind = request["type"].as_str().unwrap();
        let error = |code: &str| json!({"type": "error", "code": code, "message": code});
        if kind != "hello" {
            self.state().requests.push(kind.to_owned());
        }
        match kind {
            "hello" => {
                let answering = if fault == "pid" { pid + 7 } else { pid };
                let mut hello = json!({"type": "hello", "proto": 1, "min_proto": 1,
                    "submission_tokens": true, "submission_fingerprints": true,
                    "server_version": "0.1.0", "pid": answering});
                if !legacy {
                    let commit = word(program, "commit").unwrap();
                    let commit = if fault == "commit" { "0000" } else { commit };
                    let folder = if fault == "folder" {
                        "elsewhere"
                    } else {
                        "state"
                    };
                    hello["server"] = json!({"commit": commit, "maintenance": true,
                        "state_dir": self.path(folder), "options": ["follow"]});
                }
                hello
            }
            "status" => self.status(program, fault),
            "why" => {
                let id = request["id"].as_str().unwrap();
                let state = self.state();
                let waits = state.queued.iter().any(|work| work.id == id);
                if state.errors.iter().any(|error| error == id) {
                    json!({"type": "why", "id": id, "waits": [], "finish":
                        {"outcome": "error", "cause": "scripted", "run_dir": ""}})
                } else if waits && fault != "queue" {
                    json!({"type": "why", "id": id, "waits": []})
                } else {
                    error("unknown_id")
                }
            }
            "maintenance" if !legacy => {
                let mark = self.path("state/maintenance.json");
                let owner = request["owner"].as_str().unwrap();
                let held = fs::read_to_string(&mark).ok();
                let held = held.map(|text| serde_json::from_str::<Value>(&text).unwrap());
                if held.is_some_and(|held| held["owner"] != owner) {
                    return error("forbidden");
                }
                if request["action"] == "open" {
                    let _ = fs::remove_file(&mark);
                } else {
                    let length = Duration::from_millis(request["for_ms"].as_u64().unwrap());
                    let until = jiff::Timestamp::try_from(self.wall() + length).unwrap();
                    let block = json!({"owner": owner, "reason": request["reason"],
                        "boot_id": "boot-1", "until": until, "level": request["level"]});
                    fs::write(&mark, block.to_string()).unwrap();
                }
                json!({"type": "applied", "op": "maintenance", "detail": ""})
            }
            "submit" => {
                if !legacy && self.level().is_some() {
                    return error("maintenance");
                }
                let id = request["id"].as_str().unwrap().to_owned();
                let mut state = self.state();
                state.log.push(format!("accept {id}"));
                state.queued.push(Work {
                    id: id.clone(),
                    steps: 1,
                    step_ms: 10 * SECOND,
                });
                drop(state);
                self.work();
                json!({"type": "accepted", "id": id, "state": "queued"})
            }
            _ => error("bad_request"),
        }
    }

    fn status(&self, program: &str, fault: &str) -> Value {
        let state = self.state();
        let row = |work: &Work| {
            json!({"id": work.id, "job": format!("j-{}", work.id), "kind": "run", "repo": null,
                "gate": null, "step": null, "shard": null, "of": null, "threads": 1,
                "started_at": "", "mem_current": 0, "label": null, "argv": []})
        };
        let waiting = |work: &Work| {
            json!({"position": 1, "id": work.id, "job": format!("j-{}", work.id), "kind": "run",
                "repo": null, "gate": null, "step": null, "shard": null, "since": "",
                "reason": "threads", "detail": "", "need": {"kind": "threads", "name": null,
                "need": 1, "free": 0, "total": 1, "holder": null, "eta_ms": null}})
        };
        let limits = word(program, "limits").unwrap_or("cgroup");
        let running: Vec<_> = state
            .running
            .iter()
            .filter(|_| fault != "jobs")
            .map(|running| row(&running.work))
            .collect();
        let gates: Vec<_> = state
            .open_gates
            .iter()
            .map(|id| {
                json!({"id": id, "repo": "/r", "gate": "default", "label": null, "client": null,
                "state": "running", "submitted_at": "", "started_at": null, "threads": 1,
                "limit": null, "mem_current": 0, "steps": []})
            })
            .collect();
        let mut doc = json!({"type": "status", "server_version": "0.1.0", "proto": 1,
            "mode": "day", "enforcement": {"state": limits, "reason": "scripted"},
            "memory_model": "shadow", "pressure": "open",
            "host": {"name": "h", "threads": 4, "busy_threads": 0.0, "mem_total": 1,
                "mem_available": 1, "mem_used": 0, "psi_mem_some_avg10": null,
                "psi_mem_full_avg10": null},
            "running": running,
            "queued": state.queued.iter().map(waiting).collect::<Vec<_>>(),
            "conflicts": [], "sampled_at": "", "free_threads": 4, "kept_threads": 0,
            "margin_bytes": 0, "profile": {"name": "day", "source": "default", "until": null},
            "holds": {"starts": null, "threads": []}, "gates": gates, "serial": []});
        if !program.starts_with("legacy") {
            doc["facts"] = json!({"queued_survives_restart":
                {"ok": fault != "store", "reason": "no secret memory"}});
        }
        doc
    }

    /// The block in force, which the daemon reads from its file each time.
    fn level(&self) -> Option<String> {
        let text = fs::read_to_string(self.path("state/maintenance.json")).ok()?;
        let mark: Value = serde_json::from_str(&text).unwrap();
        let until: jiff::Timestamp = mark["until"].as_str().unwrap().parse().unwrap();
        (until > jiff::Timestamp::try_from(self.wall()).unwrap())
            .then(|| mark["level"].as_str().unwrap().to_owned())
    }

    /// Lets accepted work go on as far as the clock and the block allow.
    fn work(&self) {
        let now = self.clock.now_ms();
        let stopped = self.level().as_deref() == Some("stop");
        let mut state = self.state();
        let Some(legacy) = state
            .daemon
            .as_ref()
            .map(|daemon| daemon.program.starts_with("legacy"))
        else {
            return;
        };
        let (ended, running): (Vec<_>, Vec<_>) = std::mem::take(&mut state.running)
            .into_iter()
            .partition(|running| running.ends_ms <= now);
        state.running = running;
        for Running { mut work, .. } in ended {
            work.steps -= 1;
            state.log.push(format!("done {} {}", work.id, work.steps));
            if work.steps > 0 {
                state.queued.insert(0, work);
            }
        }
        if state.running.is_empty()
            && !state.queued.is_empty()
            && state.hold.is_none()
            && (legacy || !stopped)
        {
            let work = state.queued.remove(0);
            let ends_ms = now + work.step_ms;
            state.running.push(Running { work, ends_ms });
        }
    }

    fn lose_running_jobs(&self) {
        let mut state = self.state();
        let running = std::mem::take(&mut state.running);
        state
            .errors
            .extend(running.into_iter().map(|running| running.work.id));
    }

    fn submit(&self, id: &str, steps: u32, step_ms: u64) {
        self.state().queued.push(Work {
            id: id.to_owned(),
            steps,
            step_ms,
        });
        self.work();
    }

    fn world<R>(self: &Arc<Self>, run: impl FnOnce(&World<'_>) -> R) -> R {
        run(&World {
            layout: &self.layout,
            state_dir: &self.path("state"),
            socket: &self.socket(),
            processes: Processes {
                root: self.path("proc"),
            },
            service: &Scripted(self),
            fence: &**self,
            timer: &**self,
            interrupted: &|| self.state().interrupted,
            tell: &|event| self.told(event),
        })
    }

    fn told(&self, event: Event<'_>) {
        match event {
            Event::Note(text) => {
                assert_shows_no_value(text);
                self.state().notes.push(text.to_owned());
            }
            Event::Step { step, done } => {
                self.event();
                let mut state = self.state();
                state.steps.push((step, done));
                let found = state
                    .on_step
                    .iter()
                    .position(|(at, after, _)| (*at, *after) == (step, done));
                let hook = found.map(|index| state.on_step.remove(index).2);
                drop(state);
                if let Some(hook) = hook {
                    hook(self);
                }
            }
        }
    }

    fn upgrade_to(self: &Arc<Self>, to: Option<&str>) -> Ended {
        let wanted = Wanted {
            to: to.map(str::to_owned),
            ..Wanted::default()
        };
        let ended = self.world(|world| upgrade::run(world, &wanted));
        assert_shows_no_value(message(&ended));
        ended
    }

    fn upgrade(self: &Arc<Self>) -> Ended {
        self.upgrade_to(None)
    }

    /// Runs the command until its event number `at`. True if it got that far.
    fn upgrade_killed_at(self: &Arc<Self>, to: Option<&str>, at: u32) -> bool {
        {
            let mut state = self.state();
            state.events = 0;
            state.kill_at = Some(at);
        }
        self.upgrade_until_killed(to)
    }

    fn upgrade_until_killed(self: &Arc<Self>, to: Option<&str>) -> bool {
        let result = catch_unwind(AssertUnwindSafe(|| self.upgrade_to(to)));
        let mut state = self.state();
        state.kill_at = None;
        let killed = std::mem::take(&mut state.dead);
        drop(state);
        match result {
            Err(payload) if !payload.is::<Killed>() => resume_unwind(payload),
            result => assert_eq!(result.is_err(), killed),
        }
        killed
    }

    fn kill_upgrade(&self) {
        self.state().dead = true;
        resume_unwind(Box::new(Killed));
    }

    /// The version whose program the daemon runs, by its folder's name.
    fn running_version(&self) -> String {
        let state = self.state();
        let pid = state.daemon.as_ref().expect("no daemon runs").pid;
        let exe = fs::read_link(self.path("proc").join(format!("{pid}/exe"))).unwrap();
        exe.parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    /// One healthy version from the links, open to new work, and nothing left of a switch.
    fn assert_settled(&self, version: &str) {
        assert_eq!(self.running_version(), version);
        assert_eq!(self.layout.current().unwrap().unwrap().name, version);
        let run: Vec<_> = fs::read_dir(self.path("run"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(run, ["aspc.sock"]);
        self.assert_open();
        let state = self.state();
        assert_eq!(state.lost, Vec::<String>::new());
    }

    fn assert_open(&self) {
        for left in ["state/switch.json", "state/maintenance.json", "fenced"] {
            assert!(!self.path(left).exists(), "{left} is left");
        }
        let mut client = Client::new(&self.socket()).unwrap();
        assert_eq!(client.ask(&json!({"type": "status"}))["type"], "status");
        let known = ["status", "why", "maintenance", "submit", "gate_detail"];
        let state = self.state();
        for request in &state.requests {
            assert!(known.contains(&request.as_str()), "{request} was sent");
        }
    }

    /// Every file, link and mode that an upgrade could change.
    fn picture(&self) -> BTreeMap<PathBuf, String> {
        let mut found = BTreeMap::new();
        let mut folders: Vec<PathBuf> = ["lib", "prefix", "units", "state", "config", "run"]
            .iter()
            .map(|name| self.path(name))
            .collect();
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(&folder).into_iter().flatten() {
                let path = entry.unwrap().path();
                let metadata = path.symlink_metadata().unwrap();
                let content = if metadata.is_symlink() {
                    fs::read_link(&path).unwrap().display().to_string()
                } else if metadata.is_file() {
                    format!("{:o} {}", metadata.permissions().mode(), read(&path))
                } else {
                    if metadata.is_dir() {
                        folders.push(path.clone());
                    }
                    String::new()
                };
                found.insert(path, content);
            }
        }
        found
    }

    fn fence_calls(&self) -> Vec<(String, u64)> {
        fs::read_to_string(self.path("fence.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let words: Vec<_> = line.split(' ').collect();
                assert_eq!(words.len(), 3, "{line}");
                assert!(!words[1].is_empty(), "{line}");
                (words[0].to_owned(), words[2].parse().unwrap())
            })
            .collect()
    }
}

/// The time the machine shows, which only a sleep of the command moves.
impl Clock for Machine {
    fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    fn wall(&self) -> SystemTime {
        self.clock.wall() + self.state().clock_jump
    }
}

impl Timer for Machine {
    fn sleep(&self, time: Duration) {
        self.clock.advance(time);
        let now = self.clock.now_ms();
        let due: Vec<Hook> = {
            let mut state = self.state();
            let (due, later) = std::mem::take(&mut state.at)
                .into_iter()
                .partition(|(at, _): &(u64, Hook)| *at <= now);
            state.at = later;
            due.into_iter().map(|(_, hook)| hook).collect()
        };
        for hook in due {
            hook(self);
        }
        self.work();
        let mut state = self.state();
        let silent: Vec<_> = state
            .open
            .iter()
            .filter(|(_, (_, since))| now - since >= 30 * SECOND)
            .map(|(key, _)| *key)
            .collect();
        for key in &silent {
            let _ = state.open[key].0.shutdown(Shutdown::Both);
        }
        state.held -= silent.len().min(state.held);
        let settled = self
            .settled
            .wait_timeout_while(state, HANG, |state| state.open.len() > state.held)
            .unwrap();
        assert!(!settled.1.timed_out(), "a connection did not end");
    }
}

impl Fence for Machine {
    fn call(&self, program: &Path, action: Action, id: &str, until: u64) -> Answer {
        if self.state().dead {
            return Answer::Failed("the command is dead".into());
        }
        Programs {
            limit: Duration::from_millis(400),
        }
        .call(program, action, id, until)
    }
}

struct Scripted<'a>(&'a Arc<Machine>);

impl Scripted<'_> {
    /// A change to the service, with a moment before and after it at which the command can die.
    fn change(
        &self,
        name: &str,
        act: impl FnOnce(&Arc<Machine>) -> Result<(), String>,
    ) -> Result<(), String> {
        self.0.event();
        self.0.log(name);
        let result = act(self.0);
        self.0.event();
        result
    }
}

impl Machine {
    fn start(self: &Arc<Self>, unit: &str) -> Result<(), String> {
        assert_eq!(unit, UNIT);
        // `start` on a unit that runs changes nothing.
        if self.state().daemon.is_some() {
            return Ok(());
        }
        self.start_daemon()
    }

    fn reload(&self) {
        self.state().loaded_unit = self.layout.active_unit_text();
    }

    fn stop(&self) -> Result<(), String> {
        {
            let mut state = self.state();
            if state.refuse_stop || std::mem::take(&mut state.refuse_next_stop) {
                return Err("the stop took too long".into());
            }
            if std::mem::take(&mut state.ignore_next_stop) {
                return Ok(());
            }
        }
        self.look("stop");
        self.end_daemon();
        let mut state = self.state();
        if std::mem::take(&mut state.take_over) {
            state.other_owner = Some(lock_state_dir(&self.path("state")).unwrap());
        }
        state.failed = false;
        let left = std::mem::take(&mut state.leave_on_stop);
        if state.loaded_unit.contains(HOLDER) {
            state.holder_group.extend(left);
        } else {
            state.own_group.extend(left);
        }
        Ok(())
    }
}

impl Service for Scripted<'_> {
    fn stop(&self, unit: &str) -> Result<(), String> {
        assert_eq!(unit, UNIT, "only the service itself may be stopped");
        self.change("stop", |machine| machine.stop())
    }

    fn start(&self, unit: &str) -> Result<(), String> {
        if unit == HOLDER {
            return self.change("start holder", |machine| {
                let mut state = machine.state();
                assert!(!state.holder_active, "the holder runs already");
                state.holder_active = true;
                Ok(())
            });
        }
        assert_eq!(unit, UNIT);
        self.change("start", |machine| machine.start(unit))
    }

    fn restart(&self, unit: &str) -> Result<(), String> {
        assert_eq!(unit, UNIT, "only the service itself may be restarted");
        self.change("restart", |machine| {
            machine.stop()?;
            machine.start(unit)
        })
    }

    fn reload(&self) -> Result<(), String> {
        assert!(!self.0.state().panic_on_reload, "scripted panic");
        self.change("reload", |machine| {
            if std::mem::take(&mut machine.state().refuse_reload) {
                return Err("the reload was refused".into());
            }
            machine.reload();
            let after_reload = machine.state().after_reload.take();
            if let Some(hook) = after_reload {
                hook(machine);
            }
            Ok(())
        })
    }

    fn main_pid(&self, unit: &str) -> Result<Option<u32>, String> {
        assert_eq!(unit, UNIT);
        let mut state = self.0.state();
        if std::mem::take(&mut state.refuse_next_pid) {
            return Err("the main process is unknown".into());
        }
        Ok(state.daemon.as_ref().map(|daemon| daemon.pid))
    }

    fn show(&self, unit: &str, property: &str) -> Result<String, String> {
        let state = self.0.state();
        let active = |active| if active { "active" } else { "inactive" };
        let text = match (unit, property) {
            (UNIT, "ActiveState") if state.failed => "failed",
            (UNIT, "ActiveState") => active(state.daemon.is_some()),
            (HOLDER, "ActiveState") => active(state.holder_active),
            (UNIT, "ControlGroup") => OWN_GROUP,
            // systemd names no group for a unit that has not run.
            (HOLDER, "ControlGroup") if !state.holder_active => "",
            (HOLDER, "ControlGroup") => HOLDER_GROUP,
            _ => panic!("{property} of {unit} was asked for"),
        };
        Ok(text.to_owned())
    }

    fn populated(&self, group: &str) -> Result<bool, String> {
        Ok(!self.processes(group).is_empty())
    }

    fn processes(&self, group: &str) -> Vec<(u32, String)> {
        let state = self.0.state();
        match group.strip_suffix("/jobs") {
            Some(OWN_GROUP) => state.own_group.clone(),
            Some(HOLDER_GROUP) => state.holder_group.clone(),
            _ => panic!("{group} is no job group"),
        }
    }
}

struct Client(BufReader<UnixStream>);

impl Client {
    fn new(socket: &Path) -> std::io::Result<Self> {
        let stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(HANG))?;
        let mut client = Self(BufReader::new(stream));
        let hello = json!({"type": "hello", "proto": 1, "client": "t", "client_version": "0"});
        assert_eq!(client.ask(&hello)["type"], "hello");
        Ok(client)
    }

    fn ask(&mut self, request: &Value) -> Value {
        writeln!(self.0.get_mut(), "{request}").unwrap();
        let mut line = String::new();
        self.0.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn submit(&mut self, id: &str) -> Value {
        self.ask(&json!({"type": "submit", "id": id}))["type"].clone()
    }
}

fn code(ended: &Ended) -> i32 {
    ended
        .result
        .as_ref()
        .map_or_else(|failure| failure.code.code(), |_| 0)
}

fn message(ended: &Ended) -> &str {
    ended
        .result
        .as_ref()
        .map_or_else(|failure| failure.message.as_str(), String::as_str)
}

#[track_caller]
fn assert_code(ended: &Ended, expected: i32) {
    assert_eq!(code(ended), expected, "{}", message(ended));
}

#[track_caller]
fn assert_shows_no_value(text: &str) {
    assert!(!text.contains(SECRET), "a value is shown: {text}");
    assert!(!text.contains(VARIABLE), "a name is shown: {text}");
}

fn lines(rows: &[Value]) -> String {
    let rows: Vec<_> = rows.iter().map(Value::to_string).collect();
    rows.join("\n") + "\n"
}

fn saved_values() -> Value {
    json!({VARIABLE: SECRET})
}

/// The rows of each ledger file. Three hold `env`: two in the live file and one in the archive.
fn ledger(env: &Value) -> [(&'static str, Vec<Value>); 2] {
    let row = |rec: Value| json!({"v": 1, "rec": rec});
    let started =
        |pid: u32| row(json!({"type": "daemon_started", "ts": "1970-01-01T00:00:00Z", "pid": pid}));
    let submitted = row(
        json!({"type": "request_submitted", "ts": "1970-01-01T00:00:00Z", "id": "r-2",
        "rejoin_ms": 1200, "request": {"type": "submit_run", "id": "r-2", "argv": ["true"],
            "cwd": "/work", "env": env, "threads": {"min": 1, "max": 2}, "mem_bytes": 7,
            "label": "unit", "fail_fast": true, "preemptible": false}}),
    );
    let queued = |job: &str, request: &str| {
        row(
            json!({"type": "job_queued", "ts": "1970-01-01T00:00:00Z", "job": {"id": job,
            "request": request, "kind": "run", "argv": ["true"], "cwd": "/work", "env": env,
            "threads": {"min": 1, "max": 2}, "mem_bytes": 7, "preemptible": false,
            "rerunnable": true, "label": "unit", "client": null, "repo": null, "repo_name": null,
            "gate": null, "step": null, "shard": null, "seed": 9}}),
        )
    };
    [
        (
            LEDGER,
            vec![started(2), submitted, queued("j-2", "r-2"), started(3)],
        ),
        (ARCHIVE, vec![queued("j-1", "r-1"), started(1)]),
    ]
}

#[test]
fn the_first_switch_stops_the_old_daemon_and_starts_the_new_one_from_the_links() {
    let machine = Machine::legacy();
    let legacy = machine.legacy_name();
    machine.import(A, "");
    write(
        &machine.path("machine.toml"),
        "# changed since the import\n",
    );

    let ended = machine.upgrade();

    assert_code(&ended, 0);
    assert_eq!(
        [ended.from.as_deref(), ended.to.as_deref()],
        [Some(legacy.as_str()), Some(A)]
    );
    assert_eq!(ended.outside, Some(Vec::new()));
    assert_eq!(
        machine.state().log,
        ["stop", "reload", "start holder", "start"]
    );
    machine.assert_settled(A);
    let layout = &machine.layout;
    assert_eq!(layout.previous().unwrap().unwrap().name, legacy);
    for name in ["aspc", "airspaced"] {
        assert_eq!(
            fs::read_link(layout.bin.join(name)).unwrap(),
            layout.lib.join("current/bin").join(name)
        );
    }
    assert!(read(&layout.units.join(UNIT)).contains(A));
    assert_eq!(read(&layout.units.join(HOLDER)), format!("# holder {A}\n"));
    assert_eq!(
        read(&layout.units.join(format!("{UNIT}.d/10.conf"))),
        "[Service]\nNice=5\n"
    );
    let saved = layout.lib.join(&legacy).join("saved");
    assert_eq!(read(&saved.join(UNIT)), LEGACY_UNIT);
    assert_eq!(
        read(&saved.join(format!("{UNIT}.d/10.conf"))),
        "[Service]\nNice=5\n"
    );
    assert_eq!(
        read(&saved.join("machine.toml")),
        "# changed since the import\n"
    );
    assert_eq!(
        machine.state().steps,
        [
            (Step::Fence, false),
            (Step::Fence, true),
            (Step::Block, false),
            (Step::CloseSocket, false),
            (Step::CloseSocket, true),
            (Step::CloseSocket, true),
            (Step::Save, false),
            (Step::Save, true),
            (Step::Stop, false),
            (Step::Stop, true),
            (Step::Replace, false),
            (Step::Replace, true),
            (Step::Start, false),
            (Step::Start, true),
            (Step::Health, false),
            (Step::Health, true),
            (Step::Open, false),
        ]
    );

    let again = machine.upgrade();
    assert_code(&again, 0);
    assert_eq!(message(&again), format!("{A} is already running"));
    assert_eq!(machine.state().log.len(), 4);
}

#[test]
fn a_restart_safe_pair_switches_under_running_and_queued_work() {
    let machine = Machine::versioned();
    write(&machine.layout.units.join(HOLDER), "# an older holder\n");
    machine.import(B, "");
    machine.submit("run@1", 1, 60 * MINUTE);
    machine.submit("wait@1", 1, SECOND);
    let pid_of_holder_job = (77, "make".to_owned());
    machine.state().holder_group.push(pid_of_holder_job.clone());

    let ended = machine.upgrade();

    assert_code(&ended, 0);
    assert_eq!(ended.outside, None);
    assert_eq!(machine.state().log, ["reload", "restart"]);
    machine.assert_settled(B);
    let state = machine.state();
    assert_eq!(state.running[0].work.id, "run@1");
    assert_eq!(state.queued[0].id, "wait@1");
    assert_eq!(state.holder_group, [pid_of_holder_job]);
    drop(state);
    assert_eq!(
        read(&machine.layout.units.join(HOLDER)),
        "# an older holder\n"
    );
    assert_eq!(machine.layout.previous().unwrap().unwrap().name, A);
    assert!(machine.clock.now_ms() < MINUTE);
}

#[test]
fn saved_values_are_cleared_while_no_daemon_runs_and_work_stays() {
    // Another process may hold the folder for up to 5 seconds after the stop.
    for held in [None, Some(5 * SECOND)] {
        let machine = Machine::versioned();
        machine.import(B, "");
        machine.submit_running_and_queued();
        machine.write_ledger(&saved_values());
        if let Some(ms) = held {
            machine.state().take_over = true;
            machine.after(ms, |machine| machine.state().other_owner = None);
        }

        let ended = machine.upgrade();

        assert_code(&ended, 0);
        assert_eq!(message(&ended), format!("switched from {A} to {B}"));
        assert_eq!(ended.outside, None);
        assert_eq!(machine.state().log, ["reload", "stop", "start"]);
        assert_eq!(machine.values_seen(), [("stop", 3), ("start", 0)]);
        assert_eq!(machine.state().notes, [REMOVED]);
        machine.assert_settled(B);
        machine.assert_work_kept();
        machine.assert_ledger(&json!({}));
        let mut left: Vec<_> = fs::read_dir(machine.path("state"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["engine.lock", ARCHIVE, LEDGER]);
    }
}

#[test]
fn a_daemon_that_is_stopped_anyway_or_down_is_not_stopped_again_to_clear_values() {
    let first = Machine::legacy();
    first.import(A, "");
    let down = Machine::versioned();
    down.end_daemon();
    down.import(B, "");
    for (machine, version, calls, seen) in [
        (
            first,
            A,
            &["stop", "reload", "start holder", "start"][..],
            &[("stop", 3), ("start", 0)][..],
        ),
        (down, B, &["reload", "start"], &[("start", 0)]),
    ] {
        machine.write_ledger(&saved_values());

        assert_code(&machine.upgrade(), 0);

        assert_eq!(machine.state().log, calls);
        assert_eq!(machine.values_seen(), seen);
        assert_eq!(machine.state().notes, [REMOVED]);
        machine.assert_settled(version);
        machine.assert_ledger(&json!({}));
    }
}

#[test]
fn a_ledger_without_values_changes_no_service_call() {
    let first = Machine::legacy();
    first.import(A, "");
    let safe = Machine::versioned();
    safe.import(B, "");
    for (machine, version, calls) in [
        (first, A, &["stop", "reload", "start holder", "start"][..]),
        (safe, B, &["reload", "restart"]),
    ] {
        machine.write_ledger(&json!({}));

        assert_code(&machine.upgrade(), 0);

        assert_eq!(machine.state().log, calls);
        assert_eq!(machine.state().notes, Vec::<String>::new());
        machine.assert_settled(version);
        machine.assert_ledger(&json!({}));
    }
}

#[test]
fn values_that_cannot_be_cleared_are_reported_and_the_new_version_runs() {
    type Spoil = fn(&Machine);
    let cases: [(&str, Spoil, &str, &[&str]); 4] = [
        (
            "the folder stays in use",
            |machine| machine.state().take_over = true,
            "another engine owns the state directory",
            &["reload", "stop", "start"],
        ),
        (
            "the stop fails",
            |machine| machine.state().refuse_next_stop = true,
            "the stop took too long",
            &["reload", "stop", "restart"],
        ),
        (
            "the process stays",
            |machine| machine.state().ignore_next_stop = true,
            "airspace-test.service did not stop",
            &["reload", "stop", "restart"],
        ),
        (
            "the process is unknown",
            |machine| {
                machine.on_step(Step::Start, false, |machine| {
                    machine.state().refuse_next_pid = true;
                });
            },
            "the main process is unknown",
            &["reload", "restart"],
        ),
    ];
    for (name, spoil, why, calls) in cases {
        let machine = Machine::versioned();
        machine.import(B, "");
        machine.submit_running_and_queued();
        machine.write_ledger(&saved_values());
        spoil(&machine);

        let ended = machine.upgrade();

        assert_code(&ended, 0);
        assert_eq!(message(&ended), format!("switched from {A} to {B}"));
        assert_eq!(machine.state().notes, [not_removed(why)], "{name}");
        assert_eq!(machine.state().log, calls, "{name}");
        machine.assert_settled(B);
        machine.assert_work_kept();
        machine.assert_ledger(&saved_values());
        let state = machine.state();
        let waited = state.seen[1].ms - state.seen[0].ms;
        let expected = if name == "the folder stays in use" {
            5 * SECOND
        } else {
            0
        };
        assert_eq!(waited, expected, "{name}");
    }
}

fn not_removed(why: &str) -> String {
    format!(
        "could not remove every environment value that an older version saved in plain text: \
         {why}; see aspc doctor"
    )
}

#[test]
fn an_archive_that_does_not_decode_is_named_and_kept_while_the_ledger_is_cleared() {
    let machine = Machine::versioned();
    machine.import(B, "");
    machine.submit_running_and_queued();
    machine.write_ledger(&saved_values());
    let broken = machine.break_archive();

    let ended = machine.upgrade();

    assert_code(&ended, 0);
    let archive = machine.path("state").join(ARCHIVE);
    let why = format!(
        "cleared 2 records in 1 files; left unchanged: {}: line 3 does not decode",
        archive.display()
    );
    assert_eq!(machine.state().notes, [not_removed(&why)]);
    assert_eq!(machine.state().log, ["reload", "stop", "start"]);
    machine.assert_settled(B);
    machine.assert_work_kept();
    assert_eq!(read(&archive), broken);
    let [(_, live), _] = ledger(&json!({}));
    assert_eq!(machine.ledger_rows(LEDGER), live);
}

#[test]
fn a_new_version_that_fails_after_the_values_were_cleared_is_replaced_by_the_old_one() {
    for (fault, refused, calls, values) in [
        (
            "broken",
            false,
            ["reload", "stop", "start", "stop", "reload", "start"],
            0,
        ),
        (
            "fault=commit",
            false,
            ["reload", "stop", "start", "stop", "reload", "start"],
            0,
        ),
        // The way back leaves what the way forward could not clear.
        (
            "broken",
            true,
            ["reload", "stop", "restart", "stop", "reload", "start"],
            3,
        ),
    ] {
        let machine = Machine::versioned();
        machine.import(B, fault);
        machine.submit_running_and_queued();
        machine.write_ledger(&saved_values());
        machine.state().refuse_next_stop = refused;

        let ended = machine.upgrade();

        assert_code(&ended, 1);
        assert!(message(&ended).ends_with(&format!("; {A} is running")));
        assert_eq!(machine.state().log, calls, "{fault}");
        machine.assert_settled(A);
        machine.assert_work_kept();
        assert_eq!(machine.values_seen().last(), Some(&("start", values)));
        machine.assert_ledger(&if refused { saved_values() } else { json!({}) });
        let first = if refused {
            not_removed("the stop took too long")
        } else {
            REMOVED.to_owned()
        };
        let state = machine.state();
        assert_eq!(state.notes[0], first);
        let about = state
            .notes
            .iter()
            .filter(|note| note.contains("plain text"));
        assert_eq!(about.count(), 1, "{fault}: {:?}", state.notes);
    }
}

#[test]
fn a_switch_killed_while_it_clears_values_is_ended_by_the_next_one() {
    type Kill = fn(&Machine);
    let cases: [(&str, Kill, &str, bool); 3] = [
        (
            "one file was replaced and the next one written",
            |machine| {
                machine.on_step(Step::Start, false, |machine| {
                    machine.stop().unwrap();
                    replace_live_ledger(machine);
                    machine.kill_upgrade();
                });
            },
            "1 records in 1 files",
            false,
        ),
        (
            "the folder was in use",
            |machine| {
                machine.state().take_over = true;
                machine.after(SECOND, |machine| {
                    machine.state().other_owner = None;
                    machine.kill_upgrade();
                });
            },
            "3 records in 2 files",
            false,
        ),
        (
            "the machine restarted",
            |machine| {
                machine.on_step(Step::Start, false, |machine| {
                    machine.stop().unwrap();
                    replace_live_ledger(machine);
                    write(&machine.path("proc/sys/kernel/random/boot_id"), "boot-2\n");
                    machine.kill_upgrade();
                });
            },
            "1 records in 1 files",
            true,
        ),
    ];
    for (name, kill, count, restarted) in cases {
        let machine = Machine::versioned();
        machine.import(B, "");
        machine.submit_running_and_queued();
        machine.write_ledger(&saved_values());
        kill(&machine);
        assert!(machine.upgrade_until_killed(None), "{name}");
        let saved = upgrade::journal::read(&machine.path("state"));
        assert_eq!(saved.unwrap().unwrap().step, Step::Start, "{name}");
        machine.state().notes.clear();
        if restarted {
            machine.boot();
        }

        let ended = machine.upgrade();

        assert_code(&ended, 0);
        machine.assert_settled(B);
        machine.assert_work_kept();
        let text = if restarted {
            format!(
                "{count} hold environment values in plain text; stop the daemon and run \
                 aspc state purge-legacy"
            )
        } else {
            format!("removed environment values that an older version saved in plain text: {count}")
        };
        let ending = format!("ending the unfinished switch from {A} to {B}");
        assert_eq!(machine.state().notes, [ending, text], "{name}");
        let [(_, live), (_, archive)] = ledger(&json!({}));
        assert_eq!(machine.ledger_rows(LEDGER), live, "{name}");
        let [_, (_, old_archive)] = ledger(&saved_values());
        let archive = if restarted { old_archive } else { archive };
        assert_eq!(machine.ledger_rows(ARCHIVE), archive, "{name}");
    }
}

/// Leaves the state folder as a process does that dies between the two files: the live one is
/// replaced, and the replacement of the archive is written in part.
fn replace_live_ledger(machine: &Machine) {
    let [(_, rows), _] = ledger(&json!({}));
    let text = lines(&rows);
    write(&machine.path("state").join(LEDGER), &text);
    write(&machine.path("state/.airspace-1-0.tmp"), &text[..40]);
}

#[test]
fn the_version_that_already_runs_is_not_stopped_for_the_values_it_stores() {
    type Prepare = fn(&Machine);
    type Notes = fn(&Machine) -> Vec<String>;
    let cases: [(&str, Prepare, Notes); 4] = [
        ("no value", |_| {}, |_| Vec::new()),
        (
            "values",
            |machine| machine.write_ledger(&saved_values()),
            |_| {
                vec![
                    "3 records in 2 files hold environment values in plain text; stop the daemon \
                     and run aspc state purge-legacy"
                        .into(),
                ]
            },
        ),
        (
            "an archive that does not decode",
            |machine| {
                machine.write_ledger(&saved_values());
                machine.break_archive();
            },
            |machine| {
                vec![format!(
                    "cannot look for environment values in every ledger file: {}: line 3 does not \
                     decode",
                    machine.path("state").join(ARCHIVE).display()
                )]
            },
        ),
        (
            "logs of old hooks",
            |machine| drop(machine.quarantine()),
            |machine| vec![quarantine_note(machine)],
        ),
    ];
    for (name, prepare, notes) in cases {
        let machine = Machine::versioned();
        machine.submit_running_and_queued();
        prepare(&machine);
        let before = machine.picture();

        let ended = machine.upgrade();

        assert_code(&ended, 0);
        assert_eq!(message(&ended), format!("{A} is already running"));
        assert_eq!(machine.state().log, Vec::<String>::new(), "{name}");
        assert_eq!(machine.state().notes, notes(&machine), "{name}");
        assert_eq!(machine.picture(), before, "{name}");
        machine.assert_settled(A);
        machine.assert_work_kept();
    }
}

fn quarantine_note(machine: &Machine) -> String {
    format!(
        "logs of old setup hooks may hold environment values: {}; read them, then stop the daemon \
         and run aspc state purge-legacy",
        machine.path("state/legacy-quarantine").display()
    )
}

#[test]
fn logs_that_the_new_version_quarantined_are_named_and_kept_after_a_finished_switch() {
    for (name, fault, code, holds_logs) in [
        ("logs", "", 0, true),
        ("an empty folder", "", 0, false),
        ("a switch taken back", "fault=commit", 1, true),
    ] {
        let machine = Machine::versioned();
        machine.import(B, fault);
        machine.on_step(Step::Start, true, move |machine| {
            if holds_logs {
                machine.quarantine();
            } else {
                fs::create_dir(machine.path("state/legacy-quarantine")).unwrap();
            }
        });

        let ended = machine.upgrade();

        assert_code(&ended, code);
        let note = quarantine_note(&machine);
        let notes = machine.state().notes.clone();
        let named = notes.iter().filter(|text| **text == note).count();
        assert_eq!(named, usize::from(name == "logs"), "{name}: {notes:?}");
        if name == "logs" {
            assert_eq!(notes.last(), Some(&note));
        }
        if holds_logs {
            let log = machine.path("state/legacy-quarantine/2026-12-13T00:00:00Z/hooks/s-old.log");
            assert_eq!(read(&log), format!("export {VARIABLE}={SECRET}\n"));
        }
    }
}

#[test]
fn a_pair_that_is_not_safe_finishes_a_queued_run_and_a_two_step_gate_first() {
    type Unsafe = fn(&Machine);
    let pairs: [(&str, Unsafe); 3] = [
        ("another state format", |machine| {
            machine.import_with(B, "", 2);
        }),
        ("the holder is down", |machine| {
            machine.import(B, "");
            machine.state().holder_active = false;
        }),
        ("the target cannot hand work over", |machine| {
            machine.import(B, "");
            let path = machine.layout.lib.join(B).join("MANIFEST.json");
            let text = read(&path).replace(r#""restart_safe":true"#, r#""restart_safe":false"#);
            fs::write(path, text).unwrap();
        }),
    ];
    for (name, prepare) in pairs {
        let machine = Machine::versioned();
        prepare(&machine);
        machine.submit("run@1", 1, 20 * SECOND);
        machine.submit("queued@1", 1, 30 * SECOND);
        machine.submit("gate@1", 2, 40 * SECOND);
        machine.on_step(Step::Block, false, |machine| {
            machine.after(10 * SECOND, |machine| {
                assert_eq!(machine.level().as_deref(), Some("drain"));
                let mut client = Client::new(&machine.socket()).unwrap();
                assert_eq!(client.submit("late@1"), "error");
            });
        });

        let ended = machine.upgrade_to(Some(B));

        assert_code(&ended, 0);
        let expected = [
            "done run@1 0",
            "done queued@1 0",
            "done gate@1 1",
            "done gate@1 0",
            "stop",
            "reload",
        ];
        assert_eq!(machine.state().log[..6], expected, "{name}");
        machine.assert_settled(B);
    }
}

#[test]
fn a_block_that_would_end_during_a_drain_is_renewed() {
    let machine = Machine::versioned();
    machine.import_with(B, "", 2);
    machine.submit("run@1", 1, 14 * MINUTE);
    machine.on_step(Step::Block, false, |machine| {
        machine.after(13 * MINUTE, |machine| {
            let mark = read(&machine.path("state/maintenance.json"));
            let mark: Value = serde_json::from_str(&mark).unwrap();
            let until: jiff::Timestamp = mark["until"].as_str().unwrap().parse().unwrap();
            let now = jiff::Timestamp::try_from(machine.wall()).unwrap();
            assert!(until.duration_since(now) >= jiff::SignedDuration::from_mins(10));
        });
    });

    assert_code(&machine.upgrade(), 0);

    let calls = machine.fence_calls();
    let ends: Vec<u64> = calls
        .iter()
        .filter(|(action, _)| action == "fence")
        .map(|(_, until)| *until)
        .collect();
    assert_eq!(ends[0], START + 20 * 60);
    assert_eq!(ends.len(), 2);
    // Each end is 20 minutes after its call, so the second call came before the first end.
    assert!(ends[1] - 20 * 60 < ends[0] && ends[1] > ends[0]);
    machine.assert_settled(B);
}

/// A fence that ended, here because the machine slept, left its runners free to take a job.
#[test]
fn a_fence_whose_end_passed_is_put_up_and_asked_again() {
    let machine = Machine::versioned();
    machine.import_with(B, "", 2);
    machine.submit("run@1", 1, 30 * SECOND);
    machine.on_step(Step::Block, false, |machine| {
        machine.after(10 * SECOND, |machine| {
            machine.state().clock_jump = Duration::from_secs(25 * 60);
            fs::write(machine.path("runner"), "75").unwrap();
            fs::remove_file(machine.path("fenced")).unwrap();
        });
        machine.after(5 * MINUTE, |machine| {
            assert!(machine.path("fenced").exists());
            assert_eq!(machine.state().log, ["done run@1 0"]);
            fs::write(machine.path("runner"), "0").unwrap();
        });
    });

    assert_code(&machine.upgrade(), 0);

    assert!(machine.clock.now_ms() >= 5 * MINUTE);
    machine.assert_settled(B);
}

#[test]
fn the_switch_waits_for_a_busy_runner() {
    let machine = Machine::legacy();
    machine.import(A, "");
    fs::write(machine.path("runner"), "75").unwrap();
    machine.after(3 * MINUTE, |machine| {
        assert_eq!(machine.state().log, Vec::<String>::new());
        assert_eq!(machine.state().steps, [(Step::Fence, false)]);
        fs::write(machine.path("runner"), "0").unwrap();
    });

    assert_code(&machine.upgrade(), 0);

    assert!(machine.clock.now_ms() >= 3 * MINUTE);
    let calls = machine.fence_calls();
    assert_eq!(calls[0].0, "fence");
    assert_eq!(calls.last().unwrap().0, "release");
    // Asked every 5 s while busy, once more before the stop and once more before opening.
    let asked = calls
        .iter()
        .filter(|(action, _)| action == "status")
        .count();
    assert_eq!(asked, 3 * 60 / 5 + 1 + 2);
}

#[test]
fn a_runner_that_is_busy_once_the_new_version_serves_is_only_mentioned() {
    let machine = Machine::legacy();
    machine.import(A, "");
    machine.on_step(Step::Health, false, |machine| {
        fs::write(machine.path("runner"), "75").unwrap();
    });

    assert_code(&machine.upgrade(), 0);

    let notes = machine.state().notes.join("\n");
    assert!(notes.contains("ci: a runner is busy"), "{notes}");
    machine.assert_settled(A);
}

#[test]
fn the_first_wait_message_names_what_must_finish() {
    type Prepare = fn(&Machine);
    let cases: [(Prepare, &str); 5] = [
        (
            |machine| machine.submit("running", 1, 5 * SECOND),
            "1 jobs running, 0 queued, 0 gates open: j-running",
        ),
        (
            |machine| {
                machine.state().hold = Some("ana".into());
                machine.submit("queued", 1, SECOND);
                machine.after(5 * SECOND, |machine| machine.state().hold = None);
            },
            "0 jobs running, 1 queued, 0 gates open: queued j-queued",
        ),
        (
            |machine| {
                machine.state().open_gates.push("g-open");
                machine.after(5 * SECOND, |machine| machine.state().open_gates.clear());
            },
            "0 jobs running, 0 queued, 1 gates open: gate g-open",
        ),
        (
            |machine| {
                let daemon = machine.state().daemon.as_ref().unwrap().pid;
                machine.proc_entry(60, daemon, &["sh", "-c", "TOKEN=s3cret"], "sh", "/x");
                machine.after(5 * SECOND, |machine| machine.end_process(60));
            },
            "airspaced still runs a command of its own: 60 sh",
        ),
        (
            |machine| {
                machine.submit("running", 1, 2 * SECOND);
                for id in ["one", "two", "three", "four"] {
                    machine.submit(id, 1, SECOND);
                }
                machine.state().open_gates.push("g-open");
                machine.after(5 * SECOND, |machine| machine.state().open_gates.clear());
            },
            "1 jobs running, 4 queued, 1 gates open: j-running, queued j-one, \
             queued j-two, queued j-three, gate g-open and 1 more",
        ),
    ];

    for (prepare, expected) in cases {
        let machine = Machine::legacy();
        machine.import(A, "");
        prepare(&machine);

        assert_code(&machine.upgrade(), 0);

        let state = machine.state();
        let first = state
            .notes
            .iter()
            .find(|note| note.starts_with("waiting until "));
        let expected = format!("waiting until accepted work has finished: {expected}");
        assert_eq!(first, Some(&expected), "{:?}", state.notes);
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn a_switch_that_is_not_safe_in_15_minutes_exits_75_and_changes_nothing() {
    type Prepare = fn(&Fixture);
    let cases: [(&str, bool, Prepare, &str); 11] = [
        (
            "a busy runner",
            false,
            |machine| fs::write(machine.path("runner"), "75").unwrap(),
            "ci: a runner is busy",
        ),
        (
            "a status that fails",
            false,
            |machine| fs::write(machine.path("runner"), "2").unwrap(),
            "ci status: exit code 2",
        ),
        (
            "a fence that fails",
            true,
            |machine| fs::write(machine.path("fail-fence"), "").unwrap(),
            "ci fence: exit code 3",
        ),
        (
            "work that never ends",
            false,
            |machine| machine.submit("long", 1, 60 * MINUTE),
            "1 jobs running, 0 queued, 0 gates open: j-long",
        ),
        (
            "work that a person holds",
            false,
            |machine| {
                machine.state().hold = Some("ana".into());
                machine.submit("held", 1, SECOND);
            },
            "0 jobs running, 1 queued, 0 gates open: queued j-held",
        ),
        (
            "a process left in the old group",
            false,
            |machine| {
                let left = (4_321, "postgres".to_owned());
                machine.state().own_group.push(left);
            },
            "processes left in the job group: 4321 (postgres)",
        ),
        (
            "a teardown that no list shows",
            false,
            |machine| {
                let daemon = machine.state().daemon.as_ref().unwrap().pid;
                let args = ["sh", "-c", "TOKEN=s3cret teardown"];
                machine.proc_entry(60, daemon, &args, "sh", "/x");
            },
            "airspaced still runs a command of its own: 60 sh",
        ),
        (
            "an unsafe pair with work that never ends",
            true,
            |machine| {
                machine.import_with(B, "", 2);
                machine.submit("long@1", 1, 60 * MINUTE);
            },
            "1 jobs running, 0 queued",
        ),
        (
            "an unsafe pair with a process left",
            true,
            |machine| {
                machine.import_with(B, "", 2);
                machine.state().holder_group.push((88, "node".into()));
            },
            "processes left in the job group: 88 (node)",
        ),
        (
            "a block of somebody else",
            true,
            |machine| {
                let until = jiff::Timestamp::try_from(machine.wall() + Duration::from_secs(9_000));
                let mark = json!({"owner": "ana", "reason": "r", "boot_id": "boot-1",
                    "until": until.unwrap(), "level": "drain"});
                fs::write(machine.path("state/maintenance.json"), mark.to_string()).unwrap();
            },
            "forbidden",
        ),
        (
            "a daemon that does not answer",
            false,
            |machine| {
                let hidden = machine.path("run/elsewhere.sock");
                fs::rename(machine.socket(), hidden).unwrap();
            },
            "airspaced does not answer",
        ),
    ];
    for (name, versioned, prepare, expected) in cases {
        let machine = if versioned {
            Machine::versioned()
        } else {
            Machine::legacy()
        };
        machine.import(if versioned { B } else { A }, "");
        prepare(&machine);
        let hold = machine.state().hold.clone();
        let before = machine.picture();

        let ended = machine.upgrade();

        assert_code(&ended, 75);
        assert!(message(&ended).contains(expected), "{name}: {ended:?}");
        let notes = machine.state().notes.join("\n");
        assert!(!format!("{ended:?} {notes}").contains("s3cret"), "{name}");
        assert_eq!(machine.picture(), before, "{name}");
        assert!(!machine.path("fenced").exists(), "{name}");
        assert_eq!(machine.fence_calls().last().unwrap().0, "release");
        let waited = machine.clock.now_ms();
        assert!((15 * MINUTE..16 * MINUTE).contains(&waited), "{name}");
        let state = machine.state();
        assert_eq!(state.hold, hold, "{name}");
        assert_eq!(state.lost, Vec::<String>::new(), "{name}");
        let touched = ["stop", "start", "restart", "reload"];
        assert!(
            !state
                .log
                .iter()
                .any(|entry| touched.contains(&entry.as_str()))
        );
    }
}

#[test]
fn a_fence_that_takes_too_long_is_ended_and_waited_for() {
    let machine = Machine::legacy();
    machine.import(A, "");
    let root = machine.path("");
    // The program and what it started both end with it.
    script(
        &machine.layout.fence_dir.join("ci"),
        &format!(
            "#!/bin/sh\ncd '{}'\nif [ \"$1\" = status ] && [ -e slow ]; then\n\
             sleep 20 & echo $! >slept; wait\nfi\nexit 0\n",
            root.display()
        ),
    );
    fs::write(machine.path("slow"), "").unwrap();
    machine.after(10 * SECOND, |machine| {
        fs::remove_file(machine.path("slow")).unwrap();
        let notes = machine.state().notes.join("\n");
        assert!(notes.contains("ci status: no answer within"), "{notes}");
        assert_eq!(machine.state().log, Vec::<String>::new());
    });

    assert_code(&machine.upgrade(), 0);

    let slept = read(&machine.path("slept"));
    let stat = PathBuf::from(format!("/proc/{}/stat", slept.trim()));
    let started = Instant::now();
    while fs::read_to_string(&stat).is_ok_and(|stat| !stat.contains(") Z ")) {
        assert!(started.elapsed() < HANG, "the fence's own child lives on");
        thread::yield_now();
    }
    machine.assert_settled(A);
}

#[test]
fn the_command_refuses_with_64_or_65_before_it_changes_anything() {
    type Prepare = fn(&Fixture);
    let cases: [(&str, i32, Prepare, &str); 9] = [
        ("no import", 64, |_| {}, "run aspc import first"),
        (
            "no fence program",
            64,
            |machine| {
                machine.import(A, "");
                fs::remove_file(machine.layout.fence_dir.join("ci")).unwrap();
            },
            "--no-ci-fence",
        ),
        (
            "a fence program others can write",
            64,
            |machine| {
                machine.import(A, "");
                let mode = fs::Permissions::from_mode(0o775);
                fs::set_permissions(machine.layout.fence_dir.join("ci"), mode).unwrap();
            },
            "can be written by group or others",
        ),
        (
            "a linked fence program",
            64,
            |machine| {
                machine.import(A, "");
                symlink("/bin/true", machine.layout.fence_dir.join("other")).unwrap();
            },
            "is not a regular file",
        ),
        (
            "a fence program that cannot run",
            64,
            |machine| {
                machine.import(A, "");
                write(&machine.layout.fence_dir.join("notes"), "");
            },
            "is not executable",
        ),
        (
            "a fence folder others can write",
            64,
            |machine| {
                machine.import(A, "");
                let mode = fs::Permissions::from_mode(0o777);
                fs::set_permissions(&machine.layout.fence_dir, mode).unwrap();
            },
            "can be written by group or others",
        ),
        (
            "a changed file",
            65,
            |machine| {
                machine.import(A, "");
                write(&machine.layout.lib.join(A).join("bin/aspc"), "other\n");
            },
            "does not match its checksum",
        ),
        (
            "a missing file",
            65,
            |machine| {
                machine.import(A, "");
                fs::remove_file(machine.layout.lib.join(A).join("install.sh")).unwrap();
            },
            "install.sh is missing",
        ),
        (
            "a state folder of another command",
            64,
            |machine| {
                machine.import(A, "fault=folder");
                let exe = machine.layout.lib.join(A).join("bin/airspaced");
                machine.end_daemon();
                machine.state().start_instead = Some(exe);
                machine.start(UNIT).unwrap();
                machine.state().log.clear();
            },
            "keeps its state in",
        ),
    ];
    for (name, expected, prepare, text) in cases {
        let machine = Machine::legacy();
        prepare(&machine);
        let before = machine.picture();

        let ended = machine.upgrade();

        assert_code(&ended, expected);
        assert!(message(&ended).contains(text), "{name}: {ended:?}");
        assert_eq!(machine.picture(), before, "{name}");
        assert!(machine.fence_calls().is_empty(), "{name}");
        assert!(machine.state().log.is_empty(), "{name}");
    }
}

#[test]
fn an_unknown_version_a_job_and_a_second_upgrade_are_refused() {
    let machine = Machine::legacy();
    machine.import(A, "");
    let before = machine.picture();
    assert_code(&machine.upgrade_to(Some(B)), 64);
    assert_code(&machine.upgrade_to(Some("../lib")), 64);
    let in_a_job = Wanted {
        in_a_job: true,
        ..Wanted::default()
    };
    let ended = machine.world(|world| upgrade::run(world, &in_a_job));
    assert_code(&ended, 64);

    let folder = File::open(&machine.layout.lib).unwrap();
    rustix::fs::flock(&folder, rustix::fs::FlockOperation::LockExclusive).unwrap();
    let ended = machine.upgrade();
    assert_code(&ended, 75);
    assert!(message(&ended).contains("another aspc upgrade is running"));
    assert_eq!(machine.picture(), before);
}

#[test]
fn without_ci_runners_the_fence_programs_are_not_called() {
    let machine = Machine::legacy();
    machine.import(A, "");
    fs::remove_dir_all(&machine.layout.fence_dir).unwrap();
    let wanted = Wanted {
        no_ci_fence: true,
        ..Wanted::default()
    };

    let ended = machine.world(|world| upgrade::run(world, &wanted));

    assert_code(&ended, 0);
    machine.assert_settled(A);
}

#[test]
fn the_newest_import_is_the_default_and_another_can_be_named() {
    let machine = Machine::versioned();
    machine.import(B, "");
    assert_code(&machine.upgrade(), 0);
    machine.assert_settled(B);
    assert_code(&machine.upgrade_to(Some(A)), 0);
    machine.assert_settled(A);
}

/// A client that connected before the socket was hidden sends its request `ms` after that.
#[track_caller]
fn assert_late_request_is_finished(ms: u64) {
    let machine = Machine::legacy();
    machine.import(A, "");
    let client = Mutex::new(Some(Client::new(&machine.socket()).unwrap()));
    machine.state().held = 1;
    machine.on_step(Step::CloseSocket, true, move |machine| {
        assert_eq!(
            fs::metadata(machine.socket()).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        let submit = move |machine: &Machine| {
            let mut client = client.lock().unwrap().take().unwrap();
            assert_eq!(client.submit("just-before"), "accepted");
            machine.state().held = 0;
        };
        if ms == 0 {
            submit(machine);
        } else {
            machine.after(ms, submit);
        }
    });

    let ended = machine.upgrade();

    assert_code(&ended, 0);
    assert_eq!(
        machine.state().log,
        [
            "accept just-before",
            "done just-before 0",
            "stop",
            "reload",
            "start holder",
            "start"
        ]
    );
    assert!(ended.outside.is_some());
    machine.assert_settled(A);
}

#[test]
fn a_request_sent_as_the_socket_is_hidden_is_finished_before_the_stop() {
    assert_late_request_is_finished(0);
}

#[test]
fn a_request_sent_while_old_connections_are_waited_out_is_finished_before_the_stop() {
    assert_late_request_is_finished(2 * SECOND);
}

#[test]
fn a_client_that_comes_after_the_socket_is_hidden_reaches_only_the_new_daemon() {
    let machine = Machine::legacy();
    machine.import(A, "");
    machine.on_step(Step::CloseSocket, true, |machine| {
        let refused = UnixStream::connect(machine.socket()).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::NotFound);
    });

    assert_code(&machine.upgrade(), 0);

    assert_eq!(machine.state().log.last().unwrap(), "start");
    let mut client = Client::new(&machine.socket()).unwrap();
    assert_eq!(client.submit("after@1"), "accepted");
    assert_eq!(machine.running_version(), A);
}

#[test]
fn a_silent_connection_is_waited_out_before_the_stop() {
    let machine = Machine::legacy();
    machine.import(A, "");
    let silent = Client::new(&machine.socket()).unwrap();
    machine.state().held = 1;
    machine.on_step(Step::Stop, false, |machine| {
        // The daemon gives a connection 30 s to send its request.
        assert!(machine.clock.now_ms() >= 30 * SECOND);
    });

    assert_code(&machine.upgrade(), 0);

    drop(silent);
    machine.assert_settled(A);
}

#[test]
fn a_plain_install_waits_for_processes_left_in_the_holder_before_switching() {
    let machine = Machine::legacy();
    machine.import(A, "");
    {
        let mut state = machine.state();
        state.holder_active = true;
        state.holder_group.push((4_321, "postgres".into()));
    }
    machine.after(30 * SECOND, |machine| {
        let mut state = machine.state();
        assert!(state.log.is_empty(), "{:?}", state.log);
        state.holder_group.clear();
    });

    assert_code(&machine.upgrade(), 0);

    let notes = machine.state().notes.join("\n");
    assert!(
        notes.contains("processes left in the job group: 4321 (postgres)"),
        "the switch did not name the process left in the holder, notes: {notes:?}"
    );
    assert_eq!(machine.state().holder_group, []);
    machine.assert_settled(A);
}

#[test]
fn a_process_left_after_the_stop_is_waited_for() {
    let machine = Machine::legacy();
    machine.import(A, "");
    machine.state().leave_on_stop = vec![(4_321, "postgres".into())];
    machine.on_step(Step::Stop, false, |machine| {
        machine.after(50 * SECOND, |machine| {
            assert_eq!(machine.state().log, ["stop"]);
            machine.state().own_group.clear();
        });
    });

    assert_code(&machine.upgrade(), 0);

    machine.assert_settled(A);
}

#[test]
fn a_process_that_never_leaves_the_old_group_needs_a_person_and_the_next_upgrade_goes_on() {
    let machine = Machine::legacy();
    let legacy = machine.legacy_name();
    machine.import(A, "");
    machine.state().leave_on_stop = vec![(4_321, "postgres".into())];

    let ended = machine.upgrade();

    assert_code(&ended, 70);
    let lib = &machine.layout.lib;
    for part in [
        "4321 (postgres)".to_owned(),
        format!("systemctl --user start {UNIT}"),
        lib.join(&legacy).display().to_string(),
        lib.join(A).display().to_string(),
        machine.layout.units.join(UNIT).display().to_string(),
    ] {
        assert!(message(&ended).contains(&part), "{part}: {ended:?}");
    }
    assert!(ended.outside.is_some());
    assert!(!machine.path("fenced").exists());
    assert!(machine.path("state/switch.json").exists());
    assert_eq!(machine.level().as_deref(), Some("stop"));
    assert_eq!(machine.state().own_group, [(4_321, "postgres".to_owned())]);
    assert_eq!(machine.state().log, ["stop", "start"]);
    assert!(!machine.layout.lib.join("current").exists());

    // Nothing is started while the process is there, and then the switch is completed.
    assert_code(&machine.upgrade(), 70);
    assert!(machine.state().daemon.is_none());
    machine.state().own_group.clear();
    assert_code(&machine.upgrade(), 0);
    machine.assert_settled(A);
}

#[test]
fn a_plain_install_cannot_switch_while_its_holder_is_populated_after_stop() {
    let machine = Machine::legacy();
    machine.import(A, "");
    write(
        &machine.layout.units.join(UNIT),
        &format!("{LEGACY_UNIT}\n[Unit]\nWants={HOLDER}\n"),
    );
    machine.reload();
    let job = (4_321, "postgres".to_owned());
    {
        let mut state = machine.state();
        state.holder_active = true;
        state.leave_on_stop.push(job.clone());
    }

    let ended = machine.upgrade();
    assert_code(&ended, 70);
    assert!(message(&ended).contains("4321 (postgres)"), "{ended:?}");
    assert_eq!(machine.state().log, ["stop", "start"]);
    assert_eq!(machine.state().holder_group, [job]);

    assert_code(&machine.upgrade(), 70);
    assert!(machine.state().daemon.is_none());

    machine.state().holder_group.clear();
    assert_code(&machine.upgrade(), 0);
    machine.assert_settled(A);
}

#[test]
fn a_process_left_in_the_holder_after_the_stop_brings_the_old_version_back() {
    let machine = Machine::versioned();
    machine.import_with(B, "", 2);
    machine.state().leave_on_stop = vec![(88, "node".into())];

    let ended = machine.upgrade();

    assert_code(&ended, 75);
    assert!(message(&ended).contains("88 (node)"), "{ended:?}");
    assert_eq!(machine.state().log, ["stop", "start"]);
    machine.assert_settled(A);
}

#[test]
fn a_service_that_does_not_stop_is_kept() {
    let machine = Machine::legacy();
    machine.import(A, "");
    machine.state().refuse_stop = true;
    let pid = machine.state().daemon.as_ref().unwrap().pid;

    let ended = machine.upgrade();

    assert_code(&ended, 75);
    assert!(message(&ended).contains("the stop took too long"));
    assert_eq!(machine.state().daemon.as_ref().unwrap().pid, pid);
    machine.assert_open();
    assert!(machine.socket().exists());
}

#[test]
fn a_new_version_that_is_not_healthy_is_replaced_by_the_old_one() {
    for (fault, expected, waits) in [
        ("broken", "airspace-test.service is failed", false),
        ("fault=commit", "reports commit 0000", true),
        ("fault=folder", "another state folder", true),
        ("fault=pid", "not the main process", true),
        ("fault=store", "no secret memory", true),
        ("limits=advisory", "limits are no longer enforced", true),
        ("fault=jobs", "job j-run@1 of run@1 is unknown", true),
        ("fault=queue", "queued request wait@1", true),
    ] {
        let machine = Machine::versioned();
        machine.import(B, fault);
        machine.submit("run@1", 1, 60 * MINUTE);
        machine.submit("wait@1", 1, SECOND);
        let unit = machine.layout.active_unit_text();

        let ended = machine.upgrade();

        assert_code(&ended, 1);
        assert!(message(&ended).contains(expected), "{fault}: {ended:?}");
        let waited = machine.clock.now_ms();
        assert_eq!(waited >= MINUTE, waits, "{fault}: {waited}");
        assert!(waited < 2 * MINUTE, "{fault}: {waited}");
        machine.assert_settled(A);
        assert_eq!(machine.layout.active_unit_text(), unit);
        assert!(machine.layout.previous().unwrap().is_none());
        let state = machine.state();
        assert_eq!(state.running[0].work.id, "run@1");
        assert_eq!(state.queued[0].id, "wait@1");
        assert_eq!(
            state.log,
            ["reload", "restart", "stop", "reload", "start"],
            "{fault}"
        );
    }
}

#[test]
fn a_job_the_new_version_lost_is_only_mentioned_on_the_way_back() {
    let machine = Machine::versioned();
    machine.import(B, "");
    machine.submit("run@1", 1, 60 * MINUTE);
    machine.on_step(Step::Start, true, Machine::lose_running_jobs);

    let ended = machine.upgrade();

    assert_code(&ended, 1);
    let lost = "job j-run@1 of run@1 was lost";
    assert!(message(&ended).contains(lost), "{ended:?}");
    let note = format!("{A} is running, but {lost}");
    assert!(machine.state().notes.contains(&note));
    assert!(machine.clock.now_ms() < 2 * MINUTE);
    machine.assert_settled(A);
}

#[test]
fn an_unfinished_switch_answers_for_lost_jobs_only_while_its_block_lasts() {
    type Pass = fn(&Machine);
    let cases: [(&str, Pass, i32, &str); 4] = [
        ("at once", |_| {}, 1, A),
        (
            "after a reboot",
            |machine| write(&machine.path("proc/sys/kernel/random/boot_id"), "boot-2\n"),
            0,
            B,
        ),
        (
            "after a reboot, with the block already written again",
            |machine| {
                write(&machine.path("proc/sys/kernel/random/boot_id"), "boot-2\n");
                let path = machine.path("state/maintenance.json");
                write(&path, &read(&path).replace("boot-1", "boot-2"));
            },
            0,
            B,
        ),
        (
            "after 21 minutes",
            |machine| machine.state().clock_jump = Duration::from_secs(21 * 60),
            0,
            B,
        ),
    ];
    for (name, pass, code, version) in cases {
        let machine = Machine::versioned();
        machine.import(B, "");
        machine.submit("run@1", 1, 60 * MINUTE);
        machine.on_step(Step::Health, false, |machine| {
            machine.state().dead = true;
            resume_unwind(Box::new(Killed));
        });
        assert!(catch_unwind(AssertUnwindSafe(|| machine.upgrade())).is_err());
        machine.state().dead = false;
        machine.lose_running_jobs();
        pass(&machine);

        let ended = machine.upgrade();

        assert_eq!(self::code(&ended), code, "{name}: {ended:?}");
        machine.assert_settled(version);
        let stopped = machine.state().log.contains(&"stop".to_owned());
        assert_eq!(stopped, version == A, "{name}");
    }
}

#[test]
fn a_switch_ended_after_a_reboot_blocks_with_the_new_boot_id() {
    let machine = Machine::versioned();
    machine.import(B, "");
    machine.on_step(Step::Replace, false, |machine| {
        machine.state().dead = true;
        resume_unwind(Box::new(Killed));
    });
    assert!(catch_unwind(AssertUnwindSafe(|| machine.upgrade())).is_err());
    machine.state().dead = false;
    machine.end_daemon();
    write(&machine.path("proc/sys/kernel/random/boot_id"), "boot-2\n");
    let (seen, mark) = std::sync::mpsc::channel();
    machine.on_step(Step::Start, false, move |machine| {
        let text = read(&machine.path("state/maintenance.json"));
        seen.send(serde_json::from_str::<Value>(&text).unwrap())
            .unwrap();
    });

    assert_code(&machine.upgrade(), 0);

    assert_eq!(mark.try_recv().unwrap()["boot_id"], "boot-2");
    machine.assert_settled(B);
}

#[test]
fn a_host_that_cannot_keep_queued_work_is_upgraded_with_a_note() {
    let why = "queued work would not survive a restart: no secret memory";
    let running = Machine::versioned_with("fault=store");
    let down = Machine::versioned_with("fault=store");
    down.end_daemon();
    for machine in [running, down] {
        machine.import(B, "fault=store");

        assert_code(&machine.upgrade(), 0);

        let note = format!("{B} is running, but {why}");
        assert!(machine.state().notes.contains(&note));
        machine.assert_settled(B);
    }

    let machine = Machine::legacy();
    machine.import(A, "fault=store");
    assert_code(&machine.upgrade(), 0);
    machine.assert_settled(A);

    let machine = Machine::versioned_with("fault=store");
    machine.end_daemon();
    machine.import(B, "broken");
    assert_code(&machine.upgrade(), 1);
    machine.assert_settled(A);
}

#[test]
fn a_switch_that_cannot_be_put_in_place_names_the_step_that_failed() {
    type Spoil = fn(&Machine);
    let cases: [(Spoil, String); 3] = [
        (
            |machine| {
                machine.on_step(Step::Replace, false, |machine| {
                    fs::remove_file(machine.layout.lib.join(B).join(BUNDLE_UNIT)).unwrap();
                });
            },
            format!("installing the units of {B} failed: "),
        ),
        (
            // Step::Replace is told of again on the way back, which needs the link movable.
            |machine| {
                machine.on_step(Step::Replace, false, |machine| {
                    fs::create_dir(machine.layout.lib.join(".current.new")).unwrap();
                });
                machine.on_step(Step::Replace, false, |machine| {
                    fs::remove_dir(machine.layout.lib.join(".current.new")).unwrap();
                });
            },
            format!("moving the links to {B} failed: "),
        ),
        (
            |machine| machine.state().refuse_reload = true,
            format!("reloading systemd for {B} failed: the reload was refused"),
        ),
    ];
    for (spoil, expected) in cases {
        let machine = Machine::versioned();
        machine.import(B, "");
        spoil(&machine);

        let ended = machine.upgrade();

        assert_code(&ended, 1);
        let message = message(&ended);
        assert!(message.starts_with(&expected), "{expected}: {message}");
        assert!(message.ends_with(&format!("; {A} is running")), "{message}");
        machine.assert_settled(A);
    }
}

#[test]
fn the_command_that_ends_an_interrupted_switch_reports_what_it_saw_fail() {
    let machine = Machine::legacy();
    let legacy = machine.legacy_name();
    machine.import(A, "");
    machine.state().panic_on_reload = true;
    assert!(catch_unwind(AssertUnwindSafe(|| machine.upgrade())).is_err());
    machine.state().panic_on_reload = false;
    machine.state().refuse_reload = true;

    let ended = machine.upgrade();

    assert_code(&ended, 1);
    assert_eq!(
        message(&ended),
        format!("reloading systemd for {A} failed: the reload was refused; {legacy} is running")
    );
    machine.assert_settled(&legacy);

    let machine = Machine::legacy();
    machine.import(A, "");
    machine.state().refuse_reload = true;
    machine.on_step(Step::Replace, false, |_| {});
    machine.on_step(Step::Replace, false, |machine| {
        machine.state().panic_on_reload = true;
    });
    assert!(catch_unwind(AssertUnwindSafe(|| machine.upgrade())).is_err());
    machine.state().panic_on_reload = false;

    let ended = machine.upgrade();

    assert_code(&ended, 1);
    assert_eq!(
        message(&ended),
        format!("the switch to {A} failed: the switch back was interrupted; {legacy} is running")
    );
    machine.assert_settled(&legacy);
}

#[test]
fn a_failed_first_switch_goes_back_to_a_version_without_commit_or_folder() {
    let machine = Machine::legacy();
    let legacy = machine.legacy_name();
    machine.import(A, "fault=commit");
    machine.state().hold = Some("ana, until 5 pm".into());

    let ended = machine.upgrade();

    assert_code(&ended, 1);
    machine.assert_settled(&legacy);
    assert_eq!(machine.layout.active_unit_text(), {
        format!("{LEGACY_UNIT}\n[Service]\nNice=5\n")
    });
    assert!(ended.outside.is_some());
    assert_eq!(machine.state().hold.as_deref(), Some("ana, until 5 pm"));
    let requests = machine.state().requests.clone();
    assert_eq!(
        requests
            .iter()
            .filter(|kind| *kind == "maintenance")
            .count(),
        0,
        "the old daemon was sent a request it does not know"
    );
    // The holder's file stays for the next attempt.
    assert!(machine.layout.units.join(HOLDER).exists());
}

/// Version A runs after a switch from the plain install.
fn switched() -> (Fixture, String) {
    let machine = Machine::legacy();
    let legacy = machine.legacy_name();
    machine.import(A, "");
    assert_code(&machine.upgrade(), 0);
    let mut state = machine.state();
    state.log.clear();
    state.steps.clear();
    drop(state);
    (machine, legacy)
}

#[test]
fn a_captured_version_can_be_named_as_the_target() {
    let (machine, legacy) = switched();

    let ended = machine.upgrade_to(Some(&legacy));

    assert_code(&ended, 0);
    machine.assert_settled(&legacy);
    assert_eq!(machine.state().log, ["stop", "reload", "start"]);
    assert_eq!(machine.layout.previous().unwrap().unwrap().name, A);
    assert!(read(&machine.layout.units.join(UNIT)).starts_with(LEGACY_UNIT));
    assert_code(&machine.upgrade_to(Some(&legacy)), 0);
    assert_code(&machine.upgrade(), 0);
    machine.assert_settled(A);
}

#[test]
fn a_captured_version_with_the_wrong_program_or_folder_is_not_healthy() {
    type Spoil = fn(&Machine);
    let cases: [(&str, Spoil, &str); 3] = [
        (
            "program",
            |machine| {
                let other = machine.path("other");
                write(&other, "legacy but rebuilt\n");
                machine.state().start_instead = Some(other);
            },
            "does not run legacy-",
        ),
        (
            "folder in a drop-in",
            |machine| {
                let file = format!("{UNIT}.d/20.conf");
                let text = "[Service]\nEnvironment=X=1 \"AIRSPACE_STATE_DIR=/srv/else where\"\n";
                write(&machine.layout.units.join(file), text);
            },
            "the unit names the state folder /srv/else where, not",
        ),
        (
            "folder on the command line",
            |machine| {
                let file = format!("{UNIT}.d/20.conf");
                let text = "[Service]\nExecStart=\nExecStart=airspaced --state-dir %h/other\n";
                write(&machine.layout.units.join(file), text);
            },
            "home/other, not",
        ),
    ];
    for (name, spoil, expected) in cases {
        let (machine, legacy) = switched();
        machine.on_step(Step::Replace, false, spoil);

        let ended = machine.upgrade_to(Some(&legacy));

        assert_code(&ended, 1);
        assert!(message(&ended).contains(expected), "{name}: {ended:?}");
        machine.assert_settled(A);
    }
}

#[test]
fn going_back_to_a_version_without_the_holder_waits_for_its_jobs() {
    let (machine, legacy) = switched();
    machine.submit("run@1", 1, 60 * SECOND);
    machine.state().holder_group.push((88, "make".into()));
    machine.after(60 * SECOND, |machine| {
        assert!(machine.state().daemon.is_some());
        machine.after(30 * SECOND, |machine| {
            assert_eq!(machine.state().log, ["done run@1 0"]);
            machine.state().holder_group.clear();
        });
    });

    assert_code(&machine.upgrade_to(Some(&legacy)), 0);

    assert!(machine.clock.now_ms() >= 90 * SECOND);
    machine.assert_settled(&legacy);

    let (machine, legacy) = switched();
    machine.state().holder_group.push((88, "make".into()));
    let before = machine.picture();
    let ended = machine.upgrade_to(Some(&legacy));
    assert_code(&ended, 75);
    assert!(message(&ended).contains("88 (make)"), "{ended:?}");
    assert_eq!(machine.picture(), before);
}

#[test]
fn when_both_versions_fail_a_person_is_told_how_to_start_the_old_one() {
    let machine = Machine::versioned();
    machine.import(B, "broken");
    machine.on_step(Step::Health, false, |machine| {
        write(
            &machine.layout.lib.join(A).join("bin/airspaced"),
            "new broken\n",
        );
    });

    let ended = machine.upgrade();

    assert_code(&ended, 70);
    for part in [
        machine.layout.lib.join(A).display().to_string(),
        machine.layout.lib.join(B).display().to_string(),
        machine.layout.units.join(UNIT).display().to_string(),
        format!("systemctl --user start {UNIT}"),
    ] {
        assert!(message(&ended).contains(&part), "{part}: {ended:?}");
    }
    assert!(!machine.path("fenced").exists());
    assert_eq!(machine.level().as_deref(), Some("stop"));
    assert_eq!(machine.layout.current().unwrap().unwrap().name, A);
}

#[test]
fn a_signal_before_the_stop_undoes_everything_and_one_after_it_waits() {
    for step in [Step::Fence, Step::Block, Step::CloseSocket] {
        for done in [false, true] {
            if (step, done) == (Step::Block, true) {
                continue;
            }
            let machine = Machine::legacy();
            machine.import(A, "");
            let before = machine.picture();
            machine.on_step(step, done, |machine| machine.state().interrupted = true);

            let ended = machine.upgrade();

            let failure = ended.result.unwrap_err();
            assert_eq!(failure.code, ExitCode::Cancelled, "{step:?} {done}");
            assert_eq!(machine.picture(), before, "{step:?} {done}");
            machine.assert_open();
            assert_eq!(machine.state().log, Vec::<String>::new());
        }
    }
    let machine = Machine::versioned();
    machine.import(B, "");
    machine.on_step(Step::Save, true, |machine| {
        machine.state().interrupted = true;
    });
    let failure = machine.upgrade().result.unwrap_err();
    assert_eq!(failure.code, ExitCode::Cancelled);
    machine.assert_settled(A);

    for step in [
        Step::Stop,
        Step::Replace,
        Step::Start,
        Step::Health,
        Step::Open,
    ] {
        for (fault, code, version) in [("", 0, A), ("fault=commit", 1, "legacy")] {
            if (step, code) == (Step::Open, 1) {
                continue;
            }
            let machine = Machine::legacy();
            let legacy = machine.legacy_name();
            machine.import(A, fault);
            machine.on_step(step, false, |machine| machine.state().interrupted = true);
            assert_code(&machine.upgrade(), code);
            machine.assert_settled(if version == A { A } else { &legacy });
        }
    }
}

#[test]
fn a_panic_still_releases_the_fence() {
    let machine = Machine::legacy();
    machine.import(A, "");
    machine.state().panic_on_reload = true;

    let result = catch_unwind(AssertUnwindSafe(|| machine.upgrade()));

    assert!(result.is_err());
    assert!(!machine.path("fenced").exists());
    assert_eq!(machine.fence_calls().last().unwrap().0, "release");
    machine.state().panic_on_reload = false;
    assert_code(&machine.upgrade(), 0);
    machine.assert_settled(A);
}

/// Kills the switch at each of its moments in turn. The next command must end it with one of
/// `codes` and leave `expected` running, or the captured version for `None`.
#[track_caller]
fn assert_ends_when_killed(
    expected: Option<&str>,
    codes: &[i32],
    prepare: impl Fn() -> (Fixture, Option<String>),
) {
    assert_ends_when_killed_and(expected, codes, prepare, |_| {});
}

/// As [`assert_ends_when_killed`], with a check of each machine after the second command.
#[track_caller]
fn assert_ends_when_killed_and(
    expected: Option<&str>,
    codes: &[i32],
    prepare: impl Fn() -> (Fixture, Option<String>),
    check: impl Fn(&Machine),
) {
    let mut at = 1;
    loop {
        let (machine, to) = prepare();
        let hold = machine.state().hold.clone();
        if !machine.upgrade_killed_at(to.as_deref(), at) {
            break;
        }
        let hidden = fs::read_dir(machine.path("run"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| *path != machine.socket());
        if let Some(hidden) = hidden {
            let journal = read(&machine.path("state/switch.json"));
            let journal: Value = serde_json::from_str(&journal).unwrap();
            assert_eq!(journal["moved"], json!(hidden), "at {at}");
        }

        let ended = machine.upgrade_to(to.as_deref());

        assert!(codes.contains(&code(&ended)), "at {at}: {ended:?}");
        let legacy = expected.is_none().then(|| machine.legacy_name());
        machine.assert_settled(expected.or(legacy.as_deref()).unwrap());
        assert_eq!(machine.state().hold, hold, "at {at}");
        check(&machine);
        at += 1;
    }
    // Six steps are told of twice and at least two changes to the service have two moments.
    assert!(at > 16, "only {at} moments");
}

#[test]
fn a_first_switch_killed_at_any_moment_is_ended_by_the_next_one() {
    assert_ends_when_killed(Some(A), &[0], || {
        let machine = Machine::legacy();
        machine.import(A, "");
        machine.state().hold = Some("ana".into());
        (machine, None)
    });
}

#[test]
fn recovery_preserves_holder_jobs_started_by_a_reboot_before_start() {
    for recorded in [true, false] {
        let machine = Machine::legacy();
        machine.import(A, "");
        if recorded {
            machine.on_step(Step::Replace, true, Machine::kill_upgrade);
        } else {
            machine.state().after_reload = Some(Box::new(Machine::kill_upgrade));
        }
        assert!(machine.upgrade_until_killed(None));
        let saved = upgrade::journal::read(&machine.path("state"))
            .unwrap()
            .unwrap();
        assert_eq!((saved.step, saved.done), (Step::Replace, recorded));

        write(&machine.path("proc/sys/kernel/random/boot_id"), "boot-2\n");
        fs::remove_file(machine.path("state/maintenance.json")).unwrap();
        machine.boot();
        assert_eq!(machine.running_version(), A);
        let job = stop_with_holder_job(&machine);

        assert_code(&machine.upgrade(), 0);
        assert_holder_job_survived(&machine, job);
    }
}

#[test]
fn recovery_waits_for_old_holder_jobs_when_only_the_target_unit_was_installed() {
    let machine = Machine::versioned();
    machine.import_with(B, "", 2);
    machine.on_step(Step::Replace, false, |machine| {
        let target = machine.layout.version(B).unwrap();
        machine.layout.install_units(&target).unwrap();
        machine.kill_upgrade();
    });
    assert!(machine.upgrade_until_killed(None));

    write(&machine.path("proc/sys/kernel/random/boot_id"), "boot-2\n");
    fs::remove_file(machine.path("state/maintenance.json")).unwrap();
    machine.boot();
    assert_eq!(machine.running_version(), A);
    let job = stop_with_holder_job(&machine);

    let ended = machine.upgrade();
    assert_code(&ended, 70);
    assert!(message(&ended).contains("4321 (make)"), "{ended:?}");
    assert_eq!(machine.state().log, Vec::<String>::new());
    assert_eq!(machine.state().holder_group, [job]);
    assert_eq!(machine.layout.current().unwrap().unwrap().name, A);
}

#[test]
fn recovery_reinstalls_the_target_after_a_restore_left_the_start_record() {
    let machine = Machine::versioned();
    machine.import_with(B, "", 2);
    machine.on_step(Step::Start, false, Machine::kill_upgrade);
    assert!(machine.upgrade_until_killed(None));

    let old = machine.layout.version(A).unwrap();
    machine.layout.restore_unit(&old).unwrap();
    machine.layout.activate(A, None).unwrap();
    fs::remove_file(machine.path("state/maintenance.json")).unwrap();
    machine.boot();
    assert_eq!(machine.running_version(), A);
    let job = stop_with_holder_job(&machine);

    let ended = machine.upgrade();
    assert_code(&ended, 70);
    assert!(message(&ended).contains("4321 (make)"), "{ended:?}");
    assert_eq!(machine.state().log, Vec::<String>::new());
    assert_eq!(machine.state().holder_group, [job]);
    assert_eq!(machine.layout.current().unwrap().unwrap().name, A);

    {
        let mut state = machine.state();
        state.holder_group.clear();
        state.running.clear();
    }
    assert_code(&machine.upgrade(), 0);
    machine.assert_settled(B);
}

#[test]
fn recovery_reports_repeated_steps_without_rewinding_the_journal() {
    let machine = Machine::versioned();
    machine.import(B, "");
    machine.on_step(Step::Open, false, Machine::kill_upgrade);
    assert!(machine.upgrade_until_killed(None));
    machine.stop().unwrap();
    machine.state().steps.clear();
    machine.on_step(Step::Replace, false, |machine| {
        let saved = upgrade::journal::read(&machine.path("state"))
            .unwrap()
            .unwrap();
        assert_eq!((saved.step, saved.done), (Step::Open, false));
    });

    assert_code(&machine.upgrade(), 0);

    assert_eq!(
        machine.state().steps,
        [
            (Step::Replace, false),
            (Step::Replace, true),
            (Step::Start, false),
            (Step::Start, true),
            (Step::Health, false),
            (Step::Health, true),
            (Step::Open, false),
        ]
    );
    machine.assert_settled(B);
}

#[test]
fn a_second_recovery_preserves_holder_jobs_if_the_first_is_killed_during_reload() {
    let machine = Machine::legacy();
    machine.import(A, "");
    machine.on_step(Step::Open, false, Machine::kill_upgrade);
    assert!(machine.upgrade_until_killed(None));
    assert_eq!(machine.running_version(), A);

    machine.clock.advance(Duration::from_millis(MAX_BLOCK_MS));
    let job = stop_with_holder_job(&machine);
    machine.state().after_reload = Some(Box::new(Machine::kill_upgrade));
    assert!(machine.upgrade_until_killed(None));

    assert_code(&machine.upgrade(), 0);
    assert_holder_job_survived(&machine, job);
}

#[test]
fn a_second_recovery_accepts_jobs_that_ended_after_the_first_block_expired() {
    let machine = Machine::versioned();
    machine.import(B, "");
    machine.submit("run@1", 1, MINUTE);
    machine.on_step(Step::Open, false, Machine::kill_upgrade);
    assert!(machine.upgrade_until_killed(None));
    assert_eq!(machine.running_version(), B);

    machine.clock.advance(Duration::from_millis(MAX_BLOCK_MS));
    machine.lose_running_jobs();
    machine.stop().unwrap();
    machine.state().after_reload = Some(Box::new(Machine::kill_upgrade));
    assert!(machine.upgrade_until_killed(None));

    assert_code(&machine.upgrade(), 0);
    machine.assert_settled(B);
}

fn stop_with_holder_job(machine: &Machine) -> (u32, String) {
    machine.submit("run@1", 1, MINUTE);
    let job = (4_321, "make".to_owned());
    machine.state().leave_on_stop.push(job.clone());
    machine.stop().unwrap();
    job
}

fn assert_holder_job_survived(machine: &Machine, job: (u32, String)) {
    machine.assert_settled(A);
    let state = machine.state();
    assert_eq!(state.holder_group, [job]);
    assert_eq!(state.running.len(), 1);
    assert_eq!(state.running[0].work.id, "run@1");
}

#[test]
fn a_first_switch_to_a_broken_version_killed_at_any_moment_is_taken_back() {
    assert_ends_when_killed(None, &[1], || {
        let machine = Machine::legacy();
        machine.import(A, "broken");
        (machine, None)
    });
}

#[test]
fn a_safe_switch_under_work_killed_at_any_moment_is_ended_by_the_next_one() {
    assert_ends_when_killed(Some(B), &[0], || {
        let machine = Machine::versioned();
        machine.import(B, "");
        machine.submit("run@1", 1, 60 * MINUTE);
        machine.submit("wait@1", 1, SECOND);
        (machine, None)
    });
}

#[test]
fn a_switch_that_clears_values_killed_at_any_moment_loses_no_record_and_no_work() {
    for (fault, code, version) in [("", 0, B), ("broken", 1, A)] {
        assert_ends_when_killed_and(
            Some(version),
            &[code],
            || {
                let machine = Machine::versioned();
                machine.import(B, fault);
                machine.submit_running_and_queued();
                machine.write_ledger(&saved_values());
                (machine, None)
            },
            |machine| {
                machine.assert_ledger(&json!({}));
                machine.assert_work_kept();
            },
        );
    }
    assert_ends_when_killed_and(
        Some(A),
        &[0],
        || {
            let machine = Machine::legacy();
            machine.import(A, "");
            machine.write_ledger(&saved_values());
            (machine, None)
        },
        |machine| machine.assert_ledger(&json!({})),
    );
}

#[test]
fn a_safe_switch_to_a_broken_version_killed_at_any_moment_is_taken_back() {
    assert_ends_when_killed(Some(A), &[1], || {
        let machine = Machine::versioned();
        machine.import(B, "broken");
        machine.submit("run@1", 1, 60 * MINUTE);
        (machine, None)
    });
}

#[test]
fn a_draining_switch_killed_at_any_moment_is_ended_by_the_next_one() {
    assert_ends_when_killed(Some(B), &[0], || {
        let machine = Machine::versioned();
        machine.import_with(B, "", 2);
        machine.submit("run@1", 1, 20 * SECOND);
        machine.submit("gate@1", 2, 5 * SECOND);
        (machine, None)
    });
}

#[test]
fn a_switch_to_the_captured_version_killed_at_any_moment_is_ended_by_the_next_one() {
    assert_ends_when_killed(None, &[0], || {
        let (machine, legacy) = switched();
        (machine, Some(legacy))
    });
}

#[test]
fn a_finished_upgrade_leaves_no_lock_while_a_copy_of_its_descriptor_is_open() {
    let machine = Machine::legacy();
    let lock = upgrade::lock(&machine.layout.lib).unwrap();
    let refused = upgrade::lock(&machine.layout.lib).err().unwrap();
    assert_eq!(refused.code.code(), 75);
    let _inherited = lock.0.try_clone().unwrap();
    drop(lock);
    drop(upgrade::lock(&machine.layout.lib).ok().unwrap());
}

#[test]
fn a_hidden_socket_is_put_back_only_while_its_daemon_runs() {
    for alive in [true, false] {
        let machine = Machine::legacy();
        machine.import(A, "");
        // Killed right after the socket was hidden: the fifth step that is told of.
        assert!(machine.upgrade_killed_at(None, 5));
        let journal: Value =
            serde_json::from_str(&read(&machine.path("state/switch.json"))).unwrap();
        let hidden = PathBuf::from(journal["moved"].as_str().unwrap());
        assert!(hidden.exists() && !machine.socket().exists());
        if !alive {
            machine.end_daemon();
        }
        fs::write(machine.path("runner"), "75").unwrap();

        let ended = machine.upgrade();

        assert_code(&ended, 75);
        assert!(ended.outside.is_some());
        assert!(!hidden.exists());
        assert_eq!(machine.socket().exists(), alive);
        assert!(!machine.path("state/switch.json").exists());
        assert!(!machine.path("fenced").exists());
    }
}

#[test]
fn a_service_that_is_down_is_started_from_the_target() {
    let machine = Machine::legacy();
    machine.import(A, "");
    machine.end_daemon();
    machine.state().own_group.push((4_321, "postgres".into()));
    machine.after(20 * SECOND, |machine| machine.state().own_group.clear());
    assert_code(&machine.upgrade(), 0);
    assert!(machine.clock.now_ms() >= 20 * SECOND);
    machine.assert_settled(A);

    // Work that A accepted waits in a form that B cannot read.
    let machine = Machine::versioned();
    machine.import_with(B, "", 2);
    machine.end_daemon();
    let before = machine.picture();
    let ended = machine.upgrade();
    assert_code(&ended, 75);
    assert!(message(&ended).contains(&format!("systemctl --user start {UNIT}")));
    assert_eq!(machine.picture(), before);
}

#[test]
fn starting_the_installed_version_again_keeps_the_way_back() {
    let (machine, legacy) = switched();
    machine.end_daemon();

    assert_code(&machine.upgrade_to(Some(A)), 0);

    machine.assert_settled(A);
    let previous = machine.layout.previous().unwrap().unwrap();
    assert_eq!(previous.name, legacy);
}

#[test]
fn commands_started_outside_airspace_are_listed_without_their_arguments() {
    let machine = Machine::legacy();
    machine.import(A, "");
    let add = |pid, parent, args: &[&str], name: &str, group: &str| {
        machine.proc_entry(pid, parent, args, name, group);
    };
    let job = format!("{HOLDER_GROUP}/jobs/req-1/j-1");
    let shell = "/slice/session.scope";
    // Under a terminal, a direct run has an observer beside its command.
    add(
        500,
        1,
        &["/x/aspc", "run", "--", "make", "s3cret"],
        "aspc",
        shell,
    );
    add(
        501,
        500,
        &["/proc/self/exe", "__tty_observer"],
        "exe",
        shell,
    );
    add(502, 500, &["make", "s3cret"], "make", shell);
    add(
        510,
        1,
        &["aspc", "--json", "--socket", "run", "run", "--", "cc"],
        "aspc",
        shell,
    );
    add(511, 510, &["cc"], "cc", shell);
    // A client that a daemon serves, and runs nested in jobs of the new and the old layout.
    add(520, 1, &["aspc", "run", "--", "make"], "aspc", shell);
    add(530, 1, &["aspc", "run", "--", "sh"], "aspc", &job);
    add(531, 530, &["sh"], "sh", &job);
    add(
        540,
        1,
        &["aspc", "run", "--", "sh"],
        "aspc",
        &format!("{OWN_GROUP}/jobs/j-2"),
    );
    add(541, 540, &["sh"], "sh", shell);
    // Other commands, also one that only names a run.
    add(550, 1, &["aspc", "attach", "run"], "aspc", shell);
    add(551, 550, &["sh"], "sh", shell);
    add(560, 1, &["bash", "run"], "bash", shell);
    add(561, 560, &["sh"], "sh", shell);

    let ended = machine.upgrade();

    assert_code(&ended, 0);
    let expected = vec![(500, "make".to_owned()), (510, "cc".to_owned())];
    assert_eq!(ended.outside, Some(expected));
    assert!(!format!("{ended:?} {:?}", machine.state().notes).contains("s3cret"));

    // A later switch between versions that hand work over has nothing to list.
    machine.import(B, "");
    assert_eq!(machine.upgrade().outside, None);
}

#[test]
fn a_job_group_is_empty_only_when_the_kernel_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let systemd = Systemd {
        mount: dir.path().to_path_buf(),
    };
    let group = &format!("{OWN_GROUP}/jobs");
    assert_eq!(systemd.populated(group), Ok(false));
    assert_eq!(systemd.processes(group), Vec::new());

    let folder = dir.path().join(group.trim_start_matches('/'));
    let events = folder.join("cgroup.events");
    write(&events, "populated 1\nfrozen 0\n");
    assert_eq!(systemd.populated(group), Ok(true));
    write(&events, "frozen 1\npopulated 0\n");
    assert_eq!(systemd.populated(group), Ok(false));
    for unclear in ["", "frozen 0\n", "populated 2\n"] {
        write(&events, unclear);
        let why = systemd.populated(group).unwrap_err();
        assert!(why.contains("does not say populated"), "{why}");
    }
    fs::remove_file(&events).unwrap();
    fs::create_dir(&events).unwrap();
    assert!(systemd.populated(group).is_err());

    // The process of a job sits in a group of its own below the one that is asked about.
    let own = std::process::id();
    let name = read(Path::new("/proc/self/comm")).trim_end().to_owned();
    write(&folder.join("cgroup.procs"), "");
    write(&folder.join("j-1/cgroup.procs"), &format!("{own}\n"));
    assert_eq!(systemd.processes(group), [(own, name)]);
}

#[test]
fn connections_are_counted_by_the_address_of_their_listener() {
    let dir = tempfile::tempdir().unwrap();
    let table = |rows: &[&str]| {
        let mut text = "Num       RefCount Protocol Flags    Type St Inode Path\n".to_owned();
        for row in rows {
            text = text + row + "\n";
        }
        write(&dir.path().join("net/unix"), &text);
        let processes = Processes {
            root: dir.path().to_path_buf(),
        };
        processes.connections(Path::new("/run/a b/aspc.sock"))
    };
    let listener =
        "000000005b561a26: 00000002 00000000 00010000 0001 01 86417087 /run/a b/aspc.sock";
    let accepted =
        "00000000131bdf70: 00000003 00000000 00000000 0001 03     5752 /run/a b/aspc.sock";
    let waiting = "00000000131bdf71: 00000002 00000000 00000000 0001 02     0 /run/a b/aspc.sock";
    let client = "00000000acd9091a: 00000003 00000000 00000000 0001 03 412824787";
    let other = "000000002aca4dcc: 00000003 00000000 00000000 0001 03 86437 /run/a b/aspc.sock.old";
    assert_eq!(table(&[listener, client, other]), Some(0));
    assert_eq!(table(&[listener, accepted, client]), Some(1));
    assert_eq!(table(&[waiting, listener]), Some(1));
    assert_eq!(table(&[accepted, waiting, listener]), Some(2));
    assert_eq!(table(&[client, accepted]), None);
}

/// Runs the real binary with a service manager that knows no service.
fn command(root: &Path) -> Command {
    script(
        &root.join("stubs/systemctl"),
        "#!/bin/sh\ncase \"$*\" in *MainPID*) echo 0 ;; esac\n",
    );
    let mut command = Command::new(env!("CARGO_BIN_EXE_aspc"));
    command
        .current_dir(root)
        .env_clear()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", root.join("stubs").display()),
        )
        .env("HOME", root.join("home"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_RUNTIME_DIR", root)
        .env("AIRSPACE_STATE_DIR", root.join("state"))
        .env("AIRSPACE_SOCKET", root.join("run/aspc.sock"))
        .env("AIRSPACE_CONFIG", root.join("machine.toml"))
        .env("AIRSPACE_LIB_DIR", root.join("lib"))
        .env("PREFIX", root.join("prefix"))
        .env("SYSTEMD_USER_DIR", root.join("units"))
        .env("AIRSPACE_UNIT", UNIT)
        .stdin(Stdio::null());
    command
}

#[test]
fn the_command_reports_each_step_and_its_result_and_exits_by_the_signal() {
    for (signal, code) in [
        (rustix::process::Signal::INT, 130),
        (rustix::process::Signal::TERM, 143),
        (rustix::process::Signal::HUP, 129),
    ] {
        let machine = Machine::legacy();
        machine.end_daemon();
        machine.import(A, "");
        fs::write(machine.path("runner"), "75").unwrap();
        let before = machine.picture();
        let mut child = command(machine.dir.path())
            .args(["--json", "upgrade", "--when-safe"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        while !line.contains("waiting until the CI runners are idle") {
            line.clear();
            assert_ne!(stderr.read_line(&mut line).unwrap(), 0, "it ended early");
        }
        let pid = rustix::process::Pid::from_child(&child);
        rustix::process::kill_process(pid, signal).unwrap();
        let mut stdout = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut stdout)
            .unwrap();

        assert_eq!(child.wait().unwrap().code(), Some(code));
        let lines: Vec<Value> = stdout
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let expected = [
            json!({"type": "step", "step": "fence"}),
            json!({"type": "result", "exit_code": code, "message": "interrupted",
                "from": machine.legacy_name(), "to": A, "outside": null}),
        ];
        assert_eq!(lines, expected);
        assert_eq!(machine.picture(), before);
        assert!(!machine.path("fenced").exists());
    }
}

#[test]
fn an_upgrade_under_nohup_goes_on_after_a_hangup() {
    let machine = Machine::legacy();
    machine.end_daemon();
    machine.import(A, "");
    fs::write(machine.path("runner"), "75").unwrap();
    let direct = command(machine.dir.path());
    let mut shell = Command::new("sh");
    shell
        .args(["-c", "trap '' HUP; exec \"$0\" upgrade --when-safe"])
        .arg(direct.get_program())
        .current_dir(machine.dir.path())
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for (name, value) in direct.get_envs() {
        shell.env(name, value.unwrap());
    }
    let mut child = shell.spawn().unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("waiting until the CI runners are idle") {
        line.clear();
        assert_ne!(stderr.read_line(&mut line).unwrap(), 0, "it ended early");
    }
    let pid = rustix::process::Pid::from_child(&child);
    for signal in [rustix::process::Signal::HUP, rustix::process::Signal::TERM] {
        rustix::process::kill_process(pid, signal).unwrap();
        thread::sleep(Duration::from_millis(50));
    }
    // The first signal that is noticed names the exit code.
    assert_eq!(child.wait().unwrap().code(), Some(143));
}

#[test]
fn the_command_refuses_inside_a_job_and_without_when_safe() {
    let machine = Machine::legacy();
    machine.import(A, "");
    let before = machine.picture();
    for (args, job) in [
        (vec!["upgrade", "--when-safe"], "j-1"),
        (vec!["upgrade"], ""),
    ] {
        let output = command(machine.dir.path())
            .env("AIRSPACE_JOB_ID", job)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(64), "{output:?}");
        assert_eq!(machine.picture(), before);
    }
}

#[test]
fn links_for_a_switch_name_only_imported_versions() {
    let machine = Machine::versioned();
    let refused = machine.layout.activate(B, Some(A)).unwrap_err();
    assert_eq!(refused.code, ExitCode::Usage);
    assert!(machine.layout.point(Link::Previous, B).is_err());
    assert_eq!(machine.layout.current().unwrap().unwrap().name, A);
}
