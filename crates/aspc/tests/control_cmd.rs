use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead as _, BufReader};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use airspace_proto::{Message, read_line, write_line};
use jiff::{SignedDuration, Timestamp};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use serde_json::{Value, json};

const KEY: &str = "profiles.gaming.max_threads";
const CONFIG: &str = "# machine\n[cpu]\nheadroom_threads = 0\n[enforcement]\nmode = 'advisory'\nconflicts = []\n[profiles.gaming] # gaming\n# maximum\nmax_threads = 8 # threads\n";

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn path(&self, name: impl AsRef<Path>) -> PathBuf {
        self.0.path().join(name)
    }

    fn command(&self, bin: impl AsRef<Path>, args: &[&str]) -> Command {
        let mut command = Command::new(bin.as_ref());
        command
            .args(args)
            .current_dir(self.0.path())
            .env("AIRSPACE_CONFIG", self.path("machine.toml"))
            .env("AIRSPACE_STATE_DIR", self.path("state"))
            .env("AIRSPACE_SOCKET", self.path("aspc.sock"))
            .env("NO_COLOR", "1")
            .env_remove("AIRSPACE_JOB_ID");
        command
    }

    fn aspc(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_aspc"), args)
            .output()
            .unwrap()
    }

    fn status(&self) -> Value {
        let output = self.aspc(&["status", "--json"]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn daemon(&self) -> Daemon {
        let path = Path::new(env!("CARGO_BIN_EXE_aspc")).with_file_name("airspaced");
        assert!(
            path.is_file(),
            "missing {}; run cargo build -p airspaced",
            path.display()
        );
        let log = fs::File::create(self.path("daemon.log")).unwrap();
        let mut daemon = Daemon(self.command(path, &[]).stderr(log).spawn().unwrap());
        let started = Instant::now();
        while UnixStream::connect(self.path("aspc.sock")).is_err() {
            assert!(
                daemon.0.try_wait().unwrap().is_none()
                    && started.elapsed() < Duration::from_secs(5),
                "{}",
                fs::read_to_string(self.path("daemon.log")).unwrap()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        daemon
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn applied(output: &Output, detail: &str) {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stdout, b"");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!("aspc: {detail}\n")
    );
}

fn error(output: &Output, code: i32, slug: &str) -> String {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr.clone()).unwrap();
    let codes: Vec<_> = stderr
        .lines()
        .filter_map(|line| line.strip_prefix("ERROR_CODE="))
        .collect();
    assert_eq!(codes, [slug]);
    stderr
}

#[test]
fn daemon_holds_jobs_releases_them_and_refuses_a_finished_gate_limit() {
    let fixture = Fixture::new();
    fs::write(fixture.path("machine.toml"), CONFIG).unwrap();
    fs::write(
        fixture.path("airspace.toml"),
        "version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n",
    )
    .unwrap();
    let _daemon = fixture.daemon();

    applied(&fixture.aspc(&["hold", "starts"]), "starts held");
    assert_eq!(
        fixture.status()["holds"],
        json!({"starts":{"until":null},"threads":[]})
    );
    let gate = fixture.aspc(&["gate", "--fail-fast"]);
    assert_eq!(gate.status.code(), Some(75), "{gate:?}");
    let id = String::from_utf8(gate.stdout).unwrap();
    let id = id.trim();
    let held = fixture.status();
    assert_eq!(held["running"], json!([]));
    let queued = held["queued"].as_array().unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0]["id"], id);
    assert_eq!(queued[0]["reason"], "hold");
    applied(&fixture.aspc(&["release", "starts"]), "starts released");
    assert_eq!(
        fixture.status()["holds"],
        json!({"starts":null,"threads":[]})
    );
    let attached = fixture.aspc(&["attach", id]);
    assert_eq!(attached.status.code(), Some(0), "{attached:?}");
    error(
        &fixture.aspc(&["limit", id, "--threads", "2"]),
        1,
        "too_late",
    );

    let before = fixture.status();
    let earliest = Timestamp::now() + SignedDuration::from_hours(1);
    applied(
        &fixture.aspc(&["hold", "threads", "4", "--purpose", "build", "--for", "1h"]),
        "held 4 threads for build",
    );
    let after = fixture.status();
    let latest = Timestamp::now() + SignedDuration::from_hours(1);
    let threads = after["holds"]["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 1);
    let until = threads[0]["until"].as_str().unwrap();
    assert_eq!(
        after["holds"],
        json!({"starts":null,"threads":[
            {"purpose":"build","threads":4,"until":until}
        ]})
    );
    let end: Timestamp = until.parse().unwrap();
    assert!(
        (earliest - SignedDuration::from_secs(1)..=latest).contains(&end),
        "{end}"
    );
    let free_after = after["free_threads"].as_u64().unwrap();
    if before["sampled_at"] == after["sampled_at"] {
        assert_eq!(
            free_after,
            before["free_threads"].as_u64().unwrap().saturating_sub(4)
        );
    } else {
        // Use the same sample when host load changes between the two requests.
        let idle = after["host"]["threads"].as_f64().unwrap()
            - after["host"]["busy_threads"].as_f64().unwrap();
        assert_eq!(
            f64::from(u32::try_from(free_after).unwrap()),
            (idle.floor() - 4.0).max(0.0)
        );
    }
    let until = "2099-01-02T03:04:05Z";
    applied(
        &fixture.aspc(&[
            "hold",
            "threads",
            "2",
            "--purpose",
            "build",
            "--until",
            until,
        ]),
        "held 2 threads for build",
    );
    assert_eq!(
        fixture.status()["holds"],
        json!({"starts":null,"threads":[{"purpose":"build","threads":2,"until":until}]})
    );
    applied(
        &fixture.aspc(&["release", "threads", "build"]),
        "released build",
    );
    assert_eq!(
        fixture.status()["holds"],
        json!({"starts":null,"threads":[]})
    );

    config_round_trip(&fixture, "machine configuration updated");
    token_round_trip(&fixture, "dashboard token ready", "dashboard token rotated");
}

fn config_round_trip(fixture: &Fixture, detail: &str) {
    applied(&fixture.aspc(&["config", "set", KEY, "12"]), detail);
    let edited = CONFIG.replace("max_threads = 8", "max_threads = 12");
    assert_eq!(
        fs::read_to_string(fixture.path("machine.toml")).unwrap(),
        edited
    );
    let invalid = error(
        &fixture.aspc(&["config", "set", KEY, "-1"]),
        65,
        "decl_invalid",
    );
    assert!(invalid.contains(KEY), "{invalid}");
    assert_eq!(
        fs::read_to_string(fixture.path("machine.toml")).unwrap(),
        edited
    );
}

fn token_round_trip(fixture: &Fixture, first_detail: &str, rotate_detail: &str) {
    let read = |rotate| {
        let mut args = vec!["dashboard", "token", "--json"];
        if rotate {
            args.push("--rotate");
        }
        let output = fixture.aspc(&args);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let token = stdout.strip_suffix('\n').unwrap();
        assert_eq!(token.len(), 64);
        assert!(
            token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        let detail = if rotate { rotate_detail } else { first_detail };
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("aspc: {detail}\n")
        );
        token.to_owned()
    };
    let token = read(false);
    assert_eq!(read(false), token);
    let rotated = read(true);
    assert_ne!(rotated, token);
    assert_eq!(read(false), rotated);
    let path = fixture.path("state/dashboard.token");
    assert_eq!(fs::read_to_string(&path).unwrap(), rotated);
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn offline_config_and_token_are_direct_and_preserve_the_files() {
    let fixture = Fixture::new();
    fs::write(fixture.path("machine.toml"), CONFIG).unwrap();
    config_round_trip(&fixture, "no daemon; machine configuration updated");
    token_round_trip(
        &fixture,
        "no daemon; dashboard token ready",
        "no daemon; dashboard token rotated",
    );
    assert!(!fixture.path("state/engine.lock").exists());
    let old = fs::metadata(fixture.path("machine.toml")).unwrap();
    applied(
        &fixture.aspc(&["config", "set", KEY, "13"]),
        "no daemon; machine configuration updated",
    );
    assert_ne!(
        old.ino(),
        fs::metadata(fixture.path("machine.toml")).unwrap().ino()
    );
}

#[test]
fn offline_config_creates_a_missing_file_and_rejects_malformed_edits() {
    let fixture = Fixture::new();
    applied(
        &fixture.aspc(&["config", "set", KEY, "12"]),
        "no daemon; machine configuration updated",
    );
    let path = fixture.path("machine.toml");
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "[profiles.gaming]\nmax_threads = 12\n"
    );
    for (key, value) in [("profiles..max_threads", "12"), (KEY, ""), (KEY, "[")] {
        let original = fs::read(&path).unwrap();
        let stderr = error(
            &fixture.aspc(&["config", "set", key, value]),
            65,
            "decl_invalid",
        );
        assert!(stderr.contains(key), "{stderr}");
        assert_eq!(fs::read(&path).unwrap(), original);
    }
    fs::write(&path, "[profiles.").unwrap();
    let stderr = error(
        &fixture.aspc(&["config", "set", KEY, "12"]),
        65,
        "decl_invalid",
    );
    assert!(stderr.contains(KEY), "{stderr}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "[profiles.");
}

#[test]
fn a_timed_custom_profile_uses_the_active_profile_as_its_base() {
    let fixture = Fixture::new();
    fs::write(fixture.path("machine.toml"), CONFIG).unwrap();
    let _daemon = fixture.daemon();
    let output = fixture.aspc(&["profile", "use", "gaming"]);
    assert!(output.status.success(), "{output:?}");
    let status = fixture.status();
    let cpus = (status["host"]["threads"].as_f64().unwrap() / 2.0).max(1.0);
    let earliest = Timestamp::now() + SignedDuration::from_hours(2);
    let output = fixture.aspc(&[
        "profile", "use", "--cpu", "50%", "--memory", "16GiB", "--for", "2h",
    ]);
    let latest = Timestamp::now() + SignedDuration::from_hours(2);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let status = fixture.status();
    let until = status["profile"]["until"].as_str().unwrap();
    let end: Timestamp = until.parse().unwrap();
    assert!((earliest - SignedDuration::from_secs(1)..=latest).contains(&end));
    assert_eq!(status["profile"]["name"], "custom");
    assert_eq!(status["facts"]["profile"]["cpu"], cpus);
    assert_eq!(status["facts"]["profile"]["memory_bytes"], 16_u64 << 30);
    assert_eq!(status["facts"]["profile"]["new_work"], "hold-heavy");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains(&format!("custom · active until {until}")),
        "{text}"
    );
    assert!(text.contains(&format!("50% ({cpus} CPUs)")), "{text}");
    assert!(text.contains("16GiB"), "{text}");

    let output = fixture.aspc(&["profile", "use", "--memory", "auto"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let status = fixture.status();
    assert_eq!(status["facts"]["profile"]["cpu"], cpus);
    assert_eq!(status["facts"]["profile"]["new_work"], "hold-heavy");
    assert_eq!(
        status["facts"]["profile"]["memory_bytes"],
        status["host"]["mem_total"].as_u64().unwrap() - status["margin_bytes"].as_u64().unwrap()
    );
}

#[test]
fn config_sets_a_profile_cpu_percentage() {
    let fixture = Fixture::new();
    applied(
        &fixture.aspc(&["config", "set", "profiles.gaming.cpu", "30%"]),
        "no daemon; machine configuration updated",
    );
    assert_eq!(
        fs::read_to_string(fixture.path("machine.toml")).unwrap(),
        "[profiles.gaming]\ncpu = \"30%\"\n"
    );
}

#[test]
fn offline_live_controls_refuse_without_creating_state() {
    let fixture = Fixture::new();
    for args in [
        &["hold", "starts"][..],
        &["hold", "threads", "4", "--purpose", "build", "--for", "1h"],
        &["release", "starts"],
        &["release", "threads", "build"],
        &["limit", "g-1", "--threads", "none"],
    ] {
        error(&fixture.aspc(args), 69, "daemon_unreachable");
    }
    assert!(!fixture.path("state").exists());
}

#[test]
fn bad_control_arguments_are_usage_errors() {
    let fixture = Fixture::new();
    for args in [
        &["hold", "threads", "4", "--for", "1h"][..],
        &["hold", "threads", "4", "--purpose", "build"],
        &[
            "hold",
            "threads",
            "4",
            "--purpose",
            "build",
            "--for",
            "1h",
            "--until",
            "12:00",
        ],
        &["hold", "starts", "--for", "1h", "--until", "12:00"],
        &["hold", "starts", "--for", "garbage"],
        &["hold", "starts", "--for=-1h"],
        &["hold", "starts", "--until", "24:00"],
        &["hold", "starts", "--until", "2000-01-01T00:00:00Z"],
        &["hold", "threads", "0", "--purpose", "build", "--for", "1h"],
        &["hold", "threads", "-1", "--purpose", "build", "--for", "1h"],
        &[
            "hold",
            "threads",
            "4294967296",
            "--purpose",
            "build",
            "--for",
            "1h",
        ],
        &["hold", "threads", "1", "--purpose", "", "--for", "1h"],
        &["release", "threads"],
        &["release", "threads", ""],
        &["limit", "g-1"],
        &["limit", "g-1", "--threads", "x"],
        &["limit", "g-1", "--threads=-1"],
        &["limit", "g-1", "--threads", "4294967296"],
        &["config", "set", KEY],
        &["dashboard", "token", "--rotate", "extra"],
    ] {
        error(&fixture.aspc(args), 64, "usage");
    }
}

#[test]
fn controls_send_exact_wire_requests_and_use_the_applied_detail() {
    let until = "2099-01-02T04:04:05+01:00";
    let cases = [
        (
            &["hold", "starts", "--for", "0s"][..],
            json!({"type":"hold_starts","for_ms":0,"until":null}),
        ),
        (
            &["hold", "starts", "--until", until][..],
            json!({"type":"hold_starts","for_ms":null,"until":"2099-01-02T03:04:05Z"}),
        ),
        (
            &[
                "hold",
                "threads",
                "4294967295",
                "--purpose",
                "tests",
                "--until",
                until,
            ][..],
            json!({"type":"hold_threads","threads":4_294_967_295_u32,"purpose":"tests","for_ms":null,"until":"2099-01-02T03:04:05Z"}),
        ),
        (
            &["release", "threads", "tests"][..],
            json!({"type":"release_threads","purpose":"tests"}),
        ),
        (
            &["limit", "g-7", "--threads", "4294967295"][..],
            json!({"type":"limit","id":"g-7","threads":4_294_967_295_u32}),
        ),
        (
            &["limit", "g-7", "--threads", "0"][..],
            json!({"type":"limit","id":"g-7","threads":0}),
        ),
        (
            &["limit", "g-7", "--threads", "none"][..],
            json!({"type":"limit","id":"g-7","threads":null}),
        ),
        (
            &["hold", "starts", "--for", "0s", "--reason", "testing"][..],
            beside(json!({"type":"hold_starts","for_ms":0,"until":null})),
        ),
        (
            &[
                "hold",
                "threads",
                "2",
                "--purpose",
                "tests",
                "--until",
                until,
                "--reason",
                "testing",
            ][..],
            beside(
                json!({"type":"hold_threads","threads":2,"purpose":"tests","for_ms":null,"until":"2099-01-02T03:04:05Z"}),
            ),
        ),
        (
            &["release", "starts", "--reason", "testing"][..],
            beside(json!({"type":"release_starts"})),
        ),
        (
            &["release", "threads", "tests", "--reason", "testing"][..],
            beside(json!({"type":"release_threads","purpose":"tests"})),
        ),
        (
            &["limit", "g-7", "--threads", "3", "--reason", "testing"][..],
            beside(json!({"type":"limit","id":"g-7","threads":3})),
        ),
        (
            &["profile", "use", "gaming", "--reason", "testing"][..],
            beside(json!({"type":"profile_use","name":"gaming","for_ms":null,"until":null})),
        ),
        (
            &["cancel", "g-7", "--reason", "testing"][..],
            beside(json!({"type":"cancel","id":"g-7"})),
        ),
    ];
    let fixture = Fixture::new();
    let listener = UnixListener::bind(fixture.path("aspc.sock")).unwrap();
    for (args, request) in cases {
        answers_one_control(&fixture, &listener, args, &request);
    }
}

/// Runs `aspc` against a daemon that offers `reason` and expects exactly `request`.
fn answers_one_control(fixture: &Fixture, listener: &UnixListener, args: &[&str], request: &Value) {
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let timeout = Timespec { tv_sec: 2, tv_nsec: 0 };
            assert_eq!(poll(&mut [PollFd::new(listener, PollFlags::IN)], Some(&timeout)).unwrap(), 1,
                "aspc did not connect to the control socket");
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let hello = read_line(&mut reader).unwrap().unwrap();
            assert_eq!(serde_json::to_value(hello).unwrap(),
                json!({"type":"hello","proto":1,"client":"aspc","client_version":env!("CARGO_PKG_VERSION")}));
            send(&mut stream, json!({"type":"hello","proto":1,"min_proto":1,"submission_tokens":true,"submission_fingerprints":true,"pid":1,
                "server_version":env!("CARGO_PKG_VERSION"),"server":{"options":["reason"]}}));
            let mut received = String::new();
            reader.read_line(&mut received).unwrap();
            assert_eq!(&serde_json::from_str::<Value>(&received).unwrap(), request);
            let op = request.get("request").unwrap_or(request)["type"].clone();
            send(&mut stream, json!({"type":"applied","op":op,"detail":"wire detail"}));
        });
        let output = fixture.aspc(args);
        if matches!(args[0], "cancel" | "profile") {
            assert_eq!(output.status.code(), Some(0), "{output:?}");
            assert_eq!(
                (output.stdout.as_slice(), output.stderr.as_slice()),
                (&b"wire detail\n"[..], &b""[..])
            );
        } else {
            applied(&output, "wire detail");
        }
    });
}

