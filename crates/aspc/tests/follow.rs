//! `aspc` against a scripted daemon that hands over a real log, index and input socket.
#![cfg(target_os = "linux")]

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead as _, BufReader, IoSlice, Read as _, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::ioctl_fionread;
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};

const BOUND: Duration = Duration::from_secs(10);

struct Fixture {
    dir: tempfile::TempDir,
    listener: Option<UnixListener>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("machine.toml"),
            "[enforcement]\nconflicts = []\n",
        )
        .unwrap();
        let listener = UnixListener::bind(dir.path().join("sock")).unwrap();
        Self {
            dir,
            listener: Some(listener),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aspc"));
        command
            .args(args)
            .current_dir(self.dir.path())
            .env("AIRSPACE_SOCKET", self.path("sock"))
            .env("AIRSPACE_STATE_DIR", self.path("state"))
            .env("AIRSPACE_CONFIG", self.path("machine.toml"))
            .env("NO_COLOR", "1")
            .env_remove("AIRSPACE_JOB_ID")
            .stdin(Stdio::null());
        command
    }

    /// Starts `aspc` with its output in files, so a test can watch them while it runs.
    fn launch(&self, args: &[&str]) -> Aspc {
        self.launch_with(args, Stdio::null())
    }

    fn launch_with(&self, args: &[&str], stdin: impl Into<Stdio>) -> Aspc {
        let child = self
            .command(args)
            .stdin(stdin)
            .stdout(File::create(self.path("stdout")).unwrap())
            .stderr(File::create(self.path("stderr")).unwrap())
            .spawn()
            .unwrap();
        Aspc {
            child,
            stdout: self.path("stdout"),
            stderr: self.path("stderr"),
        }
    }

    fn accept(&self) -> Peer {
        let listener = self.listener.as_ref().unwrap();
        assert!(readable(listener.as_fd(), BOUND), "aspc did not connect");
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(BOUND)).unwrap();
        Peer {
            reader: BufReader::new(stream.try_clone().unwrap()),
            stream,
        }
    }

    /// Accepts, answers `hello` and returns the request that follows.
    fn request(&self) -> (Peer, Value) {
        let mut peer = self.hello(&["follow", "rejoin_ms"]);
        let request = peer.line();
        (peer, request)
    }

    /// Accepts and answers `hello` as a daemon that lists `options`.
    fn hello(&self, options: &[&str]) -> Peer {
        let mut peer = self.accept();
        assert_eq!(peer.line()["type"], "hello");
        peer.send(&json!({"type": "hello", "proto": 1, "min_proto": 1,
            "submission_tokens": true, "submission_fingerprints": true,
            "server_version": env!("CARGO_PKG_VERSION"), "pid": 1,
            "server": {"options": options}}));
        peer
    }

    fn report(&self) -> Option<Value> {
        let bytes = fs::read(self.path("report.json")).ok()?;
        Some(serde_json::from_slice(&bytes).unwrap())
    }
}

fn readable(fd: BorrowedFd<'_>, limit: Duration) -> bool {
    let limit = Timespec {
        tv_sec: limit.as_secs().try_into().unwrap(),
        tv_nsec: limit.subsec_nanos().into(),
    };
    poll(
        &mut [PollFd::from_borrowed_fd(fd, PollFlags::IN)],
        Some(&limit),
    )
    .unwrap()
        == 1
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + BOUND;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Peer {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Peer {
    fn line(&mut self) -> Value {
        let mut line = String::new();
        self.reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn send(&mut self, value: &Value) {
        self.try_send(value).unwrap();
    }

    fn try_send(&mut self, value: &Value) -> io::Result<()> {
        let mut line = serde_json::to_vec(value).unwrap();
        line.push(b'\n');
        self.stream.write_all(&line)
    }

    fn accepted(&mut self) {
        self.send(&json!({"type": "accepted", "id": "r-1", "state": "running", "run": true}));
    }

    fn output(&mut self, log: &Log, input: Option<&UnixStream>) {
        let mut line = serde_json::to_vec(
            &json!({"type": "output", "id": "r-1", "job": "j-1", "input": input.is_some()}),
        )
        .unwrap();
        line.push(b'\n');
        let mut fds = vec![log.file.as_fd(), log.index.as_fd()];
        fds.extend(input.map(AsFd::as_fd));
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(3))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        assert!(control.push(SendAncillaryMessage::ScmRights(&fds)));
        let sent = rustix::net::sendmsg(
            &self.stream,
            &[IoSlice::new(&line)],
            &mut control,
            SendFlags::empty(),
        )
        .unwrap();
        assert_eq!(sent, line.len());
    }

    fn finished(&mut self, outcome: &str, exit_code: i32) {
        self.send(&finished(outcome, exit_code));
    }
}

fn finished(outcome: &str, exit_code: i32) -> Value {
    json!({"type": "run_finished", "id": "r-1", "outcome": outcome, "exit_code": exit_code,
        "waited_ms": 0, "wall_ms": 0, "peak_bytes": 0})
}

/// An output log and its index, written as the shim writes them.
struct Log {
    file: File,
    index: File,
    end: u64,
}

const OUT: u32 = 1;
const ERR: u32 = 2;

impl Log {
    fn new(fixture: &Fixture, name: &str) -> Self {
        let open = |suffix: &str| {
            OpenOptions::new()
                .create_new(true)
                .read(true)
                .append(true)
                .open(fixture.path(&format!("{name}.{suffix}")))
                .unwrap()
        };
        Self {
            file: open("log"),
            index: open("idx"),
            end: 0,
        }
    }

    fn write(&mut self, channel: u32, text: &[u8]) {
        self.file.write_all(text).unwrap();
        self.end += text.len() as u64;
        let mut record = Vec::new();
        record.extend(channel.to_le_bytes());
        record.extend(0u32.to_le_bytes());
        record.extend(self.end.to_le_bytes());
        self.index.write_all(&record).unwrap();
    }
}

struct Aspc {
    child: Child,
    stdout: PathBuf,
    stderr: PathBuf,
}

impl Aspc {
    fn stdout(&self) -> String {
        String::from_utf8_lossy(&fs::read(&self.stdout).unwrap()).into_owned()
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&fs::read(&self.stderr).unwrap()).into_owned()
    }

    fn exit(&mut self) -> i32 {
        let mut status = None;
        wait_for("aspc to exit", || {
            status = self.child.try_wait().unwrap();
            status.is_some()
        });
        status.unwrap().code().unwrap()
    }
}

impl Drop for Aspc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const RUN: [&str; 6] = ["run", "--submission-token", "tok", "--", "tool", "arg"];

/// The token and fingerprint a rejoin of `submitted` must name.
fn rejoin_of(submitted: &Value) -> Value {
    let request: airspace_proto::Request =
        serde_json::from_value(submitted["request"].clone()).unwrap();
    let options = serde_json::from_value(submitted["options"].clone()).unwrap();
    json!({"type": "with_options", "options": {"follow": true}, "request":
        {"type": "attach_submission", "submission_token": "tok",
         "fingerprint": request.fingerprint_with(&options)}})
}

#[test]
fn a_run_asks_to_follow_sends_no_descriptors_and_prints_the_log_in_order() {
    let fixture = Fixture::new();
    let mut aspc = fixture.launch(&RUN);
    let (mut peer, request) = fixture.request();
    assert_eq!(request["type"], "with_options");
    assert_eq!(request["options"], json!({"follow": true}));
    assert_eq!(request["request"]["type"], "submit_run");
    let mut log = Log::new(&fixture, "run");
    log.write(OUT, b"before\n");
    peer.accepted();
    peer.output(&log, None);
    wait_for("the first line", || aspc.stdout() == "before\n");
    // Nothing more comes from the daemon: the log alone brings these.
    log.write(ERR, b"warning\n");
    log.write(OUT, b"after\n");
    wait_for("later output", || {
        aspc.stdout() == "before\nafter\n" && aspc.stderr() == "warning\n"
    });
    peer.finished("failed", 3);
    assert_eq!(aspc.exit(), 3);
    assert_eq!(aspc.stdout(), "before\nafter\n");
    assert_eq!(aspc.stderr(), "warning\naspc: r-1 exited 3\n");
}

#[test]
fn the_whole_log_is_printed_when_the_result_arrives_first_and_the_reader_is_slow() {
    let fixture = Fixture::new();
    let mut log = Log::new(&fixture, "run");
    // Far more than a pipe holds.
    let lines = (0..60_000)
        .map(|line| format!("line {line}\n"))
        .collect::<Vec<_>>()
        .concat();
    log.write(OUT, lines.as_bytes());
    let mut child = fixture
        .command(&RUN)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (mut peer, _) = fixture.request();
    peer.accepted();
    peer.output(&log, None);
    peer.finished("passed", 0);
    // Slower than a reader is allowed once a job is lost; a finished job's reader has no limit.
    std::thread::sleep(Duration::from_millis(1500));
    let mut printed = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut printed)
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(printed, lines);
}

