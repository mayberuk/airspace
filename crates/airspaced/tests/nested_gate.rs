//! `aspc gate` and `aspc repro` started inside a job, checked from the client's side.

#[allow(dead_code)]
mod support;

use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixListener;
use std::thread;

use support::{Scope, TestDaemon};

/// Two threads at most, so a job holding one leaves exactly one for a gate inside it.
const CAP: &str = "[profiles.desk]\nmax_threads = 2\n";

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

/// Runs `aspc gate` inside a one-thread run; returns the parent's id, then the inner client's exit
/// code and stderr.
fn gate_inside_a_run(gate: &str) -> (Scope, String, String, String) {
    let scope = Scope::new();
    let machine = scope.path("machine.toml");
    let text = fs::read_to_string(&machine).unwrap();
    fs::write(&machine, format!("{text}{CAP}")).unwrap();
    fs::write(scope.repo().join("airspace.toml"), DECLARATION).unwrap();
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

/// The request line that `aspc` sends from inside job `s-9` to a daemon that lists `options`.
fn sent_to(options: &str, args: &[&str]) -> String {
    let scope = Scope::new();
    fs::write(scope.repo().join("airspace.toml"), DECLARATION).unwrap();
    let listener = UnixListener::bind(scope.path("aspc.sock")).unwrap();
    let hello = format!(
        "{{\"type\":\"hello\",\"proto\":1,\"min_proto\":1,\"submission_tokens\":true,\
         \"submission_fingerprints\":true,\"server_version\":\"0.1.0\",\"pid\":1,\
         \"server\":{{\"options\":[{options}]}}}}\n"
    );
    let daemon = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut writer = stream;
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        writer.write_all(hello.as_bytes()).unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        writer
            .write_all(b"{\"type\":\"error\",\"code\":\"bad_request\",\"message\":\"stop\"}\n")
            .unwrap();
        line
    });
    let aspc = std::path::Path::new(env!("CARGO_BIN_EXE_airspaced")).with_file_name("aspc");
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