fn beside(request: Value) -> Value {
    let mut frame = json!({"type":"with_options","options":{"reason":"testing"}});
    frame["request"] = request;
    frame
}

fn send(stream: &mut UnixStream, value: Value) {
    let message: Message = serde_json::from_value(value).unwrap();
    write_line(stream, &message).unwrap();
}

#[test]
fn offline_file_errors_use_their_exit_codes() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.path("machine.toml")).unwrap();
    let stderr = error(
        &fixture.aspc(&["config", "set", KEY, "12"]),
        65,
        "decl_invalid",
    );
    assert!(stderr.contains(KEY), "{stderr}");
    assert!(fixture.path("machine.toml").is_dir());
    fs::remove_dir(fixture.path("machine.toml")).unwrap();
    fs::create_dir(fixture.path("state")).unwrap();
    fs::write(fixture.path("state/dashboard.token"), "corrupt").unwrap();
    let stderr = error(&fixture.aspc(&["dashboard", "token"]), 70, "internal");
    assert!(stderr.contains("invalid dashboard token file"), "{stderr}");
    assert_eq!(
        fs::read_to_string(fixture.path("state/dashboard.token")).unwrap(),
        "corrupt"
    );
}

#[test]
fn concurrent_offline_token_mint_publishes_one_value() {
    let fixture = Fixture::new();
    let mut command = fixture.command(env!("CARGO_BIN_EXE_aspc"), &["dashboard", "token"]);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let first = command.spawn().unwrap();
    let second = command.output().unwrap();
    let first = first.wait_with_output().unwrap();
    assert_eq!(first.status.code(), Some(0), "{first:?}");
    assert_eq!(second.status.code(), Some(0), "{second:?}");
    assert_eq!(first.stdout, second.stdout);
    assert_eq!(first.stdout.len(), 65);
}