#[test]
fn a_reader_that_stops_does_not_keep_the_client_from_the_daemon() {
    let fixture = Fixture::new();
    let mut log = Log::new(&fixture, "run");
    let lines = (0..60_000)
        .map(|line| format!("line {line}\n"))
        .collect::<Vec<_>>()
        .concat();
    log.write(OUT, lines.as_bytes());
    let mut child = fixture
        .command(&RUN)
        .stdout(Stdio::piped())
        .stderr(File::create(fixture.path("stderr")).unwrap())
        .spawn()
        .unwrap();
    let (mut peer, _) = fixture.request();
    peer.accepted();
    peer.output(&log, None);
    // Leaves the pipe with some room, but less than the client has waiting.
    let mut stdout = child.stdout.take().unwrap();
    let mut printed = vec![0; 8192];
    stdout.read_exact(&mut printed).unwrap();
    drop(peer);
    wait_for("the loss", || {
        let stderr = fs::read_to_string(fixture.path("stderr")).unwrap();
        stderr.contains("reattaching")
    });
    let (mut peer, _) = fixture.request();
    peer.accepted();
    peer.output(&log, None);
    peer.finished("passed", 0);
    stdout.read_to_end(&mut printed).unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(printed, lines.as_bytes());
}

#[test]
fn a_rejoin_keeps_printing_while_the_daemon_is_down_and_continues_at_the_next_byte() {
    let fixture = Fixture::new();
    let mut aspc = fixture.launch(&RUN);
    let (mut peer, submitted) = fixture.request();
    let mut log = Log::new(&fixture, "run");
    log.write(OUT, b"one\n");
    peer.accepted();
    peer.output(&log, None);
    wait_for("the first line", || aspc.stdout() == "one\n");
    drop(peer);
    wait_for("the loss", || aspc.stderr().contains("reattaching"));
    log.write(OUT, b"two\n");
    wait_for("output without a daemon", || aspc.stdout() == "one\ntwo\n");
    let (mut peer, request) = fixture.request();
    assert_eq!(request, rejoin_of(&submitted));
    peer.accepted();
    peer.output(&log, None);
    log.write(OUT, b"three\n");
    peer.finished("passed", 0);
    assert_eq!(aspc.exit(), 0);
    assert_eq!(aspc.stdout(), "one\ntwo\nthree\n");
    assert_eq!(
        aspc.stderr(),
        "aspc: r-1 lost the daemon; reattaching\naspc: r-1 reattached\naspc: r-1 exited 0\n"
    );
}

