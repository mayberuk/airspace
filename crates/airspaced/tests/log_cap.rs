//! The cap on a job's log, checked against the real `airspaced` and `aspc`.

#[allow(dead_code)]
mod support;

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use support::{Scope, TestDaemon, wait_bounded};

const CAP: usize = 4 * 1024;
const BURST: usize = 256 * 1024;
const NOTICE: &str =
    "airspace: log cut at 4KiB; the job keeps running and later output is dropped\n";

fn scope_with_cap(cap: &str) -> Scope {
    let scope = Scope::new();
    let mut machine = OpenOptions::new()
        .append(true)
        .open(scope.path("machine.toml"))
        .unwrap();
    writeln!(machine, "[logs]\nmax_bytes = '{cap}'").unwrap();
    fs::write(scope.path("burst"), "0".repeat(BURST)).unwrap();
    scope
}

fn run_logs(daemon: &TestDaemon) -> Vec<String> {
    fs::read_dir(daemon.state().join("runs"))
        .unwrap()
        .flat_map(|run| fs::read_dir(run.unwrap().path()).unwrap())
        .map(|file| file.unwrap().path())
        .filter(|file| file.extension().is_some_and(|extension| extension == "log"))
        .map(|file| fs::read_to_string(file).unwrap())
        .collect()
}

fn wait_for<T>(what: &str, mut read: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(value) = read() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_output(path: &Path, expected: &str) {
    wait_for("the stored prefix to reach the follower", || {
        (fs::read_to_string(path).unwrap() == expected).then_some(())
    });
}

#[test]
fn a_job_past_its_log_cap_keeps_its_exit_code_and_the_client_is_told() {
    for (case, cap, kept, stderr) in [
        ("stdout producer", "4KiB", CAP, false),
        ("stderr producer", "4KiB", CAP, true),
        ("uncapped stdout producer", "off", BURST, false),
    ] {
        let scope = scope_with_cap(cap);
        let daemon = TestDaemon::start(&scope);
        let channel = if stderr { ">&2" } else { "" };
        let command = format!("timeout 10s cat ../burst {channel} && exit 3; exit 91");
        let output = daemon
            .aspc(&["run", "--no-fallback", "--", "sh", "-c", &command])
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(3), "{case}: {output:?}");
        let printed = "0".repeat(kept);
        let cut = kept < BURST;
        let stored = if cut {
            format!("{printed}\n{NOTICE}")
        } else {
            printed.clone()
        };
        assert_eq!(run_logs(&daemon), [stored.as_str()], "{case}");
        let stdout = if stderr { "" } else { &printed };
        assert_eq!(output.stdout, stdout.as_bytes(), "{case}");
        let errors = String::from_utf8_lossy(&output.stderr);
        let job_stderr = if stderr { &stored } else { NOTICE };
        assert_eq!(errors.contains(job_stderr), cut, "{case}: {errors}");
        assert_eq!(
            errors.contains("could not store all of it"),
            cut,
            "{case}: {errors}"
        );
    }
}

#[test]
fn a_new_follower_after_restart_sees_the_prefix_count_toward_the_cap() {
    let scope = scope_with_cap("4KiB");
    let mut daemon = TestDaemon::start(&scope);
    let owner_stdout = scope.path("owner.stdout");
    let mut owner = daemon
        .aspc(&[
            "run",
            "--no-fallback",
            "--id",
            "cross-cap",
            "--",
            "sh",
            "-c",
            "echo $$ > pid; printf 'before\\n' || exit 91; \
             i=0; while [ ! -f go ] && [ \"$i\" -lt 600 ]; do sleep 0.05; i=$((i+1)); done; \
             [ -f go ] && timeout 10s cat ../burst && exit 3; exit 91",
        ])
        .stdout(File::create(&owner_stdout).unwrap())
        .stderr(File::create(scope.path("owner.stderr")).unwrap())
        .spawn()
        .unwrap();
    let pid = wait_for("the job pid", || {
        fs::read_to_string(scope.repo().join("pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
    });
    scope.record_session(pid);
    let prefix = "before\n";
    wait_for_output(&owner_stdout, prefix);
    assert_eq!(run_logs(&daemon), [prefix]);
    daemon.kill();
    daemon.restart();

    let follower_stdout = scope.path("follower.stdout");
    let follower_stderr = scope.path("follower.stderr");
    let mut follower = daemon
        .aspc(&["attach", "cross-cap"])
        .stdout(File::create(&follower_stdout).unwrap())
        .stderr(File::create(&follower_stderr).unwrap())
        .spawn()
        .unwrap();
    wait_for_output(&follower_stdout, prefix);
    fs::write(scope.repo().join("go"), "").unwrap();
    assert_eq!(wait_bounded(&mut follower).code(), Some(3));
    assert_eq!(wait_bounded(&mut owner).code(), Some(3));
    let printed = format!("{prefix}{}", "0".repeat(CAP - prefix.len()));
    assert_eq!(fs::read_to_string(follower_stdout).unwrap(), printed);
    assert_eq!(run_logs(&daemon), [format!("{printed}\n{NOTICE}")]);
    let errors = fs::read_to_string(follower_stderr).unwrap();
    assert!(errors.contains(NOTICE), "{errors}");
    assert!(errors.contains("could not store all of it"), "{errors}");
}

#[test]
fn shards_and_teardown_hooks_use_the_configured_merged_log() {
    for (cap, kept, fd_type) in [("4KiB", CAP, "-p"), ("off", BURST, "-f")] {
        let scope = scope_with_cap(cap);
        let mut machine = OpenOptions::new()
            .append(true)
            .open(scope.path("machine.toml"))
            .unwrap();
        writeln!(machine, "[resources]\nidle_teardown = '1ms'").unwrap();
        fs::write(
            scope.repo().join("airspace.toml"),
            "version = 1\n[resources.db]\nsetup = 'true'\nteardown = 'sh ../merged.sh'\n\
             [steps.unit]\nrun = 'sh ../merged.sh'\nuses = ['db']\n[gates]\ndefault = ['unit']\n",
        )
        .unwrap();
        fs::write(
            scope.path("merged.sh"),
            format!(
                "test {fd_type} /proc/self/fd/1 && printf 'out\\n' && printf 'err\\n' >&2 && \
                 timeout 10s cat ../burst >&2"
            ),
        )
        .unwrap();
        let daemon = TestDaemon::start(&scope);
        let output = daemon
            .aspc(&["--no-local", "gate", "default", "--guard", "off"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{cap}: {output:?}");
        let prefix = "out\nerr\n";
        let cut = kept < BURST;
        let expected = if cut {
            format!("{prefix}{}\n{NOTICE}", "0".repeat(kept - prefix.len()))
        } else {
            format!("{prefix}{}", "0".repeat(kept))
        };
        assert_eq!(run_logs(&daemon), [expected.as_str()], "{cap}");

        let hooks = daemon.state().join("hooks");
        let (log, exit) = wait_for("the teardown hook to finish", || {
            fs::read_dir(&hooks).ok()?.find_map(|entry| {
                let path = entry.unwrap().path();
                let id = path.file_name()?.to_str()?.strip_suffix(".teardown.log")?;
                let exit = fs::read(hooks.join(format!("{id}.exit.json"))).ok()?;
                Some((path, serde_json::from_slice::<Value>(&exit).unwrap()))
            })
        });
        assert_eq!(exit["exit_code"], 0, "{cap}: {exit}");
        assert_eq!(exit["output_lost"].as_bool().unwrap_or(false), cut, "{cap}");
        assert_eq!(fs::read_to_string(log).unwrap(), expected, "{cap}");
    }
}