#[test]
fn offline_concurrent_config_edits_keep_both_keys_and_comments() {
    let fixture = Fixture::new();
    fs::write(fixture.path("machine.toml"), CONFIG).unwrap();
    let first = fixture
        .command(env!("CARGO_BIN_EXE_aspc"), &["config", "set", KEY, "12"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let second = fixture.aspc(&["config", "set", "profiles.gaming.new_work", "hold-heavy"]);
    applied(
        &first.wait_with_output().unwrap(),
        "no daemon; machine configuration updated",
    );
    applied(&second, "no daemon; machine configuration updated");
    let expected =
        CONFIG.replace("max_threads = 8", "max_threads = 12") + "new_work = \"hold-heavy\"\n";
    assert_eq!(
        fs::read_to_string(fixture.path("machine.toml")).unwrap(),
        expected
    );
}

fn submission_fixture() -> (Fixture, Daemon) {
    let fixture = Fixture::new();
    fs::write(fixture.path("machine.toml"), CONFIG).unwrap();
    let daemon = fixture.daemon();
    (fixture, daemon)
}

#[test]
fn nested_submission_token_bypasses_the_queue() {
    let (fixture, _daemon) = submission_fixture();
    applied(&fixture.aspc(&["hold", "starts"]), "starts held");
    let output = fixture
        .command(
            env!("CARGO_BIN_EXE_aspc"),
            &[
                "run",
                "--submission-token",
                "nested",
                "--fail-fast",
                "--",
                "printf",
                "nested",
            ],
        )
        .env("AIRSPACE_JOB_ID", "outer")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stdout, b"nested");
    assert_eq!(fixture.status()["queued"], json!([]));
}

#[test]
fn submission_token_rejects_changed_command_kind_id_or_environment() {
    let (fixture, daemon) = submission_fixture();
    let original = ["run", "--submission-token", "same", "--", "true"];
    assert!(fixture.aspc(&original).status.success());
    for args in [
        &["run", "--submission-token", "same", "--", "false"][..],
        &["gate", "--submission-token", "same", "--", "true"],
        &[
            "run",
            "--submission-token",
            "same",
            "--id",
            "r-other",
            "--",
            "true",
        ],
    ] {
        error(&fixture.aspc(args), 64, "submission_conflict");
    }
    drop(daemon);
    let _daemon = fixture.daemon();
    assert!(fixture.aspc(&original).status.success());
    let changed = fixture
        .command(env!("CARGO_BIN_EXE_aspc"), &original)
        .env("TEST_SUBMISSION_MARKER", "different")
        .output()
        .unwrap();
    error(&changed, 64, "submission_conflict");
}

#[test]
fn submission_token_attach_leaves_run_stdout_to_the_command() {
    let (fixture, _daemon) = submission_fixture();
    applied(&fixture.aspc(&["hold", "starts"]), "starts held");
    let run = fixture.aspc(&[
        "run",
        "--submission-token",
        "output",
        "--fail-fast",
        "--",
        "printf",
        "payload",
    ]);
    assert_eq!(run.status.code(), Some(75), "{run:?}");
    applied(&fixture.aspc(&["release", "starts"]), "starts released");
    // The second attach starts after the job has ended and still reads its log from the start.
    for _ in 0..2 {
        let output = fixture.aspc(&["attach", "--json", "--submission-token", "output"]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "payload");
    }
}

#[test]
fn submission_planning_failure_leaves_the_report_untouched() {
    let (fixture, _daemon) = submission_fixture();
    fs::write(fixture.path("state/runs"), "blocked").unwrap();
    fs::write(fixture.path("report"), "original").unwrap();
    let output = fixture.aspc(&["gate", "--report", "report", "--", "true"]);
    let stderr = error(&output, 70, "internal");
    assert!(!stderr.contains("SUBMISSION_TOKEN="));
    assert_eq!(
        fs::read_to_string(fixture.path("report")).unwrap(),
        "original"
    );
}

#[test]
fn submission_retry_preserves_fail_fast_while_held() {
    let (fixture, _daemon) = submission_fixture();
    assert!(
        fixture
            .aspc(&["hold", "starts", "--for", "2s"])
            .status
            .success()
    );
    for verb in ["run", "gate"] {
        let args = [
            verb,
            "--submission-token",
            verb,
            "--fail-fast",
            "--",
            "true",
        ];
        let first = fixture.aspc(&args);
        assert_eq!(first.status.code(), Some(75), "{first:?}");
        let retry = fixture.aspc(&args);
        assert_eq!(retry.status.code(), Some(75), "{retry:?}");
        assert_eq!(retry.stdout, first.stdout);
    }
    assert_eq!(fixture.status()["queued"].as_array().unwrap().len(), 2);
}

#[test]
fn submission_attach_keeps_the_untracked_lint_verdict() {
    let (fixture, daemon) = lint_fixture();
    fs::write(
        fixture.path("server_test.go"),
        "package x\nfunc TestX() { net.Listen(\"tcp\", \":8080\") }\n",
    )
    .unwrap();

    let gate = fixture.aspc(&[
        "gate",
        "--base",
        "HEAD",
        "--submission-token",
        "lint",
        "--report",
        "first",
    ]);
    error(&gate, 1, "lint_failed");
    fs::remove_file(fixture.path("server_test.go")).unwrap();
    drop(daemon);
    let _daemon = fixture.daemon();
    fs::write(fixture.path("server_test.go"), [0xff]).unwrap();
    let retry = fixture.aspc(&["gate", "--base", "HEAD", "--submission-token", "lint"]);
    error(&retry, 1, "lint_failed");
    let fresh = fixture.aspc(&["gate", "--base", "HEAD", "--submission-token", "fresh"]);
    error(&fresh, 70, "lint_unknown");
    let attach = fixture.aspc(&[
        "attach",
        "--submission-token",
        "lint",
        "--report",
        "attached",
    ]);
    error(&attach, 1, "lint_failed");
    let report =
        |name| serde_json::from_slice::<Value>(&fs::read(fixture.path(name)).unwrap()).unwrap();
    assert_eq!(report("first")["lint"][0]["rule"], "fixed-port");
    assert_eq!(report("attached"), report("first"));
}

fn lint_fixture() -> (Fixture, Daemon) {
    let (fixture, daemon) = submission_fixture();
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "--allow-empty",
            "-qm",
            "base",
        ],
    ] {
        assert!(fixture.command("git", args).status().unwrap().success());
    }
    fs::write(fixture.path("airspace.toml"), "version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n[lint]\ngate = 'fail'\n").unwrap();
    (fixture, daemon)
}

