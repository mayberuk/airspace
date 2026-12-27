use std::collections::BTreeMap;
use std::fs;
use std::io::{BufReader, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use airspace_proto::{Message, read_line, write_line};
use serde_json::{Value, json};
use tempfile::TempDir;

const SECRET: &str = "s3cret-value";

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        let fixture = Self(tempfile::tempdir().unwrap());
        fs::create_dir(fixture.path("stubs")).unwrap();
        fs::create_dir(fixture.path("state")).unwrap();
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn stub(&self, program: &str, body: &str) {
        let path = self.path("stubs").join(program);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aspc"));
        command
            .args(args)
            .current_dir(self.0.path())
            .env("AIRSPACE_CONFIG", self.path("machine.toml"))
            .env("AIRSPACE_STATE_DIR", self.path("state"))
            .env("AIRSPACE_SOCKET", self.path("aspc.sock"))
            .env("PATH", self.path("stubs"))
            .env("NO_COLOR", "1")
            .env_remove("AIRSPACE_JOB_ID");
        command
    }

    fn aspc(&self, args: &[&str]) -> Output {
        self.command(args).stdin(Stdio::null()).output().unwrap()
    }

    fn doctor_output(&self, args: &[&str]) -> Output {
        let _ = fs::remove_file(self.path("aspc.sock"));
        let listener = UnixListener::bind(self.path("aspc.sock")).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                for reply in [
                    json!({"type":"hello","proto":1,"min_proto":1,"submission_tokens":true,
                        "submission_fingerprints":true,
                        "server_version":env!("CARGO_PKG_VERSION"),"pid":1}),
                    json!({"type":"doctor","checks":[]}),
                ] {
                    read_line(&mut reader).unwrap().unwrap();
                    let reply: Message = serde_json::from_value(reply).unwrap();
                    write_line(&mut stream, &reply).unwrap();
                }
            });
            self.aspc(args)
        })
    }

    fn doctor(&self) -> (Option<i32>, Vec<Value>, String) {
        let output = self.doctor_output(&["--json", "doctor"]);
        let all = text(&output);
        let doc: Value = serde_json::from_slice(&output.stdout).expect(&all);
        (
            output.status.code(),
            doc["checks"].as_array().unwrap().clone(),
            all,
        )
    }

    fn healthy(&self) {
        self.stub(
            "systemctl",
            "[ \"$*\" = '--user --version' ] && echo 'systemd 254 (254.1)' && echo +PAM",
        );
        self.stub(
            "loginctl",
            &format!(
                "[ \"$*\" = 'show-user {} --property=Linger' ] && echo Linger=yes",
                airspace_host::user_id()
            ),
        );
    }

    /// A ledger as an older version left it, with one record that holds values.
    fn old_ledger(&self, name: &str) -> String {
        let job = json!({"v":1,"rec":{"type":"job_queued","ts":"1970-01-01T00:00:00Z",
            "job":{"id":"j-1","request":"r-1","kind":"run","argv":["true"],"cwd":"/",
                "env":{"TOKEN":SECRET},"threads":{"min":1,"max":1},"mem_bytes":null,
                "preemptible":false,"rerunnable":false,"label":null,"client":null,"repo":null,
                "repo_name":null,"gate":null,"step":null,"shard":null,"seed":0}}});
        let text = format!("{job}\n");
        fs::write(self.path("state").join(name), &text).unwrap();
        text
    }

    fn quarantine(&self) -> PathBuf {
        let folder = self.path("state/legacy-quarantine");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("s-old.log"), "private").unwrap();
        folder
    }

    fn ledger(&self) -> String {
        fs::read_to_string(self.path("state/ledger.jsonl")).unwrap()
    }

    fn state_snapshot(&self) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        fn collect(dir: &Path, entries: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let bytes = if path.is_dir() {
                    collect(&path, entries);
                    None
                } else {
                    Some(fs::read(&path).unwrap())
                };
                entries.insert(path, bytes);
            }
        }
        let mut entries = BTreeMap::new();
        collect(&self.path("state"), &mut entries);
        entries
    }
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn row(checks: &[Value], name: &str) -> (bool, String) {
    let row = checks
        .iter()
        .find(|row| row["name"] == name)
        .unwrap_or_else(|| panic!("no {name} row in {checks:?}"));
    (
        row["ok"].as_bool().unwrap(),
        row["detail"].as_str().unwrap().to_owned(),
    )
}

