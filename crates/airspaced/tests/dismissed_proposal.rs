//! A dismissed serial-lane proposal stays dismissed for whoever asks about its gate again.

#[allow(dead_code)]
mod support;

use std::fs;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use support::{Scope, TestDaemon};

const LIMIT: Duration = Duration::from_secs(20);

/// Two units that fail when run beside each other and pass alone. The first, combined attempt
/// waits for `go`, so that a test can act while the gate is unfinished.
fn scope() -> Scope {
    let scope = Scope::new();
    let machine = fs::read_to_string(scope.path("machine.toml")).unwrap();
    fs::write(
        scope.path("machine.toml"),
        format!("{machine}[queue]\nresult_retention = '2s'\n"),
    )
    .unwrap();
    let repo = scope.repo();
    fs::write(
        repo.join("airspace.toml"),
        "version = 1\n[steps.unit]\nrun = 'sh check.sh {units}'\nunits = ['t/*.sh']\nshards = 1\n\
         [gates]\ndefault = ['unit']\n",
    )
    .unwrap();
    fs::create_dir(repo.join("t")).unwrap();
    for unit in ["t/a.sh", "t/b.sh"] {
        fs::write(repo.join(unit), "").unwrap();
    }
    fs::write(
        repo.join("check.sh"),
        "[ \"$#\" -eq 1 ] || { : > started; cat go >/dev/null; exit 1; }\n\
         [ ! -e \"$1.ran\" ] || exit 0\n: > \"$1.ran\"\n\
         case $1 in *a.sh) : > meet ;; *) : < meet ;; esac\nexit 1\n",
    )
    .unwrap();
    for fifo in ["go", "meet"] {
        let made = Command::new("mkfifo").arg(repo.join(fifo)).status();
        assert!(made.unwrap().success());
    }
    scope
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < LIMIT, "no {what} within {LIMIT:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn run(daemon: &TestDaemon, args: &[&str]) -> Output {
    daemon.aspc(args).output().unwrap()
}

fn listed(daemon: &TestDaemon) -> String {
    let output = run(daemon, &["--json", "serial", "list"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    reply["proposals"].to_string()
}

fn dismiss_both(daemon: &TestDaemon) {
    for unit in ["t/a.sh", "t/b.sh"] {
        let output = run(
            daemon,
            &["serial", "dismiss", "--step", "unit", "--unit", unit],
        );
        assert_eq!(output.status.code(), Some(0), "{output:?}");
    }
    assert_eq!(listed(daemon), "[]");
}

/// Attaches to the failed gate, which must leave the serial lane and the proposals alone.
fn attach_leaves_it_dismissed(scope: &Scope, daemon: &TestDaemon, id: &str) {
    let output = run(daemon, &["attach", id]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let serial = fs::read_to_string(scope.repo().join("airspace.serial.toml")).ok();
    assert_eq!(serial, None);
    assert_eq!(listed(daemon), "[]");
}

#[test]
fn a_report_proposal_stays_dismissed_after_a_restart() {
    let scope = scope();
    let mut daemon = TestDaemon::start(&scope);
    let report = scope.path("report.json");
    let gate = daemon
        .aspc(&["gate", "--report", report.to_str().unwrap()])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    until("first attempt", || scope.repo().join("started").exists());
    fs::write(scope.repo().join("go"), "go\n").unwrap();
    let gate = gate.wait_with_output().unwrap();
    assert_eq!(gate.status.code(), Some(1), "{gate:?}");
    let result: serde_json::Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
    assert_eq!(result["serial_proposals"].as_array().unwrap().len(), 2);
    dismiss_both(&daemon);

    daemon.restart();

    assert_eq!(listed(&daemon), "[]");
    attach_leaves_it_dismissed(&scope, &daemon, result["id"].as_str().unwrap());
}

#[test]
fn a_write_proposal_dismissed_after_its_client_was_cut_off_is_not_written_on_attach() {
    let scope = scope();
    let mut daemon = TestDaemon::start(&scope);
    let mut gate = daemon
        .aspc(&["gate", "--guard", "write"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    until("first attempt", || scope.repo().join("started").exists());
    gate.kill().unwrap();
    gate.wait().unwrap();
    fs::write(scope.repo().join("go"), "go\n").unwrap();
    // The daemon takes unclaimed proposals over only when it stops keeping the result.
    until("proposals", || {
        listed(&daemon).contains("t/a.sh") && listed(&daemon).contains("t/b.sh")
    });
    let pending: serde_json::Value = serde_json::from_str(&listed(&daemon)).unwrap();
    let id = pending[0]["gate"].as_str().unwrap().to_owned();
    dismiss_both(&daemon);

    attach_is_refused_and_writes_nothing(&scope, &daemon, &id);
    daemon.restart();
    attach_is_refused_and_writes_nothing(&scope, &daemon, &id);
}

/// The result is gone by the time its proposals can be dismissed, so there is nothing left to
/// write them from.
fn attach_is_refused_and_writes_nothing(scope: &Scope, daemon: &TestDaemon, id: &str) {
    let output = run(daemon, &["attach", id]);
    assert_eq!(output.status.code(), Some(64), "{output:?}");
    let serial = fs::read_to_string(scope.repo().join("airspace.serial.toml")).ok();
    assert_eq!(serial, None);
    assert_eq!(listed(daemon), "[]");
}
