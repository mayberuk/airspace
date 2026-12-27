//! What this machine has to offer before setup touches it.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};
use serde::Serialize;

use super::plan::Release;
use crate::env_var;
use crate::layout::Layout;
use crate::upgrade::service::{Service, Systemd};

const MANAGER_LIMIT: Duration = Duration::from_secs(5);
const PATH_LINE: &str = "export PATH=\"$HOME/.local/bin:$PATH\"";

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub ok: bool,
    pub required: bool,
    pub detail: String,
    pub fix: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Installed {
    Nothing,
    Versioned(Release),
    /// An install whose binaries are files, from before version folders.
    Plain,
    /// The first thing found that no install of airspace leaves behind.
    Unknown(PathBuf),
    /// A service unit, where nothing is installed, that setup cannot prove is its own.
    Unit {
        path: PathBuf,
        fault: UnitFault,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnitFault {
    Running,
    /// Not byte for byte the unit that this release installs.
    Different,
    /// systemd takes the unit from a file other than the layout's.
    Elsewhere,
    Unreadable,
}

/// Judged the way `install.sh` and the upgrade judge it, but without writing, which
/// [`Layout::installed`] does for a plain install.
pub fn installed(layout: &Layout) -> Installed {
    let current = layout.lib.join("current");
    let mut foreign = None;
    for name in ["aspc", "airspaced"] {
        let path = layout.bin.join(name);
        let Ok(metadata) = path.symlink_metadata() else {
            continue;
        };
        if metadata.is_file() {
            // The upgrade knows a plain install by its daemon.
            if layout
                .bin
                .join("airspaced")
                .symlink_metadata()
                .is_ok_and(|daemon| daemon.is_file())
            {
                return Installed::Plain;
            }
            foreign.get_or_insert(path);
        } else if !fs::read_link(&path).is_ok_and(|target| target.starts_with(&current)) {
            foreign.get_or_insert(path);
        }
    }
    if let Some(path) = foreign {
        return Installed::Unknown(path);
    }
    if current.symlink_metadata().is_err() {
        return Installed::Nothing;
    }
    match layout.current() {
        Ok(Some(version)) => Installed::Versioned(Release {
            commit: version.manifest.commit,
            version: version.manifest.version,
        }),
        _ => Installed::Unknown(current),
    }
}

/// `install.sh` overwrites and restarts the unit, so with nothing installed it has to be either
/// absent everywhere, or the stopped one that a failed first install of this same release left.
pub fn unaccounted_unit(layout: &Layout, bundle: Option<&Path>) -> Option<Installed> {
    let systemd = Systemd {
        mount: "/sys/fs/cgroup".into(),
    };
    judge_unit(layout, bundle, &systemd)
}

fn judge_unit(layout: &Layout, bundle: Option<&Path>, service: &dyn Service) -> Option<Installed> {
    let path = layout.units.join(&layout.unit);
    let refuse = |path: PathBuf, fault| Some(Installed::Unit { path, fault });
    let show = |property| service.show(&layout.unit, property);
    let data = match path.symlink_metadata() {
        Ok(data) => Some(data),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return refuse(path, UnitFault::Unreadable),
    };
    let Some(data) = data else {
        return match show("LoadState").as_deref() {
            Ok("not-found") => None,
            Ok(_) => match show("FragmentPath") {
                Ok(loaded) if !loaded.is_empty() => refuse(loaded.into(), UnitFault::Elsewhere),
                _ => refuse(path, UnitFault::Unreadable),
            },
            Err(_) => refuse(path, UnitFault::Unreadable),
        };
    };
    match show("ActiveState").as_deref() {
        Ok("inactive" | "failed") => {}
        Ok(_) => return refuse(path, UnitFault::Running),
        Err(_) => return refuse(path, UnitFault::Unreadable),
    }
    let ours = data.is_file()
        && bundle.is_some_and(|bundle| {
            // As `install.sh` writes it under another unit name.
            fs::read_to_string(bundle.join("units/airspace.service")).is_ok_and(|unit| {
                let unit = unit.replace("airspace-jobs.service", &layout.holder_unit());
                fs::read(&path).is_ok_and(|text| text == unit.as_bytes())
            })
        });
    if !ours {
        return refuse(path, UnitFault::Different);
    }
    match show("FragmentPath") {
        // Empty where the unit folder is not one that systemd searches.
        Ok(loaded) if loaded.is_empty() || Path::new(&loaded) == path => None,
        Ok(loaded) => refuse(loaded.into(), UnitFault::Elsewhere),
        Err(_) => refuse(path, UnitFault::Unreadable),
    }
}

/// What the checks are judged from.
pub struct Host {
    pub os: &'static str,
    pub arch: &'static str,
    pub uid: u32,
    pub sudo: bool,
    pub systemd: (bool, String),
    /// The user manager's control group, when it answers.
    pub manager: Option<String>,
    pub booted_by_systemd: bool,
    pub cgroup_root: PathBuf,
    pub path: Option<OsString>,
    pub bin: PathBuf,
}

impl Host {
    pub fn probe(layout: &Layout, systemd: (bool, String)) -> Self {
        Self {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            uid: airspace_host::user_id(),
            sudo: env_var("SUDO_USER").is_some_and(|user| !user.is_empty()),
            systemd,
            manager: manager_group(),
            booted_by_systemd: Path::new("/run/systemd/system").is_dir(),
            cgroup_root: "/sys/fs/cgroup".into(),
            path: env_var("PATH"),
            bin: layout.bin.clone(),
        }
    }
}

fn manager_group() -> Option<String> {
    let mut child = Command::new("systemctl")
        .args(["--user", "show", "-p", "ControlGroup", "--value"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < MANAGER_LIMIT => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
                let _ = child.wait();
                return None;
            }
        }
    };
    let mut text = String::new();
    io::Read::take(child.stdout.take()?, 4096)
        .read_to_string(&mut text)
        .ok()?;
    let group = text.trim();
    (status.success() && group.starts_with('/')).then(|| group.to_owned())
}

pub fn run(host: &Host, installed: &Installed) -> Vec<Check> {
    vec![
        platform(host),
        account(host),
        systemd(host),
        user_manager(host),
        cgroup(host),
        path(host),
        install(installed),
    ]
}

fn pass(name: &'static str, detail: impl Into<String>) -> Check {
    Check {
        name,
        ok: true,
        required: name != "path",
        detail: detail.into(),
        fix: None,
    }
}

fn fail(name: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Check {
    Check {
        ok: false,
        fix: Some(fix.into()),
        ..pass(name, detail)
    }
}

fn platform(host: &Host) -> Check {
    if host.os == "linux" && matches!(host.arch, "x86_64" | "aarch64") {
        pass("platform", format!("{} Linux", host.arch))
    } else {
        fail(
            "platform",
            format!("{} on {} is not supported", host.os, host.arch),
            "use x86-64 or 64-bit ARM Linux",
        )
    }
}

fn account(host: &Host) -> Check {
    match (host.uid, host.sudo) {
        (0, true) => fail(
            "account",
            "started with sudo",
            "run it without sudo, as the account that will use airspace",
        ),
        (0, false) => pass("account", "root; jobs will run as root"),
        (uid, _) => pass("account", format!("user id {uid}; jobs will run as you")),
    }
}

fn systemd(host: &Host) -> Check {
    let (ok, detail) = &host.systemd;
    if *ok {
        pass("systemd", detail)
    } else {
        fail(
            "systemd",
            detail,
            "use a distribution release with systemd 254 or newer",
        )
    }
}

fn user_manager(host: &Host) -> Check {
    if host.manager.is_some() {
        return pass("user-manager", "the systemd user manager answers");
    }
    let fix = if host.booted_by_systemd {
        "log in directly (a console or SSH), not with su or sudo -i, then try again"
    } else {
        "this system was not started with systemd; in WSL, set systemd=true in /etc/wsl.conf \
         and restart it"
    };
    fail(
        "user-manager",
        "the systemd user manager does not answer",
        fix,
    )
}

fn cgroup(host: &Host) -> Check {
    if !host.cgroup_root.join("cgroup.controllers").is_file() {
        return fail(
            "cgroup",
            "cgroup v2 is not mounted",
            "start the machine with systemd.unified_cgroup_hierarchy=1",
        );
    }
    let Some(group) = &host.manager else {
        return pass(
            "cgroup",
            "cgroup v2; the controllers are checked once the user manager answers",
        );
    };
    let listed = host
        .cgroup_root
        .join(group.trim_start_matches('/'))
        .join("cgroup.controllers");
    let listed = fs::read_to_string(listed).unwrap_or_default();
    let missing: Vec<&str> = ["cpu", "memory"]
        .into_iter()
        .filter(|wanted| !listed.split_whitespace().any(|found| found == *wanted))
        .collect();
    if missing.is_empty() {
        return pass("cgroup", "cgroup v2 with the cpu and memory controllers");
    }
    fail(
        "cgroup",
        format!(
            "the user manager lacks these controllers: {}",
            missing.join(", ")
        ),
        "add Delegate=cpu memory pids in a drop-in for user@.service, then log in again",
    )
}

fn path(host: &Host) -> Check {
    let bin = host.bin.display();
    let listed = host
        .path
        .as_ref()
        .is_some_and(|path| std::env::split_paths(path).any(|folder| folder == host.bin));
    if listed {
        pass("path", format!("{bin} is on PATH"))
    } else {
        Check {
            required: false,
            ..fail(
                "path",
                format!("{bin} is not on PATH"),
                format!("add this line to your shell's start-up file: {PATH_LINE}"),
            )
        }
    }
}

fn install(installed: &Installed) -> Check {
    match installed {
        Installed::Nothing => pass("install", "nothing is installed"),
        Installed::Versioned(release) => pass(
            "install",
            format!(
                "version {} (commit {}) is installed",
                release.version, release.commit
            ),
        ),
        Installed::Plain => pass("install", "an older install without version folders"),
        Installed::Unknown(path) => fail(
            "install",
            format!("setup does not know this file: {}", path.display()),
            "move it away, then run setup again",
        ),
        Installed::Unit { path, fault } => unit_check(path, *fault),
    }
}

fn unit_check(path: &Path, fault: UnitFault) -> Check {
    let unit = path.file_name().unwrap_or_default().to_string_lossy();
    let at = path.display();
    let why = match fault {
        UnitFault::Running => "is running",
        UnitFault::Different => "differs from the one in this release",
        UnitFault::Elsewhere => "is not the one that setup would install",
        UnitFault::Unreadable => "cannot be checked",
    };
    let fix = match fault {
        UnitFault::Running | UnitFault::Different => format!(
            "if it may be replaced, run: systemctl --user stop {unit}; move the file away, then \
             run setup again"
        ),
        UnitFault::Elsewhere => format!(
            "if it may be replaced, run: systemctl --user stop {unit}; remove {at}, run \
             systemctl --user daemon-reload, then run setup again"
        ),
        UnitFault::Unreadable => format!(
            "make sure that this answers and that the file can be read, then run setup again: \
             systemctl --user show -p LoadState -p ActiveState -p FragmentPath {unit}"
        ),
    };
    fail(
        "install",
        format!("airspace is not installed, but the service unit {at} {why}"),
        fix,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn healthy(root: &Path) -> Host {
        fs::write(root.join("cgroup.controllers"), "cpuset cpu memory pids\n").unwrap();
        fs::create_dir_all(root.join("user")).unwrap();
        fs::write(root.join("user/cgroup.controllers"), "cpu memory pids\n").unwrap();
        Host {
            os: "linux",
            arch: "x86_64",
            uid: 1000,
            sudo: false,
            systemd: (true, "version 257".into()),
            manager: Some("/user".into()),
            booted_by_systemd: true,
            cgroup_root: root.to_owned(),
            path: Some("/usr/bin:/home/a/.local/bin".into()),
            bin: "/home/a/.local/bin".into(),
        }
    }

    /// The only check that fails after `change`, as `(name, required, detail, fix)`.
    fn only_failure(change: impl FnOnce(&mut Host, &Path)) -> (&'static str, bool, String, String) {
        let root = tempfile::tempdir().unwrap();
        let mut host = healthy(root.path());
        change(&mut host, root.path());
        let checks = run(&host, &Installed::Nothing);
        assert_eq!(checks.len(), 7);
        let failed: Vec<_> = checks.into_iter().filter(|check| !check.ok).collect();
        assert_eq!(failed.len(), 1, "{failed:?}");
        let check = failed.into_iter().next().unwrap();
        (check.name, check.required, check.detail, check.fix.unwrap())
    }

    #[test]
    fn a_healthy_host_passes_every_check() {
        let root = tempfile::tempdir().unwrap();
        let checks = run(&healthy(root.path()), &Installed::Nothing);
        let names: Vec<_> = checks.iter().map(|check| (check.name, check.ok)).collect();
        assert_eq!(
            names,
            [
                "platform",
                "account",
                "systemd",
                "user-manager",
                "cgroup",
                "path",
                "install"
            ]
            .map(|name| (name, true))
        );
    }

    type Change = Box<dyn FnOnce(&mut Host, &Path)>;

    #[test]
    fn each_check_fails_alone_with_its_fix() {
        let log_in = "log in directly (a console or SSH), not with su or sudo -i, then try again";
        let delegate =
            "add Delegate=cpu memory pids in a drop-in for user@.service, then log in again";
        let cases: [(Change, &str, &str, &str); 8] = [
            (
                Box::new(|host, _| host.arch = "riscv64"),
                "platform",
                "linux on riscv64 is not supported",
                "use x86-64 or 64-bit ARM Linux",
            ),
            (
                Box::new(|host, _| (host.uid, host.sudo) = (0, true)),
                "account",
                "started with sudo",
                "run it without sudo, as the account that will use airspace",
            ),
            (
                Box::new(|host, _| host.systemd = (false, "version 253; old".into())),
                "systemd",
                "version 253; old",
                "use a distribution release with systemd 254 or newer",
            ),
            (
                Box::new(|host, _| host.manager = None),
                "user-manager",
                "the systemd user manager does not answer",
                log_in,
            ),
            (
                Box::new(|host, _| (host.manager, host.booted_by_systemd) = (None, false)),
                "user-manager",
                "the systemd user manager does not answer",
                "this system was not started with systemd; in WSL, set systemd=true in \
                 /etc/wsl.conf and restart it",
            ),
            (
                Box::new(|_, root| fs::remove_file(root.join("cgroup.controllers")).unwrap()),
                "cgroup",
                "cgroup v2 is not mounted",
                "start the machine with systemd.unified_cgroup_hierarchy=1",
            ),
            (
                Box::new(|_, root| {
                    fs::write(root.join("user/cgroup.controllers"), "cpuset memory\n").unwrap();
                }),
                "cgroup",
                "the user manager lacks these controllers: cpu",
                delegate,
            ),
            (
                Box::new(|host, _| host.manager = Some("/absent".into())),
                "cgroup",
                "the user manager lacks these controllers: cpu, memory",
                delegate,
            ),
        ];
        for (change, name, detail, fix) in cases {
            assert_eq!(
                only_failure(change),
                (name, true, detail.to_owned(), fix.to_owned())
            );
        }
    }

    struct Manager {
        load: &'static str,
        active: &'static str,
        fragment: String,
    }

    impl Service for Manager {
        fn show(&self, _: &str, property: &str) -> Result<String, String> {
            let value = match property {
                "LoadState" => self.load,
                "ActiveState" => self.active,
                "FragmentPath" => &self.fragment,
                _ => "",
            };
            if value == "?" {
                Err("no answer".into())
            } else {
                Ok(value.to_owned())
            }
        }
        fn stop(&self, _: &str) -> Result<(), String> {
            unreachable!()
        }
        fn start(&self, _: &str) -> Result<(), String> {
            unreachable!()
        }
        fn restart(&self, _: &str) -> Result<(), String> {
            unreachable!()
        }
        fn reload(&self) -> Result<(), String> {
            unreachable!()
        }
        fn main_pid(&self, _: &str) -> Result<Option<u32>, String> {
            unreachable!()
        }
        fn populated(&self, _: &str) -> Result<bool, String> {
            unreachable!()
        }
        fn processes(&self, _: &str) -> Vec<(u32, String)> {
            unreachable!()
        }
    }

    const UNIT_TEXT: &str = "[Unit]\nWants=airspace-jobs.service\n";

    /// A home with a bundle, and no unit file yet.
    fn unit_home() -> (tempfile::TempDir, Layout, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().to_owned();
        let layout = Layout::from_env(|name| (name == "HOME").then(|| home.clone().into()));
        let bundle = root.path().join("bundle");
        fs::create_dir_all(bundle.join("units")).unwrap();
        fs::write(bundle.join("units/airspace.service"), UNIT_TEXT).unwrap();
        fs::create_dir_all(&layout.units).unwrap();
        (root, layout, bundle)
    }

    fn manager(load: &'static str, active: &'static str, fragment: &Path) -> Manager {
        Manager {
            load,
            active,
            fragment: fragment.display().to_string(),
        }
    }

    fn refused(path: &Path, fault: UnitFault) -> Installed {
        Installed::Unit {
            path: path.to_owned(),
            fault,
        }
    }

    #[test]
    fn without_a_unit_file_only_a_unit_that_systemd_does_not_find_is_fresh() {
        let (_root, layout, bundle) = unit_home();
        let path = layout.units.join(&layout.unit);
        let other = Path::new("/etc/systemd/user/airspace.service");
        let judge = |service| judge_unit(&layout, Some(&bundle), &service);

        assert_eq!(judge(manager("not-found", "inactive", Path::new(""))), None);
        for active in ["active", "inactive"] {
            assert_eq!(
                judge(manager("loaded", active, other)),
                Some(refused(other, UnitFault::Elsewhere))
            );
        }
        assert_eq!(
            judge(manager("?", "inactive", Path::new(""))),
            Some(refused(&path, UnitFault::Unreadable))
        );
    }

    #[test]
    fn a_unit_file_is_fresh_only_when_it_is_this_releases_and_stopped() {
        let (_root, layout, bundle) = unit_home();
        let path = layout.units.join(&layout.unit);
        let other = Path::new("/etc/systemd/user/airspace.service");
        let judge = |service| judge_unit(&layout, Some(&bundle), &service);
        fs::write(&path, UNIT_TEXT).unwrap();

        for active in ["inactive", "failed"] {
            assert_eq!(judge(manager("loaded", active, &path)), None);
        }
        assert_eq!(
            judge(manager("loaded", "active", &path)),
            Some(refused(&path, UnitFault::Running))
        );
        assert_eq!(
            judge(manager("loaded", "?", &path)),
            Some(refused(&path, UnitFault::Unreadable))
        );
        assert_eq!(
            judge(manager("loaded", "inactive", other)),
            Some(refused(other, UnitFault::Elsewhere))
        );
        assert_eq!(
            judge(manager("loaded", "inactive", Path::new("?"))),
            Some(refused(&path, UnitFault::Unreadable))
        );
    }

    #[test]
    fn a_unit_under_the_library_folder_authorises_nothing() {
        let (_root, layout, bundle) = unit_home();
        let path = layout.units.join(&layout.unit);
        let backup = layout.lib.join("older/units");
        fs::create_dir_all(&backup).unwrap();
        for file in [&path, &backup.join("airspace.service")] {
            fs::write(file, "[Service]\nExecStart=/older\n").unwrap();
        }

        assert_eq!(
            judge_unit(
                &layout,
                Some(&bundle),
                &manager("loaded", "inactive", &path)
            ),
            Some(refused(&path, UnitFault::Different))
        );
    }

    #[test]
    fn a_missing_path_entry_is_not_required() {
        assert_eq!(
            only_failure(|host, _| host.path = Some("/usr/bin".into())),
            (
                "path",
                false,
                "/home/a/.local/bin is not on PATH".to_owned(),
                "add this line to your shell's start-up file: \
                 export PATH=\"$HOME/.local/bin:$PATH\""
                    .to_owned()
            )
        );
    }

    #[test]
    fn plain_root_passes_and_says_so() {
        let root = tempfile::tempdir().unwrap();
        let mut host = healthy(root.path());
        host.uid = 0;
        assert_eq!(
            account(&host),
            pass("account", "root; jobs will run as root")
        );
    }
}
