use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use jiff::{SignedDuration, Timestamp};
use serde_json::Value;

const MACHINE: &str = "[enforcement]\nconflicts = []\n\
[profiles.gaming]\nkeep_cpus = \"0-1\"\nmax_threads = 2\nnew_work = \"hold-heavy\"\n";

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("machine.toml"), MACHINE).unwrap();
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn aspc(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_aspc"))
            .args(args)
            .current_dir(self.dir.path())
            .env("AIRSPACE_SOCKET", self.path("missing.sock"))
            .env("AIRSPACE_STATE_DIR", self.path("state"))
            .env("AIRSPACE_CONFIG", self.path("machine.toml"))
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.aspc(args);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn error_codes(output: &Output) -> Vec<String> {
    stderr(output)
        .lines()
        .filter_map(|line| line.strip_prefix("ERROR_CODE="))
        .map(str::to_owned)
        .collect()
}

fn timestamp(value: &Value) -> Timestamp {
    value.as_str().unwrap().parse().unwrap()
}

#[test]
fn list_shows_desk_and_the_defined_profile() {
    let env = Env::new();
    let output = env.aspc(&["profile", "list"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let text = stdout(&output);
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert!(
        lines[0].starts_with("▶ desk · default · active · built in · "),
        "{text}"
    );
    assert!(
        lines[1].starts_with("· gaming · built in · 2 CPUs · "),
        "{text}"
    );
    assert!(lines[1].ends_with("new work hold-heavy"), "{text}");
    assert!(lines[2].starts_with("· server · built in · "), "{text}");

    let doc = env.json(&["--json", "profile"]);
    assert_eq!(doc["type"], "profiles");
    assert_eq!(doc["default"], "desk");
    assert_eq!(doc["active"]["name"], "desk");
    assert_eq!(doc["active"]["source"], "default");
    let names: Vec<_> = doc["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|profile| profile["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["desk", "gaming", "server"]);
    let gaming = &doc["profiles"][1];
    assert_eq!(gaming["builtin"], true);
    assert_eq!(gaming["keep_cpus"], "0-1");
    assert_eq!(gaming["max_threads"], 2);
    assert_eq!(gaming["new_work"], "hold-heavy");
}

#[test]
fn show_prints_one_profile_and_defaults_to_the_active_one() {
    let env = Env::new();
    let gaming = env.json(&["--json", "profile", "show", "gaming"]);
    assert_eq!(gaming["name"], "gaming");
    assert_eq!(gaming["max_threads"], 2);
    let active = env.json(&["--json", "profile", "show"]);
    assert_eq!(active["name"], "desk");
    let text = stdout(&env.aspc(&["profile", "show", "gaming"]));
    assert!(text.starts_with("gaming · built in\n"), "{text}");
    assert!(text.contains("cpu          2 CPUs\n"), "{text}");
    assert!(text.contains("new work     hold-heavy\n"), "{text}");
}

#[test]
fn use_for_one_hour_makes_status_report_gaming_until_an_hour_ahead() {
    let env = Env::new();
    let before = Timestamp::now();
    let output = env.aspc(&["profile", "use", "gaming", "--for", "1h"]);
    let after = Timestamp::now();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output)
            .lines()
            .filter(|line| line.contains("no daemon"))
            .count(),
        1,
        "{}",
        stderr(&output)
    );
    let status = env.json(&["--json", "status"]);
    assert_eq!(status["type"], "status");
    assert_eq!(status["mode"], "gaming");
    assert_eq!(status["profile"]["name"], "gaming");
    assert_eq!(status["profile"]["source"], "set");
    let until = timestamp(&status["profile"]["until"]);
    let hour = SignedDuration::from_hours(1);
    assert!(until >= before + hour && until <= after + hour, "{until}");

    let listed = env.json(&["--json", "profile", "list"]);
    assert_eq!(listed["active"]["name"], "gaming");
    assert_eq!(timestamp(&listed["active"]["until"]), until);
}

#[test]
fn use_until_an_rfc3339_time_ends_at_that_instant() {
    let env = Env::new();
    let end = (Timestamp::now() + SignedDuration::from_hours(2))
        .round(jiff::Unit::Second)
        .unwrap();
    let output = env.aspc(&["profile", "use", "gaming", "--until", &end.to_string()]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let status = env.json(&["--json", "status"]);
    assert_eq!(status["profile"]["name"], "gaming");
    assert_eq!(timestamp(&status["profile"]["until"]), end);
}

#[test]
fn use_without_a_time_has_no_end() {
    let env = Env::new();
    assert_eq!(
        env.aspc(&["profile", "use", "gaming"]).status.code(),
        Some(0)
    );
    let status = env.json(&["--json", "status"]);
    assert_eq!(status["profile"]["name"], "gaming");
    assert_eq!(status["profile"]["until"], Value::Null);
}

#[test]
fn undefined_profile_exits_64_with_unknown_profile() {
    let env = Env::new();
    for args in [
        &["profile", "use", "racing"][..],
        &["profile", "use", "racing", "--for", "1h"][..],
        &["profile", "show", "racing"][..],
    ] {
        let output = env.aspc(args);
        assert_eq!(
            output.status.code(),
            Some(64),
            "{args:?}: {}",
            stderr(&output)
        );
        assert_eq!(error_codes(&output), ["unknown_profile"], "{args:?}");
    }
    let status = env.json(&["--json", "status"]);
    assert_eq!(status["profile"]["name"], "desk");
}

#[test]
fn configured_amounts_show_the_percentage_next_to_the_resolved_value() {
    let env = Env::new();
    fs::write(env.path("machine.toml"), format!(
        "{MACHINE}\n[profiles.focus]\ncpu = '25%'\nmemory = '50%'\nkeep_free.cpu = 3\nkeep_free.memory = '2GiB'\nnew_work = 'hold-all'\n"
    )).unwrap();
    let host = env.json(&["--json", "status"]);
    let cpus = (host["host"]["threads"].as_f64().unwrap() / 4.0).max(1.0);
    let memory_bytes = (host["host"]["mem_total"].as_u64().unwrap() / 2).max(1 << 30);
    let memory = airspace_model::format_size(memory_bytes);
    let list = stdout(&env.aspc(&["profile", "list"]));
    assert_eq!(
        list.lines()
            .find(|line| line.starts_with("· focus "))
            .unwrap(),
        format!(
            "· focus · defined · 25% ({cpus} CPUs) · 50% ({memory}) · kept free 3 CPUs, 2GiB memory · new work hold-all"
        ),
    );
    let shown = stdout(&env.aspc(&["profile", "show", "focus"]));
    assert_eq!(
        shown,
        format!(
            "focus · defined\ncpu          25% ({cpus} CPUs)\nmemory       50% ({memory})\nkept free    3 CPUs, 2GiB memory\nkeep cpus    none\nnew work     hold-all\npriority     none\n"
        ),
    );
}

#[test]
fn name_or_amount_is_required_and_amounts_are_checked() {
    let env = Env::new();
    let output = env.aspc(&["profile", "use"]);
    assert_eq!(output.status.code(), Some(64), "{output:?}");
    assert_eq!(error_codes(&output), ["usage"]);
    assert!(
        stderr(&output).contains("aspc profile use --cpu 50%"),
        "{output:?}"
    );

    for (flag, amount, accepted) in [
        ("--cpu", "0%", "cpu must be a positive number"),
        ("--memory", "0GiB", "memory must be a positive size"),
    ] {
        let output = env.aspc(&["profile", "use", flag, amount]);
        assert_eq!(output.status.code(), Some(64), "{output:?}");
        assert_eq!(error_codes(&output), ["usage"]);
        assert!(stderr(&output).contains(accepted), "{output:?}");
    }
}

#[test]
fn bad_times_are_usage_errors() {
    let env = Env::new();
    for args in [
        &["profile", "use", "gaming", "--for", "soon"][..],
        &["profile", "use", "gaming", "--until", "tomorrow"][..],
        &[
            "profile",
            "use",
            "gaming",
            "--until",
            "2000-01-01T00:00:00Z",
        ][..],
        &[
            "profile", "use", "gaming", "--for", "1h", "--until", "23:00",
        ][..],
    ] {
        let output = env.aspc(args);
        assert_eq!(
            output.status.code(),
            Some(64),
            "{args:?}: {}",
            stderr(&output)
        );
        assert_eq!(error_codes(&output), ["usage"], "{args:?}");
    }
}
