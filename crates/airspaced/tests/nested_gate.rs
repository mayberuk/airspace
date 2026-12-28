//! `aspc gate` and `aspc repro` started inside a job, checked from the client's side.

#[allow(dead_code)]
mod support;

use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::symlink;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::thread;
use std::time::Duration;

use airspace_host::{HostProbe as _, LinuxHost};
use serde_json::{Value, json};
use support::{Scope, TestDaemon};

/// Two threads at most, so a job holding one leaves exactly one for a gate inside it.
const CAP: &str = "max_threads = 2\n";

const DECLARATION: &str = r"version = 1
[steps.small]
run = 'printf ran >> ../ran'
[steps.big]
run = 'printf ran >> ../ran'
threads = 2
[gates]
small = ['small']
big = ['big']
";

fn scope_with(profile_settings: &str, declaration: &str) -> Scope {
    let scope = Scope::new();
    let machine = scope.path("machine.toml");
    let text = fs::read_to_string(&machine).unwrap();
    let profiles = ["desk", "gaming", "server"]
        .map(|name| format!("[profiles.{name}]\n{profile_settings}"))
        .concat();
    fs::write(&machine, format!("{text}{profiles}")).unwrap();
    fs::write(scope.repo().join("airspace.toml"), declaration).unwrap();
    scope
}

fn gate_inside_a_run(gate: &str) -> (Scope, String, String, String) {
    let scope = scope_with(CAP, DECLARATION);
    let daemon = TestDaemon::start(&scope);
    let aspc = daemon.aspc(&[]).get_program().to_owned();
    let script = r#"printf %s "$AIRSPACE_JOB_ID" > ../parent
        "$1" gate "$2" > ../out 2> ../err
        printf %s $? > ../code"#;
    let output = daemon
        .aspc(&["run", "--threads", "1", "--", "sh", "-c", script, "sh"])
        .arg(aspc)
        .arg(gate)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    drop(daemon);
    let read = |name: &str| fs::read_to_string(scope.path(name)).unwrap();
    let (parent, code, err) = (read("parent"), read("code"), read("err"));
    (scope, parent, code, err)
}

#[test]
fn a_gate_that_can_never_start_inside_its_job_exits_64() {
    let (scope, parent, code, err) = gate_inside_a_run("big");
    assert_eq!(code, "64", "{err}");
    let message = format!(
        "gate big can never start inside job {parent}: step big needs 2 threads and the jobs \
         around it hold 1 of 2. Run it outside that job, or start that job with fewer threads."
    );
    assert!(err.contains(&message), "{err}");
    assert!(!err.contains("this gate runs inside job"), "{err}");
    assert!(!scope.path("ran").exists());
}

#[test]
fn a_gate_that_fits_inside_its_job_runs_and_warns_once() {
    let (scope, parent, code, err) = gate_inside_a_run("small");
    assert_eq!(code, "0", "{err}");
    let warning = format!(
        "aspc: this gate runs inside job {parent}, which keeps its own threads until the gate ends"
    );
    assert_eq!(
        err.lines().filter(|line| *line == warning).count(),
        1,
        "{err}"
    );
    assert_eq!(fs::read_to_string(scope.path("ran")).unwrap(), "ran");
}

fn assert_gate_runs_without_a_warning(scope: &Scope, daemon: &TestDaemon, parent: &str) {
    let gate = daemon
        .aspc(&["--no-local", "gate", "small"])
        .env("AIRSPACE_JOB_ID", parent)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&gate.stderr);
    assert_eq!(gate.status.code(), Some(0), "{err}");
    assert!(!err.contains("this gate runs inside job"), "{err}");
    assert_eq!(fs::read_to_string(scope.path("ran")).unwrap(), "ran");
}

#[test]
fn a_gate_with_an_unknown_parent_runs_without_a_warning() {
    let scope = scope_with(CAP, DECLARATION);
    let daemon = TestDaemon::start(&scope);
    assert_gate_runs_without_a_warning(&scope, &daemon, "s-unknown");
}