#[test]
fn untracked_fifo_symlink_cannot_block_the_engine() {
    let (fixture, _daemon) = lint_fixture();
    assert!(
        fixture
            .command("mkfifo", &["pipe"])
            .status()
            .unwrap()
            .success()
    );
    symlink("pipe", fixture.path("pipe_test.go")).unwrap();
    let bounded = |args: &[&str]| {
        fixture
            .command(
                "timeout",
                &[
                    "--foreground",
                    "--signal=KILL",
                    "5s",
                    env!("CARGO_BIN_EXE_aspc"),
                ],
            )
            .args(args)
            .output()
            .unwrap()
    };
    let gate = bounded(&["gate", "--base", "HEAD"]);
    let status = bounded(&["status", "--json"]);
    assert!(status.status.success(), "{status:?}");
    error(&gate, 70, "lint_unknown");
}

#[test]
fn untracked_non_utf8_test_path_is_linted() {
    let (fixture, _daemon) = lint_fixture();
    fs::write(
        fixture.path(OsStr::from_bytes(b"server-\xff_test.go")),
        "package x\nfunc TestX() { net.Listen(\"tcp\", \":8080\") }\n",
    )
    .unwrap();
    let gate = fixture.aspc(&["gate", "--base", "HEAD", "--report", "report"]);
    error(&gate, 1, "lint_failed");
    let report: Value = serde_json::from_slice(&fs::read(fixture.path("report")).unwrap()).unwrap();
    assert_eq!(report["lint"][0]["rule"], "fixed-port");
    assert_eq!(report["steps"], json!([]));
}

