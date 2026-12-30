//! What the real `airspaced` puts in the service manager's file store for queued work.

#[allow(dead_code)]
mod support;

use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use serde_json::{Value, json};
use support::{Scope, TestDaemon, wait_bounded};

const HANG: Duration = Duration::from_secs(30);
const FULL: &str = "airspace cannot keep more queued work safe; try again when some has finished";
const NO_STORE: &str = "the service has no file descriptor store";
const MARKER: &str = "private-marker";

/// `TestDaemon` hands the daemon this process's environment, so the test runs itself again with
/// the file store announced rather than changing its own.
fn with_file_store(test: &str, capacity: u32, body: impl FnOnce()) {
    if std::env::var_os("QUEUED_INPUTS_CHILD").is_some() {
        return body();
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env("QUEUED_INPUTS_CHILD", "1")
        .env("FDSTORE", capacity.to_string())
        .output()
        .unwrap();
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && printed.contains("1 passed"),
        "{printed}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let started = Instant::now();
    while !condition() {
        assert!(started.elapsed() < HANG, "waited too long for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn succeed(command: &mut Command) -> Output {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    output
}

fn hold_starts(daemon: &TestDaemon) {
    succeed(&mut daemon.aspc(&["hold", "starts", "--for", "1h"]));
}

/// Queues a run over the socket and returns the connection once the daemon has replied. The rejoin
/// window keeps the run queued after the connection closes, but it only starts while one is open.
fn submit(daemon: &TestDaemon, repo: &Path, argv: &[&str]) -> UnixStream {
    let mut stream = UnixStream::connect(daemon.socket()).unwrap();
    stream.set_read_timeout(Some(HANG)).unwrap();
    let mut replies = BufReader::new(stream.try_clone().unwrap());
    let run = json!({"type": "submit_run", "argv": argv, "cwd": repo, "env": {},
        "threads": {"min": 1, "max": 1}, "mem_bytes": null, "label": null,
        "fail_fast": false, "preemptible": true, "id": null});
    for (request, expected) in [
        (
            json!({"type": "hello", "proto": 1, "client": "aspc", "client_version": "0.1.0"}),
            "hello",
        ),
        // A run without `follow` has to come with the three descriptors of its stdio.
        (
            json!({"type": "with_options", "options": {"follow": true, "rejoin_ms": 600_000},
                "request": run}),
            "accepted",
        ),
    ] {
        writeln!(stream, "{request}").unwrap();
        let mut line = String::new();
        replies.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["type"], expected, "{reply}");
    }
    stream
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            found.extend(files(&entry.path()));
        } else if kind.is_file() {
            found.push(entry.path());
        }
    }
    found
}

fn holds(bytes: &[u8], needle: &str) -> bool {
    bytes
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

fn submitted(state: &Path) -> Vec<Value> {
    let ledger = files(state)
        .into_iter()
        .find(|path| path.ends_with("ledger.jsonl"))
        .expect("a ledger");
    fs::read_to_string(ledger)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["rec"].clone())
        .filter(|record| record["type"] == "request_submitted")
        .collect()
}

fn survival(daemon: &TestDaemon) -> Value {
    let output = succeed(&mut daemon.aspc(&["--json", "status"]));
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    status["facts"]["queued_survives_restart"].clone()
}

#[test]
fn inputs_are_stored_by_the_reply_and_removed_after_the_finish() {
    with_file_store(
        "inputs_are_stored_by_the_reply_and_removed_after_the_finish",
        2048,
        || {
            let scope = Scope::new();
            let daemon = TestDaemon::start(&scope);
            assert_eq!(survival(&daemon), json!({"ok": true}));
            hold_starts(&daemon);
            let done = scope.path("done");

            let argv = ["touch", done.to_str().unwrap()];
            let _following = submit(&daemon, &scope.repo(), &argv);

            let stored = scope.manager().stored();
            assert_eq!(stored.len(), 1, "{stored:?}");
            let name = &stored[0].0;
            assert!(name.starts_with("aq-") && name.len() == 23, "{name}");
            let rows = submitted(daemon.state());
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["inputs"], json!(name));
            assert!(!done.exists());

            succeed(&mut daemon.aspc(&["release", "starts"]));

            wait_until("the job", || done.exists());
            wait_until("the release", || scope.manager().stored().is_empty());
        },
    );
}

