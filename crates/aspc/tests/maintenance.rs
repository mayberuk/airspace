//! `aspc` against a scripted daemon that is being replaced.
#![cfg(target_os = "linux")]

use std::fs::{self, File};
use std::io::{BufRead as _, BufReader, ErrorKind, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};

const BOUND: Duration = Duration::from_secs(10);
/// Appends to a file, so that a second run of the command shows.
const APPEND: [&str; 4] = ["--", "sh", "-c", "echo ran >> ran"];
const UPGRADING: &str = "aspc: airspace is being upgraded; waiting up to ";

struct Fixture {
    dir: tempfile::TempDir,
    listener: Option<UnixListener>,
}

impl Fixture {
    fn new() -> Self {
        let mut fixture = Self::without_daemon();
        fixture.listen();
        fixture
    }

    fn without_daemon() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("state")).unwrap();
        fs::create_dir(dir.path().join("repo")).unwrap();
        fs::write(
            dir.path().join("repo/airspace.toml"),
            "version = 1\n[steps.unit]\nrun = 'echo ran >> ran'\n[gates]\ndefault = ['unit']\n",
        )
        .unwrap();
        let fixture = Self {
            dir,
            listener: None,
        };
        fixture.configure("");
        fixture
    }

    fn configure(&self, text: &str) {
        fs::write(
            self.path("machine.toml"),
            format!("[enforcement]\nconflicts = []\n{text}"),
        )
        .unwrap();
    }

    fn listen(&mut self) {
        self.listener = Some(UnixListener::bind(self.path("sock")).unwrap());
    }

    /// Takes the socket away, as a daemon that ends does.
    fn stop(&mut self) {
        self.listener = None;
        fs::remove_file(self.path("sock")).unwrap();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn claim(&self, boot_id: &str) {
        fs::write(
            self.path("state/daemon.json"),
            json!({"pid": 1, "boot_id": boot_id, "starttime": 2, "version": "0",
                "unit": "airspace-x.service"})
            .to_string(),
        )
        .unwrap();
    }

    fn block(&self, boot_id: &str, lasts: Duration) {
        let until = jiff::Timestamp::now()
            .checked_add(jiff::SignedDuration::try_from(lasts).unwrap())
            .unwrap();
        fs::write(
            self.path("state/maintenance.json"),
            json!({"owner": "upgrade-1", "reason": "aspc upgrade", "boot_id": boot_id,
                "until": until, "level": "stop"})
            .to_string(),
        )
        .unwrap();
    }

    fn launch(&self, args: &[&[&str]]) -> Aspc {
        let child = Command::new(env!("CARGO_BIN_EXE_aspc"))
            .args(args.concat())
            .current_dir(self.path("repo"))
            .env("AIRSPACE_SOCKET", self.path("sock"))
            .env("AIRSPACE_STATE_DIR", self.path("state"))
            .env("AIRSPACE_CONFIG", self.path("machine.toml"))
            .env("NO_COLOR", "1")
            .env_remove("AIRSPACE_JOB_ID")
            .stdin(Stdio::null())
            .stdout(File::create(self.path("stdout")).unwrap())
            .stderr(File::create(self.path("stderr")).unwrap())
            .spawn()
            .unwrap();
        Aspc {
            child,
            stderr: self.path("stderr"),
        }
    }

    /// Accepts and answers `hello` as a daemon that lists `options`, then reads the request.
    fn try_request_with(&self, options: &[&str]) -> Option<(Peer, Value)> {
        let listener = self.listener.as_ref().unwrap();
        let limit = Timespec {
            tv_sec: BOUND.as_secs().try_into().unwrap(),
            tv_nsec: 0,
        };
        let mut waiting = [PollFd::from_borrowed_fd(listener.as_fd(), PollFlags::IN)];
        assert_eq!(poll(&mut waiting, Some(&limit)), Ok(1), "no connection");
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(BOUND)).unwrap();
        let mut peer = Peer {
            reader: BufReader::new(stream.try_clone().unwrap()),
            stream,
        };
        assert_eq!(peer.try_line()?["type"], "hello");
        peer.try_send(&json!({"type": "hello", "proto": 1, "min_proto": 1,
            "submission_tokens": true, "submission_fingerprints": true, "repro_env_guard": true,
            "server_version": env!("CARGO_PKG_VERSION"), "pid": 1,
            "server": {"options": options, "maintenance": true}}))?;
        let request = peer.try_line()?;
        Some((peer, request))
    }

    fn request_with(&self, options: &[&str]) -> (Peer, Value) {
        self.try_request_with(options)
            .expect("the client hung up during the handshake")
    }

    /// `None` when the client's wait ran out partway, which it may on its last attempt.
    fn try_request(&self) -> Option<(Peer, Value)> {
        self.try_request_with(&["follow", "rejoin_ms"])
    }

    fn request(&self) -> (Peer, Value) {
        self.request_with(&["follow", "rejoin_ms"])
    }

    fn ran(&self) -> String {
        fs::read_to_string(self.path("repo/ran")).unwrap_or_default()
    }

    fn report(&self) -> Option<Value> {
        let bytes = fs::read(self.path("report.json")).ok()?;
        Some(serde_json::from_slice(&bytes).unwrap())
    }
}