#[test]
fn attach_refuses_a_pass_without_a_recorded_untracked_lint_verdict() {
    let (fixture, daemon) = lint_fixture();
    let gate = fixture.aspc(&[
        "gate",
        "--base",
        "HEAD",
        "--submission-token",
        "legacy",
        "--report",
        "report",
    ]);
    assert!(gate.status.success(), "{gate:?}");
    drop(daemon);
    let report: Value = serde_json::from_slice(&fs::read(fixture.path("report")).unwrap()).unwrap();
    let id = report["id"].as_str().unwrap();
    let path = fixture.path("state/runs").join(id).join("plan.json");
    let mut plan: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    plan.as_object_mut().unwrap().remove("lint_complete");
    fs::write(path, serde_json::to_vec(&plan).unwrap()).unwrap();
    let _daemon = fixture.daemon();
    error(
        &fixture.aspc(&["attach", "--submission-token", "legacy"]),
        70,
        "lint_unknown",
    );
    error(&fixture.aspc(&["attach", id]), 70, "lint_unknown");
}

const CONTROLS: &[&[&str]] = &[
    &["hold", "starts"],
    &["hold", "threads", "1", "--purpose", "tests", "--for", "1h"],
    &["release", "starts"],
    &["release", "threads", "tests"],
    &["limit", "g-7", "--threads", "1"],
    &["profile", "use", "gaming"],
    &["cancel", "g-7"],
];

