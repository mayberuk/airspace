#[test]
fn cli_cases() {
    // Not under the target folder: a deep checkout puts a socket there past the path limit.
    let short = tempfile::tempdir().unwrap();
    let root = short.path().join("aspc-cli-cmd");
    let path = |name: &str| root.join(name).to_string_lossy().into_owned();
    trycmd::TestCases::new()
        .register_bin("aspc", trycmd::cargo::cargo_bin!("aspc"))
        .env("AIRSPACE_SOCKET", path("missing.sock"))
        .env("AIRSPACE_STATE_DIR", path("state"))
        .env("AIRSPACE_CONFIG", path("machine.toml"))
        .env("NO_COLOR", "1")
        .case("tests/cmd/*.toml");
}

mod fake_daemon {
    use std::fs::File;
    use std::io::{IoSliceMut, Read as _, Write as _};
    use std::mem::MaybeUninit;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::thread::JoinHandle;

    use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags};
    use serde_json::{Value, json};

    pub type Script = Box<dyn FnOnce(&mut Peer) + Send>;

    pub struct Peer {
        stream: UnixStream,
        pub received: Vec<Value>,
    }

    impl Peer {
        /// Reads one line, collecting any descriptors sent with it.
        pub fn line(&mut self) -> (Value, Vec<OwnedFd>) {
            let mut bytes = Vec::new();
            let mut fds = Vec::new();
            loop {
                let mut byte = [0u8; 1];
                let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(3))];
                let mut control = RecvAncillaryBuffer::new(&mut space);
                let received = rustix::net::recvmsg(
                    &self.stream,
                    &mut [IoSliceMut::new(&mut byte)],
                    &mut control,
                    RecvFlags::empty(),
                )
                .unwrap();
                for message in control.drain() {
                    if let RecvAncillaryMessage::ScmRights(rights) = message {
                        fds.extend(rights);
                    }
                }
                assert_eq!(received.bytes, 1, "client closed mid-line");
                if byte[0] == b'\n' {
                    break;
                }
                bytes.push(byte[0]);
            }
            let value: Value = serde_json::from_slice(&bytes).unwrap();
            self.received.push(value.clone());
            (value, fds)
        }

        pub fn send(&mut self, value: &Value) {
            let mut line = serde_json::to_vec(value).unwrap();
            line.push(b'\n');
            self.stream.write_all(&line).unwrap();
        }

        pub fn hello(&mut self, server_version: &str) {
            self.hello_with_repro_env_guard(server_version, None);
        }

        pub fn hello_with_repro_env_guard(
            &mut self,
            server_version: &str,
            repro_env_guard: Option<bool>,
        ) {
            let (hello, fds) = self.line();
            assert_eq!(
                hello,
                json!({"type": "hello", "proto": 1, "client": "aspc", "client_version": env!("CARGO_PKG_VERSION")})
            );
            assert!(fds.is_empty());
            let mut reply = json!({"type": "hello", "proto": 1, "min_proto": 1,
                "submission_tokens": true, "submission_fingerprints": true,
                "server_version": server_version, "pid": 4242});
            if let Some(flag) = repro_env_guard {
                reply["repro_env_guard"] = json!(flag);
            }
            self.send(&reply);
        }

        pub fn hello_for_limits(&mut self, options: &[&str], why_pages: bool) {
            let (request, fds) = self.line();
            assert_eq!(
                request,
                json!({"type":"hello","client":"aspc","proto":1,"client_version":env!("CARGO_PKG_VERSION")})
            );
            assert!(fds.is_empty());
            self.send(
                &json!({"type":"hello","proto":1,"min_proto":1,"submission_tokens":true,
                "submission_fingerprints":true,"server_version":env!("CARGO_PKG_VERSION"),"pid":1,
                "server":{"options":options,"why_pages":why_pages}}),
            );
        }

        pub fn expect_closed(&mut self) {
            self.stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            assert_eq!(
                self.stream.read(&mut [0]).unwrap(),
                0,
                "a refused request was sent"
            );
        }

        pub fn hello_listing_caller_env(&mut self) {
            self.line();
            self.send(&json!({"type": "hello", "proto": 1, "min_proto": 1,
                "submission_tokens": true, "submission_fingerprints": true,
                "server_version": env!("CARGO_PKG_VERSION"), "pid": 4242,
                "server": {"options": ["caller_env"]}}));
        }

        pub fn hello_listing_follow(&mut self) {
            self.line();
            self.send(&json!({"type": "hello", "proto": 1, "min_proto": 1,
                "submission_tokens": true, "submission_fingerprints": true,
                "server_version": env!("CARGO_PKG_VERSION"), "pid": 4242,
                "server": {"options": ["follow", "rejoin_ms"]}}));
        }

        /// Completes the hello exchange and returns the single request that follows it.
        pub fn request(&mut self) -> (Value, Vec<OwnedFd>) {
            self.hello(env!("CARGO_PKG_VERSION"));
            self.line()
        }
    }

    pub struct Daemon {
        pub dir: tempfile::TempDir,
        pub socket: PathBuf,
        thread: Option<JoinHandle<Vec<Value>>>,
    }

    impl Daemon {
        pub fn start(scripts: Vec<Script>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("aspc.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            std::fs::write(
                dir.path().join("machine.toml"),
                "[enforcement]\nconflicts = []\n",
            )
            .unwrap();
            let thread = std::thread::spawn(move || {
                let mut received = Vec::new();
                for script in scripts {
                    let (stream, _) = listener.accept().unwrap();
                    let mut peer = Peer {
                        stream,
                        received: Vec::new(),
                    };
                    script(&mut peer);
                    received.append(&mut peer.received);
                }
                received
            });
            Self {
                dir,
                socket,
                thread: Some(thread),
            }
        }

        pub fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        pub fn command(&self, cwd: &Path, args: &[&str]) -> Command {
            let mut command = Command::new(env!("CARGO_BIN_EXE_aspc"));
            command
                .args(args)
                .current_dir(cwd)
                .env("AIRSPACE_SOCKET", &self.socket)
                .env("AIRSPACE_STATE_DIR", self.path("state"))
                .env("AIRSPACE_CONFIG", self.path("machine.toml"))
                .env("NO_COLOR", "1")
                .env_remove("AIRSPACE_JOB_ID");
            command
        }

        pub fn aspc(&self, args: &[&str]) -> Output {
            self.command(self.dir.path(), args).output().unwrap()
        }

        /// Every message the daemon received, once each scripted connection has finished.
        pub fn received(mut self) -> Vec<Value> {
            self.thread.take().unwrap().join().unwrap()
        }
    }

    impl Drop for Daemon {
        fn drop(&mut self) {
            if let Some(thread) = self.thread.take()
                && thread.join().is_err()
                && !std::thread::panicking()
            {
                panic!("a scripted daemon connection failed its assertions");
            }
        }
    }

    pub fn write_fd(fd: OwnedFd, text: &str) {
        File::from(fd).write_all(text.as_bytes()).unwrap();
    }
}

