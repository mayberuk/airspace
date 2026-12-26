//! What a daemon restart keeps, checked against the real `airspaced` under a stand-in manager.

mod support;

use std::fs::{self, File};
use std::io::{IoSlice, Read, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd as _, BorrowedFd};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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

/// Every wait in a job ends by itself after 30 s, so a failed test cannot leave it running.
const AWAIT: &str =
    "await() { i=0; while [ ! -e $1 ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; }\n";

fn job(scope: &Scope, script: &str) {
    fs::write(scope.repo().join("job.sh"), format!("{AWAIT}{script}")).unwrap();
}

fn mark(scope: &Scope, name: &str) {
    fs::write(scope.repo().join(name), "").unwrap();
}

fn job_pid(scope: &Scope) -> u32 {
    wait_for("the job's pid", || {
        let text = fs::read_to_string(scope.repo().join("pid")).ok()?;
        text.strip_suffix('\n')?.parse().ok()
    })
}

fn wait_for_mark(scope: &Scope, name: &str) {
    wait_for(name, || scope.repo().join(name).exists().then_some(()));
}

/// Reads a client's pipe on another thread, and leaves it full while held.
struct Pipe {
    bytes: Arc<Mutex<Vec<u8>>>,
    held: Arc<AtomicBool>,
    reader: thread::JoinHandle<()>,
}

impl Pipe {
    fn read(mut pipe: impl Read + Send + 'static) -> Self {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let held = Arc::new(AtomicBool::new(false));
        let (sink, pause) = (Arc::clone(&bytes), Arc::clone(&held));
        let reader = thread::spawn(move || {
            let mut chunk = [0; 4096];
            loop {
                while pause.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(5));
                }
                match pipe.read(&mut chunk).unwrap() {
                    0 => return,
                    read => sink.lock().unwrap().extend_from_slice(&chunk[..read]),
                }
            }
        });
        Self {
            bytes,
            held,
            reader,
        }
    }

    fn text(&self) -> String {
        String::from_utf8(self.bytes.lock().unwrap().clone()).unwrap()
    }

    fn wait_for(&self, line: &str) {
        wait_for(line, || self.text().contains(line).then_some(()));
    }

    /// Call once the client has exited.
    fn finish(self) -> String {
        self.held.store(false, Ordering::SeqCst);
        self.reader.join().unwrap();
        String::from_utf8(self.bytes.lock().unwrap().clone()).unwrap()
    }
}

struct Following {
    client: Client,
    out: Pipe,
    err: Pipe,
}

