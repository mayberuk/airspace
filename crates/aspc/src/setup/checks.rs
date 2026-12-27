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
    /// A service of the unit's name, where nothing is installed.
    Unit {
        path: PathBuf,
        fault: UnitFault,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UnitFault {
    Running,
    /// A file at the path that install would write.
    File,
    /// A file anywhere else, which may be another service's.
    Elsewhere,
    Alias(String),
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

/// `install.sh` overwrites and restarts the unit, so with nothing installed its name must be unused.
pub fn unaccounted_unit(layout: &Layout) -> Option<Installed> {
    let systemd = Systemd {
        mount: "/sys/fs/cgroup".into(),
    };
    judge_unit(layout, manager_property("UnitPath").as_deref(), &systemd)
}

fn judge_unit(layout: &Layout, search: Option<&str>, service: &dyn Service) -> Option<Installed> {
    let path = layout.units.join(&layout.unit);
    let refuse = |path: PathBuf, fault| Some(Installed::Unit { path, fault });
    let show = |property| service.show(&layout.unit, property);
    let states = (show("Id"), show("LoadState"), show("ActiveState"));
    let ((Ok(name), Ok(load), Ok(active)), Ok(loaded), Some(search)) =
        (states, show("FragmentPath"), search)
    else {
        return refuse(path, UnitFault::Unreadable);
    };
    if name != layout.unit {
        return refuse(path, UnitFault::Alias(name));
    }
    let folders = search.split_whitespace().map(Path::new);
    let files = [PathBuf::from(loaded), path.clone()]
        .into_iter()
        .chain(folders.map(|folder| folder.join(&layout.unit)));
    // A mask reports /dev/null; its link is one of the other files.
    for file in files.filter(|file| !file.starts_with("/dev/null")) {
        match file.symlink_metadata() {
            Ok(_) if file == path => return refuse(file, UnitFault::File),
            Ok(_) => return refuse(file, UnitFault::Elsewhere),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return refuse(path, UnitFault::Unreadable),
        }
    }
    match (load.as_str(), active.as_str()) {
        ("not-found", "inactive" | "failed") => None,
        // Loaded from a file that has gone, until the manager reloads.
        (_, "inactive" | "failed") => refuse(path, UnitFault::Unreadable),
        _ => refuse(path, UnitFault::Running),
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
            manager: manager_property("ControlGroup"),
            booted_by_systemd: Path::new("/run/systemd/system").is_dir(),
            cgroup_root: "/sys/fs/cgroup".into(),
            path: env_var("PATH"),
            bin: layout.bin.clone(),
        }
    }
}

fn manager_property(property: &str) -> Option<String> {
    let mut child = Command::new("systemctl")
        .args(["--user", "show", "-p", property, "--value"])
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
    io::Read::take(child.stdout.take()?, 1 << 16)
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
        Installed::Unit { path, fault } => unit_check(path, fault),
    }
}