struct Peer {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Peer {
    fn try_line(&mut self) -> Option<Value> {
        let mut line = String::new();
        // A client that hangs up with a reply unread resets the connection instead of ending it.
        match self.reader.read_line(&mut line) {
            Err(error) if error.kind() == ErrorKind::ConnectionReset => return None,
            read => read.unwrap(),
        };
        (!line.is_empty()).then(|| serde_json::from_str(&line).unwrap())
    }

    fn try_send(&mut self, value: &Value) -> Option<()> {
        match self.stream.write_all(format!("{value}\n").as_bytes()) {
            Err(error) if error.kind() == ErrorKind::BrokenPipe => None,
            sent => {
                sent.unwrap();
                Some(())
            }
        }
    }

    fn send(&mut self, value: &Value) {
        self.try_send(value).expect("the client hung up");
    }

    fn try_refuse(&mut self, code: &str) -> Option<()> {
        self.try_send(&json!({"type": "error", "code": code, "message": "scripted"}))
    }

    fn refuse(&mut self, code: &str) {
        self.try_refuse(code).expect("the client hung up");
    }

    fn run_to_the_end(&mut self) {
        self.send(&json!({"type": "accepted", "id": "r-1", "state": "running", "run": true}));
        self.send(
            &json!({"type": "run_finished", "id": "r-1", "outcome": "passed", "exit_code": 0,
                "waited_ms": 0, "wall_ms": 0, "peak_bytes": 0}),
        );
    }
}

impl Peer {
    fn pass_the_gate(&mut self) {
        self.send(&json!({"type": "accepted", "id": "g-1", "state": "running", "run": false}));
        self.send(&json!({"type": "gate_finished", "id": "g-1", "result":
            {"type": "gate_result", "proto": 1, "id": "g-1", "repo": "/placeholder",
            "gate": "default", "outcome": "passed", "exit_code": 0,
            "submitted_at": "2026-12-11T10:00:00Z", "finished_at": "2026-12-11T10:00:05Z",
            "wall_ms": 0, "waited_ms": 0, "steps": [], "serial_proposals": [],
            "serial_written": false, "lint": [], "resource_interruptions": []}}));
    }
}

struct Aspc {
    child: Child,
    stderr: PathBuf,
}

impl Aspc {
    fn stderr(&self) -> String {
        fs::read_to_string(&self.stderr).unwrap()
    }

    fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    fn exit(&mut self) -> i32 {
        wait_for("aspc to exit", || !self.running());
        self.child.wait().unwrap().code().unwrap()
    }

