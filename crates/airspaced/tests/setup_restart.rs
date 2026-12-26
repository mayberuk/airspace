//! A real `airspaced`, killed around a real setup hook that must have its effect once.

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use support::{Scope, TestDaemon, wait_bounded};

const HANG: Duration = Duration::from_secs(30);
const MARKER: &str = "private-marker-612";
const DECLARATION: &str = "version = 1
[resources.db]
setup = 'sh ../setup.sh {name}'
teardown = 'sh ../teardown.sh {name}'
[steps.unit]
run = 'sh ../unit.sh'
uses = ['db']
[gates]
default = ['unit']
";
/// Each script notes its run, then waits for the test. The wait ends by itself if the test is gone.
const SCRIPT: &str = r#"
printf '%s\n' "$1" >> ../NAME.runs
tries=0
while [ ! -e ../NAME.go ] && [ "$tries" -lt 600 ]; do
    tries=$((tries + 1))
    sleep 0.05
done
"#;

/// `TestDaemon` hands the daemon this process's environment, so the test runs itself again with
/// the file store announced rather than changing its own.
fn with_file_store(test: &str, body: impl FnOnce()) {
    if std::env::var_os("SETUP_RESTART_CHILD").is_some() {
        return body();
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env("SETUP_RESTART_CHILD", "1")
        .env("FDSTORE", "2048")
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

struct World {
    scope: Scope,
    daemon: TestDaemon,
}

impl World {
    fn new() -> Self {
        let scope = Scope::new();
        let config = scope.path("machine.toml");
        let machine = fs::read_to_string(&config).unwrap();
        fs::write(
            &config,
            format!("{machine}[resources]\nidle_teardown = '1ms'\n"),
        )
        .unwrap();
        fs::write(scope.repo().join("airspace.toml"), DECLARATION).unwrap();
        fs::write(scope.path("exports"), format!("DB_URL={MARKER}\n")).unwrap();
        for (name, rest) in [
            ("setup", "cat ../exports"),
            ("unit", "printf '%s' \"$DB_URL\" > ../seen"),
            ("teardown", ""),
        ] {
            let script = SCRIPT.replace("NAME", name);
            fs::write(scope.path(&format!("{name}.sh")), script + rest).unwrap();
        }
        let daemon = TestDaemon::start(&scope);
        Self { scope, daemon }
    }

    fn hold_starts(&self, hold: bool) {
        let args: &[&str] = if hold {
            &["hold", "starts", "--for", "1h"]
        } else {
            &["release", "starts"]
        };
        assert!(self.daemon.aspc(args).status().unwrap().success());
    }

    fn submit(&self) -> Child {
        self.daemon
            .aspc(&["--no-local", "gate", "default"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn runs(&self, script: &str) -> Vec<String> {
        let path = self.scope.path(&format!("{script}.runs"));
        let text = fs::read_to_string(path).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }

    fn wait_for(&self, script: &str) {
        wait_until(script, || !self.runs(script).is_empty());
    }

    fn let_end(&self, script: &str) {
        fs::write(self.scope.path(&format!("{script}.go")), "").unwrap();
    }

    fn hook_exits(&self) -> usize {
        let hooks = self.daemon.state().join("hooks");
        let ended = |path: &PathBuf| path.to_str().unwrap().ends_with(".exit.json");
        files(&hooks).iter().filter(|path| ended(path)).count()
    }

    /// Has the setup's processes killed if the test fails before it lets them end.
    fn record_hook(&self, kind: &str) {
        let record = files(&self.daemon.state().join("instances"))
            .into_iter()
            .find(|path| path.to_str().unwrap().ends_with(&format!(".{kind}.json")))
            .expect("a record of the running hook");
        let record: Value = serde_json::from_slice(&fs::read(record).unwrap()).unwrap();
        let pid = u32::try_from(record["pid"].as_u64().unwrap()).unwrap();
        self.scope.record_session(pid);
    }

    fn check_no_file_has_the_export(&self) {
        let mut kept = files(self.daemon.state());
        kept.push(self.scope.path("daemon.log"));
        assert!(kept.len() > 3, "{kept:?}");
        for path in kept {
            let bytes = fs::read(&path).unwrap();
            let found = bytes
                .windows(MARKER.len())
                .any(|window| window == MARKER.as_bytes());
            assert!(!found, "{}", path.display());
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Killed {
    BeforeTheSetup,
    DuringTheSetup,
    OnceTheSetupHadEnded,
    DuringTheShard,
    DuringTheTeardown,
}

fn setup_runs_once(killed: Killed) {
    let mut world = World::new();
    world.hold_starts(true);
    let client = world.submit();
    let ledger = world.daemon.state().join("ledger.jsonl");
    wait_until("the queued shard", || {
        fs::read_to_string(&ledger).is_ok_and(|text| text.contains("\"job_queued\""))
    });
    if killed == Killed::BeforeTheSetup {
        world.daemon.kill();
        world.daemon.restart();
        assert_eq!(world.runs("setup"), [] as [String; 0]);
    }
    world.hold_starts(false);

    world.wait_for("setup");
    world.record_hook("setup");
    if killed == Killed::DuringTheSetup {
        world.daemon.kill();
        world.check_no_file_has_the_export();
        world.daemon.restart();
    }
    if killed == Killed::OnceTheSetupHadEnded {
        world.daemon.kill();
        world.let_end("setup");
        wait_until("the end of the setup", || world.hook_exits() == 1);
        world.check_no_file_has_the_export();
        world.daemon.restart();
    }
    world.let_end("setup");

    world.wait_for("unit");
    if killed == Killed::DuringTheShard {
        world.daemon.kill();
        world.check_no_file_has_the_export();
        world.daemon.restart();
    }
    world.let_end("unit");

    world.wait_for("teardown");
    world.record_hook("teardown");
    if killed == Killed::DuringTheTeardown {
        world.daemon.kill();
        world.daemon.restart();
    }
    world.let_end("teardown");

    finish(&world, client, killed);
}

fn finish(world: &World, mut client: Child, killed: Killed) {
    let status = wait_bounded(&mut client);
    let output = client.wait_with_output().unwrap();
    assert_eq!(status.code(), Some(0), "{killed:?}: {output:?}");
    wait_until("the release of the stored inputs", || {
        world.scope.manager().stored().is_empty()
    });
    let set_up = world.runs("setup");
    assert_eq!(set_up.len(), 1, "{killed:?}: {set_up:?}");
    assert_eq!(world.runs("unit").len(), 1, "{killed:?}");
    assert_eq!(world.runs("teardown"), set_up, "{killed:?}");
    let seen = fs::read_to_string(world.scope.path("seen")).unwrap();
    assert_eq!(seen, MARKER, "{killed:?}");
    world.check_no_file_has_the_export();
}

#[test]
fn a_setup_has_its_effect_once_whenever_the_daemon_is_killed() {
    with_file_store(
        "a_setup_has_its_effect_once_whenever_the_daemon_is_killed",
        || {
            for killed in [
                Killed::BeforeTheSetup,
                Killed::DuringTheSetup,
                Killed::OnceTheSetupHadEnded,
                Killed::DuringTheShard,
                Killed::DuringTheTeardown,
            ] {
                setup_runs_once(killed);
            }
        },
    );
}