#[test]
fn a_gate_with_a_finished_parent_runs_without_a_warning() {
    let scope = scope_with(CAP, DECLARATION);
    let daemon = TestDaemon::start(&scope);
    let run = daemon
        .aspc(&[
            "run",
            "--no-fallback",
            "--threads",
            "1",
            "--",
            "sh",
            "-c",
            r#"printf %s "$AIRSPACE_JOB_ID""#,
        ])
        .output()
        .unwrap();
    assert_eq!(
        run.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let parent = String::from_utf8(run.stdout).unwrap();
    assert_ne!(parent, "");
    assert_gate_runs_without_a_warning(&scope, &daemon, &parent);
}

#[test]
fn a_later_step_that_needs_the_parents_pool_is_refused_at_submission() {
    let scope = scope_with(
        CAP,
        r"version = 1
[resources.db]
setup = 'true'
pool = 1
[steps.holder]
run = 'sh ../inside.sh'
uses = ['db']
[steps.first]
run = 'printf ran > ../ran'
[steps.later]
run = 'true'
needs = ['first']
uses = ['db']
[gates]
hold = ['holder']
blocked = ['later']
",
    );
    let daemon = TestDaemon::start(&scope);
    symlink(daemon.aspc(&[]).get_program(), scope.path("aspc")).unwrap();
    fs::write(
        scope.path("inside.sh"),
        r#"printf %s "$AIRSPACE_JOB_ID" > ../parent
AIRSPACE_SOCKET=../aspc.sock AIRSPACE_CONFIG=../machine.toml AIRSPACE_STATE_DIR=../state \
../aspc --no-local gate blocked --deadline 3s > ../out 2> ../err
printf %s $? > ../code"#,
    )
    .unwrap();
    let output = daemon
        .aspc(&["--no-local", "gate", "hold"])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let read = |name: &str| fs::read_to_string(scope.path(name)).unwrap();
    let parent = read("parent");
    assert_ne!(parent, "");
    let err = read("err");
    assert_eq!(read("code"), "64", "{err}");
    let message = format!(
        "aspc: gate blocked can never start inside job {parent}: step later needs db, which \
         job {parent} holds until it ends. Run it outside that job."
    );
    assert!(err.lines().any(|line| line == message), "{err}");
    assert!(!scope.path("ran").exists());
}

#[test]
fn a_daemon_run_refuses_a_scalar_thread_count_above_the_reserved_cpu_ceiling() {
    let threads = LinuxHost::new().unwrap().facts().unwrap().threads;
    let last_cpu = threads.max(2) - 1;
    let scope = scope_with(&format!("{CAP}keep_cpus = '1-{last_cpu}'\n"), DECLARATION);
    let daemon = TestDaemon::start(&scope);
    let output = daemon
        .aspc(&[
            "run",
            "--no-fallback",
            "--fail-fast",
            "--threads",
            "2",
            "--",
            "printf",
            "ran",
        ])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{err}");
    assert!(
        err.lines().any(|line| {
            line == "aspc: 2 threads can never be free here: this machine gives a job at most 1"
        }),
        "{err}"
    );
    assert_eq!(output.stdout.as_slice(), b"");
}

fn peer_request(listener: &UnixListener, options: &str) -> (UnixStream, String) {
    let (mut stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let hello = format!(
        "{{\"type\":\"hello\",\"proto\":1,\"min_proto\":1,\"submission_tokens\":true,\
         \"submission_fingerprints\":true,\"server_version\":\"0.1.0\",\"pid\":1,\
         \"server\":{{\"options\":[{options}]}}}}\n"
    );
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    stream.write_all(hello.as_bytes()).unwrap();
    line.clear();
    reader.read_line(&mut line).unwrap();
    (stream, line)
}

fn sent_to(options: &str, args: &[&str]) -> String {
    let scope = scope_with("", DECLARATION);
    let listener = UnixListener::bind(scope.path("aspc.sock")).unwrap();
    let options = options.to_owned();
    let daemon = thread::spawn(move || {
        let (mut writer, line) = peer_request(&listener, &options);
        writer
            .write_all(b"{\"type\":\"error\",\"code\":\"bad_request\",\"message\":\"stop\"}\n")
            .unwrap();
        line
    });
    let aspc = Path::new(env!("CARGO_BIN_EXE_airspaced")).with_file_name("aspc");
    let output = scope
        .command(aspc)
        .args(args)
        .env("AIRSPACE_JOB_ID", "s-9")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(64), "{args:?}");
    daemon.join().unwrap()
}

#[test]
fn a_nested_gate_warns_once_when_the_daemon_replays_confirmation_on_reattach() {
    let scope = scope_with("", DECLARATION);
    let listener = UnixListener::bind(scope.path("aspc.sock")).unwrap();
    let peer = thread::spawn(move || {
        let options = r#""parent_job","rejoin_ms""#;
        let (mut stream, request) = peer_request(&listener, options);
        let submit: Value = serde_json::from_str(&request).unwrap();
        assert_eq!(submit["request"]["type"], "submit_gate");
        assert_eq!(submit["options"]["parent_job"], "s-9");
        let accepted = json!({"type": "accepted", "id": "g-9", "state": "running"});
        let confirmed = json!({"type": "applied", "op": "parent_job", "detail": "s-9"});
        writeln!(stream, "{accepted}\n{confirmed}").unwrap();
        drop(stream);

        let (mut stream, request) = peer_request(&listener, options);
        let attach: Value = serde_json::from_str(&request).unwrap();
        assert_eq!(attach["request"]["type"], "attach_submission");
        assert_eq!(
            attach["request"]["submission_token"],
            submit["request"]["submission_token"]
        );
        let finished = json!({
            "type": "gate_finished", "id": "g-9",
            "result": {
                "proto": 1, "id": "g-9", "repo": "/placeholder", "gate": "small",
                "outcome": "passed", "exit_code": 0, "submitted_at": "2026-12-11T10:00:00Z",
                "finished_at": "2026-12-11T10:00:00Z", "wall_ms": 0, "waited_ms": 0,
                "steps": [], "serial_proposals": [], "serial_written": false, "lint": [],
                "resource_interruptions": []
            }
        });
        writeln!(stream, "{accepted}\n{confirmed}\n{finished}").unwrap();
    });
    let aspc = Path::new(env!("CARGO_BIN_EXE_airspaced")).with_file_name("aspc");
    let output = scope
        .command(aspc)
        .args(["gate", "small", "--rejoin-for", "2s"])
        .env("AIRSPACE_JOB_ID", "s-9")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{err}");
    peer.join().unwrap();
    let (before, after) = err
        .split_once("aspc: g-9 lost the daemon; reattaching\n")
        .unwrap_or_else(|| panic!("{err}"));
    assert!(
        after.lines().any(|line| line == "aspc: g-9 reattached"),
        "{err}"
    );
    let warnings: Vec<_> = before
        .lines()
        .filter(|line| line.contains("this gate runs inside job"))
        .collect();
    assert_eq!(
        warnings,
        ["aspc: this gate runs inside job s-9, which keeps its own threads until the gate ends"]
    );
    assert!(!after.contains("this gate runs inside job"), "{err}");
}

#[test]
fn parent_job_is_sent_only_to_a_daemon_that_lists_it() {
    let gate: &[&str] = &["gate", "small"];
    let repro: &[&str] = &["repro", "g-1", "--shard", "1"];
    for (args, options, sent) in [
        (gate, r#""caller_env","parent_job""#, true),
        (gate, r#""caller_env""#, false),
        (repro, r#""parent_job""#, true),
        (repro, "", false),
    ] {
        let line = sent_to(options, args);
        assert!(line.contains("submit_"), "{args:?}: {line}");
        assert_eq!(
            line.contains(r#""parent_job":"s-9""#),
            sent,
            "{args:?} with [{options}]: {line}"
        );
        assert_eq!(line.contains("parent_job"), sent, "{line}");
    }
}