#[test]
fn a_reason_outside_its_bounds_exits_64_and_sends_nothing() {
    let fixture = Fixture::new();
    let listener = UnixListener::bind(fixture.path("aspc.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let long = "é".repeat(201);
    for control in CONTROLS {
        for reason in ["", long.as_str(), "two\nlines"] {
            let mut args = control.to_vec();
            args.extend(["--reason", reason]);
            let stderr = error(&fixture.aspc(&args), 64, "usage");
            assert!(stderr.contains("--reason"), "{stderr}");
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock,
                "{args:?} connected"
            );
        }
    }
    assert!(!fixture.path("state").exists());
}

#[test]
fn a_daemon_that_cannot_record_a_reason_is_warned_about_once_and_not_sent_it() {
    let fixture = Fixture::new();
    let listener = UnixListener::bind(fixture.path("aspc.sock")).unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            read_line(&mut reader).unwrap().unwrap();
            send(
                &mut stream,
                json!({"type":"hello","proto":1,"min_proto":1,"pid":1,"submission_tokens":true,
                    "submission_fingerprints":true,"server_version":env!("CARGO_PKG_VERSION")}),
            );
            let mut received = String::new();
            reader.read_line(&mut received).unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&received).unwrap(),
                json!({"type":"release_starts"})
            );
            send(
                &mut stream,
                json!({"type":"applied","op":"release_starts","detail":"wire detail"}),
            );
        });
        let output = fixture.aspc(&["release", "starts", "--reason", "testing"]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "aspc: this daemon cannot record a reason; it was not sent\naspc: wire detail\n"
        );
    });
}

