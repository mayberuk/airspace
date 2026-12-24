use std::fs;
use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// A HOME in which only the pointer file says where state goes.
struct Env(tempfile::TempDir);

impl Env {
    fn new(pointer: &str) -> Self {
        let env = Self(tempfile::tempdir().unwrap());
        fs::write(
            env.path("machine.toml"),
            "[enforcement]\nmode = 'advisory'\nconflicts = []\n[dashboard]\nenabled = false\n",
        )
        .unwrap();
        let file = env.pointer();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, pointer).unwrap();
        env
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn pointer(&self) -> PathBuf {
        self.path("home/.config/airspace/state-dir")
    }

    fn default_state(&self) -> PathBuf {
        self.path("xdg-state/airspace")
    }

    fn command(&self, binary: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(binary);
        command
            .args(args)
            .current_dir(self.0.path())
            .env("HOME", self.path("home"))
            .env("XDG_STATE_HOME", self.path("xdg-state"))
            .env("XDG_RUNTIME_DIR", self.0.path())
            .env("AIRSPACE_SOCKET", self.path("aspc.sock"))
            .env("AIRSPACE_CONFIG", self.path("machine.toml"))
            .env("NO_COLOR", "1")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("AIRSPACE_STATE_DIR")
            .env_remove("AIRSPACE_JOB_ID")
            .env_remove("AIRSPACE_NO_ROUTE");
        command
    }

    fn aspc(&self, args: &[&str]) -> Output {
        self.command(&aspc(), args).output().unwrap()
    }
}

fn aspc() -> PathBuf {
    env!("CARGO_BIN_EXE_aspc").into()
}

fn airspaced() -> PathBuf {
    let binary = aspc().with_file_name("airspaced");
    assert!(
        binary.is_file(),
        "missing {}; run cargo build -p airspaced",
        binary.display()
    );
    binary
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_daemon_and_its_clients_resolve_one_folder_from_the_pointer() {
    let env = Env::new("");
    let named = env.path("named");
    fs::write(env.pointer(), format!("{}\n", named.display())).unwrap();
    let log = fs::File::create(env.path("daemon.log")).unwrap();
    let mut daemon = Daemon(env.command(&airspaced(), &[]).stderr(log).spawn().unwrap());
    let started = Instant::now();
    while UnixStream::connect(env.path("aspc.sock")).is_err() {
        assert!(
            daemon.0.try_wait().unwrap().is_none() && started.elapsed() < Duration::from_secs(5),
            "{}",
            fs::read_to_string(env.path("daemon.log")).unwrap()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let owner: serde_json::Value =
        serde_json::from_slice(&fs::read(named.join("daemon.json")).unwrap()).unwrap();
    assert_eq!(owner["pid"], daemon.0.id());
    drop(daemon);

    let refused = env.aspc(&["queue"]);

    assert_eq!(refused.status.code(), Some(69), "{}", stderr(&refused));
    assert!(
        stderr(&refused).starts_with(&format!(
            "aspc: the airspace daemon owns {} and is not answering; ",
            named.display()
        )),
        "{}",
        stderr(&refused)
    );
    assert!(!env.default_state().exists());
}

#[test]
fn the_local_fallback_uses_the_pointed_folder() {
    let env = Env::new("");
    let named = env.path("named");
    fs::write(env.pointer(), format!("{}\n", named.display())).unwrap();

    let output = env.aspc(&["queue"]);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(named.join("ledger.jsonl").is_file());
    assert!(!env.default_state().exists());
}

#[test]
fn a_bad_pointer_stops_every_program_with_65() {
    for pointer in ["", "relative/state\n", "/srv/a\n/srv/b\n"] {
        let env = Env::new(pointer);
        for (binary, args) in [
            (aspc(), &["queue"][..]),
            (aspc(), &["status"]),
            (aspc(), &["run", "--", "true"]),
            (airspaced(), &[]),
        ] {
            let output = env.command(&binary, args).output().unwrap();
            let text = stderr(&output);
            assert_eq!(
                output.status.code(),
                Some(65),
                "{pointer:?} {args:?}: {text}"
            );
            assert!(
                text.contains(&env.pointer().display().to_string()),
                "{pointer:?} {args:?}: {text}"
            );
        }
        assert!(!env.default_state().exists(), "{pointer:?}");
    }
}

#[test]
fn a_bad_pointer_leaves_the_hook_routing_by_machine_toml() {
    let env = Env::new("relative\n");
    fs::write(env.path("machine.toml"), "[route]\nheavy = ['make']\n").unwrap();
    let mut child = env
        .command(&aspc(), &["hook", "pre-tool-use"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"tool_name":"Bash","tool_input":{"command":"make all"}}"#)
        .unwrap();

    let output = child.wait_with_output().unwrap();

    assert_eq!(output.status.code(), Some(0));
    let rewrite: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        rewrite["hookSpecificOutput"]["updatedInput"]["command"],
        "aspc run -- make all"
    );
}
