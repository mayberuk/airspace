//! What becomes of a command whose shim is killed, checked against the real `airspaced`.

#[allow(dead_code)]
mod support;

use std::fs;
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use serde_json::Value;
use support::{Scope, TestDaemon, wait_bounded};

const SHARD: &str = "version = 1
[steps.once]
run = 'echo $$ >> lines; sleep 1'
rerunnable = true
[gates]
onceg = ['once']
";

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

fn process(pid: u32) -> Pid {
    Pid::from_raw(i32::try_from(pid).unwrap()).unwrap()
}

#[test]
fn a_rerunnable_shard_whose_shim_is_killed_runs_once() {
    for while_down in [false, true] {
        let scope = Scope::new();
        fs::write(scope.repo().join("airspace.toml"), SHARD).unwrap();
        let mut daemon = TestDaemon::start(&scope);
        let report = scope.path("report.json");
        let mut gate = daemon
            .aspc(&["gate", "onceg", "--guard", "off", "--report"])
            .arg(&report)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let lines = scope.repo().join("lines");
        let shell: u32 = wait_for("the command's line", || {
            let text = fs::read_to_string(&lines).ok()?;
            text.strip_suffix('\n')?.parse().ok()
        });
        let shim = scope.record_session(shell);
        if while_down {
            daemon.kill();
        }
        kill_process(process(shim), Signal::KILL).unwrap();
        test_kill_process(process(shell)).expect("only the shim was killed");
        let id = wait_for("the gate's id", || {
            let ledger = fs::read_to_string(daemon.state().join("ledger.jsonl")).ok()?;
            ledger.lines().find_map(|line| {
                let row: Value = serde_json::from_str(line).ok()?;
                let submitted = row["rec"]["type"] == "request_submitted";
                submitted.then(|| row["rec"]["id"].as_str().map(str::to_owned))?
            })
        });
        if while_down {
            daemon.restart();
        }
        let attached = daemon
            .aspc(&["attach", &id, "--report"])
            .arg(&report)
            .output()
            .unwrap();
        assert_eq!(attached.status.code(), Some(71), "{attached:?}");
        let result: Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
        assert_eq!(result["resource_interruptions"][0]["kind"], "lost");
        wait_for("the command to end", || {
            test_kill_process(process(shell)).is_err().then_some(())
        });
        assert_eq!(fs::read_to_string(&lines).unwrap(), format!("{shell}\n"));
        let status = daemon.aspc(&["status", "--json"]).output().unwrap();
        let status: Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(status["running"], Value::Array(Vec::new()));
        assert_eq!(status["queued"], Value::Array(Vec::new()));
        wait_bounded(&mut gate);
    }
}