#[test]
fn the_end_of_a_real_job_is_seen_at_once_not_at_the_next_sample() {
    with_file_store(
        "the_end_of_a_real_job_is_seen_at_once_not_at_the_next_sample",
        2048,
        || {
            let scope = Scope::new();
            let machine = scope.path("machine.toml");
            let config = fs::read_to_string(&machine).unwrap().replace(
                "[memory]\n",
                "[memory]\nsample_interval = '60s'\nidle_sample_interval = '60s'\n",
            );
            fs::write(&machine, config).unwrap();
            let daemon = TestDaemon::start(&scope);
            let (started, release) = (scope.path("started"), scope.path("release"));
            succeed(Command::new("mkfifo").arg(&release));

            let command = format!(
                "touch '{}'; read line < '{}'",
                started.display(),
                release.display()
            );
            let _following = submit(&daemon, &scope.repo(), &["sh", "-c", &command]);
            // A busy machine can refuse the first try, and each command makes the daemon try again.
            wait_until("the job to start", || {
                succeed(&mut daemon.aspc(&["status"]));
                started.exists()
            });
            // The look after the last command must be over, or it could see the end by itself.
            thread::sleep(Duration::from_millis(300));
            fs::write(&release, "go\n").unwrap();

            // `HANG` is shorter than the sample interval, so only the job's end can wake the daemon.
            wait_until("the end to be recorded", || {
                let ledger = fs::read_to_string(daemon.state().join("ledger.jsonl")).unwrap();
                ledger.contains("\"job_finished\"")
            });
        },
    );
}

#[test]
fn a_full_store_refuses_with_exit_75_and_leaves_the_ledger_without_a_trace() {
    with_file_store(
        "a_full_store_refuses_with_exit_75_and_leaves_the_ledger_without_a_trace",
        1,
        || {
            let scope = Scope::new();
            let daemon = TestDaemon::start(&scope);
            hold_starts(&daemon);
            submit(&daemon, &scope.repo(), &["true"]);
            scope.manager().refuse_new(true);

            let output = daemon
                .aspc(&["--no-local", "run", "--", "printf", "refused-work"])
                .output()
                .unwrap();

            assert_eq!(output.status.code(), Some(75), "{output:?}");
            assert!(holds(&output.stderr, FULL), "{output:?}");
            assert_eq!(submitted(daemon.state()).len(), 1);
            for path in files(daemon.state()) {
                let Some(bytes) = support::read_listed(&path) else {
                    continue;
                };
                assert!(!holds(&bytes, "refused-work"), "{}", path.display());
            }
        },
    );
}

#[test]
fn a_file_the_manager_does_not_keep_refuses_the_request_and_records_nothing() {
    with_file_store(
        "a_file_the_manager_does_not_keep_refuses_the_request_and_records_nothing",
        2048,
        || {
            let scope = Scope::new();
            let daemon = TestDaemon::start(&scope);
            scope.manager().refuse_new(true);

            let output = daemon
                .aspc(&["--no-local", "run", "--", "printf", "refused-work"])
                .output()
                .unwrap();

            assert!(!output.status.success(), "{output:?}");
            let why = "cannot keep the launch inputs safe: systemd did not keep the file";
            assert!(holds(&output.stderr, why), "{output:?}");
            assert_eq!(submitted(daemon.state()), Vec::<Value>::new());
            assert_eq!(scope.manager().stored(), Vec::new());
        },
    );
}

