//! What the programs the real `airspaced` runs for itself inherit from it.

#[allow(dead_code)]
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::process::{Child, Stdio};
use std::time::Duration;

use support::Scope;

const HANG: Duration = Duration::from_secs(30);

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Clone, Copy, PartialEq)]
enum FoundOn {
    DaemonPath,
    CallerPath,
}

// Runs one gate on a daemon that was started with a soft open-file limit of 512, with a stand-in
// for `program` on the `PATH` the daemon looks it up in. Returns what each run of the stand-in was
// given.
fn inherited_by(program: &str, found_on: FoundOn, declaration: &str, gate: &[&str]) -> Vec<String> {
    let scope = Scope::new();
    fs::write(scope.repo().join("airspace.toml"), declaration).unwrap();
    let stand_ins = scope.path("daemon-bin");
    fs::create_dir(&stand_ins).unwrap();
    let seen = scope.path("seen");
    let script = format!(
        "#!/bin/sh\n\
         echo \"$(ulimit -Sn) ${{NOTIFY_SOCKET-unset}}\" >>'{}'\n\
         if [ \"$1\" = list ]; then pwd; fi\n",
        seen.display()
    );
    let stand_in = stand_ins.join(program);
    fs::write(&stand_in, script).unwrap();
    fs::set_permissions(&stand_in, fs::Permissions::from_mode(0o700)).unwrap();

    let notify = scope.path("ready.sock");
    let ready = UnixDatagram::bind(&notify).unwrap();
    ready.set_read_timeout(Some(HANG)).unwrap();
    let mut daemon = scope.command("/bin/sh");
    let mut path = stand_ins.into_os_string();
    path.push(":");
    path.push(
        daemon
            .get_envs()
            .find_map(|(name, value)| value.filter(|_| name == "PATH"))
            .unwrap(),
    );
    if found_on == FoundOn::DaemonPath {
        daemon.env("PATH", &path);
    }
    let _daemon = Killed(
        daemon
            .args(["-c", r#"ulimit -Sn 512 && exec "$0""#])
            .arg(env!("CARGO_BIN_EXE_airspaced"))
            .env("NOTIFY_SOCKET", &notify)
            .env_remove("FDSTORE")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut message = [0; 64];
    let length = ready.recv(&mut message).unwrap();
    assert_eq!(&message[..length], b"READY=1");

    let aspc = Path::new(env!("CARGO_BIN_EXE_airspaced")).with_file_name("aspc");
    let mut caller = scope.command(aspc);
    if found_on == FoundOn::CallerPath {
        caller.env("PATH", &path);
    }
    let output = caller
        .args(["--no-local", "gate", "--guard", "off"])
        .args(gate)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    fs::read_to_string(seen)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_git_that_finds_changed_files_to_lint_is_given_nothing_of_the_daemons() {
    let declaration = "version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n";

    let seen = inherited_by("git", FoundOn::DaemonPath, declaration, &["--base", "HEAD"]);

    assert_eq!(seen, ["512 unset", "512 unset"]);
}

#[test]
fn the_go_that_lists_packages_is_given_nothing_of_the_daemons() {
    let declaration = "version = 1\n[steps.unit]\nrun = 'true {units}'\nunits = ['go:./...']\n\
                       [gates]\ndefault = ['unit']\n";

    let seen = inherited_by("go", FoundOn::CallerPath, declaration, &[]);

    assert_eq!(seen, ["512 unset"]);
}
