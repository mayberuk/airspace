use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;

struct Env {
    dir: tempfile::TempDir,
    repo: PathBuf,
}

const LANE: &str = "# serial lane, edited by aspc\nversion = 1\n";

impl Env {
    fn new(declaration: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join("units")).unwrap();
        for unit in ["a.t", "b.t", "c.t"] {
            fs::write(repo.join("units").join(unit), "").unwrap();
        }
        fs::write(repo.join("airspace.toml"), declaration).unwrap();
        fs::write(repo.join("airspace.serial.toml"), LANE).unwrap();
        fs::write(
            repo.join("check.sh"),
            "if [ \"$#\" -gt 1 ]; then exit 1; fi\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("machine.toml"),
            "[enforcement]\nconflicts = []\n",
        )
        .unwrap();
        Self { dir, repo }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn aspc(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_aspc"))
            .args(args)
            .current_dir(&self.repo)
            .env("AIRSPACE_SOCKET", self.path("missing.sock"))
            .env("AIRSPACE_STATE_DIR", self.path("state"))
            .env("AIRSPACE_CONFIG", self.path("machine.toml"))
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    }

    fn lane(&self) -> String {
        fs::read_to_string(self.repo.join("airspace.serial.toml")).unwrap()
    }

    fn list(&self) -> Value {
        let output = self.aspc(&["--json", "serial", "list"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn error_codes(output: &Output) -> Vec<String> {
    stderr(output)
        .lines()
        .filter_map(|line| line.strip_prefix("ERROR_CODE="))
        .map(str::to_owned)
        .collect()
}

fn entries(list: &Value) -> Vec<(String, String)> {
    list["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["step"].as_str().unwrap().to_owned(),
                entry["unit"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

const PASSING: &str = "version = 1\n[steps.unit]\nrun = \"true {units}\"\nunits = [\"units/*.t\"]\n\
[gates]\ndefault = [\"unit\"]\n";

/// Each unit clashes once, beside another part of the shard, and passes after that. The pipe holds
/// each of two parts until the other has started, so they overlap on any machine.
const CLASH: &str = "case $# in 3) exit 1 ;; 1) [ ! -e \"$1.ran\" ] || exit 0; : > \"$1.ran\" ;; esac\n\
     case $1 in *a.t) : > meet ;; *) : < meet ;; esac\nexit 1\n";

const PARALLEL_ONLY: &str = "version = 1\n[steps.unit]\n\
run = \"sh check.sh {units}\"\nunits = [\"units/*.t\"]\nshards = 1\n\
[gates]\ndefault = [\"unit\"]\n";

fn add(env: &Env, unit: &str) -> Output {
    env.aspc(&[
        "serial",
        "add",
        "--step",
        "unit",
        "--unit",
        unit,
        "--reason",
        "fails beside b",
        "--evidence",
        "gate g-1",
        "--note",
        "may be a real race",
    ])
}

#[test]
fn add_without_a_daemon_edits_the_file_keeping_comments() {
    let env = Env::new(PASSING);
    let output = add(&env, "units/a.t");
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(stderr(&output).contains("no daemon"), "{}", stderr(&output));
    let lane = env.lane();
    assert!(lane.starts_with(LANE), "{lane}");
    let list = env.list();
    assert_eq!(list["type"], "serial");
    assert_eq!(
        entries(&list),
        [("unit".to_owned(), "units/a.t".to_owned())]
    );
    let entry = &list["entries"][0];
    assert_eq!(entry["reason"], "fails beside b");
    assert_eq!(entry["evidence"], "gate g-1");
    assert_eq!(entry["note"], "may be a real race");
    assert_eq!(entry["since"].as_str().unwrap().len(), 10);
}

#[test]
fn remove_drops_only_the_named_entry() {
    let env = Env::new(PASSING);
    assert_eq!(add(&env, "units/a.t").status.code(), Some(0));
    assert_eq!(add(&env, "units/b.t").status.code(), Some(0));
    let output = env.aspc(&["serial", "remove", "--step", "unit", "--unit", "units/a.t"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        entries(&env.list()),
        [("unit".to_owned(), "units/b.t".to_owned())]
    );
    assert!(env.lane().starts_with(LANE));
}

#[test]
fn remove_or_dismiss_of_something_absent_is_a_usage_error() {
    let env = Env::new(PASSING);
    for args in [
        &["serial", "remove", "--step", "unit", "--unit", "units/z.t"][..],
        &["serial", "dismiss", "--step", "unit", "--unit", "units/z.t"][..],
    ] {
        let output = env.aspc(args);
        assert_eq!(
            output.status.code(),
            Some(64),
            "{args:?}: {}",
            stderr(&output)
        );
        assert_eq!(error_codes(&output), ["usage"]);
    }
    assert_eq!(env.lane(), LANE);
}

#[test]
fn list_shows_report_guard_proposals_and_dismiss_drops_one() {
    let env = Env::new(PARALLEL_ONLY);
    fs::write(env.repo.join("check.sh"), CLASH).unwrap();
    let pipe = Command::new("mkfifo").arg(env.repo.join("meet")).status();
    assert!(pipe.unwrap().success());
    let gate = env.aspc(&["gate", "--guard", "report"]);
    assert_eq!(gate.status.code(), Some(1), "{}", stderr(&gate));
    let list = env.list();
    let pending: Vec<_> = list["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["unit"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(pending, ["units/a.t", "units/b.t", "units/c.t"]);
    let output = env.aspc(&["serial", "dismiss", "--step", "unit", "--unit", "units/b.t"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let pending: Vec<_> = env.list()["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["unit"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(pending, ["units/a.t", "units/c.t"]);
    assert_eq!(env.lane(), LANE);
}

#[test]
fn prove_that_passes_every_run_removes_the_entry_and_names_the_seeds() {
    let env = Env::new(PASSING);
    assert_eq!(add(&env, "units/b.t").status.code(), Some(0));
    let output = env.aspc(&[
        "serial",
        "prove",
        "--step",
        "unit",
        "--unit",
        "units/b.t",
        "--runs",
        "2",
        "--seed",
        "41",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("seeds 41, 42\n"),
        "{}",
        stderr(&output)
    );
    assert_eq!(entries(&env.list()), Vec::<(String, String)>::new());
    assert!(env.lane().starts_with(LANE));
}

#[test]
fn prove_that_fails_keeps_the_entry_and_appends_the_failed_seeds() {
    let env = Env::new(PARALLEL_ONLY);
    assert_eq!(add(&env, "units/b.t").status.code(), Some(0));
    let output = env.aspc(&[
        "serial",
        "prove",
        "--step",
        "unit",
        "--unit",
        "units/b.t",
        "--runs",
        "2",
        "--seed",
        "7",
    ]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(error_codes(&output), ["prove_failed"]);
    let list = env.list();
    assert_eq!(
        entries(&list),
        [("unit".to_owned(), "units/b.t".to_owned())]
    );
    let evidence = list["entries"][0]["evidence"].as_str().unwrap();
    assert!(evidence.starts_with("gate g-1 | prove "), "{evidence}");
    assert!(
        evidence.ends_with(": failed 2/2 (seeds 7, 8)"),
        "{evidence}"
    );
}

#[test]
fn prove_of_a_unit_outside_the_lane_is_a_usage_error() {
    let env = Env::new(PASSING);
    let output = env.aspc(&["serial", "prove", "--step", "unit", "--unit", "units/a.t"]);
    assert_eq!(output.status.code(), Some(64), "{}", stderr(&output));
    assert_eq!(error_codes(&output), ["usage"]);
}

#[test]
fn prove_with_zero_runs_is_a_usage_error() {
    let env = Env::new(PASSING);
    assert_eq!(add(&env, "units/b.t").status.code(), Some(0));
    let output = env.aspc(&[
        "serial",
        "prove",
        "--step",
        "unit",
        "--unit",
        "units/b.t",
        "--runs",
        "0",
    ]);
    assert_eq!(output.status.code(), Some(64), "{}", stderr(&output));
    assert_eq!(
        entries(&env.list()),
        [("unit".to_owned(), "units/b.t".to_owned())]
    );
}