use std::process::Output;

use fake_daemon::{Daemon, Script, write_fd};
use serde_json::{Value, json};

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

fn script(body: impl FnOnce(&mut fake_daemon::Peer) + Send + 'static) -> Script {
    Box::new(body)
}

fn status_doc(server_version: &str) -> Value {
    let running = |id: &str, argv: Value| {
        json!({"id": id, "job": format!("j-{id}"), "kind": "run", "repo": null, "gate": null,
            "step": null, "shard": null, "of": null, "threads": 2,
            "started_at": "2026-12-11T10:00:00Z", "mem_current": 0, "label": null, "argv": argv})
    };
    json!({
        "type": "status", "server_version": server_version, "proto": 1, "mode": "desk",
        "enforcement": {"state": "cgroup", "reason": ""}, "memory_model": "shadow",
        "pressure": "open",
        "host": {"name": "box", "threads": 8, "busy_threads": 1.0, "mem_total": 1024,
            "mem_available": 512, "mem_used": 512, "psi_mem_some_avg10": null,
            "psi_mem_full_avg10": null},
        "running": [running("r-1", json!(["cargo", "test", "--", "it's"])), running("r-2", json!([]))],
        "queued": [], "conflicts": [], "sampled_at": "2026-12-11T10:00:01Z",
        "free_threads": 6, "kept_threads": 0, "margin_bytes": 0,
        "profile": {"name": "desk", "source": "default", "until": null},
        "holds": {"starts": null, "threads": []}, "gates": [], "serial": []
    })
}

#[test]
fn version_skew_error_exits_78() {
    let daemon = Daemon::start(vec![script(|peer| {
        peer.line();
        peer.send(&json!({"type": "error", "code": "version_skew", "message": "too old"}));
    })]);
    let output = daemon.aspc(&["status"]);
    assert_eq!(output.status.code(), Some(78), "{}", stderr(&output));
    assert_eq!(error_codes(&output), ["version_skew"]);
}

#[test]
fn hello_range_excluding_the_client_exits_78() {
    let daemon = Daemon::start(vec![script(|peer| {
        peer.line();
        peer.send(&json!({"type": "hello", "proto": 3, "min_proto": 2,
            "server_version": "3.0.0", "pid": 1}));
    })]);
    let output = daemon.aspc(&["--json", "status"]);
    assert_eq!(output.status.code(), Some(78), "{}", stderr(&output));
    assert_eq!(error_codes(&output), ["version_skew"]);
    assert_eq!(stdout(&output), "");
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

/// Answers `hello` as a daemon built from `commit` does; `None` is one that predates `server`.
fn hello_from_build(
    version: &'static str,
    repro_env_guard: Option<bool>,
    commit: Option<&'static str>,
) -> Script {
    script(move |peer| {
        peer.line();
        let mut reply = json!({"type": "hello", "proto": 1, "min_proto": 1,
            "submission_tokens": true, "submission_fingerprints": true,
            "server_version": version, "pid": 4242});
        if let Some(flag) = repro_env_guard {
            reply["repro_env_guard"] = json!(flag);
        }
        if let Some(commit) = commit {
            reply["server"] = json!({"commit": commit});
        }
        peer.send(&reply);
    })
}

const OTHER_COMMIT: &str = "1111111122222222222222222222222222222222-dirty";

#[test]
fn version_json_reports_the_daemons_repro_env_guard() {
    let same = env!("CARGO_PKG_VERSION");
    // A daemon built before the flag can report the client's own version.
    for (version, hello_flag, commit, expected) in [
        ("0.0.9", Some(true), None, true),
        ("0.0.9", None, None, false),
        (same, Some(true), Some(OTHER_COMMIT), true),
        (same, None, None, false),
    ] {
        let daemon = Daemon::start(vec![hello_from_build(version, hello_flag, commit)]);
        let output = daemon.aspc(&["version", "--json", "--no-local"]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{version} {hello_flag:?}: {}",
            stderr(&output)
        );
        let printed: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            printed,
            json!({"type": "version", "client_version": env!("CARGO_PKG_VERSION"), "proto": 1,
                "commit": airspace_build::COMMIT, "server_version": version,
                "server_commit": commit, "server_pid": 4242, "repro_env_guard": expected}),
            "daemon {version}, hello flag: {hello_flag:?}"
        );
    }
}