    fn codes(&self) -> Vec<String> {
        self.stderr()
            .lines()
            .filter_map(|line| line.strip_prefix("ERROR_CODE="))
            .map(str::to_owned)
            .collect()
    }

    fn lines_with(&self, text: &str) -> usize {
        self.stderr()
            .lines()
            .filter(|line| line.contains(text))
            .count()
    }
}

impl Drop for Aspc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + BOUND;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn this_boot() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap()
        .trim()
        .to_owned()
}

/// The request inside its options, when it came with any.
fn inner(request: &Value) -> &Value {
    request.get("request").unwrap_or(request)
}

/// The rest of `stderr` once its closing line, which names an id made up by the run, has been
/// checked.
fn before_the_closing_line(stderr: &str) -> String {
    let at = stderr
        .trim_end()
        .rfind('\n')
        .map_or(0, |newline| newline + 1);
    let (rest, last) = stderr.split_at(at);
    assert!(
        last.starts_with("aspc: r-") && last.ends_with(" exited 0\n"),
        "{stderr}"
    );
    rest.to_owned()
}

#[test]
fn a_daemon_that_dies_before_its_reply_never_makes_the_client_run_the_command() {
    for claimed in [false, true] {
        let mut fixture = Fixture::new();
        if claimed {
            fixture.claim(&this_boot());
        }
        let report = fixture.path("report.json");
        let mut aspc = fixture.launch(&[
            &["run", "--rejoin-for", "2s", "--report"],
            &[report.to_str().unwrap()],
            &APPEND,
        ]);
        let (peer, request) = fixture.request();
        let token = inner(&request)["submission_token"]
            .as_str()
            .unwrap()
            .to_owned();
        fixture.stop();
        drop(peer);
        assert_eq!(aspc.exit(), 72, "{}", aspc.stderr());
        assert_eq!(fixture.ran(), "", "{claimed}");
        let stderr = aspc.stderr();
        assert!(
            stderr.contains(&format!("\nSUBMISSION_TOKEN={token}\n")),
            "{stderr}"
        );
        assert_eq!(aspc.codes(), ["outcome_unknown"]);
        assert_eq!(
            fixture.report().unwrap(),
            json!({"type": "outcome_unknown", "proto": 1, "submission_token": token,
                "exit_code": 72})
        );
    }
}

#[test]
fn a_submission_the_next_daemon_has_is_followed_and_not_sent_again() {
    let mut fixture = Fixture::new();
    let mut aspc = fixture.launch(&[&["run"], &APPEND]);
    let (peer, submitted) = fixture.request();
    fixture.stop();
    drop(peer);
    fixture.listen();
    let (mut peer, again) = fixture.request();
    assert_eq!(inner(&again)["type"], "attach_submission");
    assert_eq!(
        inner(&again)["submission_token"],
        inner(&submitted)["submission_token"]
    );
    peer.run_to_the_end();
    assert_eq!(aspc.exit(), 0, "{}", aspc.stderr());
    assert_eq!(fixture.ran(), "");
}

#[test]
fn a_submission_the_next_daemon_does_not_know_is_sent_again_unchanged() {
    let mut fixture = Fixture::new();
    let mut aspc = fixture.launch(&[&["run"], &APPEND]);
    let (peer, submitted) = fixture.request();
    fixture.stop();
    drop(peer);
    fixture.listen();
    let (mut peer, attach) = fixture.request();
    assert_eq!(inner(&attach)["type"], "attach_submission");
    peer.refuse("unknown_id");
    drop(peer);
    let (mut peer, again) = fixture.request();
    assert_eq!(again, submitted);
    peer.run_to_the_end();
    assert_eq!(aspc.exit(), 0, "{}", aspc.stderr());
    assert_eq!(fixture.ran(), "");
}