#[test]
fn with_more_than_a_thousand_stored_requests_clients_connect_and_jobs_start() {
    with_file_store(
        "with_more_than_a_thousand_stored_requests_clients_connect_and_jobs_start",
        2048,
        || {
            let scope = Scope::new();
            // The daemon inherits the usual soft limit, below the descriptors it has to hold.
            let ours = getrlimit(Resource::Nofile);
            let usual = Rlimit {
                current: Some(1024),
                maximum: ours.maximum,
            };
            setrlimit(Resource::Nofile, usual).unwrap();
            let daemon = TestDaemon::start(&scope);
            // The stand-in manager in this process holds every stored descriptor too.
            let enough = Rlimit {
                current: ours.maximum,
                maximum: ours.maximum,
            };
            setrlimit(Resource::Nofile, enough).unwrap();
            hold_starts(&daemon);
            let started = scope.path("started");

            let argv = ["touch", started.to_str().unwrap()];
            let _following = submit(&daemon, &scope.repo(), &argv);
            for _ in 1..1100 {
                submit(&daemon, &scope.repo(), &["true"]);
            }

            assert_eq!(scope.manager().stored().len(), 1100);
            succeed(&mut daemon.aspc(&["--no-local", "status"]));
            succeed(&mut daemon.aspc(&["release", "starts"]));
            wait_until("a job", || started.exists());
        },
    );
}

#[test]
fn a_restart_releases_only_what_no_waiting_request_owns() {
    with_file_store(
        "a_restart_releases_only_what_no_waiting_request_owns",
        2048,
        || {
            let scope = Scope::new();
            let mut daemon = TestDaemon::start(&scope);
            hold_starts(&daemon);
            submit(&daemon, &scope.repo(), &["true"]);
            let waiting = scope.manager().stored();
            assert_eq!(waiting.len(), 1);
            let ledger = daemon.state().join("ledger.jsonl");
            let before = fs::read(&ledger).unwrap();
            submit(&daemon, &scope.repo(), &["true"]);
            assert_eq!(scope.manager().stored().len(), 2);
            daemon.kill();
            // As if the daemon had been killed between storing the file and recording the request.
            fs::write(&ledger, before).unwrap();

            daemon.restart();

            wait_until("the release", || scope.manager().stored().len() == 1);
            assert_eq!(scope.manager().stored(), waiting);
        },
    );
}