#[test]
fn version_human_reports_the_daemons_repro_env_guard() {
    let same = env!("CARGO_PKG_VERSION");
    let differs = "note: the daemon is a different build from this client\n";
    for (version, hello_flag, commit, shown, note, expected) in [
        (
            "0.0.9",
            Some(true),
            None,
            "commit unknown".to_owned(),
            differs,
            "yes",
        ),
        (
            "0.0.9",
            None,
            None,
            "commit unknown".to_owned(),
            differs,
            "not advertised",
        ),
        (
            same,
            None,
            None,
            "commit unknown".to_owned(),
            "",
            "not advertised",
        ),
        (
            same,
            None,
            Some(airspace_build::COMMIT),
            own_commit(),
            "",
            "not advertised",
        ),
        (
            same,
            None,
            Some(OTHER_COMMIT),
            "11111111-dirty".to_owned(),
            differs,
            "not advertised",
        ),
    ] {
        let daemon = Daemon::start(vec![hello_from_build(version, hello_flag, commit)]);
        let output = daemon.aspc(&["version", "--no-local"]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{hello_flag:?}: {}",
            stderr(&output)
        );
        assert_eq!(
            stdout(&output),
            format!(
                "aspc {same} ({}) · protocol 1\ndaemon {version} ({shown}) · pid 4242\n{note}repro refuses a missing environment: {expected}\n",
                own_commit()
            ),
            "daemon {version} {commit:?}"
        );
    }
}

#[test]
fn status_json_prints_each_running_argv_as_the_daemon_sent_it() {
    let daemon = Daemon::start(vec![script(|peer| {
        peer.hello("0.0.9");
        let (request, _) = peer.line();
        assert_eq!(request, json!({"type": "status"}));
        peer.send(&status_doc("0.0.9"));
    })]);
    let output = daemon.aspc(&["--json", "status", "--full"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("daemon version 0.0.9 differs"),
        "{}",
        stderr(&output)
    );
    let printed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        printed["running"][0]["argv"],
        json!(["cargo", "test", "--", "it's"])
    );
    assert_eq!(printed["running"][1]["argv"], json!([]));
    assert_eq!(printed, status_doc("0.0.9"));
}

fn gate_result(id: &str, outcome: &str, exit_code: i32, proposals: &Value) -> Value {
    json!({"type": "gate_result", "proto": 1, "id": id, "repo": "/placeholder", "gate": "default",
        "outcome": outcome, "exit_code": exit_code, "submitted_at": "2026-12-11T10:00:00Z",
        "finished_at": "2026-12-11T10:00:05Z", "wall_ms": 5000, "waited_ms": 0,
        "steps": [], "serial_proposals": proposals, "serial_written": false, "lint": [],
        "resource_interruptions": []})
}

fn repo_with(daemon: &Daemon, declaration: &str) -> std::path::PathBuf {
    let repo = daemon.path("repo");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(repo.join("airspace.toml"), declaration).unwrap();
    repo.canonicalize().unwrap()
}

const DECLARATION: &str =
    "version = 1\n[steps.unit]\nrun = \"true\"\n[gates]\ndefault = [\"unit\"]\n";