#[test]
fn a_daemon_that_drops_every_submission_ends_the_wait_with_72() {
    let fixture = Fixture::new();
    let mut aspc = fixture.launch(&[&["run", "--rejoin-for", "2s"], &APPEND]);
    let started = Instant::now();
    let listener = fixture.listener.as_ref().unwrap();
    listener.set_nonblocking(true).unwrap();
    while aspc.running() {
        assert!(started.elapsed() < BOUND, "{}", aspc.stderr());
        std::thread::sleep(Duration::from_millis(10));
        let mut waiting = [PollFd::from_borrowed_fd(listener.as_fd(), PollFlags::IN)];
        if poll(&mut waiting, Some(&Timespec::default())) == Ok(1)
            && let Some((mut peer, request)) = fixture.try_request()
            && inner(&request)["type"] == "attach_submission"
        {
            peer.try_refuse("unknown_id");
        }
    }
    assert_eq!(aspc.exit(), 72, "{}", aspc.stderr());
    assert_eq!(aspc.lines_with("SUBMISSION_TOKEN="), 1);
    assert_eq!(fixture.ran(), "");
}

#[test]
fn a_client_that_meets_the_block_submits_again_with_the_same_token() {
    let run = [&["run"][..], &APPEND].concat();
    let followed = &["follow", "rejoin_ms"][..];
    for (args, kind, options) in [
        (&run[..], "submit_run", followed),
        (&run, "submit_run", &[]),
        (&["gate"], "submit_gate", followed),
        (&["gate"], "submit_gate", &[]),
    ] {
        let fixture = Fixture::new();
        // Shorter than the refusals last, so that only the longer wait gets to the end of them.
        fixture.configure("[queue]\nclient_grace = '1s'\n");
        let mut aspc = fixture.launch(&[args]);
        let (mut peer, first) = fixture.request_with(options);
        assert_eq!(inner(&first)["type"], kind);
        peer.refuse("maintenance");
        for _ in 0..2 {
            let refused = Instant::now();
            let (mut peer, again) = fixture.request_with(options);
            assert_eq!(again, first);
            assert!(refused.elapsed() < Duration::from_secs(3));
            peer.refuse("maintenance");
        }
        let (mut peer, last) = fixture.request_with(options);
        assert_eq!(last, first);
        if kind == "submit_gate" {
            peer.pass_the_gate();
        } else {
            peer.run_to_the_end();
        }
        assert_eq!(aspc.exit(), 0, "{args:?}: {}", aspc.stderr());
        assert!(
            aspc.stderr()
                .starts_with(&format!("{UPGRADING}20 minutes to submit\n")),
            "{}",
            aspc.stderr()
        );
        assert_eq!(aspc.lines_with(UPGRADING), 1, "{args:?}");
        assert_eq!(fixture.ran(), "");
    }
}

#[test]
fn an_attach_waits_for_a_daemon_that_is_away() {
    let by_id: &[&str] = &["attach", "r-1"];
    let by_token: &[&str] = &["attach", "--submission-token", "tok"];
    for (upgrading, by) in [(false, by_id), (true, by_token)] {
        let mut fixture = Fixture::without_daemon();
        fixture.claim(&this_boot());
        if upgrading {
            fixture.block(&this_boot(), Duration::from_secs(60));
        }
        let mut aspc = fixture.launch(&[by, &["--rejoin-for", "8s"]]);
        wait_for("the wait", || aspc.lines_with("waiting up to 8 s") == 1);
        fixture.listen();
        let (mut peer, _) = fixture.request();
        peer.run_to_the_end();
        assert_eq!(aspc.exit(), 0, "{}", aspc.stderr());
        fixture.stop();

        let mut aspc = fixture.launch(&[by, &["--rejoin-for", "1s"]]);
        assert_eq!(aspc.exit(), 69, "{}", aspc.stderr());
        assert_eq!(aspc.codes(), ["daemon_unreachable"]);
        assert_eq!(aspc.lines_with("waiting up to 1 s"), 1);
    }
}