#[test]
fn files_that_change_across_a_rejoin_exit_72_without_printing_them() {
    let args = [
        "run",
        "--submission-token",
        "tok",
        "--report",
        "report.json",
        "--",
        "true",
    ];
    for (other_log, other_index) in [(true, true), (true, false), (false, true)] {
        let changed = format!("other log {other_log}, other index {other_index}");
        let fixture = Fixture::new();
        let mut aspc = fixture.launch(&args);
        let (mut peer, _) = fixture.request();
        let mut log = Log::new(&fixture, "run");
        log.write(OUT, b"mine\n");
        peer.accepted();
        peer.output(&log, None);
        wait_for("the first line", || aspc.stdout() == "mine\n");
        drop(peer);
        let mut other = Log::new(&fixture, "other");
        other.write(OUT, b"mine\nsomeone else's\n");
        if !other_log {
            other.file = log.file.try_clone().unwrap();
        }
        if !other_index {
            other.index = log.index.try_clone().unwrap();
        }
        let (mut peer, _) = fixture.request();
        peer.accepted();
        peer.output(&other, None);
        if let Err(error) = peer.try_send(&finished("passed", 0)) {
            assert_eq!(
                error.kind(),
                io::ErrorKind::BrokenPipe,
                "{changed}: {error}"
            );
        }
        assert_eq!(aspc.exit(), 72, "{changed}");
        assert_eq!(aspc.stdout(), "mine\n", "{changed}");
        assert!(
            aspc.stderr().contains("different output files"),
            "{changed}"
        );
        assert!(
            aspc.stderr().contains("SUBMISSION_TOKEN=tok\n"),
            "{changed}"
        );
        assert_eq!(fixture.report().unwrap()["type"], "outcome_unknown");
    }
}

#[test]
fn a_daemon_that_stays_away_past_the_rejoin_time_exits_72_with_the_token() {
    let run: &[&str] = &["run"];
    let repro: &[&str] = &["repro", "g-1", "--shard", "1"];
    for (verb, rest, options) in [
        (
            run,
            &["--", "true"][..],
            json!({"follow": true, "rejoin_ms": 1000}),
        ),
        (repro, &[][..], json!({"rejoin_ms": 1000})),
    ] {
        let mut fixture = Fixture::new();
        let flags = [
            "--submission-token",
            "tok",
            "--rejoin-for",
            "1s",
            "--report",
            "report.json",
        ];
        let mut aspc = fixture.launch(&[verb, &flags, rest].concat());
        let (mut peer, request) = fixture.request();
        assert_eq!(request["options"], options);
        peer.accepted();
        fixture.listener = None;
        let lost = Instant::now();
        drop(peer);
        assert_eq!(aspc.exit(), 72);
        assert!(lost.elapsed() >= Duration::from_millis(900));
        let closing = if verb == run {
            "aspc: r-1 exited 72 (outcome_unknown)\n"
        } else {
            ""
        };
        assert_eq!(
            aspc.stderr(),
            format!(
                "aspc: r-1 lost the daemon; reattaching\nSUBMISSION_TOKEN=tok\n\
                 aspc: could not confirm reattach with the daemon\nERROR_CODE=outcome_unknown\n\
                 {closing}"
            )
        );
        assert_eq!(
            fixture.report().unwrap(),
            json!({"type": "outcome_unknown", "proto": 1, "submission_token": "tok", "exit_code": 72})
        );
    }
}

#[test]
fn rejoin_for_takes_one_second_to_thirty_minutes_on_every_following_verb() {
    let fixture = Fixture::new();
    let verbs: [(&[&str], &[&str]); 4] = [
        (&["run"], &["--", "true"]),
        (&["gate"], &[]),
        (&["repro"], &["g-1", "--shard", "1"]),
        (&["attach"], &["r-1"]),
    ];
    for (verb, rest) in verbs {
        for refused in ["999ms", "0s", "1801s", "31m", "soon"] {
            let args = [verb, &["--rejoin-for", refused], rest].concat();
            let output = fixture.command(&args).output().unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(64), "{args:?}: {stderr}");
            assert!(stderr.ends_with("ERROR_CODE=usage\n"), "{args:?}: {stderr}");
        }
    }
    // The accepted bounds get as far as looking for a daemon.
    for accepted in ["1s", "30m"] {
        for (verb, rest) in verbs {
            let args = [verb, &["--no-local", "--rejoin-for", accepted], rest].concat();
            let output = fixture
                .command(&args)
                .env("AIRSPACE_SOCKET", fixture.path("nobody"))
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(69), "{args:?}: {stderr}");
        }
    }
}

/// Each answer a program acts on, by exit code, `ERROR_CODE=`, report type and token line.
/// Arguments, replies, exit status, `ERROR_CODE`, the report's type and outcome, and whether the
/// token line is printed.
type Row = (
    &'static [&'static str],
    Vec<Value>,
    i32,
    Option<&'static str>,
    Option<(&'static str, Option<&'static str>)>,
    bool,
);

const REPORTED_RUN: &[&str] = &[
    "run",
    "--submission-token",
    "tok",
    "--report",
    "report.json",
    "--",
    "true",
];
const BY_TOKEN: &[&str] = &[
    "attach",
    "--submission-token",
    "tok",
    "--report",
    "report.json",
];
const REPORTED_GATE: &[&str] = &[
    "gate",
    "--submission-token",
    "tok",
    "--report",
    "report.json",
    "--",
    "true",
];

fn gate_finished(outcome: &str, exit_code: i32) -> Value {
    json!({"type": "gate_finished", "id": "g-1", "result":
        {"type": "gate_result", "proto": 1, "id": "g-1", "repo": "/placeholder", "gate": "default",
        "outcome": outcome, "exit_code": exit_code, "submitted_at": "2026-12-11T10:00:00Z",
        "finished_at": "2026-12-11T10:00:05Z", "wall_ms": 0, "waited_ms": 0, "steps": [],
        "serial_proposals": [], "serial_written": false, "lint": [],
        "resource_interruptions": []}})
}

const BY_ID: &[&str] = &["attach", "r-1", "--report", "report.json"];

fn error(code: &str) -> Value {
    json!({"type": "error", "code": code, "message": "scripted"})
}

fn run_accepted() -> Value {
    json!({"type": "accepted", "id": "r-1", "state": "running", "run": true})
}

fn gate_and_attach_rows() -> Vec<Row> {
    let gate_accepted = json!({"type": "accepted", "id": "g-1", "state": "running"});
    vec![
        (
            REPORTED_GATE,
            vec![gate_accepted.clone(), gate_finished("failed", 1)],
            1,
            Some("gate_failed"),
            Some(("gate_result", Some("failed"))),
            false,
        ),
        (
            BY_TOKEN,
            vec![gate_accepted, gate_finished("error", 70)],
            70,
            Some("internal"),
            Some(("gate_result", Some("error"))),
            false,
        ),
        (
            BY_TOKEN,
            vec![run_accepted(), error("internal")],
            72,
            Some("outcome_unknown"),
            Some(("outcome_unknown", None)),
            true,
        ),
        (
            BY_TOKEN,
            vec![error("result_truncated")],
            70,
            Some("result_truncated"),
            None,
            false,
        ),
        (
            BY_ID,
            vec![error("internal")],
            70,
            Some("internal"),
            None,
            false,
        ),
    ]
}