#[test]
fn gate_through_the_daemon_streams_events_and_writes_proposals() {
    let (tx, rx) = std::sync::mpsc::channel::<std::path::PathBuf>();
    let daemon = Daemon::start(vec![script(move |peer| {
        let repo = rx.recv().unwrap();
        peer.hello_listing_caller_env();
        let (mut frame, fds) = peer.line();
        assert_eq!(fds.len(), 0);
        let mut request = frame["request"].take();
        assert_eq!(
            frame,
            json!({"type": "with_options", "request": null, "options": {"caller_env":
                {"HOME": "/caller/home", "PATH": "/caller/bin:/usr/bin:/bin"}}})
        );
        assert!(
            request
                .as_object_mut()
                .unwrap()
                .remove("submission_token")
                .unwrap()
                .is_string()
        );
        assert_eq!(
            request,
            json!({"type": "submit_gate", "repo": repo.to_str().unwrap(), "gate": "default",
                "steps": [], "base": null, "env": {"K": "V"}, "fallback_argv": null,
                "fail_fast": false, "deadline_ms": 90000, "guard": "write", "label": "ci",
                "client": "dp"})
        );
        peer.send(&json!({"type": "accepted", "id": "g-1", "state": "queued"}));
        peer.send(
            &json!({"type": "shard", "id": "g-1", "step": "unit", "shard": 1, "of": 1,
            "state": "running", "units": [], "log": "/x"}),
        );
        let mut result = gate_result(
            "g-1",
            "passed",
            0,
            &json!([{"step": "unit",
            "unit": "pkg/a", "reason": "fails beside other shards; passes alone",
            "evidence": "gate g-1", "since": "2026-12-11", "note": null}]),
        );
        result["repo"] = json!(repo.to_str().unwrap());
        peer.send(&json!({"type": "gate_finished", "id": "g-1", "result": result}));
    })]);
    let repo = repo_with(&daemon, DECLARATION);
    std::fs::write(repo.join("airspace.serial.toml"), "# mine\nversion = 1\n").unwrap();
    tx.send(repo.clone()).unwrap();
    let report = daemon.path("report.json");
    let output = daemon
        .command(
            &repo,
            &[
                "--json",
                "gate",
                "--guard",
                "write",
                "--env",
                "K=V",
                "--deadline",
                "90s",
                "--label",
                "ci",
                "--client",
                "dp",
                "--report",
                report.to_str().unwrap(),
            ],
        )
        .env("HOME", "/caller/home")
        .env("PATH", "/caller/bin:/usr/bin:/bin")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let lines: Vec<Value> = stdout(&output)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0]["type"], "shard");
    assert_eq!(lines[1]["type"], "gate_result");
    assert_eq!(lines[1]["serial_written"], true);
    let written: Value = serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
    assert_eq!(written, lines[1]);
    let lane = std::fs::read_to_string(repo.join("airspace.serial.toml")).unwrap();
    assert!(lane.starts_with("# mine\nversion = 1\n"), "{lane}");
    assert!(lane.contains("unit = \"pkg/a\""), "{lane}");
    assert!(lane.contains("since = 2026-12-11"), "{lane}");
    assert_eq!(daemon.received().len(), 2);
}