#[test]
fn a_block_that_outlasts_the_wait_is_reported_as_nothing_accepted() {
    let gate = ["gate", "--fail-fast"];
    let fail_fast = ["run", "--fail-fast"];
    let patient = ["run", "--rejoin-for", "1s"];
    for (args, command, sends) in [
        (&fail_fast[..], &APPEND[..], 1),
        (&gate, &[], 1),
        (&patient, &APPEND, 2),
    ] {
        let fixture = Fixture::new();
        let report = fixture.path("report.json");
        let mut aspc = fixture.launch(&[args, &["--report", report.to_str().unwrap()], command]);
        let started = Instant::now();
        let mut sent = 0;
        let listener = fixture.listener.as_ref().unwrap();
        while aspc.running() {
            assert!(started.elapsed() < BOUND, "{args:?}");
            std::thread::sleep(Duration::from_millis(10));
            let mut waiting = [PollFd::from_borrowed_fd(listener.as_fd(), PollFlags::IN)];
            if poll(&mut waiting, Some(&Timespec::default())) == Ok(1)
                && let Some((mut peer, _)) = fixture.try_request()
            {
                peer.try_refuse("maintenance");
                sent += 1;
            }
        }
        assert_eq!(aspc.exit(), 75, "{args:?}: {}", aspc.stderr());
        assert!((1..=sends).contains(&sent), "{args:?}: {sent}");
        assert_eq!(aspc.codes(), ["maintenance"], "{args:?}");
        assert_eq!(aspc.lines_with("SUBMISSION_TOKEN="), 0, "{args:?}");
        assert_eq!(fixture.report(), None, "{args:?}");
        assert_eq!(fixture.ran(), "", "{args:?}");
        assert_eq!(aspc.lines_with(UPGRADING), sends - 1, "{args:?}");
    }
}

#[test]
fn one_send_without_an_answer_makes_the_end_of_the_wait_72() {
    let mut fixture = Fixture::new();
    let mut aspc = fixture.launch(&[&["run", "--rejoin-for", "3s"], &APPEND]);
    let (peer, _) = fixture.request();
    drop(peer);
    let (mut peer, attach) = fixture.request();
    assert_eq!(inner(&attach)["type"], "attach_submission");
    peer.refuse("unknown_id");
    let (mut peer, again) = fixture.request();
    assert_eq!(inner(&again)["type"], "submit_run");
    peer.refuse("maintenance");
    fixture.stop();
    assert_eq!(aspc.exit(), 72, "{}", aspc.stderr());
    assert_eq!(aspc.lines_with("SUBMISSION_TOKEN="), 1);
    assert_eq!(fixture.ran(), "");
}

#[test]
fn a_submission_without_an_answer_is_waited_for_longer_than_the_client_grace() {
    for refused_first in [false, true] {
        let mut fixture = Fixture::new();
        fixture.configure("[queue]\nclient_grace = '1s'\n");
        let mut aspc = fixture.launch(&[&["run"], &APPEND]);
        let (mut peer, submitted) = fixture.request();
        if refused_first {
            drop(peer);
            let (next, attach) = fixture.request();
            assert_eq!(inner(&attach)["type"], "attach_submission");
            peer = next;
            peer.refuse("unknown_id");
        }
        fixture.stop();
        drop(peer);
        std::thread::sleep(Duration::from_millis(2_500));
        assert!(aspc.running(), "{refused_first}: {}", aspc.stderr());
        fixture.listen();
        let (mut peer, again) = fixture.request();
        if refused_first {
            assert_eq!(again, submitted);
        } else {
            assert_eq!(inner(&again)["type"], "attach_submission");
        }
        peer.run_to_the_end();
        assert_eq!(aspc.exit(), 0, "{}", aspc.stderr());
        assert_eq!(fixture.ran(), "");
    }
}