fn answer_rows() -> Vec<Row> {
    let refused = |code: &'static str, exit: i32| -> Row {
        (
            REPORTED_RUN,
            vec![error(code)],
            exit,
            Some(code),
            None,
            false,
        )
    };
    vec![
        (
            REPORTED_RUN,
            vec![finished("passed", 0)],
            0,
            None,
            Some(("run_result", Some("passed"))),
            false,
        ),
        // A lost job is a final result.
        (
            BY_TOKEN,
            vec![run_accepted(), finished("error", 71)],
            71,
            None,
            Some(("run_result", Some("error"))),
            false,
        ),
        (
            BY_ID,
            vec![run_accepted(), finished("error", 71)],
            71,
            None,
            Some(("run_result", Some("error"))),
            false,
        ),
        (
            REPORTED_RUN,
            vec![finished("queued", 0)],
            75,
            Some("queued"),
            Some(("run_result", Some("queued"))),
            false,
        ),
        refused("inputs_full", 75),
        (
            REPORTED_RUN,
            vec![error("outcome_unknown")],
            72,
            Some("outcome_unknown"),
            Some(("outcome_unknown", None)),
            true,
        ),
        (
            BY_TOKEN,
            vec![error("unknown_id")],
            64,
            Some("unknown_id"),
            None,
            false,
        ),
        (
            BY_TOKEN,
            vec![error("internal")],
            72,
            Some("outcome_unknown"),
            Some(("outcome_unknown", None)),
            true,
        ),
        refused("version_skew", 78),
        refused("submission_conflict", 64),
        refused("daemon_owned", 69),
        refused("decl_invalid", 65),
        refused("usage", 64),
    ]
}

#[test]
fn every_answer_reaches_a_program_through_the_report_and_the_error_code() {
    let rows = answer_rows().into_iter().chain(gate_and_attach_rows());
    for (args, replies, exit, code, report, token_line) in rows {
        let fixture = Fixture::new();
        let mut aspc = fixture.launch(args);
        let (mut peer, _) = fixture.request();
        for reply in &replies {
            peer.send(reply);
        }
        assert_eq!(aspc.exit(), exit, "{args:?} {replies:?}: {}", aspc.stderr());
        let stderr = aspc.stderr();
        let codes: Vec<&str> = stderr
            .lines()
            .filter_map(|line| line.strip_prefix("ERROR_CODE="))
            .collect();
        assert_eq!(codes, Vec::from_iter(code), "{args:?} {replies:?}");
        assert_eq!(
            stderr.contains("SUBMISSION_TOKEN=tok\n"),
            token_line,
            "{args:?} {replies:?}: {stderr}"
        );
        let written = fixture.report();
        let written = written
            .as_ref()
            .map(|report| (report["type"].as_str().unwrap(), report["outcome"].as_str()));
        assert_eq!(written, report, "{args:?} {replies:?}");
    }
}

#[test]
fn no_daemon_and_a_skewed_daemon_are_named_without_a_token_line() {
    let fixture = Fixture::new();
    let output = fixture
        .command(&["attach", "--submission-token", "tok"])
        .env("AIRSPACE_SOCKET", fixture.path("nobody"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(69));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.ends_with("ERROR_CODE=daemon_unreachable\n") && !stderr.contains("SUBMISSION_TOKEN"),
        "{stderr}"
    );
    let mut aspc = fixture.launch(REPORTED_RUN);
    let mut peer = fixture.accept();
    peer.line();
    peer.send(&json!({"type": "hello", "proto": 3, "min_proto": 2,
        "server_version": "9.0.0", "pid": 1}));
    assert_eq!(aspc.exit(), 78);
    let stderr = aspc.stderr();
    assert!(
        stderr.ends_with("ERROR_CODE=version_skew\n") && !stderr.contains("SUBMISSION_TOKEN"),
        "{stderr}"
    );
    assert_eq!(fixture.report(), None);
}

#[test]
fn an_attach_that_loses_the_daemon_before_an_answer_reports_the_outcome_unknown() {
    let mut fixture = Fixture::new();
    let args = [BY_TOKEN, &["--rejoin-for", "1s"]].concat();
    let mut aspc = fixture.launch(&args);
    let (peer, _) = fixture.request();
    fixture.listener = None;
    drop(peer);
    assert_eq!(aspc.exit(), 72, "{}", aspc.stderr());
    let stderr = aspc.stderr();
    assert!(stderr.contains("SUBMISSION_TOKEN=tok\n"), "{stderr}");
    assert!(stderr.ends_with("ERROR_CODE=outcome_unknown\n"), "{stderr}");
    assert_eq!(
        fixture.report().unwrap(),
        json!({"type": "outcome_unknown", "proto": 1, "submission_token": "tok", "exit_code": 72})
    );
}

#[test]
fn an_unknown_token_is_final_until_a_daemon_has_accepted_it() {
    let unknown = json!({"type": "error", "code": "unknown_id", "message": "scripted"});
    for accepted_first in [false, true] {
        let fixture = Fixture::new();
        let args = ["attach", "--submission-token", "tok", "--rejoin-for", "1s"];
        let mut aspc = fixture.launch(&args);
        let (mut peer, _) = fixture.request();
        if accepted_first {
            peer.accepted();
        }
        drop(peer);
        if accepted_first {
            // Each attempt meets the same answer until the rejoin time is spent.
            let listener = fixture.listener.as_ref().unwrap();
            while readable(listener.as_fd(), Duration::from_millis(1500)) {
                let (mut peer, _) = fixture.request();
                peer.send(&unknown);
            }
            assert_eq!(aspc.exit(), 72, "{}", aspc.stderr());
            assert!(aspc.stderr().contains("SUBMISSION_TOKEN=tok\n"));
        } else {
            let (mut peer, _) = fixture.request();
            peer.send(&unknown);
            assert_eq!(aspc.exit(), 64, "{}", aspc.stderr());
            assert!(aspc.stderr().ends_with("ERROR_CODE=unknown_id\n"));
            assert!(!aspc.stderr().contains("SUBMISSION_TOKEN"));
        }
    }
}