fn unit_check(path: &Path, fault: &UnitFault) -> Check {
    let unit = path.file_name().unwrap_or_default().to_string_lossy();
    let at = path.display();
    let found = match fault {
        UnitFault::Running => format!("{unit} is running, but its file is gone"),
        UnitFault::File | UnitFault::Elsewhere => format!("there is a service file at {at}"),
        UnitFault::Alias(name) => format!("the name {unit} belongs to another service: {name}"),
        UnitFault::Unreadable => format!("{unit} cannot be checked"),
    };
    let halfway = "if a first setup that stopped halfway";
    let else_free = format!("otherwise airspace needs the name {unit} free");
    let fix = match fault {
        UnitFault::Running => format!(
            "{halfway} started it, run: systemctl --user stop {unit}; then run setup again; \
             {else_free}"
        ),
        UnitFault::File => format!(
            "{halfway} left it, run: systemctl --user stop {unit}; remove {at}; run systemctl \
             --user daemon-reload; then run setup again; {else_free}"
        ),
        UnitFault::Elsewhere | UnitFault::Alias(_) => format!(
            "leave that service as it is, free the name {unit} (see systemctl --user cat {unit}), \
             then run setup again"
        ),
        UnitFault::Unreadable => format!(
            "run systemctl --user daemon-reload, make sure that the unit folders can be read and \
             that these answer, then run setup again: systemctl --user show -p UnitPath; \
             systemctl --user show -p Id -p LoadState -p ActiveState -p FragmentPath {unit}"
        ),
    };
    fail(
        "install",
        format!("airspace is not installed, but {found}"),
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
        name: &'static str,
        load: &'static str,
        active: &'static str,
        fragment: String,
    }

    impl Service for Manager {
        fn show(&self, _: &str, property: &str) -> Result<String, String> {
            let value = match property {
                "Id" => self.name,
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

    /// A home with an empty unit folder, and a second folder that the manager searches.
    fn unit_home() -> (tempfile::TempDir, Layout, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().to_owned();
        let layout = Layout::from_env(|name| (name == "HOME").then(|| home.clone().into()));
        let other = root.path().join("other");
        fs::create_dir_all(&layout.units).unwrap();
        fs::create_dir_all(&other).unwrap();
        (root, layout, other)
    }

    fn manager(load: &'static str, active: &'static str, fragment: &Path) -> Manager {
        Manager {
            name: "airspace.service",
            load,
            active,
            fragment: fragment.display().to_string(),
        }
    }

    fn judged(layout: &Layout, other: &Path, manager: &Manager) -> Option<(PathBuf, UnitFault)> {
        let search = format!("{} {}", layout.units.display(), other.display());
        judge_unit(layout, Some(&search), manager).map(|installed| match installed {
            Installed::Unit { path, fault } => (path, fault),
            other => panic!("{other:?}"),
        })
    }

    #[test]
    fn a_name_that_nothing_holds_is_fresh() {
        let (_root, layout, other) = unit_home();
        for active in ["inactive", "failed"] {
            let unused = manager("not-found", active, Path::new(""));
            assert_eq!(judged(&layout, &other, &unused), None, "{active}");
        }
    }

    #[test]
    fn a_unit_that_runs_or_is_still_loaded_without_its_file_is_refused() {
        let (_root, layout, other) = unit_home();
        let path = layout.units.join(&layout.unit);
        let gone = other.join("airspace.service");
        for (load, active, fragment, fault) in [
            ("not-found", "active", Path::new(""), UnitFault::Running),
            ("not-found", "activating", Path::new(""), UnitFault::Running),
            ("loaded", "active", &gone, UnitFault::Running),
            ("loaded", "inactive", &gone, UnitFault::Unreadable),
        ] {
            assert_eq!(
                judged(&layout, &other, &manager(load, active, fragment)),
                Some((path.clone(), fault)),
                "{load} {active}"
            );
        }
    }

    #[test]
    fn a_loaded_unit_and_a_file_left_on_disk_are_refused() {
        let (_root, layout, other) = unit_home();
        let path = layout.units.join(&layout.unit);
        let theirs = other.join("airspace.service");
        let unknown = manager("not-found", "inactive", Path::new(""));
        let mask = Path::new("/dev/null");

        fs::write(&theirs, "[Service]\n").unwrap();
        for manager in [manager("loaded", "inactive", &theirs), unknown] {
            assert_eq!(
                judged(&layout, &other, &manager),
                Some((theirs.clone(), UnitFault::Elsewhere))
            );
        }

        fs::write(&path, "[Service]\n").unwrap();
        assert_eq!(
            judged(&layout, &other, &manager("loaded", "active", &theirs)),
            Some((theirs, UnitFault::Elsewhere)),
            "the file that systemd loads is named first"
        );
        for fragment in [path.as_path(), mask, Path::new("")] {
            assert_eq!(
                judged(&layout, &other, &manager("loaded", "inactive", fragment)),
                Some((path.clone(), UnitFault::File)),
                "{fragment:?}"
            );
        }
    }

    #[test]
    fn a_name_that_is_another_services_alias_is_refused_by_that_name() {
        let (_root, layout, other) = unit_home();
        let path = layout.units.join(&layout.unit);
        fs::write(&path, "[Service]\n").unwrap();
        let alias = Manager {
            name: "other.service",
            ..manager("loaded", "active", &path)
        };
        assert_eq!(
            judged(&layout, &other, &alias),
            Some((path, UnitFault::Alias("other.service".into())))
        );
    }

    #[test]
    fn an_answer_or_a_folder_that_cannot_be_read_is_refused() {
        let (root, layout, other) = unit_home();
        let path = layout.units.join(&layout.unit);
        let unreadable = Some((path.clone(), UnitFault::Unreadable));
        let fine = || manager("not-found", "inactive", Path::new(""));
        for broken in [
            Manager {
                name: "?",
                ..fine()
            },
            Manager {
                load: "?",
                ..fine()
            },
            Manager {
                active: "?",
                ..fine()
            },
            Manager {
                fragment: "?".into(),
                ..fine()
            },
        ] {
            assert_eq!(judged(&layout, &other, &broken), unreadable);
        }
        assert_eq!(
            judge_unit(&layout, None, &fine()),
            Some(Installed::Unit {
                path,
                fault: UnitFault::Unreadable
            })
        );
        // Looking below a file fails with something other than "not found".
        let not_a_folder = root.path().join("file");
        fs::write(&not_a_folder, "").unwrap();
        assert_eq!(judged(&layout, &not_a_folder, &fine()), unreadable);
    }

    #[test]
    fn no_refusal_advises_touching_a_service_of_another_name_or_file() {
        let at = Path::new("/etc/systemd/user/airspace.service");
        for (fault, found) in [
            (
                UnitFault::Elsewhere,
                "there is a service file at /etc/systemd/user/airspace.service",
            ),
            (
                UnitFault::Alias("other.service".into()),
                "the name airspace.service belongs to another service: other.service",
            ),
        ] {
            let check = unit_check(at, &fault);
            assert_eq!(
                check.detail,
                format!("airspace is not installed, but {found}")
            );
            assert_eq!(
                check.fix.unwrap(),
                "leave that service as it is, free the name airspace.service (see systemctl \
                 --user cat airspace.service), then run setup again"
            );
        }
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
