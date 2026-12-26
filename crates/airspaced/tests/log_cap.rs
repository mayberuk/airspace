//! The cap on a job's log, checked against the real `airspaced` and `aspc`.

#[allow(dead_code)]
mod support;

use std::fs::{self, OpenOptions};
use std::io::Write as _;

use support::{Scope, TestDaemon};

/// 1024 prints of 64 zeros, so 64 KiB, far more than a pipe holds past the cap.
const PRINTER: &str = "i=0; while [ $i -lt 1024 ]; do printf %064d 0; i=$((i+1)); done; exit 3";
const NOTICE: &str =
    "airspace: log cut at 4KiB; the job keeps running and later output is dropped\n";

#[test]
fn a_job_past_its_log_cap_keeps_its_exit_code_and_the_client_is_told() {
    for (cap, kept, cut) in [("4KiB", 4096, true), ("off", 65_536, false)] {
        let scope = Scope::new();
        let mut machine = OpenOptions::new()
            .append(true)
            .open(scope.path("machine.toml"))
            .unwrap();
        write!(machine, "[logs]\nmax_bytes = '{cap}'\n").unwrap();
        let daemon = TestDaemon::start(&scope);

        let output = daemon
            .aspc(&["run", "--", "sh", "-c", PRINTER])
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(3), "{cap}: {output:?}");
        let printed = "0".repeat(kept);
        let stored = if cut {
            format!("{printed}\n{NOTICE}")
        } else {
            printed.clone()
        };
        let runs = fs::read_dir(daemon.state().join("runs")).unwrap();
        let logs: Vec<String> = runs
            .flat_map(|run| fs::read_dir(run.unwrap().path()).unwrap())
            .map(|file| file.unwrap().path())
            .filter(|file| file.extension().is_some_and(|extension| extension == "log"))
            .map(|file| fs::read_to_string(file).unwrap())
            .collect();
        assert_eq!(logs, [stored], "{cap}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), printed, "{cap}");
        let errors = String::from_utf8_lossy(&output.stderr);
        assert_eq!(errors.contains(NOTICE), cut, "{cap}: {errors}");
        assert_eq!(
            errors.contains("could not store all of it"),
            cut,
            "{cap}: {errors}"
        );
    }
}