#[test]
fn a_queued_run_and_gate_finish_for_their_clients_after_the_daemon_is_killed() {
    with_file_store(
        "a_queued_run_and_gate_finish_for_their_clients_after_the_daemon_is_killed",
        2048,
        || {
            let scope = Scope::new();
            fs::write(
                scope.repo().join("airspace.toml"),
                "version = 1\n\
                 [steps.first]\nrun = 'echo \"first $QUEUED_FOR\"'\n\
                 [steps.second]\nrun = 'echo \"second $QUEUED_FOR\"; exit 3'\nneeds = ['first']\n\
                 [gates]\ndefault = ['second']\n",
            )
            .unwrap();
            let mut daemon = TestDaemon::start(&scope);
            hold_starts(&daemon);
            let client = |args: &[&str], value: &str| {
                daemon
                    .aspc(args)
                    .env("QUEUED_FOR", value)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap()
            };
            let script = r#"echo "run $QUEUED_FOR"; echo "error $QUEUED_FOR" >&2; exit 7"#;
            let run = client(&["--no-local", "run", "--", "sh", "-c", script], "the-run");
            let gate = [
                "--no-local",
                "gate",
                "default",
                "--env",
                "QUEUED_FOR=the-gate",
                "--print-logs",
                "all",
            ];
            let gate = client(&gate, "unsent");
            wait_until("both requests", || submitted(daemon.state()).len() == 2);
            daemon.kill();

            daemon.restart();
            assert_eq!(scope.manager().stored().len(), 2);
            succeed(&mut daemon.aspc(&["release", "starts"]));

            let finished = |mut client: Child| {
                let code = wait_bounded(&mut client).code();
                let output = client.wait_with_output().unwrap();
                let text = |bytes| String::from_utf8(bytes).unwrap();
                (code, text(output.stdout), text(output.stderr))
            };
            let (code, stdout, stderr) = finished(run);
            assert_eq!(
                (code, stdout.as_str()),
                (Some(7), "run the-run\n"),
                "{stderr}"
            );
            assert!(stderr.contains("error the-run\n"), "{stderr}");
            let (code, stdout, stderr) = finished(gate);
            assert_eq!(code, Some(1), "{stdout}{stderr}");
            let printed = format!("{stdout}{stderr}");
            for line in ["first the-gate", "second the-gate"] {
                assert_eq!(printed.matches(line).count(), 1, "{line} in {printed}");
            }
            wait_until("the release", || scope.manager().stored().is_empty());
        },
    );
}

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Starts `daemon`, which has to be ready, accept work and give the same reason in `status` and
/// `doctor` for not keeping it. Returns that reason.
fn serves_without_keeping(scope: &Scope, mut daemon: Command) -> String {
    let notify = scope.path("ready.sock");
    let ready = UnixDatagram::bind(&notify).unwrap();
    ready.set_read_timeout(Some(HANG)).unwrap();
    let _daemon = Killed(
        daemon
            .env("NOTIFY_SOCKET", &notify)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut message = [0; 64];
    let length = ready.recv(&mut message).unwrap();
    assert_eq!(&message[..length], b"READY=1");
    let aspc = Path::new(env!("CARGO_BIN_EXE_airspaced")).with_file_name("aspc");

    succeed(
        scope
            .command(&aspc)
            .args(["--no-local", "run", "--", "true"]),
    );

    let status = succeed(scope.command(&aspc).args(["--json", "status"]));
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    let survival = &status["facts"]["queued_survives_restart"];
    assert_eq!(survival["ok"], json!(false), "{survival}");
    let reason = survival["reason"].as_str().unwrap().to_owned();

    let doctor = scope.command(&aspc).arg("doctor").output().unwrap();
    let text = String::from_utf8_lossy(&doctor.stdout);
    let note = format!("queued work will not survive a restart: {reason}");
    assert!(text.lines().any(|line| line == note), "{text}");
    reason
}

#[test]
fn a_daemon_without_a_file_store_is_ready_and_says_queued_work_will_not_survive() {
    let scope = Scope::new();
    let mut daemon = scope.daemon_command();
    daemon.env_remove("FDSTORE");

    assert_eq!(serves_without_keeping(&scope, daemon), NO_STORE);
}

#[test]
fn a_daemon_without_systemd_analyze_accepts_work_and_names_the_missing_tool() {
    let scope = Scope::new();
    let no_tools = scope.path("no-tools");
    fs::create_dir(&no_tools).unwrap();
    let mut daemon = scope.daemon_command();
    daemon.env("FDSTORE", "2048").env("PATH", &no_tools);

    let reason = serves_without_keeping(&scope, daemon);

    assert!(reason.contains("systemd-analyze"), "{reason}");
}

#[test]
fn a_daemon_without_secret_memory_accepts_work_and_says_why_it_is_not_kept() {
    let scope = Scope::new();
    let mut daemon = scope.command(Path::new("/bin/sh"));
    daemon
        // No locked memory, which secret memory cannot be mapped without.
        .args(["-c", r#"ulimit -S -l 0 && exec "$0""#])
        .arg(env!("CARGO_BIN_EXE_airspaced"))
        .env("FDSTORE", "2048");

    let reason = serves_without_keeping(&scope, daemon);

    assert!(
        reason.starts_with("secret memory is unavailable: "),
        "{reason}"
    );
}

fn fifo(path: &Path) {
    succeed(Command::new("mkfifo").arg(path));
}

/// The pid a command wrote to `path` once it has finished writing it.
fn written_pid(path: &Path) -> u32 {
    wait_until(&path.display().to_string(), || {
        fs::read_to_string(path).is_ok_and(|text| text.ends_with('\n'))
    });
    let pid = fs::read_to_string(path).unwrap().trim().parse().unwrap();
    fs::remove_file(path).unwrap();
    pid
}

/// The airspace shim a command runs under.
fn shim_of(mut pid: u32) -> u32 {
    while !holds(&fs::read(format!("/proc/{pid}/cmdline")).unwrap(), "__shim") {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let (_, fields) = stat.rsplit_once(") ").unwrap();
        pid = fields.split(' ').nth(1).unwrap().parse().unwrap();
        assert!(pid > 1, "no shim above the command");
    }
    pid
}

/// Everything airspace itself holds or writes, while `command` waits.
fn assert_unseen(scope: &Scope, daemon: &TestDaemon, command: u32, what: &str) {
    scope.record_session(command);
    let environ = |pid: u32| fs::read(format!("/proc/{pid}/environ")).unwrap();
    assert!(
        holds(&environ(command), MARKER),
        "{what}: the command has no marker to look for"
    );
    for (process, pid) in [("daemon", daemon.pid()), ("shim", shim_of(command))] {
        for file in ["environ", "cmdline"] {
            let bytes = fs::read(format!("/proc/{pid}/{file}")).unwrap();
            assert!(!holds(&bytes, MARKER), "{what}: {process} {file}");
        }
    }
    assert_no_file_holds_it(scope, daemon);
}

fn assert_no_file_holds_it(scope: &Scope, daemon: &TestDaemon) {
    let mut paths = files(daemon.state());
    paths.push(scope.path("daemon.log"));
    for path in paths {
        let bytes = fs::read(&path).unwrap();
        assert!(!holds(&bytes, MARKER), "{}", path.display());
    }
}

#[test]
fn no_marker_value_reaches_the_state_folder_the_log_or_an_airspace_process() {
    with_file_store(
        "no_marker_value_reaches_the_state_folder_the_log_or_an_airspace_process",
        2048,
        || {
            let scope = Scope::new();
            let mut machine = fs::read_to_string(scope.path("machine.toml")).unwrap();
            machine.push_str("[resources]\nidle_teardown = '1s'\n");
            fs::write(scope.path("machine.toml"), machine).unwrap();
            fs::write(
                scope.repo().join("airspace.toml"),
                r#"version = 1
[resources.db]
setup = 'echo $$ > "$PROBE/hook"; [ -e "$PROBE/set-up" ] || cat "$PROBE/hook-go"; printf "FROM_HOOK=%s\n" "$AIRSPACE_MARKER"'
teardown = 'true'
[steps.unit]
run = 'echo $$ > "$PROBE/shard"; cat "$PROBE/shard-go"; exit 1'
uses = ['db']
[gates]
default = ['unit']
"#,
            )
            .unwrap();
            let probe = scope.path("probe");
            fs::create_dir(&probe).unwrap();
            for name in ["hook-go", "shard-go", "run-go"] {
                fifo(&probe.join(name));
            }
            let daemon = TestDaemon::start(&scope);
            let client = |args: &[&str], value: &str| {
                daemon
                    .aspc(args)
                    .env("AIRSPACE_MARKER", format!("{MARKER}-{value}"))
                    .env("PROBE", &probe)
                    .stdout(Stdio::null())
                    .stderr(Stdio::inherit())
                    .spawn()
                    .unwrap()
            };
            let go = |name: &str| fs::write(probe.join(name), "").unwrap();

            // Without the `exit` the shell becomes `cat`, and its environment reads as empty meanwhile.
            let script = r#"echo $$ > "$PROBE/run"; cat "$PROBE/run-go"; exit"#;
            let mut run = client(&["--no-local", "run", "--", "sh", "-c", script], "run");
            assert_unseen(&scope, &daemon, written_pid(&probe.join("run")), "run");
            go("run-go");
            assert!(wait_bounded(&mut run).success());

            let env_file = scope.path("gate.env");
            let lines = format!("AIRSPACE_MARKER={MARKER}-gate\nPROBE={}\n", probe.display());
            fs::write(&env_file, lines).unwrap();
            let env_file = env_file.to_str().unwrap();
            let args = ["--no-local", "gate", "default", "--env-file", env_file];
            let mut gate = client(&args, "unsent");
            assert_unseen(&scope, &daemon, written_pid(&probe.join("hook")), "hook");
            fs::write(probe.join("set-up"), "").unwrap();
            go("hook-go");
            assert_unseen(&scope, &daemon, written_pid(&probe.join("shard")), "gate");
            go("shard-go");
            assert_eq!(wait_bounded(&mut gate).code(), Some(1));

            let rows = submitted(daemon.state());
            let id = rows.last().unwrap()["id"].as_str().unwrap();
            let mut repro = client(&["--no-local", "repro", id, "--shard", "1"], "repro");
            // The shard's environment is the original gate's, so it still carries that value.
            assert_unseen(&scope, &daemon, written_pid(&probe.join("shard")), "repro");
            go("shard-go");
            assert_eq!(wait_bounded(&mut repro).code(), Some(1));

            wait_until("the teardown and release", || {
                scope.manager().stored().is_empty()
            });
            assert_no_file_holds_it(&scope, &daemon);
        },
    );
}