#[test]
fn a_fail_fast_client_that_was_never_answered_ends_with_72_at_the_block() {
    let run = [&["run", "--fail-fast"][..], &APPEND].concat();
    for args in [&run[..], &["gate", "--fail-fast"]] {
        let fixture = Fixture::new();
        let mut aspc = fixture.launch(&[args]);
        let (peer, _) = fixture.request();
        drop(peer);
        let (mut peer, attach) = fixture.request();
        assert_eq!(inner(&attach)["type"], "attach_submission");
        peer.refuse("unknown_id");
        let (mut peer, _) = fixture.request();
        peer.refuse("maintenance");
        assert_eq!(aspc.exit(), 72, "{args:?}: {}", aspc.stderr());
        assert_eq!(aspc.codes(), ["outcome_unknown"], "{args:?}");
        assert_eq!(aspc.lines_with("SUBMISSION_TOKEN="), 1, "{args:?}");
        assert_eq!(fixture.ran(), "", "{args:?}");
    }
}

#[test]
fn any_refusal_after_a_send_without_an_answer_ends_with_72() {
    for (code, at_attach) in [
        ("inputs_full", false),
        ("bad_request", false),
        ("unknown_id", false),
        ("internal", true),
    ] {
        let fixture = Fixture::new();
        let report = fixture.path("report.json");
        let mut aspc = fixture.launch(&[&["run", "--report", report.to_str().unwrap()], &APPEND]);
        let (peer, submitted) = fixture.request();
        let token = inner(&submitted)["submission_token"].clone();
        drop(peer);
        let (mut peer, attach) = fixture.request();
        assert_eq!(inner(&attach)["type"], "attach_submission");
        if !at_attach {
            peer.refuse("unknown_id");
            let (next, again) = fixture.request();
            assert_eq!(again, submitted);
            peer = next;
        }
        peer.refuse(code);
        assert_eq!(aspc.exit(), 72, "{code}: {}", aspc.stderr());
        assert_eq!(aspc.codes(), ["outcome_unknown"], "{code}");
        let line = format!("SUBMISSION_TOKEN={}\n", token.as_str().unwrap());
        assert!(aspc.stderr().contains(&line), "{code}: {}", aspc.stderr());
        assert_eq!(fixture.report().unwrap()["submission_token"], token);
        assert_eq!(fixture.ran(), "", "{code}");
    }
}

#[test]
fn a_token_conflict_on_the_resend_stays_definite() {
    let fixture = Fixture::new();
    let mut aspc = fixture.launch(&[&["run"], &APPEND]);
    let (peer, _) = fixture.request();
    drop(peer);
    let (mut peer, _) = fixture.request();
    peer.refuse("unknown_id");
    let (mut peer, _) = fixture.request();
    peer.refuse("submission_conflict");
    assert_eq!(aspc.exit(), 64, "{}", aspc.stderr());
    assert_eq!(aspc.codes(), ["submission_conflict"]);
    assert_eq!(aspc.lines_with("SUBMISSION_TOKEN="), 0);
    assert_eq!(fixture.ran(), "");
}

#[test]
fn a_refused_first_send_keeps_the_code_of_its_refusal() {
    for (code, exit) in [
        ("inputs_full", 75),
        ("bad_request", 64),
        ("unknown_id", 64),
        ("submission_conflict", 64),
        ("internal", 70),
    ] {
        let fixture = Fixture::new();
        let mut aspc = fixture.launch(&[&["run"], &APPEND]);
        let (mut peer, _) = fixture.request();
        peer.refuse(code);
        assert_eq!(aspc.exit(), exit, "{code}: {}", aspc.stderr());
        assert_eq!(aspc.lines_with("SUBMISSION_TOKEN="), 0, "{code}");
        assert_eq!(fixture.ran(), "", "{code}");
    }
}