#[test]
fn gate_outcomes_map_to_their_exit_codes() {
    for (outcome, code, slug) in [
        ("failed", 1, Some("gate_failed")),
        ("resource_interrupted", 71, Some("resource_interrupted")),
        ("deadline", 124, Some("deadline")),
        ("cancelled", 130, Some("cancelled")),
        ("queued", 75, Some("queued")),
        ("error", 70, Some("internal")),
    ] {
        let daemon = Daemon::start(vec![script(move |peer| {
            peer.request();
            peer.send(&json!({"type": "accepted", "id": "g-7", "state": "queued"}));
            peer.send(&json!({"type": "gate_finished", "id": "g-7",
                "result": gate_result("g-7", outcome, code, &json!([]))}));
        })]);
        let repo = repo_with(&daemon, DECLARATION);
        let output = daemon.command(&repo, &["gate"]).output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(code),
            "{outcome}: {}",
            stderr(&output)
        );
        assert_eq!(
            error_codes(&output),
            slug.into_iter().collect::<Vec<_>>(),
            "{outcome}"
        );
        let expected_stdout = if outcome == "queued" { "g-7\n" } else { "" };
        assert_eq!(stdout(&output), expected_stdout, "{outcome}");
        assert!(
            stderr(&output)
                .lines()
                .any(|line| line.starts_with("aspc: gate g-7 ")
                    && line.ends_with(&format!(" · exit {code}"))),
            "{outcome}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn gate_result_reports_the_process_status_when_report_writing_fails() {
    for abbreviated in [false, true] {
        let daemon = Daemon::start(vec![script(move |peer| {
            peer.request();
            let mut result = gate_result("g-7", "passed", 0, &json!([]));
            if abbreviated {
                result["ledger_record"] = json!({"id": "g-7", "path": "/ledger"});
            }
            peer.send(&json!({"type": "gate_finished", "id": "g-7", "result": result}));
        })]);
        let repo = repo_with(&daemon, DECLARATION);
        let report = daemon.path("missing/report.json");
        let output = daemon
            .command(&repo, &["gate", "--report", report.to_str().unwrap()])
            .output()
            .unwrap();
        let stderr = stderr(&output);
        assert_eq!(output.status.code(), Some(70), "{stderr}");
        assert_eq!(error_codes(&output), ["internal"]);
        let line = stderr
            .lines()
            .find(|line| line.starts_with("aspc: gate g-7 "))
            .expect("gate result line");
        if abbreviated {
            assert_eq!(
                line,
                "aspc: gate g-7 result abbreviated, exit 70. See request_finished in /ledger"
            );
        } else {
            assert!(line.ends_with(" · exit 70"), "{line}");
        }
    }
}

#[test]
fn gate_reattaches_when_the_daemon_drops_mid_request() {
    let (tx, rx) = std::sync::mpsc::channel();
    let daemon = Daemon::start(vec![
        script(move |peer| {
            peer.hello_listing_follow();
            let (request, fds) = peer.line();
            // A gate has no output of its own to follow, and the rejoin time goes with it.
            assert_eq!(request["options"], json!({"rejoin_ms": 1_200_000}));
            assert!(fds.is_empty());
            let submitted: airspace_proto::Request =
                serde_json::from_value(request["request"].clone()).unwrap();
            tx.send(
                json!({"type": "with_options", "options": {"rejoin_ms": 1_200_000},
                "request": {"type": "attach_submission",
                    "submission_token": submitted.submission_token(),
                    "fingerprint": submitted.submission_fingerprint()}}),
            )
            .unwrap();
            peer.send(&json!({"type": "accepted", "id": "g-9", "state": "queued"}));
        }),
        script(move |peer| {
            peer.hello_listing_follow();
            let (request, _) = peer.line();
            assert_eq!(request, rx.recv().unwrap());
            peer.send(&json!({"type": "accepted", "id": "g-9", "state": "running"}));
            peer.send(&json!({"type": "gate_finished", "id": "g-9",
                "result": gate_result("g-9", "passed", 0, &json!([]))}));
        }),
    ]);
    let repo = repo_with(&daemon, DECLARATION);
    let output = daemon
        .command(&repo, &["gate", "--rejoin-for", "20m"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("g-9 lost the daemon; reattaching")
            && stderr(&output).contains("g-9 reattached"),
        "{}",
        stderr(&output)
    );
    assert_eq!(daemon.received().len(), 4);
}

#[test]
fn run_hands_its_stdio_to_the_daemon_and_exits_with_the_commands_status() {
    let daemon = Daemon::start(vec![script(|peer| {
        let (request, fds) = peer.request();
        assert_eq!(request["type"], "submit_run");
        assert_eq!(request["argv"], json!(["cargo", "test"]));
        assert_eq!(request["threads"], json!({"min": 2, "max": 4}));
        assert_eq!(request["mem_bytes"], Value::Null);
        assert_eq!(request["preemptible"], false);
        assert_eq!(request["fail_fast"], false);
        assert_eq!(request["label"], "tests");
        assert_eq!(request["env"]["RUN_MARKER"], "present");
        assert!(request["cwd"].as_str().unwrap().starts_with('/'));
        assert_eq!(fds.len(), 3);
        let mut fds = fds.into_iter();
        let _stdin = fds.next().unwrap();
        write_fd(fds.next().unwrap(), "from-daemon-stdout\n");
        write_fd(fds.next().unwrap(), "from-daemon-stderr\n");
        peer.send(&json!({"type": "accepted", "id": "r-1", "state": "queued"}));
        peer.send(
            &json!({"type": "run_finished", "id": "r-1", "outcome": "failed",
            "exit_code": 3, "waited_ms": 5, "wall_ms": 10, "peak_bytes": 99}),
        );
    })]);
    let report = daemon.path("run.json");
    let output = daemon
        .command(
            daemon.dir.path(),
            &[
                "run",
                "--threads",
                "2..4",
                "--no-preempt",
                "--label",
                "tests",
                "--report",
                report.to_str().unwrap(),
                "--",
                "cargo",
                "test",
            ],
        )
        .env("RUN_MARKER", "present")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    assert_eq!(stdout(&output), "from-daemon-stdout\n");
    assert!(stderr(&output).contains("from-daemon-stderr\n"));
    assert_eq!(error_codes(&output), Vec::<String>::new());
    let written: Value = serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
    assert_eq!(
        written,
        json!({"type": "run_result", "proto": 1, "id": "r-1", "outcome": "failed",
            "exit_code": 3, "waited_ms": 5, "wall_ms": 10, "peak_bytes": 99})
    );
}

#[test]
fn run_and_gate_send_exact_limits_in_options() {
    for memory in ["--memory", "--mem"] {
        let daemon = Daemon::start(vec![script(|peer| {
            peer.hello_for_limits(&["follow", "limits"], false);
            let (message, fds) = peer.line();
            assert_eq!(message["type"], "with_options");
            assert_eq!(
                message["options"],
                json!({"follow":true,"limits":{"cpu":4.0,"memory":2_147_483_648.0}})
            );
            assert_eq!(message["request"]["type"], "submit_run");
            assert_eq!(message["request"]["argv"], json!(["true"]));
            assert_eq!(message["request"]["mem_bytes"], Value::Null);
            assert!(fds.is_empty());
            peer.send(&run_finished(1));
        })]);
        let output = daemon.aspc(&["run", "--cpus", "4", memory, "2GiB", "--", "true"]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(output.stdout, b"");
        assert_eq!(stderr(&output), "aspc: r-1 exited 0\n");
    }

    let daemon = Daemon::start(vec![script(|peer| {
        peer.hello_for_limits(&["limits"], false);
        let (message, fds) = peer.line();
        assert_eq!(message["type"], "with_options");
        assert_eq!(
            message["options"],
            json!({"limits":{"cpu":2.5,"memory":1_073_741_824.0}})
        );
        assert_eq!(message["request"]["type"], "submit_gate");
        assert_eq!(message["request"]["gate"], "default");
        assert!(fds.is_empty());
        peer.send(&json!({"type":"gate_finished","id":"g-1",
                         "result":gate_result("g-1","passed",0,&json!([]))}));
    })]);
    let repo = repo_with(&daemon, DECLARATION);
    let output = daemon
        .command(
            &repo,
            &["gate", "--cpus", "2.5", "--memory", "1GiB", "default"],
        )
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

#[test]
fn old_daemon_receives_no_limited_submission() {
    for args in [
        &["run", "--cpus", "4", "--", "true"][..],
        &["run", "--memory", "2GiB", "--", "true"],
        &["gate", "--cpus", "4", "test", "--", "true"],
        &["profile", "use", "--cpu", "50%"],
    ] {
        let daemon = Daemon::start(vec![script(|peer| {
            peer.hello_for_limits(&["follow"], false);
            peer.expect_closed();
        })]);
        let output = daemon.aspc(args);
        let stderr = stderr(&output);
        assert_eq!(
            output.status.code(),
            Some(if args[0] == "profile" { 64 } else { 78 }),
            "{stderr}"
        );
        assert!(
            stderr.contains(&format!("requires airspace {}", env!("CARGO_PKG_VERSION"))),
            "{stderr}"
        );
        assert!(stderr.contains("limits"), "{stderr}");
        assert_eq!(daemon.received().len(), 1);
    }
}

fn run_finished(wall_ms: u64) -> Value {
    json!({"type":"run_finished","id":"r-1","outcome":"passed","exit_code":0,
           "waited_ms":4000,"wall_ms":wall_ms,"peak_bytes":99})
}

#[test]
fn usage_summary_obeys_the_duration_json_and_report_rules() {
    for (wall_ms, json_output, report, shown) in [
        (4999, false, false, false),
        (5000, false, false, true),
        (5001, false, false, true),
        (5000, true, false, false),
        (5000, false, true, false),
    ] {
        let mut scripts = vec![script(move |peer| {
            peer.hello_for_limits(&["follow"], true);
            let (message, fds) = peer.line();
            assert_eq!(message["options"], json!({"follow":true}));
            assert_eq!(message["request"]["type"], "submit_run");
            assert_eq!(message["request"]["argv"], json!(["true"]));
            assert!(fds.is_empty());
            peer.send(&run_finished(wall_ms));
        })];
        let used = json!({"cpu_seconds":9.5,"cpu_peak":6.2,"cpu_limit":8.0,
                          "memory_peak":99,"waited_ms":4217});
        if shown || report {
            let usage = used.clone();
            scripts.push(script(move |peer| {
                let (request, fds) = peer.request();
                assert_eq!(request, json!({"type":"why_page","id":"r-1","limit":1}));
                assert!(fds.is_empty());
                let finish = json!({"outcome":"passed","cause":"passed","exit_code":0,
                    "signal":null,"log":null,"run_dir":"/run/r-1",
                    "started_at":"2000-01-01T00:00:00Z","ended_at":"2000-01-01T00:00:01Z",
                    "used":usage});
                peer.send(&json!({"type":"why_page","id":"r-1","state":"finished",
                                  "waits":[],"next":null,"finish":finish}));
            }));
        }
        let daemon = Daemon::start(scripts);
        let path = daemon.path("report.json");
        let mut args = vec!["run"];
        if json_output {
            args.push("--json");
        }
        if report {
            args.extend(["--report", path.to_str().unwrap()]);
        }
        args.extend(["--", "true"]);
        let output = daemon.aspc(&args);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert_eq!(
            stderr(&output),
            if shown {
                "used 1.9 of 8 CPUs, peak 6.2, waited 4 s\naspc: r-1 exited 0\n"
            } else {
                "aspc: r-1 exited 0\n"
            }
        );
        if report {
            let value: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            assert_eq!(value["used"], used);
        }
    }
}

#[test]
fn run_help_describes_memory_pressure() {
    let daemon = Daemon::start(vec![]);
    let output = daemon.aspc(&["run", "--help"]);
    let help = stdout(&output);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        help.contains(
            "Exclude CMD when airspace picks a job to stop for memory pressure in enforce mode"
        ),
        "{help}"
    );
}

#[test]
fn run_caps_the_default_threads_but_not_an_explicit_count() {
    let available = std::thread::available_parallelism().unwrap().get();
    let capped = available.min(8);
    for (flags, threads) in [
        (&[][..], json!({"min": 1, "max": capped})),
        (&["--threads", "16"][..], json!({"min": 16, "max": 16})),
    ] {
        let daemon = Daemon::start(vec![script(move |peer| {
            let (request, _) = peer.request();
            assert_eq!(request["threads"], threads);
            peer.send(&json!({"type": "accepted", "id": "r-1", "state": "queued"}));
            peer.send(
                &json!({"type": "run_finished", "id": "r-1", "outcome": "passed",
                "exit_code": 0, "waited_ms": 0, "wall_ms": 1, "peak_bytes": 1}),
            );
        })]);
        let args = [&["run"][..], flags, &["--", "true"]].concat();
        let output = daemon.command(daemon.dir.path(), &args).output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    }
}

#[test]
fn run_finished_with_a_reason_tells_the_caller() {
    let daemon = Daemon::start(vec![script(|peer| {
        peer.request();
        peer.send(
            &json!({"type": "run_finished", "id": "r-3", "outcome": "resource_interrupted",
            "exit_code": 71, "waited_ms": 0, "wall_ms": 1, "peak_bytes": 1,
            "reason": "memory_cap: the kernel killed this run for memory"}),
        );
    })]);
    let output = daemon.aspc(&["run", "--", "true"]);
    assert_eq!(output.status.code(), Some(71), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("aspc: memory_cap: the kernel killed this run for memory\n"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_gate_stopped_for_memory_tells_the_caller_why() {
    let daemon = Daemon::start(vec![script(|peer| {
        peer.request();
        peer.send(&json!({"type": "accepted", "id": "g-8", "state": "queued"}));
        let mut result = gate_result("g-8", "resource_interrupted", 71, &json!([]));
        result["resource_interruptions"] = json!([{"step": "unit", "shard": 1,
            "kind": "memory_cap", "detail": "memory_cap: the kernel killed this step"}]);
        peer.send(&json!({"type": "gate_finished", "id": "g-8", "result": result}));
    })]);
    let repo = repo_with(&daemon, DECLARATION);
    let output = daemon.command(&repo, &["gate"]).output().unwrap();
    assert_eq!(output.status.code(), Some(71), "{}", stderr(&output));
    assert!(
        stderr(&output)
            .contains("aspc: gate g-8 unit shard 1: memory_cap: the kernel killed this step\n"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_gate_past_its_deadline_tells_the_caller_how_long_it_ran_and_waited() {
    let daemon = Daemon::start(vec![script(|peer| {
        peer.request();
        peer.send(&json!({"type": "accepted", "id": "g-9", "state": "queued"}));
        let mut result = gate_result("g-9", "deadline", 74, &json!([]));
        result["resource_interruptions"] = json!([{"step": "", "shard": 0,
            "kind": "deadline", "detail": "ran 10 m of the 10 m allowed; waited 42 m"}]);
        peer.send(&json!({"type": "gate_finished", "id": "g-9", "result": result}));
    })]);
    let repo = repo_with(&daemon, DECLARATION);
    let output = daemon.command(&repo, &["gate"]).output().unwrap();
    assert!(
        stderr(&output).contains("aspc: gate g-9: ran 10 m of the 10 m allowed; waited 42 m\n"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn run_outcomes_map_to_airspace_codes() {
    for (outcome, exit_code, expected, slug, out) in [
        ("passed", 0, 0, None, ""),
        ("queued", 75, 75, Some("queued"), "r-2\n"),
        ("preempted", 76, 76, Some("preempted"), ""),
        ("cancelled", 130, 130, Some("cancelled"), ""),
        ("error", 127, 127, Some("not_found"), ""),
        ("failed", 137, 137, None, ""),
    ] {
        let daemon = Daemon::start(vec![script(move |peer| {
            peer.request();
            peer.send(
                &json!({"type": "run_finished", "id": "r-2", "outcome": outcome,
                "exit_code": exit_code, "waited_ms": 0, "wall_ms": 0, "peak_bytes": 0}),
            );
        })]);
        let output = daemon.aspc(&["run", "--fail-fast", "--", "true"]);
        assert_eq!(
            output.status.code(),
            Some(expected),
            "{outcome}: {}",
            stderr(&output)
        );
        assert_eq!(
            error_codes(&output),
            slug.into_iter().collect::<Vec<_>>(),
            "{outcome}"
        );
        assert_eq!(stdout(&output), out, "{outcome}");
    }
}

#[test]
fn profile_use_sends_the_duration_and_reports_applied() {
    let daemon = Daemon::start(vec![script(|peer| {
        let (request, _) = peer.request();
        assert_eq!(
            request,
            json!({"type": "profile_use", "name": "gaming", "for_ms": 3_600_000, "until": null})
        );
        peer.send(&json!({"type": "applied", "op": "profile_use", "detail": "using gaming"}));
    })]);
    let output = daemon.aspc(&["profile", "use", "gaming", "--for", "1h"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "using gaming\n");
    assert!(!stderr(&output).contains("no daemon"));
}

#[test]
fn profile_use_until_sends_an_rfc3339_timestamp() {
    let daemon = Daemon::start(vec![script(|peer| {
        let (request, _) = peer.request();
        assert_eq!(request["for_ms"], Value::Null);
        assert_eq!(request["until"], "2099-01-02T03:04:05Z");
        peer.send(&json!({"type": "error", "code": "unknown_profile", "message": "unknown profile \"gaming\""}));
    })]);
    let output = daemon.aspc(&[
        "profile",
        "use",
        "gaming",
        "--until",
        "2099-01-02T04:04:05+01:00",
    ]);
    assert_eq!(output.status.code(), Some(64), "{}", stderr(&output));
    assert_eq!(error_codes(&output), ["unknown_profile"]);
}

#[test]
fn daemon_errors_map_to_exit_codes() {
    for (args, code, slug, expected) in [
        (&["attach", "g-404"][..], "unknown_id", "unknown_id", 64),
        (&["cancel", "g-1"][..], "too_late", "too_late", 1),
        (&["why", "g-1"][..], "internal", "internal", 70),
        (&["doctor"][..], "internal", "internal", 70),
    ] {
        let daemon = Daemon::start(vec![script(move |peer| {
            peer.request();
            peer.send(&json!({"type": "error", "code": code, "message": "no"}));
        })]);
        let output = daemon.aspc(args);
        assert_eq!(
            output.status.code(),
            Some(expected),
            "{args:?}: {}",
            stderr(&output)
        );
        assert_eq!(error_codes(&output), [slug], "{args:?}");
    }
}

#[test]
fn attach_to_a_run_hands_over_stdio() {
    let daemon = Daemon::start(vec![script(|peer| {
        let (request, fds) = peer.request();
        assert_eq!(request, json!({"type": "attach", "id": "r-5"}));
        assert_eq!(fds.len(), 3);
        write_fd(fds.into_iter().nth(1).unwrap(), "replayed\n");
        peer.send(
            &json!({"type": "run_finished", "id": "r-5", "outcome": "passed",
            "exit_code": 0, "waited_ms": 0, "wall_ms": 0, "peak_bytes": 0}),
        );
    })]);
    let output = daemon.aspc(&["attach", "r-5"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "replayed\n");
}

#[test]
fn attach_to_a_daemon_that_can_be_followed_sends_the_rejoin_time_and_no_descriptors() {
    let daemon = Daemon::start(vec![script(|peer| {
        peer.hello_listing_follow();
        let (request, fds) = peer.line();
        assert_eq!(
            request,
            json!({"type": "with_options", "options": {"follow": true, "rejoin_ms": 90_000},
                "request": {"type": "attach", "id": "r-5"}})
        );
        assert!(fds.is_empty());
        peer.send(
            &json!({"type": "run_finished", "id": "r-5", "outcome": "passed",
            "exit_code": 0, "waited_ms": 0, "wall_ms": 0, "peak_bytes": 0}),
        );
    })]);
    let output = daemon.aspc(&["attach", "--rejoin-for", "90s", "r-5"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

#[test]
fn attach_writes_proposals_the_daemon_is_not_keeping_pending() {
    let (tx, rx) = std::sync::mpsc::channel::<std::path::PathBuf>();
    let proposals = json!([{"step": "unit", "unit": "pkg/b", "reason": "r", "evidence": "e",
        "since": "2026-12-11", "note": null}]);
    let finished = proposals.clone();
    let daemon = Daemon::start(vec![
        script(move |peer| {
            let repo = rx.recv().unwrap();
            peer.request();
            let mut result = gate_result("g-3", "passed", 0, &finished);
            result["repo"] = json!(repo.to_str().unwrap());
            peer.send(&json!({"type": "gate_finished", "id": "g-3", "result": result}));
        }),
        script(|peer| {
            let (request, _) = peer.request();
            assert_eq!(request, json!({"type": "gate_detail", "id": "g-3"}));
            peer.send(
                &json!({"type": "gate_detail", "id": "g-3", "repo": "/r", "gate": "default",
                "label": null, "client": null, "state": "finished", "outcome": "passed",
                "submitted_at": "t", "started_at": null, "finished_at": null, "limit": null,
                "seed": 1, "steps": [], "shards": [], "lint": [], "proposals": [], "result": null}),
            );
        }),
    ]);
    let repo = repo_with(&daemon, DECLARATION);
    tx.send(repo.clone()).unwrap();
    let output = daemon.command(&repo, &["attach", "g-3"]).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let lane = std::fs::read_to_string(repo.join("airspace.serial.toml")).unwrap();
    assert!(lane.contains("unit = \"pkg/b\""), "{lane}");
}

#[test]
fn run_json_never_prints_events_on_stdout() {
    let daemon = Daemon::start(vec![script(|peer| {
        peer.request();
        peer.send(&json!({"type": "accepted", "id": "r-8", "state": "queued"}));
        peer.send(
            &json!({"type": "queued", "id": "r-8", "position": 1, "of": 2,
            "reason": "cpu", "detail": "2 idle"}),
        );
        peer.send(&json!({"type": "started", "id": "r-8", "job": "j-1", "pid": 9}));
        peer.send(
            &json!({"type": "run_finished", "id": "r-8", "outcome": "passed",
            "exit_code": 0, "waited_ms": 0, "wall_ms": 0, "peak_bytes": 0}),
        );
    })]);
    let output = daemon.aspc(&["--json", "run", "--", "true"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "");
    assert!(
        stderr(&output).contains("aspc: r-8 queued — position 1 of 2, waiting for cpu"),
        "{}",
        stderr(&output)
    );
}

#[allow(dead_code)]
#[path = "../src/cli.rs"]
mod cli;

#[test]
fn every_visible_argument_of_every_command_has_a_help_text() {
    fn walk(command: &clap::Command, path: &str, bare: &mut Vec<String>) {
        for arg in command.get_arguments() {
            let help = arg.get_help().or_else(|| arg.get_long_help());
            if !arg.is_hide_set() && help.is_none_or(|help| help.to_string().trim().is_empty()) {
                bare.push(format!("{path} {}", arg.get_id()));
            }
        }
        for sub in command.get_subcommands() {
            walk(sub, &format!("{path} {}", sub.get_name()), bare);
        }
    }
    let mut command = <cli::Cli as clap::CommandFactory>::command();
    command.build();
    let mut bare = Vec::new();
    walk(&command, "aspc", &mut bare);
    assert_eq!(bare, Vec::<String>::new());
}