#[test]
fn a_lost_part_of_the_log_is_warned_about_and_keeps_the_exit_code() {
    let fixture = Fixture::new();
    let mut aspc = fixture.launch(&RUN);
    let (mut peer, _) = fixture.request();
    let mut log = Log::new(&fixture, "run");
    log.write(OUT, b"kept\n");
    peer.accepted();
    peer.output(&log, None);
    peer.send(&json!({"type": "output_lost", "id": "r-1", "job": "j-1"}));
    peer.finished("failed", 4);
    assert_eq!(aspc.exit(), 4);
    assert_eq!(aspc.stdout(), "kept\n");
    assert_eq!(
        aspc.stderr(),
        "aspc: the output log is incomplete: job j-1 could not store all of it\n\
         aspc: r-1 exited 4\n"
    );
}

#[test]
fn a_closed_reader_loses_its_channel_and_nothing_else() {
    let fixture = Fixture::new();
    let mut log = Log::new(&fixture, "run");
    let mut child = fixture
        .command(&RUN)
        .stdout(Stdio::piped())
        .stderr(File::create(fixture.path("stderr")).unwrap())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let (mut peer, _) = fixture.request();
    peer.accepted();
    peer.output(&log, None);
    for _ in 0..3 {
        log.write(OUT, b"unread\n");
    }
    log.write(ERR, b"still here\n");
    peer.finished("failed", 5);
    assert_eq!(child.wait().unwrap().code(), Some(5));
    assert_eq!(
        fs::read_to_string(fixture.path("stderr")).unwrap(),
        "still here\naspc: r-1 exited 5\n"
    );
}

/// Reads input frames from the shim's end until `frames` hold `length` bytes of payload.
fn payload(shim: &mut UnixStream, length: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    while bytes.len() < length {
        let frame = frame(shim);
        assert!(!frame.is_empty(), "input ended after {} bytes", bytes.len());
        bytes.extend(frame);
    }
    bytes
}

fn frame(shim: &mut UnixStream) -> Vec<u8> {
    let mut length = [0; 4];
    shim.read_exact(&mut length).unwrap();
    let mut frame = vec![0; u32::from_le_bytes(length) as usize];
    shim.read_exact(&mut frame).unwrap();
    frame
}

fn shim_pair() -> (UnixStream, UnixStream) {
    let (client, shim) = UnixStream::pair().unwrap();
    shim.set_read_timeout(Some(BOUND)).unwrap();
    (client, shim)
}

#[test]
fn input_reaches_the_shim_once_in_order_and_ends_with_one_zero_frame() {
    let fixture = Fixture::new();
    let mut aspc = fixture.launch_with(&RUN, Stdio::piped());
    let mut stdin = aspc.child.stdin.take().unwrap();
    let (mut peer, _) = fixture.request();
    let log = Log::new(&fixture, "run");
    let (client, mut shim) = shim_pair();
    peer.accepted();
    peer.output(&log, Some(&client));
    drop(client);
    stdin.write_all(b"first\n").unwrap();
    assert_eq!(payload(&mut shim, 6), b"first\n");
    drop(stdin);
    assert_eq!(frame(&mut shim), b"");
    peer.finished("passed", 0);
    assert_eq!(aspc.exit(), 0);
    let mut rest = Vec::new();
    shim.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, b"");
}

#[test]
fn input_stays_on_a_working_connection_across_a_rejoin_and_moves_when_it_fails() {
    let fixture = Fixture::new();
    let mut aspc = fixture.launch_with(&RUN, Stdio::piped());
    let mut stdin = aspc.child.stdin.take().unwrap();
    let (mut peer, _) = fixture.request();
    let log = Log::new(&fixture, "run");
    let (client, mut shim) = shim_pair();
    peer.accepted();
    peer.output(&log, Some(&client));
    drop(client);
    stdin.write_all(b"before\n").unwrap();
    assert_eq!(payload(&mut shim, 7), b"before\n");
    drop(peer);
    stdin.write_all(b"down\n").unwrap();
    assert_eq!(payload(&mut shim, 5), b"down\n");
    let (mut peer, _) = fixture.request();
    let (client, mut replacement) = shim_pair();
    peer.accepted();
    peer.output(&log, Some(&client));
    drop(client);
    wait_for("the rejoin", || aspc.stderr().contains("reattached"));
    stdin.write_all(b"after\n").unwrap();
    assert_eq!(payload(&mut shim, 6), b"after\n");
    // Stopped, so that the client meets the closed connection and the new input in one wake-up.
    let pid = stop(&aspc);
    drop(shim);
    stdin.write_all(b"moved\n").unwrap();
    kill_process(pid, Signal::CONT).unwrap();
    assert_eq!(payload(&mut replacement, 6), b"moved\n");
    drop(stdin);
    assert_eq!(frame(&mut replacement), b"");
    peer.finished("passed", 0);
    assert_eq!(aspc.exit(), 0);
}

/// Stops `aspc`, so that what it has sent can be counted and what it does next ordered.
fn stop(aspc: &Aspc) -> Pid {
    let pid = Pid::from_child(&aspc.child);
    kill_process(pid, Signal::STOP).unwrap();
    wait_for("the stop", || {
        let stat = fs::read_to_string(format!("/proc/{}/stat", aspc.child.id())).unwrap();
        stat.contains(") T ")
    });
    pid
}