#[test]
fn systemd_must_be_254_or_newer() {
    let missing = "not found; airspace needs systemd 254 or newer to keep jobs over a restart";
    for (version, ok, detail) in [
        (
            Some("systemd 253 (253.9)"),
            false,
            "version 253; 254 or newer is needed to keep jobs over a restart",
        ),
        (Some("systemd 254 (254.1)"), true, "version 254"),
        (Some("systemd 256~rc1 (x)"), true, "version 256"),
        (None, false, missing),
    ] {
        let fixture = Fixture::new();
        fixture.healthy();
        match version {
            Some(line) => fixture.stub("systemctl", &format!("echo '{line}'")),
            None => fs::remove_file(fixture.path("stubs/systemctl")).unwrap(),
        }

        let (code, checks, all) = fixture.doctor();

        assert_eq!(row(&checks, "systemd"), (ok, detail.to_owned()), "{all}");
        assert_eq!(code, Some(i32::from(!ok)), "{all}");
    }
}

#[test]
fn lingering_is_reported_and_never_fails_doctor() {
    for (body, detail) in [
        ("echo Linger=yes", "on"),
        (
            "echo Linger=no",
            "off: the daemon stops when you log out; turn it on with: loginctl enable-linger",
        ),
        ("exit 1", "state unknown; informational"),
    ] {
        let fixture = Fixture::new();
        fixture.healthy();
        fixture.stub(
            "loginctl",
            &format!(
                "[ \"$*\" = 'show-user {} --property=Linger' ] || exit 2\n{body}",
                airspace_host::user_id()
            ),
        );

        let (code, checks, all) = fixture.doctor();

        assert_eq!(
            row(&checks, "lingering"),
            (true, detail.to_owned()),
            "{all}"
        );
        assert_eq!(code, Some(0), "{all}");

        let output = fixture.doctor_output(&["doctor"]);
        assert_eq!(output.status.code(), Some(0), "{}", text(&output));
        let stdout = String::from_utf8(output.stdout).unwrap();
        let expected = format!("✓ lingering {detail}");
        assert!(stdout.lines().any(|line| line == expected), "{stdout}");
    }
}

#[test]
fn stored_environment_values_are_counted_and_never_shown() {
    let fixture = Fixture::new();
    fixture.healthy();
    let (code, checks, all) = fixture.doctor();
    assert_eq!(row(&checks, "stored environments"), (true, "none".into()));
    assert_eq!(code, Some(0), "{all}");

    let live = fixture.old_ledger("ledger.jsonl");
    fs::write(
        fixture.path("state/ledger.jsonl"),
        format!("{live}{}", live.replace("j-1", "j-2")),
    )
    .unwrap();
    fixture.old_ledger("ledger.jsonl.1");
    let (code, checks, all) = fixture.doctor();
    assert_eq!(
        row(&checks, "stored environments"),
        (
            false,
            "3 records in 2 files hold environment values in plain text; stop the daemon and run \
             aspc state purge-legacy"
                .into()
        )
    );
    assert_eq!(code, Some(1), "{all}");
    assert!(!all.contains(SECRET) && !all.contains("TOKEN"), "{all}");

    let file = fixture.path("state/ledger.jsonl.1");
    fs::write(&file, format!("{{\"v\":1,\"rec\":\"{SECRET}\"}}\n")).unwrap();
    for is_directory in [false, true] {
        if is_directory {
            fs::remove_file(&file).unwrap();
            fs::create_dir(&file).unwrap();
        }
        let (code, checks, all) = fixture.doctor();
        let (ok, detail) = row(&checks, "stored environments");
        assert!(!ok && detail.contains(file.to_str().unwrap()), "{detail}");
        assert_eq!(code, Some(1), "{all}");
        assert!(!all.contains(SECRET), "{all}");
    }
}

