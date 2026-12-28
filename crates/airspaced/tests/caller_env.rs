//! What a gate's steps see of the submitting client's environment, checked against the real
//! `airspaced`.

#[allow(dead_code)]
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use serde_json::Value;
use support::{Scope, TestDaemon};

const DECLARATION: &str = r#"version = 1
[steps.unit]
run = 'printf "%s|%s\n" "$HOME" "$PATH" >> ../seen'
[gates]
default = ['unit']
"#;

struct Caller {
    home: &'static str,
    path: &'static str,
}

const FIRST: Caller = Caller {
    home: "/nonexistent/first-home-marker",
    path: "/usr/bin:/bin:/nonexistent/first-path-marker",
};
const SECOND: Caller = Caller {
    home: "/nonexistent/second-home-marker",
    path: "/usr/bin:/bin:/nonexistent/second-path-marker",
};

/// Runs `aspc` as `caller`, returning the id in the report it wrote.
fn submit(daemon: &TestDaemon, scope: &Scope, caller: &Caller, args: &[&str]) -> String {
    let report = scope.path("report.json");
    let output = daemon
        .aspc(args)
        .arg("--report")
        .arg(&report)
        .env("HOME", caller.home)
        .env("PATH", caller.path)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&fs::read(report).unwrap()).unwrap();
    report["id"].as_str().unwrap().to_owned()
}

/// The `HOME|PATH` line each step wrote since the last call.
fn seen(scope: &Scope) -> Vec<String> {
    let file = scope.path("seen");
    let text = fs::read_to_string(&file).unwrap();
    fs::remove_file(file).unwrap();
    text.lines().map(str::to_owned).collect()
}

fn line(home: &str, path: &str) -> String {
    format!("{home}|{path}")
}

/// Every file under `dir` holding any of `values`, and how many files were read.
fn holding(dir: &Path, values: &[&str], read: &mut usize) -> Vec<String> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            found.extend(holding(&entry.path(), values, read));
        } else if kind.is_file() {
            *read += 1;
            let Some(bytes) = support::read_listed(&entry.path()) else {
                continue;
            };
            for value in values {
                if bytes
                    .windows(value.len())
                    .any(|window| window == value.as_bytes())
                {
                    found.push(format!("{}: {value}", entry.path().display()));
                }
            }
        }
    }
    found
}

#[test]
fn a_gate_and_its_repro_after_a_restart_see_their_callers_home_and_path() {
    let scope = Scope::new();
    fs::write(scope.repo().join("airspace.toml"), DECLARATION).unwrap();
    let mut daemon = TestDaemon::start(&scope);

    let gate = submit(&daemon, &scope, &FIRST, &["gate"]);
    assert_eq!(seen(&scope), [line(FIRST.home, FIRST.path)]);

    submit(
        &daemon,
        &scope,
        &FIRST,
        &["gate", "--env", "HOME=/flag/home"],
    );
    assert_eq!(seen(&scope), [line("/flag/home", FIRST.path)]);

    daemon.restart();
    submit(&daemon, &scope, &SECOND, &["repro", &gate, "--shard", "1"]);
    assert_eq!(seen(&scope), [line(SECOND.home, SECOND.path)]);

    daemon.terminate();
    let mut read = 0;
    let found = holding(
        daemon.state(),
        &[
            "first-home-marker",
            "first-path-marker",
            "second-home-marker",
            "second-path-marker",
        ],
        &mut read,
    );
    assert_eq!(found, Vec::<String>::new());
    assert!(read > 0, "nothing was stored under the state folder");
}

#[test]
fn go_is_found_through_the_callers_path_and_passed_variables_reach_the_steps() {
    let scope = Scope::new();
    let machine = scope.path("machine.toml");
    let mut config = fs::read_to_string(&machine).unwrap();
    config.push_str("[client]\npass_env = ['CALLER_MARK', 'CALLER_UNSET']\n");
    fs::write(&machine, config).unwrap();
    fs::write(
        scope.repo().join("airspace.toml"),
        r#"version = 1
[steps.unit]
run = 'printf "%s|%s|%s\n" {units} "$CALLER_MARK" "${{CALLER_UNSET-unset}}" >> ../seen'
units = ['go:./...']
[gates]
default = ['unit']
"#,
    )
    .unwrap();
    // A `go` in a folder only the caller's PATH names, listing one package.
    let tools = scope.path("caller-tools");
    fs::create_dir(&tools).unwrap();
    fs::write(tools.join("go"), "#!/bin/sh\nprintf '%s\\n' \"$PWD/pkg\"\n").unwrap();
    fs::set_permissions(tools.join("go"), fs::Permissions::from_mode(0o755)).unwrap();
    let daemon = TestDaemon::start(&scope);

    let output = daemon
        .aspc(&["gate"])
        .env("PATH", format!("{}:/usr/bin:/bin", tools.display()))
        .env("CALLER_MARK", "passed-marker-318")
        .env_remove("CALLER_UNSET")
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(seen(&scope), ["./pkg|passed-marker-318|unset"]);

    let mut read = 0;
    let found = holding(daemon.state(), &["passed-marker-318"], &mut read);
    assert_eq!(found, Vec::<String>::new());
    assert!(read > 0, "nothing was stored under the state folder");
}
