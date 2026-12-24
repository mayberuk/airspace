//! What a daemon restart keeps, checked against the real `airspaced` under a stand-in manager.

mod support;

use std::fs::{self, File};
use std::io::{IoSlice, Read as _};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd as _, BorrowedFd};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
use serde_json::Value;
use support::{Scope, TestDaemon, fdstore_table, wait_bounded};

/// The example output in `systemd-analyze(1)` of systemd 262.
const REAL_TABLE: &str = "\
FDNAME TYPE DEVNO   INODE RDEVNO PATH             FLAGS
stored sock 0:8   4218620 -      socket:[4218620] ro
stored sock 0:8   4213198 -      socket:[4213198] ro
stored sock 0:8   4213190 -      socket:[4213190] ro
";

/// The shard stops by itself after 30 s, so a failed test cannot leave it running.
const HELD_SHARD: &str = "version = 1
[steps.hold]
run = 'echo $$ >> pids; i=0; while [ ! -e release ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; exit 3'
[gates]
holdg = ['hold']
";

struct Client(Child);

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "timed out waiting for {what}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn running_shard(daemon: &TestDaemon) -> Option<Value> {
    let output = daemon.aspc(&["status", "--json"]).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    status["running"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["gate"] == "holdg")
        .cloned()
}

/// The kernel's start time of a live process, which a reused pid would not share.
fn start_time(pid: u32) -> String {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let (_, fields) = stat.rsplit_once(") ").unwrap();
    assert!(!fields.starts_with('Z'), "process {pid} has exited: {stat}");
    fields.split(' ').nth(19).unwrap().to_owned()
}