#[test]
fn quarantined_logs_are_named_beside_stored_values_and_kept() {
    let fixture = Fixture::new();
    fixture.healthy();
    let folder = fixture.path("state/legacy-quarantine");
    fs::create_dir(&folder).unwrap();
    let (code, checks, all) = fixture.doctor();
    assert_eq!(row(&checks, "stored environments"), (true, "none".into()));
    assert_eq!(code, Some(0), "{all}");

    fixture.quarantine();
    let logs = format!(
        "logs of old setup hooks may hold environment values: {}; read them, then stop the daemon \
         and run aspc state purge-legacy",
        folder.display()
    );
    let (code, checks, all) = fixture.doctor();
    assert_eq!(
        row(&checks, "stored environments"),
        (false, logs.clone()),
        "{all}"
    );
    assert_eq!(code, Some(1), "{all}");

    fixture.old_ledger("ledger.jsonl");
    let (code, checks, all) = fixture.doctor();
    let both = format!(
        "1 records in 1 files hold environment values in plain text; stop the daemon and run aspc \
         state purge-legacy; {logs}"
    );
    assert_eq!(row(&checks, "stored environments"), (false, both), "{all}");
    assert_eq!(code, Some(1), "{all}");
    assert_eq!(
        fs::read_to_string(folder.join("s-old.log")).unwrap(),
        "private"
    );

    fs::remove_file(fixture.path("state/ledger.jsonl")).unwrap();
    fs::remove_dir_all(&folder).unwrap();
    fs::write(&folder, "no folder").unwrap();
    let (_, checks, all) = fixture.doctor();
    assert_eq!(row(&checks, "stored environments"), (false, logs), "{all}");
}