/// The payload of the whole frames waiting at the shim's end, and the bytes of a torn one.
fn held(shim: &mut UnixStream) -> (Vec<u8>, usize) {
    shim.set_nonblocking(true).unwrap();
    let mut bytes = Vec::new();
    let end = shim.read_to_end(&mut bytes).unwrap_err();
    assert_eq!(end.kind(), std::io::ErrorKind::WouldBlock);
    let mut rest = &bytes[..];
    let mut payload = Vec::new();
    while let Some((length, tail)) = rest.split_first_chunk::<4>() {
        let Some((frame, after)) = tail.split_at_checked(u32::from_le_bytes(*length) as usize)
        else {
            break;
        };
        payload.extend_from_slice(frame);
        rest = after;
    }
    (payload, rest.len())
}

#[test]
fn a_frame_half_sent_when_its_connection_fails_is_sent_whole_on_the_next() {
    let fixture = Fixture::new();
    let input: Vec<u8> = (0..200_000u32).map(|byte| (byte % 251) as u8).collect();
    fs::write(fixture.path("input"), &input).unwrap();
    let mut aspc = fixture.launch_with(&RUN, File::open(fixture.path("input")).unwrap());
    let (mut peer, _) = fixture.request();
    let log = Log::new(&fixture, "run");
    let (client, mut shim) = shim_pair();
    let (spare, mut replacement) = shim_pair();
    peer.accepted();
    peer.output(&log, Some(&client));
    peer.output(&log, Some(&spare));
    drop((client, spare));
    // The shim takes nothing, so the client stops part way through a frame.
    std::thread::sleep(Duration::from_millis(300));
    let pid = stop(&aspc);
    let (first, torn) = held(&mut shim);
    assert!(!first.is_empty() && torn > 0, "{} and {torn}", first.len());
    assert_eq!(first, input[..first.len()]);
    drop(shim);
    kill_process(pid, Signal::CONT).unwrap();
    let mut moved = Vec::new();
    loop {
        let frame = frame(&mut replacement);
        if frame.is_empty() {
            break;
        }
        moved.extend(frame);
    }
    assert_eq!(moved.len(), input.len() - first.len());
    assert!(moved.as_slice().eq(&input[first.len()..]));
    peer.finished("passed", 0);
    assert_eq!(aspc.exit(), 0);
}

#[test]
fn at_most_64_kib_of_input_is_read_ahead_of_the_shim() {
    const OFFERED: usize = 256 << 10;
    let fixture = Fixture::new();
    let (input, mut writer) = std::io::pipe().unwrap();
    // Refilled rather than enlarged: past `pipe-user-pages-soft` the kernel refuses to grow a pipe.
    fcntl_setfl(&writer, OFlags::NONBLOCK).unwrap();
    let mut given = 0;
    let mut taken = || {
        while given < OFFERED {
            match writer.write(&[b'x'; 4096]) {
                Ok(written) => given += written,
                Err(error) => {
                    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
                    break;
                }
            }
        }
        given as u64 - ioctl_fionread(&input).unwrap()
    };
    let _aspc = fixture.launch_with(&RUN, input.try_clone().unwrap());
    let (mut peer, _) = fixture.request();
    let log = Log::new(&fixture, "run");
    let (client, _shim) = shim_pair();
    peer.accepted();
    peer.output(&log, Some(&client));
    wait_for("the first input", || taken() > 0);
    // Long enough for a client without a limit to take all of it.
    let until = Instant::now() + Duration::from_millis(500);
    while Instant::now() < until {
        taken();
        std::thread::sleep(Duration::from_millis(1));
    }
    let taken = taken();
    assert!(taken <= 64 << 10, "{taken}");
}

#[test]
fn a_follower_that_does_not_own_the_input_leaves_stdin_alone() {
    let fixture = Fixture::new();
    let (mut input, mut writer) = std::io::pipe().unwrap();
    writer.write_all(b"not yours\n").unwrap();
    let mut aspc = fixture.launch_with(&RUN, input.try_clone().unwrap());
    let (mut peer, _) = fixture.request();
    let mut log = Log::new(&fixture, "run");
    log.write(OUT, b"watching\n");
    peer.accepted();
    peer.output(&log, None);
    wait_for("output", || aspc.stdout() == "watching\n");
    peer.finished("passed", 0);
    assert_eq!(aspc.exit(), 0);
    drop(writer);
    let mut left = String::new();
    input.read_to_string(&mut left).unwrap();
    assert_eq!(left, "not yours\n");
}

#[test]
fn a_loop_over_the_lines_of_a_file_runs_each_of_them() {
    let fixture = Fixture::new();
    fs::write(fixture.path("tests.txt"), "one\ntwo\nthree\n").unwrap();
    let mut shell = Command::new("sh")
        .args([
            "-c",
            "read -r title; while read -r t; do \"$ASPC\" run -- tool \"$t\"; done",
        ])
        .env("ASPC", env!("CARGO_BIN_EXE_aspc"))
        .env("AIRSPACE_SOCKET", fixture.path("sock"))
        .env("AIRSPACE_STATE_DIR", fixture.path("state"))
        .env("AIRSPACE_CONFIG", fixture.path("machine.toml"))
        .env_remove("AIRSPACE_JOB_ID")
        .stdin(File::open(fixture.path("tests.txt")).unwrap())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    for (name, input) in [("two", &b"three\n"[..]), ("three", b"")] {
        let (mut peer, request) = fixture.request();
        assert_eq!(request["request"]["argv"], json!(["tool", name]));
        let log = Log::new(&fixture, name);
        let (client, mut shim) = shim_pair();
        peer.accepted();
        peer.output(&log, Some(&client));
        drop(client);
        assert_eq!(payload(&mut shim, input.len()), input);
        assert_eq!(frame(&mut shim), b"");
        peer.finished("passed", 0);
    }
    wait_for("the loop to end", || shell.try_wait().unwrap().is_some());
}