#[test]
fn the_owner_gets_its_own_wait_after_a_block_ends() {
    let mut fixture = Fixture::without_daemon();
    fixture.configure("[queue]\nclient_grace = '2s'\n");
    fixture.claim(&this_boot());
    fixture.block(&this_boot(), Duration::from_secs(600));
    let mut aspc = fixture.launch(&[&["run"], &APPEND]);
    wait_for("the wait", || aspc.lines_with(UPGRADING) == 1);
    std::thread::sleep(Duration::from_millis(2_500));
    fs::remove_file(fixture.path("state/maintenance.json")).unwrap();
    wait_for("the wait for the owner", || {
        aspc.lines_with("but one owns") == 1
    });
    fixture.listen();
    let (mut peer, request) = fixture.request();
    assert_eq!(inner(&request)["type"], "submit_run");
    peer.run_to_the_end();
    assert_eq!(aspc.exit(), 0, "{}", aspc.stderr());
    assert_eq!(fixture.ran(), "");
}

#[test]
fn a_run_waits_for_a_socket_that_is_missing_for_two_seconds() {
    let mut fixture = Fixture::without_daemon();
    fixture.claim(&this_boot());
    let mut aspc = fixture.launch(&[&["run"], &APPEND]);
    std::thread::sleep(Duration::from_secs(2));
    assert!(aspc.running(), "{}", aspc.stderr());
    assert_eq!(fixture.ran(), "");
    fixture.listen();
    let (mut peer, request) = fixture.request();
    assert_eq!(inner(&request)["type"], "submit_run");
    peer.run_to_the_end();
    assert_eq!(aspc.exit(), 0, "{}", aspc.stderr());
    assert_eq!(fixture.ran(), "");
    assert_eq!(
        aspc.stderr(),
        format!(
            "aspc: no daemon at {}, but one owns {}; waiting up to 30 s for it\n\
             aspc: r-1 exited 0\n",
            fixture.path("sock").display(),
            fixture.path("state").display()
        )
    );
}

#[test]
fn a_gate_waits_for_the_daemon_that_owns_the_folder() {
    let mut fixture = Fixture::without_daemon();
    fixture.claim(&this_boot());
    let mut aspc = fixture.launch(&[&["gate", "--fail-fast"]]);
    wait_for("the wait", || aspc.lines_with("waiting up to") == 1);
    fixture.listen();
    let (mut peer, request) = fixture.request();
    assert_eq!(inner(&request)["type"], "submit_gate");
    peer.refuse("inputs_full");
    assert_eq!(aspc.exit(), 75, "{}", aspc.stderr());
    assert_eq!(aspc.codes(), ["inputs_full"]);
}

#[test]
fn a_daemon_that_ends_during_the_handshake_is_waited_for() {
    let mut fixture = Fixture::new();
    fixture.claim(&this_boot());
    let mut aspc = fixture.launch(&[&["run"], &APPEND]);
    let (stream, _) = fixture.listener.as_ref().unwrap().accept().unwrap();
    stream.set_read_timeout(Some(BOUND)).unwrap();
    let mut hello = String::new();
    BufReader::new(&stream).read_line(&mut hello).unwrap();
    fixture.stop();
    drop(stream);
    wait_for("the wait", || {
        !aspc.running() || aspc.lines_with("but one owns") == 1
    });
    assert!(aspc.running(), "{}", aspc.stderr());
    fixture.listen();
    let (mut peer, request) = fixture.request();
    assert_eq!(inner(&request)["type"], "submit_run");
    peer.run_to_the_end();
    assert_eq!(aspc.exit(), 0, "{}", aspc.stderr());
    assert_eq!(fixture.ran(), "");
}

#[test]
fn a_run_without_a_socket_waits_for_the_block_and_then_runs_directly() {
    let fixture = Fixture::without_daemon();
    fixture.configure("[queue]\nclient_grace = '1s'\n");
    fixture.block(&this_boot(), Duration::from_secs(600));
    let mut aspc = fixture.launch(&[&["run"], &APPEND]);
    wait_for("the wait", || aspc.lines_with(UPGRADING) == 1);
    std::thread::sleep(Duration::from_millis(1_500));
    assert!(aspc.running(), "{}", aspc.stderr());
    assert_eq!(fixture.ran(), "");
    fs::remove_file(fixture.path("state/maintenance.json")).unwrap();
    assert_eq!(aspc.exit(), 0, "{}", aspc.stderr());
    assert_eq!(fixture.ran(), "ran\n");
    assert_eq!(
        before_the_closing_line(&aspc.stderr()),
        format!(
            "{UPGRADING}20 minutes to submit\naspc: no daemon at {} (start it with: airspaced); \
             running the command directly, unmanaged\n",
            fixture.path("sock").display()
        )
    );
}