#[test]
fn purge_without_yes_or_a_terminal_changes_nothing() {
    let fixture = Fixture::new();
    fixture.old_ledger("ledger.jsonl");
    fixture.quarantine();
    let before = fixture.state_snapshot();
    let args = ["state", "purge-legacy"];
    for with_input in [false, true] {
        let output = if with_input {
            let mut child = fixture
                .command(&args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(b"y\n").unwrap();
            child.wait_with_output().unwrap()
        } else {
            fixture.aspc(&args)
        };
        let all = text(&output);
        assert_eq!(output.status.code(), Some(64), "{all}");
        assert!(all.contains("--yes"), "{all}");
        assert!(all.contains("1 records in 1 files"), "{all}");
        assert!(!all.contains(SECRET), "{all}");
        assert_eq!(fixture.state_snapshot(), before);
    }
}

#[test]
fn a_confirmed_purge_clears_the_values_and_the_quarantine() {
    let fixture = Fixture::new();
    let ledger = fixture.old_ledger("ledger.jsonl");
    let quarantine = fixture.quarantine();

    let output = fixture.aspc(&["state", "purge-legacy", "--yes"]);

    let all = text(&output);
    assert_eq!(output.status.code(), Some(0), "{all}");
    assert!(
        all.contains("removed environment values from 1 records in 1 files"),
        "{all}"
    );
    assert!(!all.contains(SECRET), "{all}");
    let mut expected: Value = serde_json::from_str(&ledger).unwrap();
    expected["rec"]["job"]["env"] = json!({});
    assert_eq!(
        serde_json::from_str::<Value>(&fixture.ledger()).unwrap(),
        expected
    );
    assert!(!quarantine.exists());

    let again = fixture.aspc(&["state", "purge-legacy", "--yes"]);
    assert_eq!(again.status.code(), Some(0), "{}", text(&again));
    assert!(
        text(&again).contains("0 records in 0 files"),
        "{}",
        text(&again)
    );
}

#[test]
fn purge_refuses_while_the_state_folder_is_owned() {
    let fixture = Fixture::new();
    fixture.old_ledger("ledger.jsonl");
    fixture.quarantine();
    let _owner = airspace_store::lock_state_dir(&fixture.path("state")).unwrap();
    let before = fixture.state_snapshot();
    let expected = format!(
        "the airspace daemon is using {}; stop it first with: \
         systemctl --user stop airspace.service",
        fixture.path("state").display()
    );
    for terminal in [false, true] {
        let output = if terminal {
            purge_on_a_terminal(&fixture, "y\n")
        } else {
            fixture.aspc(&["state", "purge-legacy", "--yes"])
        };
        let all = text(&output);
        assert_eq!(output.status.code(), Some(69), "{all}");
        assert!(all.contains(&expected), "{all}");
        assert_eq!(fixture.state_snapshot(), before);
    }
}

#[test]
fn purge_names_a_file_it_cannot_decode() {
    let fixture = Fixture::new();
    let broken = format!("{{\"v\":1,\"rec\":\"{SECRET}\"}}\n");
    fs::write(fixture.path("state/ledger.jsonl"), &broken).unwrap();

    let output = fixture.aspc(&["state", "purge-legacy", "--yes"]);

    let all = text(&output);
    assert_eq!(output.status.code(), Some(70), "{all}");
    let file = fixture.path("state/ledger.jsonl");
    assert!(all.contains(file.to_str().unwrap()), "{all}");
    assert!(!all.contains(SECRET), "{all}");
    assert_eq!(fixture.ledger(), broken);
}

#[test]
fn an_offline_doctor_names_an_unreadable_ledger_without_quoting_it() {
    let fixture = Fixture::new();
    fixture.healthy();
    let good = fixture.old_ledger("ledger.jsonl");
    let bad = good.replace(
        &format!("{{\"TOKEN\":\"{SECRET}\"}}"),
        &format!("\"TOKEN={SECRET}\""),
    );
    assert_ne!(bad, good);
    let file = fixture.path("state/ledger.jsonl");
    fs::write(&file, format!("{good}{bad}")).unwrap();

    let output = fixture.aspc(&["--json", "doctor"]);

    let all = text(&output);
    let doc: Value = serde_json::from_slice(&output.stdout).expect(&all);
    let (ok, detail) = row(doc["checks"].as_array().unwrap(), "state-dir");
    let named = format!("{}: line 2 does not decode", file.display());
    assert!(!ok && detail.contains(&named), "{detail}");
    assert_eq!(output.status.code(), Some(1), "{all}");
    assert!(!all.contains(SECRET) && !all.contains("TOKEN"), "{all}");
}

/// Runs the purge under a terminal that `script` makes, and types `answer`.
fn purge_on_a_terminal(fixture: &Fixture, answer: &str) -> Output {
    let script = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|folder| folder.join("script"))
        .find(|path| path.is_file())
        .expect("util-linux script");
    let mut command = Command::new(script);
    command
        .args(["-qec", "\"$ASPC\" state purge-legacy", "/dev/null"])
        .env("ASPC", env!("CARGO_BIN_EXE_aspc"))
        .env("SHELL", "/bin/sh")
        .env("AIRSPACE_CONFIG", fixture.path("machine.toml"))
        .env("AIRSPACE_STATE_DIR", fixture.path("state"))
        .env("AIRSPACE_SOCKET", fixture.path("aspc.sock"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(answer.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    drop(input);
    output
}

#[test]
fn purge_asks_on_a_terminal_and_acts_only_on_yes() {
    let question = "Remove environment values from 1 records in 1 files? \
                    This cannot be undone. [y/N]";
    for (answer, removes) in [("y\n", true), ("n\n", false), ("\n", false)] {
        let fixture = Fixture::new();
        let ledger = fixture.old_ledger("ledger.jsonl");

        let output = purge_on_a_terminal(&fixture, answer);

        let all = text(&output);
        assert_eq!(output.status.code(), Some(0), "{answer:?}: {all}");
        assert!(all.contains(question), "{answer:?}: {all}");
        assert!(!all.contains(SECRET), "{all}");
        if removes {
            let mut expected: Value = serde_json::from_str(&ledger).unwrap();
            expected["rec"]["job"]["env"] = json!({});
            assert_eq!(
                serde_json::from_str::<Value>(&fixture.ledger()).unwrap(),
                expected
            );
        } else {
            assert_eq!(fixture.ledger(), ledger, "{answer:?}: {all}");
        }
    }
}

#[test]
fn purge_help_describes_the_ledger_and_daemon_requirement() {
    let fixture = Fixture::new();
    let output = fixture.aspc(&["state", "purge-legacy", "--help"]);
    let all = text(&output);
    assert!(output.status.success(), "{all}");
    assert!(all.contains("older versions stored in the ledger"), "{all}");
    assert!(all.contains("The daemon must be stopped"), "{all}");
}

#[test]
fn an_update_by_install_sh_mentions_the_flag_for_a_machine_without_ci() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.path("prefix/bin")).unwrap();
    fs::write(fixture.path("prefix/bin/aspc"), "old").unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/install.sh");

    let output = Command::new("bash")
        .arg(script)
        .args(["--dry-run", "--bundle"])
        .arg(fixture.path("stubs"))
        .env("HOME", fixture.path("home"))
        .env("PREFIX", fixture.path("prefix"))
        .env("AIRSPACE_LIB_DIR", fixture.path("lib"))
        .env("SYSTEMD_USER_DIR", fixture.path("units"))
        .env_remove("AIRSPACE_UNIT")
        .stdin(Stdio::null())
        .output()
        .unwrap();

    let out = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines[lines.len() - 2],
        "no CI on this machine? add --no-ci-fence",
        "{out}"
    );
    assert!(
        lines[lines.len() - 1].ends_with(" upgrade --when-safe"),
        "{out}"
    );
}