impl Following {
    fn start(daemon: &TestDaemon, args: &[&str], stdin: Stdio) -> Self {
        let mut client = Client(
            daemon
                .aspc(args)
                .stdin(stdin)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let out = Pipe::read(client.0.stdout.take().unwrap());
        let err = Pipe::read(client.0.stderr.take().unwrap());
        Self { client, out, err }
    }

    /// The exit code, stdout, the job's own stderr lines and the client's lines about the daemon.
    fn finish(mut self) -> (Option<i32>, String, String, [usize; 2]) {
        self.out.held.store(false, Ordering::SeqCst);
        let status = wait_bounded(&mut self.client.0);
        let stderr = self.err.finish();
        let notices = [" lost the daemon; reattaching", " reattached"]
            .map(|notice| stderr.lines().filter(|line| line.ends_with(notice)).count());
        let own = stderr
            .lines()
            .filter(|line| !line.starts_with("aspc: "))
            .map(|line| format!("{line}\n"))
            .collect::<Vec<_>>()
            .concat();
        (status.code(), self.out.finish(), own, notices)
    }

    fn wait_for_notice(&self, notice: &str, times: usize) {
        let started = Instant::now();
        while self.err.text().matches(notice).count() != times {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "timed out waiting for {times} of {notice:?}; stdout {} bytes, stderr:\n{}",
                self.out.text().len(),
                self.err.text()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn lines(stream: &str, numbers: impl IntoIterator<Item = u32>) -> String {
    numbers
        .into_iter()
        .map(|number| format!("{stream} {number}\n"))
        .collect::<Vec<_>>()
        .concat()
}

#[test]
fn two_clients_print_every_line_once_across_three_daemon_kills() {
    let scope = Scope::new();
    job(
        &scope,
        "echo $$ >> pid
say() { echo \"out $1\"; echo \"err $1\" >&2; sleep 0.02; }
say 1; say 2
await down; say 3; say 4
await burst; seq -f 'out %g' 5 30004; : > burst_printed
await rest; i=30005; while [ $i -le 30024 ]; do say $i; sleep 0.05; i=$((i+1)); done
await finish
exit 7
",
    );
    let mut daemon = TestDaemon::start(&scope);
    let owner = Following::start(
        &daemon,
        &["run", "--submission-token", "lines", "--", "sh", "job.sh"],
        Stdio::null(),
    );
    let shell = job_pid(&scope);
    let shim = scope.record_session(shell);
    let born = [start_time(shim), start_time(shell)];
    owner.out.wait_for("out 2\n");
    owner.err.wait_for("err 2\n");

    // Killed with the client idle, and the job prints on while there is no daemon.
    daemon.kill();
    mark(&scope, "down");
    owner.out.wait_for("out 4\n");
    daemon.restart();
    owner.wait_for_notice(" reattached", 1);
    let second = Following::start(
        &daemon,
        &["attach", "--submission-token", "lines"],
        Stdio::null(),
    );
    second.out.wait_for("out 4\n");

    // Killed with more output waiting than the owner's unread pipe can take.
    owner.out.held.store(true, Ordering::SeqCst);
    mark(&scope, "burst");
    wait_for_mark(&scope, "burst_printed");
    daemon.kill();
    owner.wait_for_notice(" lost the daemon", 2);
    daemon.restart();
    owner.wait_for_notice(" reattached", 2);
    owner.out.held.store(false, Ordering::SeqCst);
    owner.out.wait_for("out 30004\n");
    second.out.wait_for("out 30004\n");

    mark(&scope, "rest");
    owner.out.wait_for("out 30007\n");
    daemon.kill();
    owner.wait_for_notice(" lost the daemon", 3);
    second.wait_for_notice(" lost the daemon", 2);
    daemon.restart();
    owner.wait_for_notice(" reattached", 3);
    second.wait_for_notice(" reattached", 2);
    assert_eq!([start_time(shim), start_time(shell)], born);
    mark(&scope, "finish");

    let out = lines("out", 1..=30024);
    let err = lines("err", (1..=4).chain(30005..=30024));
    // The second client attached after the first kill, so it met only two.
    for (client, met) in [(owner, 3), (second, 2)] {
        let (code, stdout, stderr, notices) = client.finish();
        assert_eq!(code, Some(7), "{stderr}");
        assert!(stdout == out, "{} bytes of {}", stdout.len(), out.len());
        assert_eq!(stderr, err);
        assert_eq!(notices, [met, met]);
    }
    assert_eq!(started_pids(daemon.state()), [u64::from(shim)]);
    assert_eq!(
        fs::read_to_string(scope.repo().join("pid")).unwrap(),
        format!("{shell}\n")
    );
}

#[test]
fn input_sent_before_during_and_after_a_restart_reaches_the_command_once() {
    let scope = Scope::new();
    let mut daemon = TestDaemon::start(&scope);
    let mut following = Following::start(&daemon, &["run", "--", "cat"], Stdio::piped());
    let mut stdin = following.client.0.stdin.take().unwrap();
    stdin.write_all(b"before\n").unwrap();
    following.out.wait_for("before\n");

    daemon.kill();
    stdin.write_all(b"during\n").unwrap();
    following.out.wait_for("during\n");
    daemon.restart();
    following.wait_for_notice(" reattached", 1);
    stdin.write_all(b"after\n").unwrap();
    drop(stdin);

    let (code, stdout, stderr, notices) = following.finish();
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "before\nduring\nafter\n");
    assert_eq!(notices, [1, 1]);
}

#[test]
fn a_job_that_ends_while_the_daemon_is_down_still_delivers_its_output_and_code() {
    let scope = Scope::new();
    job(
        &scope,
        "echo $$ > pid; echo started; await release; echo ended; echo warned >&2; exit 5\n",
    );
    let mut daemon = TestDaemon::start(&scope);
    let following = Following::start(&daemon, &["run", "--", "sh", "job.sh"], Stdio::null());
    let shell = job_pid(&scope);
    scope.record_session(shell);
    following.out.wait_for("started\n");

    daemon.kill();
    mark(&scope, "release");
    wait_for("the job's exit", || {
        (!Path::new(&format!("/proc/{shell}")).exists()).then_some(())
    });
    daemon.restart();

    let (code, stdout, stderr, _) = following.finish();
    assert_eq!(code, Some(5), "{stderr}");
    assert_eq!(stdout, "started\nended\n");
    assert_eq!(stderr, "warned\n");
}

#[test]
fn a_reader_that_closes_stdout_still_gets_stderr_and_the_exit_code() {
    let scope = Scope::new();
    job(
        &scope,
        "echo $$ > pid; echo first; await release
seq -f 'out %g' 1 30000; echo last >&2; exit 4
",
    );
    let mut daemon = TestDaemon::start(&scope);
    let mut client = Client(
        daemon
            .aspc(&["run", "--", "sh", "job.sh"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    scope.record_session(job_pid(&scope));
    let mut stdout = client.0.stdout.take().unwrap();
    let mut first = [0; 6];
    stdout.read_exact(&mut first).unwrap();
    assert_eq!(&first, b"first\n");
    drop(stdout);
    let err = Pipe::read(client.0.stderr.take().unwrap());

    daemon.kill();
    mark(&scope, "release");
    daemon.restart();

    assert_eq!(wait_bounded(&mut client.0).code(), Some(4));
    let stderr = err.finish();
    assert_eq!(
        stderr
            .lines()
            .filter(|line| !line.starts_with("aspc: "))
            .collect::<Vec<_>>(),
        ["last"]
    );
}

/// Moves every ledger record back, as if the daemon had written it that long ago.
fn age_the_ledger(state: &Path, by: jiff::SignedDuration) {
    let path = state.join("ledger.jsonl");
    let then = jiff::Timestamp::now().checked_sub(by).unwrap().to_string();
    let aged: String = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| {
            let mut row: Value = serde_json::from_str(line).unwrap();
            row["rec"]["ts"] = then.as_str().into();
            row.to_string() + "\n"
        })
        .collect();
    fs::write(&path, aged).unwrap();
}

#[test]
fn a_pruned_gate_that_is_retained_again_does_not_stop_the_daemon() {
    let scope = Scope::new();
    fs::write(
        scope.repo().join("airspace.toml"),
        "version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n",
    )
    .unwrap();
    let mut daemon = TestDaemon::start(&scope);
    let gate = daemon.aspc(&["gate", "--guard", "off"]).output().unwrap();
    assert!(gate.status.success(), "{gate:?}");
    daemon.terminate();

    age_the_ledger(daemon.state(), jiff::SignedDuration::from_hours(8 * 24));
    let runs = daemon.state().join("runs");
    let folders = || fs::read_dir(&runs).unwrap().count();
    assert_eq!(folders(), 1);
    daemon.restart();
    wait_for("the run folder to be removed", || {
        (folders() == 0).then_some(())
    });
    daemon.terminate();

    let machine = scope.path("machine.toml");
    let text = fs::read_to_string(&machine).unwrap();
    fs::write(&machine, text + "[queue]\nresult_retention = '720h'\n").unwrap();
    daemon.restart();
    let status = daemon.aspc(&["status", "--json"]).output().unwrap();
    assert!(status.status.success(), "{status:?}");
}
