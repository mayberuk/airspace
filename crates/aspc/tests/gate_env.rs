//! What `aspc` sends of its caller's environment beside a submission.

use std::ffi::OsStr;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::thread::JoinHandle;

use airspace_proto::{Request, RequestOptions};
use serde_json::{Value, json};

const HOME: &str = "/caller/home";
const PATH: &str = "/caller/bin:/usr/bin:/bin";

struct Fixture {
    dir: tempfile::TempDir,
    repo: PathBuf,
}

/// A daemon that lists `options`, answers each connection's one request with the next reply and
/// hangs up.
struct Daemon(JoinHandle<Vec<Value>>);

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        std::fs::write(
            repo.join("airspace.toml"),
            "version = 1\n[steps.unit]\nrun = \"true\"\n[gates]\ndefault = [\"unit\"]\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("vars"), "A=file\nB=file\n").unwrap();
        std::fs::write(
            dir.path().join("machine.toml"),
            "[enforcement]\nconflicts = []\n",
        )
        .unwrap();
        Self { dir, repo }
    }

    fn configure(&self, tables: &str) {
        std::fs::write(
            self.dir.path().join("machine.toml"),
            format!("[enforcement]\nconflicts = []\n{tables}"),
        )
        .unwrap();
    }

    fn daemon(&self, options: &[&str], replies: Vec<Value>) -> Daemon {
        let listener = UnixListener::bind(self.dir.path().join("aspc.sock")).unwrap();
        let mut hello = json!({"type": "hello", "proto": 1, "min_proto": 1,
            "submission_tokens": true, "submission_fingerprints": true,
            "server_version": env!("CARGO_PKG_VERSION"), "pid": 4242});
        if !options.is_empty() {
            hello["server"] = json!({"options": options});
        }
        Daemon(std::thread::spawn(move || {
            replies
                .into_iter()
                .map(|reply| {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut read = || -> Value {
                        let mut line = String::new();
                        reader.read_line(&mut line).unwrap();
                        serde_json::from_str(&line).unwrap()
                    };
                    assert_eq!(read()["type"], "hello");
                    stream.write_all(format!("{hello}\n").as_bytes()).unwrap();
                    let request = read();
                    stream.write_all(format!("{reply}\n").as_bytes()).unwrap();
                    request
                })
                .collect()
        }))
    }

    fn aspc(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aspc"));
        command
            .args(args)
            .current_dir(&self.repo)
            .env_clear()
            .env("AIRSPACE_SOCKET", self.dir.path().join("aspc.sock"))
            .env("AIRSPACE_STATE_DIR", self.dir.path().join("state"))
            .env("AIRSPACE_CONFIG", self.dir.path().join("machine.toml"))
            .env("NO_COLOR", "1")
            .env("HOME", HOME)
            .env("PATH", PATH)
            .env("UNRELATED_TOKEN", "unrelated");
        command
    }

    /// The one message `aspc` sends for `command` to a daemon listing `options`.
    fn sent(&self, options: &[&str], command: &mut Command) -> (Value, Output) {
        let daemon = self.daemon(options, vec![refusal()]);
        let output = command.output().unwrap();
        let mut received = daemon.0.join().unwrap();
        (received.remove(0), output)
    }

    fn gate(&self) -> Command {
        let file = self.dir.path().join("vars");
        self.aspc(&[
            "gate",
            "--env-file",
            file.to_str().unwrap(),
            "--env",
            "B=flag",
        ])
    }
}

fn refusal() -> Value {
    json!({"type": "error", "code": "version_skew", "message": "no"})
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn caller_env(pairs: &[(&str, &str)]) -> Value {
    let env: serde_json::Map<String, Value> = pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), json!(value)))
        .collect();
    json!({"caller_env": env})
}

#[test]
fn each_planned_submission_carries_home_and_path_beside_the_request() {
    for (args, kind) in [
        (None, "submit_gate"),
        (Some(&["repro", "g-1", "--shard", "1"][..]), "submit_repro"),
        (
            Some(
                &[
                    "serial", "prove", "--step", "unit", "--unit", "pkg/a", "--runs", "2",
                ][..],
            ),
            "serial_prove",
        ),
    ] {
        let fixture = Fixture::new();
        fixture.configure("[client]\npass_env = [\"GOPRIVATE\", \"EMPTY\", \"NOT_SET\"]\n");
        let mut command = args.map_or_else(|| fixture.gate(), |args| fixture.aspc(args));
        command
            .env("GOPRIVATE", "git.example.test")
            .env("EMPTY", "");
        let (frame, output) = fixture.sent(&["caller_env"], &mut command);
        assert_eq!(frame["type"], "with_options", "{kind}: {}", stderr(&output));
        assert_eq!(
            frame["options"],
            caller_env(&[
                ("HOME", HOME),
                ("PATH", PATH),
                ("GOPRIVATE", "git.example.test"),
                ("EMPTY", ""),
            ]),
            "{kind}"
        );
        assert_eq!(frame["request"]["type"], kind);
        if kind == "submit_gate" {
            assert_eq!(frame["request"]["env"], json!({"A": "file", "B": "flag"}));
        }
        assert!(!frame.to_string().contains("unrelated"), "{kind}");
    }
}

