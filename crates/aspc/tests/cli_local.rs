use std::fs;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

struct Env {
    dir: tempfile::TempDir,
    repo: PathBuf,
}

impl Env {
    fn new(machine: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        fs::write(
            dir.path().join("machine.toml"),
            format!("[enforcement]\nconflicts = []\n{machine}"),
        )
        .unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "test@example.invalid"]);
        git(&repo, &["config", "user.name", "test"]);
        Self { dir, repo }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn declare(&self, text: &str) {
        fs::write(self.repo.join("airspace.toml"), text).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aspc"));
        command
            .args(args)
            .current_dir(&self.repo)
            .env("AIRSPACE_SOCKET", self.path("missing.sock"))
            .env("AIRSPACE_STATE_DIR", self.path("state"))
            .env("AIRSPACE_CONFIG", self.path("machine.toml"))
            .env("NO_COLOR", "1")
            .env_remove("AIRSPACE_JOB_ID")
            .env_remove("AIRSPACE_NO_ROUTE");
        command
    }

    fn aspc(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn report(&self, name: &str) -> Value {
        serde_json::from_slice(&fs::read(self.path(name)).unwrap()).unwrap()
    }
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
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

fn step_names(report: &Value) -> Vec<(String, String)> {
    report["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| {
            (
                step["step"].as_str().unwrap().to_owned(),
                step["outcome"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

const TWO_STEPS: &str = "version = 1\n\
[steps.first]\nrun = \"printf first\"\n\
[steps.second]\nrun = \"printf second\"\nneeds = [\"first\"]\n\
[gates]\ndefault = [\"second\"]\n";

#[test]
fn in_process_repro_of_a_pruned_gate_says_its_files_are_gone() {
    let env = Env::new("");
    env.declare(TWO_STEPS);
    let report = env.path("report.json");
    let gate = env.aspc(&["gate", "--report", report.to_str().unwrap()]);
    assert!(gate.status.success(), "{}", stderr(&gate));
    let id = env.report("report.json")["id"].as_str().unwrap().to_owned();
    fs::remove_dir_all(env.path("state/runs").join(&id)).unwrap();

    let repro = env.aspc(&["repro", &id, "--shard", "1"]);

    assert_eq!(repro.status.code(), Some(64), "{}", stderr(&repro));
    let gone = format!("the files of {id} are gone, so it cannot be run again");
    assert!(stderr(&repro).contains(&gone), "{}", stderr(&repro));
}

#[test]
fn in_process_gate_passes_and_writes_its_report() {
    let env = Env::new("");
    env.declare(TWO_STEPS);
    let report = env.path("report.json");
    let output = env.aspc(&["gate", "--report", report.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        error_codes(&output),
        Vec::<String>::new(),
        "{}",
        stderr(&output)
    );
    let report = env.report("report.json");
    assert_eq!(report["type"], "gate_result");
    assert_eq!(report["proto"], 1);
    assert_eq!(report["gate"], "default");
    assert_eq!(report["outcome"], "passed");
    assert_eq!(report["exit_code"], 0);
    assert_eq!(
        report["repo"],
        env.repo.canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(
        step_names(&report),
        [
            ("first".to_owned(), "passed".to_owned()),
            ("second".to_owned(), "passed".to_owned())
        ]
    );
    let leftovers: Vec<_> = fs::read_dir(env.dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| {
            Path::new(name)
                .extension()
                .is_some_and(|extension| extension == "tmp")
        })
        .collect();
    assert_eq!(leftovers, Vec::<String>::new());
}

#[test]
fn failing_step_exits_one_with_gate_failed_and_its_log() {
    let env = Env::new("");
    env.declare(
        "version = 1\n\
         [steps.ok]\nrun = \"printf fine\"\n\
         [steps.broken]\nrun = \"printf boom-output; exit 3\"\n\
         [gates]\nunit = [\"ok\", \"broken\"]\n",
    );
    let output = env.aspc(&[
        "gate",
        "unit",
        "--report",
        env.path("r.json").to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(error_codes(&output), ["gate_failed"]);
    let text = stderr(&output);
    assert!(
        text.contains("=== airspace broken shard 1/1 (0 units) ===\nboom-output"),
        "{text}"
    );
    assert!(
        !text.contains("fine\n"),
        "passed logs are not printed: {text}"
    );
    let report = env.report("r.json");
    assert_eq!(report["outcome"], "failed");
    assert_eq!(report["exit_code"], 1);
    let broken = report["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["step"] == "broken")
        .unwrap();
    assert_eq!(broken["outcome"], "failed");
    assert_eq!(broken["shards"][0]["exit_code"], 3);
}

#[test]
fn print_logs_none_and_all() {
    let env = Env::new("");
    env.declare(
        "version = 1\n[steps.ok]\nrun = \"printf fine-output\"\n\
         [steps.broken]\nrun = \"printf boom-output; exit 3\"\n[gates]\nunit = [\"ok\", \"broken\"]\n",
    );
    let none = env.aspc(&["gate", "--print-logs", "none"]);
    assert_eq!(none.status.code(), Some(1));
    assert!(!stderr(&none).contains("=== airspace"), "{}", stderr(&none));
    let all = env.aspc(&["gate", "--print-logs", "all"]);
    let text = stderr(&all);
    assert!(
        text.contains("=== airspace ok shard 1/1 (0 units) ===\nfine-output"),
        "{text}"
    );
    assert!(
        text.contains("=== airspace broken shard 1/1 (0 units) ===\nboom-output"),
        "{text}"
    );
}

#[test]
fn no_local_without_a_daemon_exits_69() {
    let env = Env::new("");
    env.declare(TWO_STEPS);
    let report = env.path("report.json");
    let output = env.aspc(&["gate", "--no-local", "--report", report.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(69), "{}", stderr(&output));
    assert_eq!(error_codes(&output), ["daemon_unreachable"]);
    assert!(!report.exists());
    assert!(!env.path("state").exists(), "no engine was opened");
}

#[test]
fn fail_fast_gate_that_cannot_start_exits_75_with_its_id() {
    let env =
        Env::new("[profile]\ndefault = \"quiet\"\n[profiles.quiet]\nnew_work = \"hold-all\"\n");
    env.declare(TWO_STEPS);
    let output = env.aspc(&[
        "gate",
        "--fail-fast",
        "--report",
        env.path("r.json").to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(75), "{}", stderr(&output));
    assert_eq!(error_codes(&output), ["queued"]);
    let report = env.report("r.json");
    assert_eq!(report["outcome"], "queued");
    assert_eq!(report["exit_code"], 75);
    let id = report["id"].as_str().unwrap();
    assert_eq!(stdout(&output), format!("{id}\n"));
}

#[test]
fn fail_fast_gate_that_starts_at_once_runs_in_process() {
    let env = Env::new("[cpu]\nheadroom_threads = 0\n");
    env.declare(TWO_STEPS);
    // The in-process engine reads this host's CPUs, so a busy runner rightly answers "queued".
    let give_up = Instant::now() + Duration::from_secs(60);
    let output = loop {
        let output = env.aspc(&["gate", "--fail-fast"]);
        let busy = output.status.code() == Some(75) && error_codes(&output) == ["queued"];
        if !busy || Instant::now() >= give_up {
            break output;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
}

#[test]
fn undeclared_repo_runs_the_fallback_command_as_one_step() {
    let env = Env::new("");
    let report = env.path("r.json");
    let output = env.aspc(&[
        "gate",
        "unit",
        "--report",
        report.to_str().unwrap(),
        "--",
        "sh",
        "-c",
        "printf fallback-ran > marker",
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        fs::read_to_string(env.repo.join("marker")).unwrap(),
        "fallback-ran"
    );
    let report = env.report("r.json");
    assert_eq!(report["gate"], "unit");
    assert_eq!(
        step_names(&report),
        [("unit".to_owned(), "passed".to_owned())]
    );
}

#[test]
fn undeclared_gate_falls_back_and_fails_with_the_command() {
    let env = Env::new("");
    env.declare(TWO_STEPS);
    let output = env.aspc(&["gate", "smoke", "--", "sh", "-c", "exit 4"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(error_codes(&output), ["gate_failed"]);
}

#[test]
fn unknown_gate_without_fallback_is_a_usage_error() {
    let env = Env::new("");
    env.declare("version = 1\n[steps.a]\nrun = \"true\"\n[gates]\none = [\"a\"]\ntwo = [\"a\"]\n");
    let output = env.aspc(&["gate"]);
    assert_eq!(output.status.code(), Some(64), "{}", stderr(&output));
    assert_eq!(error_codes(&output), ["usage"]);
}

#[test]
fn invalid_declaration_exits_65() {
    let env = Env::new("");
    env.declare("version = 1\n[steps.a]\nrun = \"true\"\nbogus = 1\n");
    let output = env.aspc(&["gate"]);
    assert_eq!(output.status.code(), Some(65), "{}", stderr(&output));
    assert_eq!(error_codes(&output), ["decl_invalid"]);
}

const PARALLEL_ONLY: &str = "version = 1\n\
[steps.unit]\n\
run = \"sh check.sh {units}\"\n\
units = [\"units/*.t\"]\nshards = 1\n\
[gates]\ndefault = [\"unit\"]\n";

/// The two units clash once, beside each other, and pass after that. The pipe holds each until the
/// other has started, so they overlap on any machine.
const CLASH: &str = "[ \"$#\" -eq 1 ] || exit 1\n[ ! -e \"$1.ran\" ] || exit 0\n: > \"$1.ran\"\n\
     case $1 in *a.t) : > meet ;; *) : < meet ;; esac\necho clash\nexit 1\n";

fn parallel_only_repo(env: &Env, script: &str) {
    env.declare(PARALLEL_ONLY);
    fs::create_dir(env.repo.join("units")).unwrap();
    fs::write(env.repo.join("units/a.t"), "").unwrap();
    fs::write(env.repo.join("units/b.t"), "").unwrap();
    fs::write(env.repo.join("check.sh"), script).unwrap();
    let pipe = Command::new("mkfifo").arg(env.repo.join("meet")).status();
    assert!(pipe.unwrap().success());
}

fn proposed_units(report: &Value) -> Vec<&str> {
    let proposals = report["serial_proposals"].as_array().unwrap().iter();
    proposals
        .map(|item| item["unit"].as_str().unwrap())
        .collect()
}

#[test]
fn guard_write_appends_parallel_only_failures_keeping_comments() {
    let env = Env::new("");
    parallel_only_repo(&env, CLASH);
    let original = "# lane kept by hand\nversion = 1 # schema\n";
    fs::write(env.repo.join("airspace.serial.toml"), original).unwrap();
    let output = env.aspc(&[
        "gate",
        "--guard",
        "write",
        "--report",
        env.path("r.json").to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(!stderr(&output).contains("aspc serial add"));
    let text = fs::read_to_string(env.repo.join("airspace.serial.toml")).unwrap();
    assert!(text.starts_with(original), "{text}");
    let lane: toml_like::Lane = toml_like::parse(&text);
    assert_eq!(
        lane.entries,
        [
            ("unit".to_owned(), "units/a.t".to_owned()),
            ("unit".to_owned(), "units/b.t".to_owned())
        ]
    );
    let report = env.report("r.json");
    assert_eq!(report["serial_written"], true);
    assert_eq!(proposed_units(&report), ["units/a.t", "units/b.t"]);
}

/// With no mode set anywhere the guard only reports, so the shard that failed stays failed.
#[test]
fn guard_report_is_the_default_and_lists_proposals_without_writing() {
    let kept = "# lane kept by hand\nversion = 1 # schema\n";
    for (mode, existing) in [
        (&["--guard", "report"][..], None),
        (&[], None),
        (&["--guard", "report"], Some(kept)),
        (&[], Some(kept)),
    ] {
        let env = Env::new("");
        parallel_only_repo(&env, CLASH);
        let lane = env.repo.join("airspace.serial.toml");
        if let Some(text) = existing {
            fs::write(&lane, text).unwrap();
        }
        let report = env.path("r.json");
        let gate = ["gate", "--report", report.to_str().unwrap()];
        let output = env.aspc(&[&gate[..], mode].concat());
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert_eq!(error_codes(&output), ["gate_failed"]);
        assert_eq!(fs::read_to_string(&lane).ok().as_deref(), existing);
        let report = env.report("r.json");
        assert_eq!(report["outcome"], "failed");
        assert_eq!(report["serial_written"], false);
        assert_eq!(proposed_units(&report), ["units/a.t", "units/b.t"]);
    }
}

#[test]
fn the_printed_command_accepts_the_proposal() {
    let env = Env::new("");
    parallel_only_repo(&env, CLASH);
    let output = env.aspc(&["gate"]);
    let text = stderr(&output);
    let lines: Vec<_> = text.lines().collect();
    let heads: Vec<_> = lines
        .iter()
        .filter(|line| line.ends_with("To accept it:"))
        .map(|line| line.split_once(" proposes ").unwrap().1)
        .collect();
    assert_eq!(
        heads,
        [
            "unit units/a.t for the serial lane. To accept it:",
            "unit units/b.t for the serial lane. To accept it:"
        ]
    );
    let command = lines
        .iter()
        .find(|line| line.starts_with("  aspc serial add") && line.contains("units/b.t"))
        .unwrap();
    let bin = Path::new(env!("CARGO_BIN_EXE_aspc")).parent().unwrap();
    let mut paths = vec![bin.to_path_buf()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let mut shell = Command::new("sh");
    let accepted = shell
        .args(["-c", command])
        .current_dir(env.dir.path())
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("AIRSPACE_SOCKET", env.path("missing.sock"))
        .env("AIRSPACE_STATE_DIR", env.path("state"))
        .env("AIRSPACE_CONFIG", env.path("machine.toml"))
        .output()
        .unwrap();
    assert_eq!(accepted.status.code(), Some(0), "{}", stderr(&accepted));
    let lane = fs::read_to_string(env.repo.join("airspace.serial.toml")).unwrap();
    assert_eq!(
        toml_like::parse(&lane).entries,
        [("unit".to_owned(), "units/b.t".to_owned())]
    );
    assert!(lane.contains("failed in parallel, passed alone"), "{lane}");
}

#[test]
fn what_the_guard_left_unchecked_is_printed_and_in_the_gate_json() {
    for (script, units, reason) in [
        (
            "[ \"$#\" -eq 1 ] || exit 1\n",
            2,
            "not reproduced: every part passed on the second run",
        ),
        (
            "exit 127\n",
            2,
            "not re-run: the shard was stopped by signal or could not start (exit 127)",
        ),
    ] {
        let env = Env::new("");
        parallel_only_repo(&env, script);
        let output = env.aspc(&["--json", "gate", "--guard", "write"]);
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        let line = format!("guard: unit shard 1: {reason}");
        let printed = stderr(&output);
        assert_eq!(
            printed.lines().filter(|text| *text == line).count(),
            1,
            "{printed}"
        );
        let json = stdout(&output);
        let result: Value = serde_json::from_str(json.lines().last().unwrap()).unwrap();
        assert_eq!(result["type"], "gate_result");
        assert_eq!(
            result["steps"][0]["guard_skips"],
            serde_json::json!([{"shard": 1, "units": units, "reason": reason}])
        );
        assert_eq!(result["serial_proposals"], serde_json::json!([]));
        assert!(!env.repo.join("airspace.serial.toml").exists());
    }
}

#[test]
fn every_skip_of_a_step_is_printed_with_or_without_json() {
    const SIGNAL: &str = "not re-run: the shard was stopped by signal or could not start";
    let skips = [
        (1, format!("{SIGNAL} (exit 126)")),
        (2, format!("{SIGNAL} (exit 127)")),
    ];
    for flags in [&["--json"][..], &[]] {
        let env = Env::new("");
        parallel_only_repo(&env, "case $1 in *a.t) exit 126 ;; *) exit 127 ;; esac\n");
        env.declare(&PARALLEL_ONLY.replace("shards = 1", "shards = 2"));
        let output = env.aspc(&[flags, &["gate"]].concat());
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));

        let printed = stderr(&output);
        let mut lines: Vec<_> = printed
            .lines()
            .filter(|line| line.starts_with("guard: "))
            .collect();
        lines.sort_unstable();
        let expected = skips
            .clone()
            .map(|(shard, reason)| format!("guard: unit shard {shard}: {reason}"));
        assert_eq!(lines, expected, "{flags:?}: {printed}");

        if !flags.is_empty() {
            let json = stdout(&output);
            let result: Value = serde_json::from_str(json.lines().last().unwrap()).unwrap();
            let mut listed = result["steps"][0]["guard_skips"]
                .as_array()
                .unwrap()
                .clone();
            listed.sort_by_key(|skip| skip["shard"].as_u64());
            let expected = skips.clone().map(
                |(shard, reason)| serde_json::json!({"shard": shard, "units": 1, "reason": reason}),
            );
            assert_eq!(listed, expected);
        }
    }
}

/// Reads `[[serial]]` step and unit pairs without a TOML dependency in this test crate.
mod toml_like {
    pub struct Lane {
        pub entries: Vec<(String, String)>,
    }

    pub fn parse(text: &str) -> Lane {
        let mut entries = Vec::new();
        let mut step = None;
        for line in text.lines() {
            let value = |key: &str| {
                line.strip_prefix(key).map(|rest| {
                    rest.trim_start_matches([' ', '='])
                        .trim_matches('"')
                        .to_owned()
                })
            };
            if let Some(found) = value("step") {
                step = Some(found);
            } else if let Some(unit) = value("unit") {
                entries.push((step.take().unwrap(), unit));
            }
        }
        Lane { entries }
    }
}

#[test]
fn lint_since_base_includes_untracked_test_files() {
    let env = Env::new("");
    env.declare(TWO_STEPS);
    git(&env.repo, &["add", "."]);
    git(&env.repo, &["commit", "-qm", "init"]);
    fs::write(
        env.repo.join("server_test.go"),
        "package x\n\nfunc TestX() {\n\tnet.Listen(\"tcp\", \":8080\")\n}\n",
    )
    .unwrap();
    let output = env.aspc(&[
        "gate",
        "--base",
        "HEAD",
        "--report",
        env.path("r.json").to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let report = env.report("r.json");
    let lint = report["lint"].as_array().unwrap();
    assert_eq!(lint.len(), 1, "{lint:?}");
    assert_eq!(lint[0]["path"], "server_test.go");
    assert_eq!(lint[0]["rule"], "fixed-port");
    assert_eq!(lint[0]["severity"], "error");
    assert_eq!(lint[0]["line"], 4);
}

#[test]
fn lint_gate_fail_fails_on_an_untracked_error() {
    let env = Env::new("");
    env.declare(&format!("{TWO_STEPS}[lint]\ngate = \"fail\"\n"));
    git(&env.repo, &["add", "."]);
    git(&env.repo, &["commit", "-qm", "init"]);
    fs::write(
        env.repo.join("tmp_test.go"),
        "package x\nvar p = \"/tmp/shared\"\n",
    )
    .unwrap();
    let output = env.aspc(&["gate", "--base", "HEAD"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(error_codes(&output), ["lint_failed"]);
}

#[test]
fn gate_json_prints_events_then_the_result_last() {
    let env = Env::new("");
    env.declare(TWO_STEPS);
    let output = env.aspc(&["--json", "gate"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let lines: Vec<Value> = stdout(&output)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let (last, events) = lines.split_last().unwrap();
    assert_eq!(last["type"], "gate_result");
    assert_eq!(last["outcome"], "passed");
    assert!(events.iter().any(|event| event["type"] == "shard"));
    for event in events {
        assert!(
            ["queued", "started", "shard", "preempted"].contains(&event["type"].as_str().unwrap()),
            "{event}"
        );
    }
}

#[test]
fn gate_waits_for_engine_busy_then_runs() {
    let env = Env::new("");
    env.declare(TWO_STEPS);
    let lock = airspace_store::lock_state_dir(&env.path("state")).unwrap();
    let mut child = env
        .command(&["gate"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let (lines, receive) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            let _ = lines.send(line.unwrap());
        }
    });
    let first = receive.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(first.contains("engine_busy"), "{first}");
    assert!(
        child.try_wait().unwrap().is_none(),
        "still waiting while the lock is held"
    );
    drop(lock);
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0));
}

#[test]
fn repro_runs_one_stored_shard_alone_and_exits_like_gate() {
    let env = Env::new("");
    env.declare(
        "version = 1\n[steps.unit]\nrun = \"test -f flag-{shard}\"\nunits = [\"units/*.t\"]\nshards = 2\n\
         [gates]\ndefault = [\"unit\"]\n",
    );
    fs::create_dir(env.repo.join("units")).unwrap();
    for unit in ["a.t", "b.t"] {
        fs::write(env.repo.join("units").join(unit), "").unwrap();
    }
    let gate = env.aspc(&[
        "gate",
        "--guard",
        "off",
        "--report",
        env.path("gate.json").to_str().unwrap(),
    ]);
    assert_eq!(gate.status.code(), Some(1), "{}", stderr(&gate));
    let id = env.report("gate.json")["id"].as_str().unwrap().to_owned();

    let failed = env.aspc(&[
        "repro",
        &id,
        "--shard",
        "2",
        "--report",
        env.path("r1.json").to_str().unwrap(),
    ]);
    assert_eq!(failed.status.code(), Some(1), "{}", stderr(&failed));
    assert_eq!(error_codes(&failed), ["gate_failed"]);

    fs::write(env.repo.join("flag-2"), "").unwrap();
    let passed = env.aspc(&[
        "repro",
        &id,
        "--shard",
        "2",
        "--report",
        env.path("r2.json").to_str().unwrap(),
    ]);
    assert_eq!(passed.status.code(), Some(0), "{}", stderr(&passed));
    let report = env.report("r2.json");
    assert_eq!(report["type"], "gate_result");
    assert_eq!(report["outcome"], "passed");
    let shards: Vec<_> = report["steps"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|step| step["shards"].as_array().unwrap().iter())
        .map(|shard| shard["shard"].as_u64().unwrap())
        .collect();
    assert_eq!(shards, [2]);
}

#[test]
fn repro_of_an_unknown_id_exits_64() {
    let env = Env::new("");
    let output = env.aspc(&["repro", "g-20990101T000000-0001", "--shard", "1"]);
    assert_eq!(output.status.code(), Some(64), "{}", stderr(&output));
    assert_eq!(error_codes(&output), ["unknown_id"]);
}

#[test]
fn repro_of_a_shard_the_gate_never_had_exits_64() {
    let env = Env::new("");
    env.declare(TWO_STEPS);
    let gate = env.aspc(&["gate", "--report", env.path("g.json").to_str().unwrap()]);
    assert_eq!(gate.status.code(), Some(0), "{}", stderr(&gate));
    let id = env.report("g.json")["id"].as_str().unwrap().to_owned();
    let output = env.aspc(&["repro", &id, "--shard", "9"]);
    assert_eq!(output.status.code(), Some(64), "{}", stderr(&output));
    assert_eq!(error_codes(&output), ["unknown_id"]);
}

#[test]
fn run_without_a_daemon_executes_directly_with_the_commands_status() {
    let env = Env::new("");
    let report = env.path("direct.json");
    let output = env.aspc(&[
        "run",
        "--report",
        report.to_str().unwrap(),
        "--",
        "sh",
        "-c",
        "printf direct; exit 7",
    ]);
    assert_eq!(output.status.code(), Some(7));
    let id = env.report("direct.json")["id"].as_str().unwrap().to_owned();
    assert_eq!(
        stderr(&output).lines().last(),
        Some(format!("aspc: {id} exited 7").as_str())
    );
    assert_eq!(stdout(&output), "direct");
    assert_eq!(
        error_codes(&output),
        Vec::<String>::new(),
        "{}",
        stderr(&output)
    );
    assert_eq!(
        stderr(&output)
            .lines()
            .filter(|line| line.contains("unmanaged"))
            .count(),
        1,
        "{}",
        stderr(&output)
    );
}

#[test]
fn an_unmanaged_run_refuses_an_impossible_thread_count() {
    let env = Env::new(concat!(
        "[cpu]\nheadroom_threads = 0\n",
        "[profiles.desk]\nmax_threads = 1\n",
        "[profiles.gaming]\nmax_threads = 1\n",
        "[profiles.server]\nmax_threads = 1\n",
    ));
    let output = env.aspc(&["run", "--threads", "2", "--", "printf", "ran"]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(64), "{err}");
    assert_eq!(error_codes(&output), ["usage"], "{err}");
    assert!(
        err.lines().any(|line| {
            line == "aspc: 2 threads can never be free here: this machine gives a job at most 1"
        }),
        "{err}"
    );
    assert_eq!(stdout(&output), "");

    let output = env.aspc(&["run", "--threads", "1", "--", "printf", "ran"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "ran");
}

#[test]
fn run_inside_a_job_executes_directly_without_a_note() {
    let env = Env::new("");
    let output = env
        .command(&["run", "--", "sh", "-c", "exit 0"])
        .env("AIRSPACE_JOB_ID", "j-1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(stderr(&output), "");
}

#[test]
fn run_inside_a_job_says_a_stated_size_sets_no_limit() {
    let env = Env::new("");
    let output = env
        .command(&["run", "--mem", "64MiB", "--", "sh", "-c", "exit 0"])
        .env("AIRSPACE_JOB_ID", "j-1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        stderr(&output),
        "aspc: nested in an airspace job, so --mem sets no limit of its own\n"
    );
}

#[test]
fn run_without_a_daemon_says_a_stated_size_is_not_applied() {
    let env = Env::new("");
    let output = env.aspc(&["run", "--mem", "64MiB", "--", "sh", "-c", "exit 0"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(
        stderr(&output).contains("unmanaged and without the --mem limit\n"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn unmanaged_runs_refuse_exact_limits() {
    let env = Env::new("");
    for (flag, value) in [("--cpus", "4"), ("--memory", "2GiB")] {
        let output = env.aspc(&["run", flag, value, "--", "printf", "must not run"]);
        assert_eq!(output.status.code(), Some(69), "{output:?}");
        assert_eq!(error_codes(&output), ["daemon_unreachable"]);
        assert!(
            stderr(&output).contains(&format!("cannot enforce {flag} without a daemon")),
            "{output:?}"
        );
        assert!(output.stdout.is_empty(), "{output:?}");
    }
}

#[test]
fn run_fallback_with_report_records_the_status() {
    let env = Env::new("");
    let report = env.path("run.json");
    let output = env.aspc(&[
        "run",
        "--report",
        report.to_str().unwrap(),
        "--",
        "sh",
        "-c",
        "exit 3",
    ]);
    assert_eq!(output.status.code(), Some(3));
    let report = env.report("run.json");
    assert_eq!(report["type"], "run_result");
    assert_eq!(report["proto"], 1);
    assert_eq!(report["outcome"], "failed");
    assert_eq!(report["exit_code"], 3);
    assert!(report["id"].as_str().unwrap().starts_with("r-"));
}

#[test]
fn run_no_fallback_exits_69() {
    let env = Env::new("");
    let output = env.aspc(&["run", "--no-fallback", "--", "sh", "-c", "printf ran"]);
    assert_eq!(output.status.code(), Some(69));
    assert_eq!(error_codes(&output), ["daemon_unreachable"]);
    assert_eq!(stdout(&output), "");
}

#[test]
fn run_of_a_missing_program_exits_127() {
    let env = Env::new("");
    let output = env
        .command(&["run", "--", "airspace-no-such-program"])
        .env("PATH", &env.repo)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(127));
    assert_eq!(error_codes(&output), ["not_found"]);
}

#[test]
fn run_rejects_a_bad_thread_range() {
    let env = Env::new("");
    let output = env.aspc(&["run", "--threads", "4..2", "--", "true"]);
    assert_eq!(output.status.code(), Some(64));
    assert_eq!(error_codes(&output), ["usage"]);
}

#[test]
fn attach_and_cancel_need_a_daemon() {
    let env = Env::new("");
    for args in [["attach", "g-1"], ["cancel", "g-1"]] {
        let output = env.aspc(&args);
        assert_eq!(output.status.code(), Some(69), "{args:?}");
        assert_eq!(error_codes(&output), ["daemon_unreachable"]);
    }
}

#[test]
fn check_prints_the_resolved_plan() {
    let env = Env::new("");
    env.declare(
        "version = 1\n[steps.build]\nrun = \"true\"\n\
         [steps.unit]\nrun = \"true {units}\"\nneeds = [\"build\"]\nunits = [\"units/*.t\"]\nshards = 2\n\
         [gates]\nunit = [\"unit\"]\n",
    );
    fs::create_dir(env.repo.join("units")).unwrap();
    for unit in ["a.t", "b.t"] {
        fs::write(env.repo.join("units").join(unit), "").unwrap();
    }
    let output = env.aspc(&["--json", "check"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["type"], "check");
    assert_eq!(doc["gates"][0]["gate"], "unit");
    let steps = doc["gates"][0]["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0]["step"], "build");
    assert_eq!(steps[1]["step"], "unit");
    assert_eq!(steps[1]["needs"], serde_json::json!(["build"]));
    let mut units: Vec<String> = steps[1]["shards"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|shard| shard["units"].as_array().unwrap().clone())
        .map(|unit| unit.as_str().unwrap().to_owned())
        .collect();
    units.sort();
    assert_eq!(units, ["units/a.t", "units/b.t"]);
    assert_eq!(steps[1]["shards"].as_array().unwrap().len(), 2);
}

#[test]
fn check_rejects_an_invalid_serial_lane() {
    let env = Env::new("");
    env.declare(TWO_STEPS);
    fs::write(env.repo.join("airspace.serial.toml"), "version = 2\n").unwrap();
    let output = env.aspc(&["check"]);
    assert_eq!(output.status.code(), Some(65), "{}", stderr(&output));
    assert_eq!(error_codes(&output), ["decl_invalid"]);
}

#[test]
fn doctor_without_a_daemon_fails_the_socket_check() {
    let env = Env::new("");
    env.declare(TWO_STEPS);
    let output = env.aspc(&["--json", "doctor"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(error_codes(&output), ["doctor_failed"]);
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["type"], "doctor");
    let checks = doc["checks"].as_array().unwrap();
    let check = |name: &str| checks.iter().find(|check| check["name"] == name).cloned();
    assert_eq!(check("socket").unwrap()["ok"], false);
    assert_eq!(check("repo-declaration").unwrap()["ok"], true);
    for name in [
        "versions",
        "state-dir",
        "psi",
        "meminfo",
        "enforcement",
        "machine-config",
    ] {
        assert!(check(name).is_some(), "{name} missing from {checks:?}");
    }
    assert_eq!(
        checks
            .iter()
            .filter(|check| check["name"] == "versions")
            .count(),
        1
    );
}

fn own_commit() -> String {
    let commit = airspace_build::COMMIT;
    match commit.split_once('-') {
        Some((hash, dirty)) => format!("{}-{dirty}", &hash[..8]),
        None => commit
            .get(..8)
            .filter(|_| commit != "unknown")
            .map_or_else(|| "commit unknown".into(), str::to_owned),
    }
}

#[test]
fn version_without_a_daemon_reports_the_client_and_protocol() {
    let env = Env::new("");
    let output = env.aspc(&["version", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        doc,
        serde_json::json!({"type": "version", "client_version": env!("CARGO_PKG_VERSION"), "proto": 1,
            "commit": airspace_build::COMMIT, "server_version": null, "server_commit": null,
            "server_pid": null, "repro_env_guard": null})
    );

    let output = env.aspc(&["version"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        format!(
            "aspc {} ({}) · protocol 1\ndaemon unreachable at {}\n",
            env!("CARGO_PKG_VERSION"),
            own_commit(),
            env.path("missing.sock").display()
        )
    );
}

#[test]
fn queue_and_why_answer_from_the_in_process_engine() {
    let env = Env::new("");
    let queue = env.aspc(&["--json", "queue"]);
    assert_eq!(queue.status.code(), Some(0), "{}", stderr(&queue));
    let doc: Value = serde_json::from_slice(&queue.stdout).unwrap();
    assert_eq!(doc, serde_json::json!({"type": "queue", "entries": []}));
    let why = env.aspc(&["why", "g-20990101T000000-0001"]);
    assert_eq!(why.status.code(), Some(64), "{}", stderr(&why));
    assert_eq!(error_codes(&why), ["unknown_id"]);
}

#[test]
fn status_human_lists_the_repos_serial_entries() {
    let env = Env::new("");
    env.declare(TWO_STEPS);
    fs::write(
        env.repo.join("airspace.serial.toml"),
        "version = 1\n[[serial]]\nstep = \"second\"\nunit = \"pkg/x\"\nreason = \"r\"\nsince = 2026-12-10\n",
    )
    .unwrap();
    let output = env.aspc(&["status"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("serial lane "), "{text}");
    assert!(text.contains("· 1 entries"), "{text}");
    assert!(text.contains("■ second pkg/x  since 2026-12-10"), "{text}");
    assert!(text.contains("· desk"), "{text}");
}

#[test]
fn setup_environment_is_delivered_without_a_disk_copy() {
    let env = Env::new("");
    env.declare("version = 1\n[resources.db]\nsetup = 'sh setup'\n[steps.unit]\nuses = ['db']\nrun = 'sh verify'\n[gates]\ndefault = ['unit']\n");
    fs::write(
        env.repo.join("setup"),
        "echo HOOK_TOKEN=hook-secret-824\necho TREE=maple-342\n",
    )
    .unwrap();
    fs::write(
        env.repo.join("verify"),
        "test \"$HOOK_TOKEN\" = hook-secret-824 && test \"$TREE\" = maple-342",
    )
    .unwrap();
    let output = env.aspc(&["gate"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    for entry in fs::read_dir(env.path("state/hooks")).unwrap() {
        let data = fs::read_to_string(entry.unwrap().path()).unwrap();
        assert!(!data.contains("hook-secret-824") && !data.contains("maple-342"));
    }
}

fn state_snapshot(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut contents = std::collections::BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            contents.extend(state_snapshot(&path));
            contents.insert(path, Vec::new());
        } else {
            let bytes = fs::read(&path).unwrap();
            contents.insert(path, bytes);
        }
    }
    contents
}

#[test]
fn no_local_never_reconciles_unfinished_work_or_edits_files() {
    let env = Env::new("[profile]\ndefault = 'quiet'\n[profiles.quiet]\nnew_work = 'hold-all'\n");
    env.declare(TWO_STEPS);
    let queued = env.aspc(&["gate", "--fail-fast"]);
    assert_eq!(queued.status.code(), Some(75));
    let state = env.path("state");
    let id = stdout(&queued);
    let id = id.trim();
    let ledger = fs::read_to_string(state.join("ledger.jsonl")).unwrap();
    assert!(ledger.contains("job_queued") && !ledger.contains("request_finished"));
    let saved = state_snapshot(&state);
    let config = fs::read(env.path("machine.toml")).unwrap();
    let commands: &[&[&str]] = &[
        &["status", "--json"],
        &["status"],
        &["status", "--line"],
        &["queue"],
        &["why", id],
        &["cancel", id],
        &["attach", id],
        &["doctor"],
        &["profile"],
        &["profile", "list"],
        &["profile", "show"],
        &["profile", "use", "desk"],
        &["serial", "list"],
        &[
            "serial", "add", "--step", "unit", "--unit", "one", "--reason", "test",
        ],
        &["serial", "remove", "--step", "unit", "--unit", "one"],
        &["serial", "dismiss", "--step", "unit", "--unit", "one"],
        &["serial", "prove", "--step", "unit", "--unit", "one"],
        &["config", "set", "profiles.quiet.max_threads", "2"],
        &["dashboard", "token", "--rotate"],
        &["hold", "starts"],
        &["release", "starts"],
        &["limit", id, "--threads", "1"],
        &["gate"],
        &["repro", id, "--shard", "1"],
        &["top", "--once"],
        &["version"],
    ];
    let run = env.aspc(&["run", "--no-local", "--", "touch", "unwanted"]);
    assert_eq!(run.status.code(), Some(69));
    assert!(!env.repo.join("unwanted").exists());
    assert_eq!(state_snapshot(&state), saved);
    for args in commands {
        let output = env.command(args).arg("--no-local").output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(69),
            "{args:?}: {}",
            stderr(&output)
        );
        assert_eq!(stdout(&output), "");
        assert_eq!(error_codes(&output), ["daemon_unreachable"]);
        assert!(stderr(&output).contains("--no-local") && stderr(&output).contains("no daemon"));
        assert_eq!(state_snapshot(&state), saved, "{args:?}");
    }
    assert_eq!(fs::read(env.path("machine.toml")).unwrap(), config);
    assert!(!env.repo.join("airspace.serial.toml").exists());
}

fn setup_fixture(script: &str) -> Env {
    let env = Env::new("");
    env.declare("version = 1\n[resources.db]\nsetup = 'sh setup'\n[steps.unit]\nuses = ['db']\nrun = 'sh verify'\n[gates]\ndefault = ['unit']\n");
    fs::write(env.repo.join("setup"), script).unwrap();
    fs::write(env.repo.join("verify"), "touch ran").unwrap();
    env
}

#[test]
fn setup_stderr_cannot_corrupt_exports() {
    let env = setup_fixture("echo TOKEN=private-732\nprintf 'progress\\377\\n' >&2\n");
    fs::write(env.repo.join("verify"), "test \"$TOKEN\" = private-732").unwrap();
    let output = env.aspc(&["gate"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(stderr(&output).contains("progress"));
    for data in state_snapshot(&env.path("state")).values() {
        assert!(!String::from_utf8_lossy(data).contains("private-732"));
    }
}

#[test]
fn invalid_setup_stdout_prevents_launch() {
    let env = setup_fixture("printf 'TOKEN=private-732\\377\\n'");
    let output = env.aspc(&["gate", "--json"]);
    assert_eq!(output.status.code(), Some(71), "{output:?}");
    assert!(!env.repo.join("ran").exists());
    assert!(stdout(&output).contains("unreadable"));
    assert!(!stdout(&output).contains("private-732"));
}

#[test]
fn rejected_env_does_not_echo_the_pair() {
    let output = Env::new("").aspc(&["gate", "--env", "=secret-735", "--", "true"]);
    assert_eq!(output.status.code(), Some(64));
    assert!(!stderr(&output).contains("secret-735"));
}

#[test]
fn reserved_setup_key_is_never_recorded_or_echoed() {
    let env = setup_fixture("echo AIRSPACE_PRIVATE_752=secret-736");
    let output = env.aspc(&["gate", "--json"]);
    assert_eq!(output.status.code(), Some(71));
    for data in state_snapshot(&env.path("state"))
        .values()
        .chain([&output.stdout, &output.stderr])
    {
        let text = String::from_utf8_lossy(data);
        assert!(!text.contains("AIRSPACE_PRIVATE_752") && !text.contains("secret-736"));
    }
}

#[test]
fn oversized_setup_stdout_fails_without_launching_the_shard() {
    let env = setup_fixture(
        "printf '#'; head -c 1048576 /dev/zero | tr '\\000' x; printf '\\nTOKEN=private-732\\n'",
    );
    let output = env.aspc(&["gate", "--json"]);
    assert_eq!(output.status.code(), Some(71), "{output:?}");
    assert!(!env.repo.join("ran").exists());
    assert!(stdout(&output).contains("setup stdout exceeds"));
    assert!(!stdout(&output).contains("private-732"));
}

fn files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .map(|path| (path.clone(), fs::read(path).unwrap()))
        .collect();
    found.sort();
    found
}

#[test]
fn a_repro_without_a_daemon_says_when_the_files_of_the_run_are_gone() {
    let env = Env::new("[queue]\nresult_retention = '0s'\n");
    env.declare(TWO_STEPS);
    let output = env.aspc(&["gate", "--report", env.path("r.json").to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let id = env.report("r.json")["id"].as_str().unwrap().to_owned();
    fs::remove_dir_all(env.path("state/runs").join(&id)).unwrap();
    let repro = env.aspc(&["repro", &id, "--shard", "1"]);
    assert_eq!(repro.status.code(), Some(64), "{}", stderr(&repro));
    assert!(
        stderr(&repro).contains(&format!("the files of {id} are gone")),
        "{}",
        stderr(&repro)
    );
}

#[test]
fn a_run_on_a_folder_claimed_in_this_boot_waits_before_it_runs_directly() {
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let claimed = format!(
        r#"{{"pid":1,"boot_id":"{}","starttime":2,"version":"0","unit":"airspace.service"}}"#,
        boot_id.trim()
    );
    for owner in [claimed.as_str(), "{torn"] {
        let env = Env::new("[queue]\nclient_grace = '1s'\n");
        fs::create_dir(env.path("state")).unwrap();
        fs::write(env.path("state/daemon.json"), owner).unwrap();
        let started = Instant::now();
        let run = env.aspc(&["run", "--", "printf", "direct"]);
        assert!(started.elapsed() >= Duration::from_secs(1), "{owner}");
        assert_eq!(run.status.code(), Some(0), "{}", stderr(&run));
        assert_eq!(stdout(&run), "direct");
        assert_eq!(stderr(&run).matches("waiting up to 1 s").count(), 1);

        let refused = env.aspc(&["run", "--no-fallback", "--", "touch", "unwanted"]);
        assert_eq!(refused.status.code(), Some(69), "{}", stderr(&refused));
        assert!(!env.repo.join("unwanted").exists());
    }
}

#[test]
fn a_folder_a_daemon_owns_is_refused_instead_of_opened() {
    let env = Env::new("");
    env.declare(TWO_STEPS);
    let state = env.path("state");
    fs::create_dir(&state).unwrap();
    fs::write(
        state.join("daemon.json"),
        r#"{"pid":1,"boot_id":"b","starttime":2,"version":"0","unit":"airspace.service"}"#,
    )
    .unwrap();
    fs::write(state.join("ledger.jsonl"), "{torn").unwrap();
    let before = files(&state);
    let message = format!(
        "the airspace daemon owns {} and is not answering; start it with: systemctl --user start airspace.service",
        state.display()
    );

    for args in [
        &["status"][..],
        &["queue"],
        &["why", "g-20990101T000000-0001"],
        &["gate"],
        &["repro", "g-20990101T000000-0001", "--shard", "1"],
        &["serial", "prove", "--step", "first", "--unit", "x"],
    ] {
        let output = env.aspc(args);
        assert_eq!(
            output.status.code(),
            Some(69),
            "{args:?}: {}",
            stderr(&output)
        );
        assert_eq!(stdout(&output), "", "{args:?}");
        assert_eq!(
            stderr(&output),
            format!("aspc: {message}\nERROR_CODE=daemon_owned\n"),
            "{args:?}"
        );
        assert_eq!(files(&state), before, "{args:?}");
    }

    let run = env.aspc(&["run", "--", "sh", "-c", "printf direct; exit 7"]);
    assert_eq!(run.status.code(), Some(7), "{}", stderr(&run));
    assert_eq!(stdout(&run), "direct");
    assert_eq!(files(&state), before);

    let doctor = env.aspc(&["--json", "doctor"]);
    assert_eq!(doctor.status.code(), Some(1), "{}", stderr(&doctor));
    assert_eq!(error_codes(&doctor), ["doctor_failed"]);
    let doc: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let checks = doc["checks"].as_array().unwrap();
    let names: Vec<_> = checks.iter().map(|check| &check["name"]).collect();
    assert_eq!(
        names,
        [
            "socket",
            "versions",
            "state-dir",
            "systemd-oomd",
            "systemd",
            "lingering",
            "stored environments",
            "repo-declaration"
        ]
    );
    let failed: Vec<_> = checks
        .iter()
        .filter(|check| check["ok"] == false)
        .map(|check| &check["name"])
        .collect();
    assert_eq!(failed, ["socket", "state-dir"]);
    assert_eq!(checks[2]["detail"], message.as_str());
    assert_eq!(files(&state), before);
}

#[test]
fn a_fallback_gate_gives_its_jobs_the_callers_variables_and_stores_none_of_them() {
    let env = Env::new("[client]\npass_env = ['CALLER_MARK', 'CALLER_UNSET']\n");
    env.declare(
        r#"version = 1
[steps.unit]
run = 'printf "%s|%s|%s|%s" "$HOME" "$PATH" "$CALLER_MARK" "${{CALLER_UNSET-unset}}" > ../seen'
[gates]
default = ['unit']
"#,
    );
    let home = "/nonexistent/fallback-home-417";
    let path = "/usr/bin:/bin:/nonexistent/fallback-path-417";
    let mark = "fallback-mark-417";
    let output = env
        .command(&["gate"])
        .env("HOME", home)
        .env("PATH", path)
        .env("CALLER_MARK", mark)
        .env_remove("CALLER_UNSET")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        fs::read_to_string(env.path("seen")).unwrap(),
        format!("{home}|{path}|{mark}|unset")
    );
    let stored = every_file(&env.path("state"));
    assert!(!stored.is_empty(), "nothing was stored");
    for (file, bytes) in stored {
        for value in [mark, "fallback-home-417", "fallback-path-417"] {
            assert!(
                !bytes
                    .windows(value.len())
                    .any(|window| window == value.as_bytes()),
                "{value} in {}",
                file.display()
            );
        }
    }
}

fn every_file(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            found.extend(every_file(&entry.path()));
        } else if kind.is_file() {
            found.push((entry.path(), fs::read(entry.path()).unwrap()));
        }
    }
    found
}

#[test]
fn go_units_are_refused_when_go_is_not_in_the_callers_path() {
    let env = Env::new("");
    env.declare(
        "version = 1\n[steps.unit]\nrun = 't {units}'\nunits = ['go:./...']\n[gates]\ndefault = ['unit']\n",
    );
    let bare = env.path("bare");
    fs::create_dir(&bare).unwrap();
    let output = env.command(&["gate"]).env("PATH", &bare).output().unwrap();
    assert_eq!(output.status.code(), Some(65), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("go was not found in your PATH"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn run_refuses_the_gate_folder_placeholder_and_starts_nothing() {
    let env = Env::new("");
    let output = env.aspc(&["run", "--", "touch", "../ran", "{gatedir}"]);
    assert_eq!(output.status.code(), Some(64), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("{gatedir} is only available to gate steps"),
        "{}",
        stderr(&output)
    );
    assert!(!env.path("ran").exists());
}