fn started_pids(state: &Path) -> Vec<u64> {
    fs::read_to_string(state.join("ledger.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["rec"]["type"] == "job_started")
        .map(|row| row["rec"]["pid"].as_u64().unwrap())
        .collect()
}

#[test]
fn a_running_gate_shard_survives_sigkill_and_restart_with_its_pid_and_exit_code() {
    let scope = Scope::new();
    fs::write(scope.repo().join("airspace.toml"), HELD_SHARD).unwrap();
    let mut daemon = TestDaemon::start(&scope);
    let mut follower = Client(
        daemon
            .aspc(&["gate", "holdg", "--guard", "off"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let shell: u32 = wait_for("the shard's pid", || {
        let text = fs::read_to_string(scope.repo().join("pids")).ok()?;
        text.strip_suffix('\n')?.parse().ok()
    });
    let shim = scope.record_session(shell);
    let born = [start_time(shim), start_time(shell)];
    let before = wait_for("the running shard", || running_shard(&daemon));
    assert_eq!(started_pids(daemon.state()), [u64::from(shim)]);

    daemon.kill();
    assert!(UnixStream::connect(daemon.socket()).is_err());
    assert_eq!([start_time(shim), start_time(shell)], born);
    daemon.restart();

    let after = running_shard(&daemon).expect("the restarted daemon lost the shard");
    assert_eq!(after["id"], before["id"]);
    assert_eq!(after["job"], before["job"]);
    assert_eq!([start_time(shim), start_time(shell)], born);

    fs::write(scope.repo().join("release"), "").unwrap();
    let report = scope.path("adopted.json");
    let attached = daemon
        .aspc(&["attach", before["id"].as_str().unwrap(), "--report"])
        .arg(&report)
        .output()
        .unwrap();
    assert_eq!(attached.status.code(), Some(1), "{attached:?}");
    let result: Value = serde_json::from_slice(&fs::read(report).unwrap()).unwrap();
    let shard = &result["steps"][0]["shards"][0];
    assert_eq!(shard["exit_code"], 3, "{result}");
    assert_eq!(shard["attempts"], 1);
    assert_eq!(started_pids(daemon.state()), [u64::from(shim)]);
    assert_eq!(
        fs::read_to_string(scope.repo().join("pids")).unwrap(),
        format!("{shell}\n")
    );
    wait_bounded(&mut follower.0);
}

#[test]
fn a_second_daemon_on_the_same_state_folder_is_refused() {
    let scope = Scope::new();
    let daemon = TestDaemon::start(&scope);
    let socket = scope.path("second.sock");

    let mut second = Client(
        scope
            .daemon_command()
            .env("AIRSPACE_SOCKET", &socket)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let status = wait_bounded(&mut second.0);
    let mut stderr = String::new();
    second
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();

    assert_eq!(status.code(), Some(70), "{stderr}");
    assert!(
        stderr.contains("another engine owns the state directory"),
        "{stderr}"
    );
    assert!(!socket.exists());
    let first = daemon.aspc(&["status", "--json"]).output().unwrap();
    assert_eq!(first.status.code(), Some(0), "{first:?}");
}

fn notify(scope: &Scope, message: &str, fds: &[BorrowedFd<'_>]) {
    let socket = UnixDatagram::unbound().unwrap();
    socket.connect(scope.manager().socket()).unwrap();
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    assert!(control.push(SendAncillaryMessage::ScmRights(fds)));
    sendmsg(
        &socket,
        &[IoSlice::new(message.as_bytes())],
        &mut control,
        SendFlags::empty(),
    )
    .unwrap();
}

fn store(scope: &Scope, name: &str) -> (File, u64) {
    let path = scope.path(name);
    fs::write(&path, name).unwrap();
    let file = File::open(path).unwrap();
    notify(scope, &format!("FDSTORE=1\nFDNAME={name}"), &[file.as_fd()]);
    let inode = file.metadata().unwrap().ino();
    (file, inode)
}

/// Returns once the manager has closed its end, as `sd_notify_barrier` does.
fn barrier(scope: &Scope) {
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    notify(scope, "BARRIER=1", &[theirs.as_fd()]);
    drop(theirs);
    ours.set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    assert_eq!(ours.read(&mut [0]).unwrap(), 0);
}

fn listen_env(pid: u32) -> Vec<String> {
    let environ = fs::read(format!("/proc/{pid}/environ")).unwrap();
    let mut found: Vec<String> = environ
        .split(|byte| *byte == 0)
        .map(|entry| String::from_utf8_lossy(entry).into_owned())
        .filter(|entry| entry.starts_with("LISTEN_"))
        .collect();
    found.sort();
    found
}

fn received_inode(pid: u32, number: u32) -> u64 {
    fs::metadata(format!("/proc/{pid}/fd/{number}"))
        .unwrap()
        .ino()
}

#[test]
fn the_manager_keeps_a_descriptor_across_a_restart_and_drops_it_on_request() {
    let scope = Scope::new();
    let mut daemon = TestDaemon::start(&scope);
    assert_eq!(listen_env(daemon.pid()), Vec::<String>::new());
    let (alpha_file, alpha) = store(&scope, "alpha");
    let (beta_file, beta) = store(&scope, "beta");
    barrier(&scope);
    drop((alpha_file, beta_file));
    assert_eq!(
        scope.manager().stored(),
        [("alpha".to_owned(), alpha), ("beta".to_owned(), beta)]
    );
    let inherited = Command::new("/bin/sh")
        .args(["-c", "ls -l /proc/self/fd"])
        .output()
        .unwrap();
    let inherited = String::from_utf8(inherited.stdout).unwrap();
    for name in ["alpha", "beta"] {
        let path = scope.path(name);
        assert!(!inherited.contains(path.to_str().unwrap()), "{inherited}");
    }

    daemon.kill();
    daemon.restart();
    let pid = daemon.pid();
    assert_eq!(
        listen_env(pid),
        [
            "LISTEN_FDNAMES=alpha:beta".to_owned(),
            "LISTEN_FDS=2".to_owned(),
            format!("LISTEN_PID={pid}"),
        ]
    );
    assert_eq!(
        [received_inode(pid, 3), received_inode(pid, 4)],
        [alpha, beta]
    );

    notify(&scope, "FDSTOREREMOVE=1\nFDNAME=alpha", &[]);
    barrier(&scope);
    assert_eq!(scope.manager().stored(), [("beta".to_owned(), beta)]);

    daemon.terminate();
    daemon.restart();
    let pid = daemon.pid();
    assert_eq!(
        listen_env(pid),
        [
            "LISTEN_FDNAMES=beta".to_owned(),
            "LISTEN_FDS=1".to_owned(),
            format!("LISTEN_PID={pid}"),
        ]
    );
    assert_eq!(received_inode(pid, 3), beta);
}

#[test]
fn the_manager_can_drop_an_entry_and_refuse_new_ones() {
    let scope = Scope::new();
    store(&scope, "alpha");
    let (_, beta) = store(&scope, "beta");
    scope.manager().drop_entry("alpha");
    assert_eq!(scope.manager().stored(), [("beta".to_owned(), beta)]);

    scope.manager().refuse_new(true);
    store(&scope, "gamma");
    assert_eq!(scope.manager().stored(), [("beta".to_owned(), beta)]);

    scope.manager().refuse_new(false);
    let (_, delta) = store(&scope, "delta");
    assert_eq!(
        scope.manager().stored(),
        [("beta".to_owned(), beta), ("delta".to_owned(), delta)]
    );
}

#[test]
fn the_stub_systemd_analyze_prints_stored_names_and_inodes_in_the_real_layout() {
    let real_rows: Vec<[String; 7]> = REAL_TABLE
        .lines()
        .skip(1)
        .map(|line| {
            let cells: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
            cells.try_into().unwrap()
        })
        .collect();
    assert_eq!(fdstore_table(&real_rows), REAL_TABLE);

    let scope = Scope::new();
    let analyze = |args: &str| {
        scope
            .command("/bin/sh")
            .args(["-c", &format!("systemd-analyze {args}")])
            .output()
            .unwrap()
    };
    let empty = analyze("--user fdstore airspace.service");
    assert_eq!(empty.status.code(), Some(0), "{empty:?}");
    assert_eq!(empty.stdout, b"");
    assert_eq!(
        String::from_utf8(empty.stderr).unwrap(),
        "No file descriptors in fdstore of 'airspace.service'.\n"
    );

    let (_, alpha) = store(&scope, "alpha");
    barrier(&scope);
    let listed = analyze("--user fdstore airspace.service");
    assert_eq!(listed.status.code(), Some(0), "{listed:?}");
    let listed = String::from_utf8(listed.stdout).unwrap();
    let cells: Vec<Vec<&str>> = listed
        .lines()
        .map(|line| line.split_whitespace().collect())
        .collect();
    assert_eq!(cells.len(), 2, "{listed}");
    assert_eq!(
        cells[0],
        REAL_TABLE
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
    );
    assert_eq!(
        [cells[1][0], cells[1][1], cells[1][3]],
        ["alpha", "reg", &alpha.to_string()]
    );

    let wrong = analyze("fdstore airspace.service");
    assert_eq!(wrong.status.code(), Some(1), "{wrong:?}");
    assert_eq!(wrong.stdout, b"");
}