#[test]
fn a_block_that_ends_by_itself_lets_the_run_go_on() {
    let fixture = Fixture::without_daemon();
    fixture.block(&this_boot(), Duration::from_secs(2));
    let mut aspc = fixture.launch(&[&["run"], &APPEND]);
    assert_eq!(aspc.exit(), 0, "{}", aspc.stderr());
    assert_eq!(aspc.lines_with(UPGRADING), 1);
    assert_eq!(fixture.ran(), "ran\n");
}

#[test]
fn without_a_socket_the_block_ends_the_wait_with_75_and_never_runs_the_command() {
    for args in [
        &["run", "--fail-fast"][..],
        &["run", "--rejoin-for", "1s"],
        &["run", "--no-fallback", "--rejoin-for", "1s"],
    ] {
        let fixture = Fixture::without_daemon();
        fixture.claim(&this_boot());
        fixture.block(&this_boot(), Duration::from_secs(600));
        let mut aspc = fixture.launch(&[args, &APPEND]);
        assert_eq!(aspc.exit(), 75, "{args:?}: {}", aspc.stderr());
        assert_eq!(aspc.codes(), ["maintenance"], "{args:?}");
        assert_eq!(fixture.ran(), "", "{args:?}");
    }
}

#[test]
fn a_block_or_an_owner_of_another_boot_holds_nothing_up() {
    let fixture = Fixture::without_daemon();
    fixture.claim("boot-before");
    fixture.block("boot-before", Duration::from_secs(600));
    let mut aspc = fixture.launch(&[&["run"], &APPEND]);
    assert_eq!(aspc.exit(), 0, "{}", aspc.stderr());
    assert_eq!(fixture.ran(), "ran\n");
    assert_eq!(
        before_the_closing_line(&aspc.stderr()),
        format!(
            "aspc: no daemon at {} (start it with: systemctl --user start airspace-x.service); \
             running the command directly, unmanaged\n",
            fixture.path("sock").display()
        )
    );
}

#[test]
fn a_run_that_is_followed_waits_longer_than_usual_while_the_block_is_set() {
    let mut fixture = Fixture::new();
    fixture.configure("[queue]\nclient_grace = '1s'\n");
    fixture.block(&this_boot(), Duration::from_secs(600));
    let mut aspc = fixture.launch(&[&["attach", "r-1"]]);
    let (mut peer, _) = fixture.request();
    peer.send(&json!({"type": "accepted", "id": "r-1", "state": "running", "run": true}));
    wait_for("the attach", || aspc.running());
    fixture.stop();
    drop(peer);
    std::thread::sleep(Duration::from_millis(2_500));
    assert!(aspc.running(), "{}", aspc.stderr());
    fixture.listen();
    let (mut peer, request) = fixture.request();
    assert_eq!(inner(&request)["type"], "attach");
    peer.run_to_the_end();
    assert_eq!(aspc.exit(), 0, "{}", aspc.stderr());
}

#[test]
fn a_signal_while_the_client_waits_submits_nothing() {
    let fixture = Fixture::new();
    let mut aspc = fixture.launch(&[&["run"], &APPEND]);
    let (mut peer, _) = fixture.request();
    peer.refuse("maintenance");
    wait_for("the wait", || aspc.lines_with(UPGRADING) == 1);
    let pid = Pid::from_child(&aspc.child);
    kill_process(pid, Signal::INT).unwrap();
    assert_eq!(aspc.exit(), 130, "{}", aspc.stderr());
    assert_eq!(aspc.codes(), ["not_submitted"]);
    assert_eq!(fixture.ran(), "");
}