#[test]
fn a_real_daemon_records_the_reason_and_status_names_the_holder() {
    let fixture = Fixture::new();
    fs::write(fixture.path("machine.toml"), CONFIG).unwrap();
    let _daemon = fixture.daemon();
    let output = fixture.aspc(&["hold", "starts", "--reason", "testing"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let ledger = fs::read_to_string(fixture.path("state/ledger.jsonl")).unwrap();
    let row = ledger
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["rec"].take())
        .find(|record| record["type"] == "control")
        .unwrap();
    let uid = fs::metadata(fixture.path("state")).unwrap().uid();
    assert_eq!(
        (&row["op"], &row["uid"], &row["client"], &row["reason"]),
        (
            &json!("hold_starts"),
            &json!(uid),
            &json!("aspc"),
            &json!("testing")
        )
    );
    let pid = row["pid"].as_u64().unwrap();
    let status = fixture.aspc(&["status"]);
    let shown = String::from_utf8(status.stdout).unwrap();
    assert!(
        shown.contains(&format!("held by aspc (pid {pid}) ")),
        "{shown}"
    );
    assert!(shown.contains(" ago: testing"), "{shown}");
}

#[test]
fn without_a_daemon_profile_use_records_the_callers_reason() {
    let fixture = Fixture::new();
    fs::write(fixture.path("machine.toml"), CONFIG).unwrap();
    let output = fixture.aspc(&["profile", "use", "gaming", "--reason", "testing"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let ledger = fs::read_to_string(fixture.path("state/ledger.jsonl")).unwrap();
    let row = ledger
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["rec"].take())
        .find(|record| record["type"] == "control")
        .unwrap();
    let uid = fs::metadata(fixture.path("state")).unwrap().uid();
    assert_eq!(
        (&row["op"], &row["uid"], &row["client"], &row["reason"]),
        (
            &json!("profile_use"),
            &json!(uid),
            &json!("aspc"),
            &json!("testing")
        )
    );
    assert!(row["pid"].as_u64().is_some_and(|pid| pid > 0), "{row}");
}

#[test]
fn status_json_without_a_daemon_counts_every_list() {
    let status = Fixture::new().status();
    assert_eq!(
        status["facts"]["totals"],
        json!({"running": 0, "queued": 0, "gates": 0, "serial": 0})
    );
}

#[test]
fn a_refused_control_command_exits_77() {
    let fixture = Fixture::new();
    let listener = UnixListener::bind(fixture.path("aspc.sock")).unwrap();
    for slug in ["forbidden", "token_required"] {
        let output = std::thread::scope(|scope| {
            scope.spawn(|| {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                read_line(&mut reader).unwrap().unwrap();
                send(
                    &mut stream,
                    json!({"type":"hello","proto":1,"min_proto":1,"pid":1,
                        "submission_tokens":true,"submission_fingerprints":true,
                        "server_version":env!("CARGO_PKG_VERSION")}),
                );
                let request = read_line(&mut reader).unwrap().unwrap();
                assert_eq!(
                    serde_json::to_value(request).unwrap(),
                    json!({"type":"cancel","id":"r-1"})
                );
                send(
                    &mut stream,
                    json!({"type":"error","code":slug,"message":"refused"}),
                );
            });
            fixture.aspc(&["cancel", "r-1"])
        });
        error(&output, 77, slug);
    }
}