#[test]
fn writing_output_leaves_the_flags_of_a_shared_stdout_alone() {
    let pipe = std::io::pipe().unwrap();
    let socket = UnixStream::pair().unwrap();
    let readers: [(OwnedFd, OwnedFd); 2] = [
        (pipe.0.into(), pipe.1.into()),
        (socket.0.into(), socket.1.into()),
    ];
    let lines = (0..200_000)
        .map(|line| format!("line {line}\n"))
        .collect::<Vec<_>>()
        .concat();
    for (reader, writer) in readers {
        let fixture = Fixture::new();
        let mut log = Log::new(&fixture, "run");
        log.write(OUT, lines.as_bytes());
        // The description another process on the same stdout would see.
        let shared = writer.try_clone().unwrap();
        let mut child = fixture.command(&RUN).stdout(writer).spawn().unwrap();
        let (mut peer, _) = fixture.request();
        peer.accepted();
        peer.output(&log, None);
        peer.finished("passed", 0);
        fcntl_setfl(&reader, OFlags::NONBLOCK).unwrap();
        let deadline = Instant::now() + BOUND;
        let mut printed = Vec::new();
        let mut chunk = [0; 4096];
        while printed.len() < lines.len() {
            assert!(Instant::now() < deadline, "{} bytes", printed.len());
            for _ in 0..64 {
                let flags = fcntl_getfl(&shared).unwrap();
                assert!(!flags.contains(OFlags::NONBLOCK), "{} bytes", printed.len());
            }
            match rustix::io::read(&reader, &mut chunk) {
                Ok(read) => printed.extend_from_slice(&chunk[..read]),
                Err(error) => assert_eq!(error, rustix::io::Errno::AGAIN),
            }
        }
        assert!(printed.as_slice().eq(lines.as_bytes()));
        assert!(child.wait().unwrap().success());
    }
}

/// Accepts a rejoin as a running run that has its log, or as a queued one that has none yet.
fn rejoined(fixture: &Fixture, log: Option<&Log>) -> Peer {
    let (mut peer, _) = fixture.request();
    match log {
        Some(log) => {
            peer.accepted();
            peer.output(log, None);
        }
        None => {
            peer.send(&json!({"type": "accepted", "id": "r-1", "state": "queued", "run": true}));
        }
    }
    peer
}

#[test]
fn a_followed_run_whose_daemon_accepts_and_drops_spends_one_rejoin_time() {
    for has_log in [true, false] {
        let fixture = Fixture::new();
        let args = [&RUN[..1], &["--rejoin-for", "1s"], &RUN[1..]].concat();
        let mut aspc = fixture.launch(&args);
        let log = Log::new(&fixture, "run");
        let log = has_log.then_some(&log);
        drop(rejoined(&fixture, log));
        let listener = fixture.listener.as_ref().unwrap();
        let mut attempts = 0;
        while attempts < 10 && readable(listener.as_fd(), Duration::from_millis(1500)) {
            drop(rejoined(&fixture, log));
            attempts += 1;
        }
        assert!((1..=5).contains(&attempts), "log {has_log}: {attempts}");
        assert_eq!(aspc.exit(), 72, "log {has_log}: {}", aspc.stderr());
    }
}

#[test]
fn a_followed_connection_that_lasted_gets_a_new_rejoin_time() {
    for has_log in [true, false] {
        let fixture = Fixture::new();
        let args = [&RUN[..1], &["--rejoin-for", "1s"], &RUN[1..]].concat();
        let mut aspc = fixture.launch(&args);
        let log = Log::new(&fixture, "run");
        let log = has_log.then_some(&log);
        drop(rejoined(&fixture, log));
        let peer = rejoined(&fixture, log);
        // Past the rejoin time that began at the first loss.
        std::thread::sleep(Duration::from_millis(1400));
        drop(peer);
        let mut peer = rejoined(&fixture, log);
        peer.finished("passed", 0);
        assert_eq!(aspc.exit(), 0, "log {has_log}: {}", aspc.stderr());
    }
}

#[test]
fn output_keeps_coming_while_a_reconnected_daemon_is_slow_to_answer() {
    let fixture = Fixture::new();
    let mut aspc = fixture.launch_with(&RUN, Stdio::piped());
    let mut stdin = aspc.child.stdin.take().unwrap();
    let (mut peer, _) = fixture.request();
    let mut log = Log::new(&fixture, "run");
    let (client, mut shim) = shim_pair();
    peer.accepted();
    peer.output(&log, Some(&client));
    drop(client);
    stdin.write_all(b"before\n").unwrap();
    assert_eq!(payload(&mut shim, 7), b"before\n");
    drop(peer);
    let (mut peer, _) = fixture.request();
    // Longer than the client gives a daemon to answer `hello`.
    std::thread::sleep(Duration::from_millis(1300));
    log.write(OUT, b"unanswered\n");
    stdin.write_all(b"typed\n").unwrap();
    wait_for("output before the answer", || {
        aspc.stdout() == "unanswered\n"
    });
    assert_eq!(payload(&mut shim, 6), b"typed\n");
    peer.accepted();
    peer.output(&log, None);
    peer.finished("passed", 0);
    assert_eq!(aspc.exit(), 0, "{}", aspc.stderr());
}

#[test]
fn a_rejoin_to_a_rolled_back_daemon_leaves_out_what_it_does_not_list() {
    for listed in [&["follow"][..], &[]] {
        let fixture = Fixture::new();
        let args = [&RUN[..1], &["--rejoin-for", "2s"], &RUN[1..]].concat();
        let mut aspc = fixture.launch(&args);
        let (mut peer, submitted) = fixture.request();
        let mut log = Log::new(&fixture, "run");
        log.write(OUT, b"one\n");
        peer.accepted();
        peer.output(&log, None);
        wait_for("the first line", || aspc.stdout() == "one\n");
        drop(peer);
        let mut expected = rejoin_of(&submitted);
        if listed.is_empty() {
            expected = expected["request"].take();
        }
        let mut peer = fixture.hello(listed);
        assert_eq!(peer.line(), expected, "{listed:?}");
        peer.accepted();
        log.write(OUT, b"two\n");
        peer.finished("passed", 0);
        assert_eq!(aspc.exit(), 0, "{listed:?}: {}", aspc.stderr());
        assert_eq!(aspc.stdout(), "one\ntwo\n", "{listed:?}");
    }
}