#[test]
fn a_daemon_that_lists_no_options_is_sent_the_plain_request() {
    let fixture = Fixture::new();
    let (frame, output) = fixture.sent(&[], &mut fixture.gate());
    assert_eq!(frame["type"], "submit_gate", "{}", stderr(&output));
    assert_eq!(frame["env"], json!({"A": "file", "B": "flag"}));
    assert!(!frame.to_string().contains(HOME), "{frame}");
    assert!(!frame.to_string().contains("/caller/bin"), "{frame}");
}

#[test]
fn a_run_sends_no_options() {
    let fixture = Fixture::new();
    let (frame, output) = fixture.sent(&["caller_env"], &mut fixture.aspc(&["run", "--", "true"]));
    assert_eq!(frame["type"], "submit_run", "{}", stderr(&output));
}

#[test]
fn a_value_that_is_not_utf8_is_left_out_with_one_warning_naming_only_the_variable() {
    for (name, kept) in [
        ("PATH", &[("HOME", HOME)][..]),
        ("HOME", &[("PATH", PATH)][..]),
        ("GOPRIVATE", &[("HOME", HOME), ("PATH", PATH)][..]),
    ] {
        let fixture = Fixture::new();
        fixture.configure("[client]\npass_env = [\"GOPRIVATE\"]\n");
        let mut command = fixture.gate();
        command.env(name, OsStr::from_bytes(b"/usr/bin:/bin:/hidden-\xff-value"));
        let (frame, output) = fixture.sent(&["caller_env"], &mut command);
        assert_eq!(frame["options"], caller_env(kept), "{name}");
        let text = stderr(&output);
        let warnings: Vec<&str> = text.lines().filter(|line| line.contains(name)).collect();
        assert_eq!(warnings.len(), 1, "{name}: {text}");
        assert!(!text.contains("hidden-"), "{text}");
    }
}

#[test]
fn a_broken_machine_config_still_sends_home_and_path_and_says_what_is_left_out() {
    let fixture = Fixture::new();
    fixture.configure("[client]\nunknown_key = 1\n");
    // With the guard given, nothing else of a gate submission needs the config.
    let (frame, output) = fixture.sent(&["caller_env"], fixture.gate().args(["--guard", "off"]));
    assert_eq!(
        frame["options"],
        caller_env(&[("HOME", HOME), ("PATH", PATH)])
    );
    assert!(stderr(&output).contains("pass_env"), "{}", stderr(&output));
}

#[test]
fn an_unset_variable_is_left_out_without_a_warning() {
    let fixture = Fixture::new();
    let mut command = fixture.gate();
    command.env_remove("HOME");
    let (frame, output) = fixture.sent(&["caller_env"], &mut command);
    assert_eq!(frame["options"], caller_env(&[("PATH", PATH)]));
    assert!(!stderr(&output).contains("HOME"), "{}", stderr(&output));
}

#[test]
fn a_reattach_names_the_fingerprint_that_covers_the_callers_environment() {
    let fixture = Fixture::new();
    fixture.configure("[client]\npass_env = [\"GOPRIVATE\"]\n");
    let daemon = fixture.daemon(
        &["caller_env"],
        vec![
            json!({"type": "accepted", "id": "g-9", "state": "queued"}),
            refusal(),
        ],
    );
    let output = fixture
        .gate()
        .env("GOPRIVATE", "git.example.test")
        .output()
        .unwrap();
    let received = daemon.0.join().unwrap();
    let request: Request = serde_json::from_value(received[0]["request"].clone()).unwrap();
    let options: RequestOptions = serde_json::from_value(received[0]["options"].clone()).unwrap();
    assert_eq!(
        received[1],
        json!({"type": "attach_submission", "submission_token": request.submission_token(),
            "fingerprint": request.fingerprint_with(&options)}),
        "{}",
        stderr(&output)
    );
    assert_ne!(
        request.fingerprint_with(&options),
        request.submission_fingerprint()
    );
    let mut without = options.clone();
    without.caller_env.remove("GOPRIVATE").unwrap();
    assert_ne!(
        request.fingerprint_with(&options),
        request.fingerprint_with(&without)
    );
}