#[test]
fn a_run_whose_output_never_arrived_is_not_rejoined_without_follow() {
    let fixture = Fixture::new();
    let args = [&RUN[..1], &["--rejoin-for", "1s"], &RUN[1..]].concat();
    let mut aspc = fixture.launch(&args);
    let (mut peer, _) = fixture.request();
    peer.accepted();
    drop(peer);
    let listener = fixture.listener.as_ref().unwrap();
    while readable(listener.as_fd(), Duration::from_millis(1500)) {
        let mut peer = fixture.hello(&[]);
        let mut sent = String::new();
        peer.reader.read_line(&mut sent).unwrap();
        assert_eq!(sent, "", "attached without the files it needs");
    }
    assert_eq!(aspc.exit(), 72, "{}", aspc.stderr());
}

#[test]
fn a_commands_own_125_through_127_have_no_airspace_reason() {
    for args in [&RUN[..], &["attach", "r-1"]] {
        for code in [125, 126, 127] {
            let fixture = Fixture::new();
            let mut aspc = fixture.launch(args);
            let (mut peer, _) = fixture.request();
            peer.send(&run_accepted());
            peer.send(&finished("failed", code));
            assert_eq!(aspc.exit(), code, "{args:?}: {}", aspc.stderr());
            let stderr = aspc.stderr();
            let expected = format!("aspc: r-1 exited {code}");
            assert_eq!(stderr.lines().last(), Some(expected.as_str()), "{args:?}");
            assert!(!stderr.contains("ERROR_CODE="), "{args:?}: {stderr}");
        }
    }
}

#[test]
fn a_closed_stderr_pipe_preserves_the_run_attach_and_gate_exit_statuses() {
    let gate_accepted = json!({"type": "accepted", "id": "g-1", "state": "running"});
    let mut interrupted = finished("error", 70);
    interrupted["reason"] = json!("launch inputs were lost");
    for (args, accepted, result, expected) in [
        (&RUN[..], run_accepted(), finished("failed", 23), 23),
        (BY_ID, run_accepted(), interrupted, 70),
        (REPORTED_GATE, gate_accepted, gate_finished("failed", 1), 1),
    ] {
        let fixture = Fixture::new();
        let mut child = fixture
            .command(args)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(child.stderr.take().unwrap());
        let (mut peer, _) = fixture.request();
        peer.send(&accepted);
        peer.send(&result);
        assert_eq!(child.wait().unwrap().code(), Some(expected), "{args:?}");
    }
}

#[test]
fn a_run_error_at_70_has_an_internal_reason_but_a_command_status_at_70_has_none() {
    for args in [REPORTED_RUN, BY_ID] {
        for (outcome, closing) in [
            ("error", "aspc: r-1 exited 70 (internal)"),
            ("failed", "aspc: r-1 exited 70"),
        ] {
            let fixture = Fixture::new();
            let mut aspc = fixture.launch(args);
            let (mut peer, _) = fixture.request();
            peer.send(&run_accepted());
            peer.send(&finished(outcome, 70));
            assert_eq!(aspc.exit(), 70, "{}", aspc.stderr());
            let stderr = aspc.stderr();
            assert_eq!(stderr.lines().last(), Some(closing), "{stderr}");
            assert_eq!(stderr.contains("ERROR_CODE=internal"), outcome == "error");
        }
    }
}

#[test]
fn a_report_write_failure_supplies_the_closing_reason() {
    for args in [REPORTED_RUN, BY_ID] {
        let fixture = Fixture::new();
        fs::create_dir(fixture.path("report.json")).unwrap();
        let mut aspc = fixture.launch(args);
        let (mut peer, _) = fixture.request();
        peer.send(&run_accepted());
        peer.send(&finished("resource_interrupted", 71));

        assert_eq!(aspc.exit(), 70, "{}", aspc.stderr());
        let stderr = aspc.stderr();
        assert!(
            stderr.lines().any(|line| line == "ERROR_CODE=internal"),
            "{stderr}"
        );
        assert_eq!(
            stderr.lines().last(),
            Some("aspc: r-1 exited 70 (internal)"),
            "{stderr}"
        );
    }
}

#[test]
fn the_last_line_on_stderr_says_how_a_run_or_attach_ended() {
    let ran = |outcome: &str, code: i32| vec![run_accepted(), finished(outcome, code)];
    let by_id: &[&str] = &["attach", "r-1"];
    let rows: [(&[&str], Vec<Value>, i32, &str); 11] = [
        (&RUN, ran("passed", 0), 0, "aspc: r-1 exited 0"),
        (&RUN, ran("failed", 3), 3, "aspc: r-1 exited 3"),
        (
            &RUN,
            ran("deadline", 124),
            124,
            "aspc: r-1 exited 124 (deadline)",
        ),
        (
            &RUN,
            ran("cancelled", 130),
            130,
            "aspc: r-1 exited 130 (cancelled)",
        ),
        (
            &RUN,
            ran("preempted", 76),
            76,
            "aspc: r-1 exited 76 (preempted)",
        ),
        (
            &RUN,
            ran("resource_interrupted", 71),
            71,
            "aspc: r-1 exited 71 (resource_interrupted)",
        ),
        (
            &RUN,
            vec![finished("queued", 0)],
            75,
            "aspc: r-1 exited 75 (queued)",
        ),
        (
            &["attach", "g-1"],
            vec![
                json!({"type": "accepted", "id": "g-1", "state": "running"}),
                gate_finished("failed", 1),
            ],
            1,
            "aspc: g-1 exited 1",
        ),
        (
            by_id,
            vec![error("unknown_id")],
            64,
            "aspc: r-1 exited 64 (unknown_id)",
        ),
        (
            by_id,
            vec![error("forbidden")],
            77,
            "aspc: r-1 exited 77 (forbidden)",
        ),
        // Nothing was accepted, so there is no id to name.
        (
            &RUN,
            vec![error("inputs_full")],
            75,
            "ERROR_CODE=inputs_full",
        ),
    ];
    for (args, replies, exit, last) in rows {
        let fixture = Fixture::new();
        let mut aspc = fixture.launch(args);
        let (mut peer, _) = fixture.request();
        for reply in &replies {
            peer.send(reply);
        }
        assert_eq!(aspc.exit(), exit, "{args:?} {replies:?}: {}", aspc.stderr());
        let stderr = aspc.stderr();
        assert_eq!(stderr.lines().last(), Some(last), "{args:?}: {stderr}");
    }
}
