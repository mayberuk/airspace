use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::fs::{MetadataExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use airspace_host::{
    Cgroups, GroupLimits, HolderGroups, HolderHost, HolderId, HolderState, HostError, LeafId,
    LeafSettings, ManagerError, Systemctl, UnitFacts, UnitManager, own_service, user_id,
};

const OWN: &str = "airspace.service";
const HOLDER: &str = "airspace-jobs.service";
const GROUP: &str = "/user/airspace-jobs.service";
const PID: u32 = 700;
/// Only bounds a hang: nothing here should come near it.
const HANG: Duration = Duration::from_secs(20);
const NEVER: Duration = Duration::from_secs(3600);

fn wait(what: &str, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < HANG, "still waiting: {what}");
        thread::yield_now();
    }
}

type Answer = Result<UnitFacts, ManagerError>;

/// Answers from a table, and holds every answer back while `silent`.
#[derive(Default)]
struct Script {
    units: Mutex<BTreeMap<String, Answer>>,
    started: Mutex<Option<Answer>>,
    calls: Mutex<Vec<String>>,
    silent: Mutex<bool>,
    speaks: Condvar,
}

impl Script {
    fn set(&self, unit: &str, answer: Answer) {
        self.units.lock().unwrap().insert(unit.to_owned(), answer);
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn count(&self, call: &str) -> usize {
        self.calls().iter().filter(|made| *made == call).count()
    }

    fn be_silent(&self, silent: bool) {
        *self.silent.lock().unwrap() = silent;
        self.speaks.notify_all();
    }

    fn call(&self, call: String) {
        self.calls.lock().unwrap().push(call);
        let silent = self.silent.lock().unwrap();
        let waited = self
            .speaks
            .wait_timeout_while(silent, HANG, |silent| *silent)
            .unwrap()
            .1;
        assert!(!waited.timed_out());
    }
}

impl UnitManager for Script {
    fn show(&self, unit: &str) -> Answer {
        self.call(format!("show {unit}"));
        let units = self.units.lock().unwrap();
        units.get(unit).cloned().unwrap_or_else(|| {
            Ok(UnitFacts {
                load: "not-found".into(),
                active: "inactive".into(),
                ..UnitFacts::default()
            })
        })
    }

    fn start(&self, unit: &str) -> Result<(), ManagerError> {
        self.call(format!("start {unit}"));
        match self.started.lock().unwrap().clone() {
            Some(answer) => {
                self.set(unit, answer);
                Ok(())
            }
            None => Err(ManagerError::Failed("start refused".into())),
        }
    }
}

struct Setup {
    dir: tempfile::TempDir,
    script: Arc<Script>,
    moves: Arc<AtomicUsize>,
    move_fails: Arc<AtomicBool>,
}

impl Setup {
    /// A running service and a running holder that passes every check.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["mount/user/airspace-jobs.service", "run", "outside"] {
            fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        let setup = Self {
            dir,
            script: Arc::default(),
            moves: Arc::default(),
            move_fails: Arc::default(),
        };
        setup.script.set(OWN, Ok(service(PID)));
        setup.script.set(HOLDER, Ok(setup.facts()));
        setup
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    fn top(&self) -> PathBuf {
        self.path("mount/user/airspace-jobs.service")
    }

    fn inode(&self) -> u64 {
        fs::metadata(self.top()).unwrap().ino()
    }

    fn facts(&self) -> UnitFacts {
        UnitFacts {
            load: "loaded".into(),
            active: "active".into(),
            delegate: true,
            control_group: Some(GROUP.into()),
            inode: Some(self.inode()),
            invocation: "first".into(),
            main_pid: 701,
            limits: Vec::new(),
        }
    }

    fn id(&self) -> HolderId {
        HolderId {
            control_group: GROUP.into(),
            inode: self.inode(),
            invocation: "first".into(),
        }
    }

    /// Asks again only when told to, or soon after no answer.
    fn host(&self) -> HolderHost {
        let (moves, fails) = (Arc::clone(&self.moves), Arc::clone(&self.move_fails));
        HolderHost {
            mount: self.path("mount"),
            owner: user_id(),
            is_cgroup2: |_| Ok(true),
            move_child: Arc::new(move |_: OwnedFd| {
                moves.fetch_add(1, Ordering::SeqCst);
                if fails.load(Ordering::SeqCst) {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                Ok(())
            }),
            first_wait: HANG,
            retry: Duration::from_millis(1),
            recheck: NEVER,
        }
    }

    fn open_with(&self, own: &str, pid: u32, host: HolderHost) -> HolderGroups {
        let manager: Arc<dyn UnitManager> = Arc::clone(&self.script) as _;
        HolderGroups::with_host(own, pid, &self.path("run"), manager, host)
    }

    fn open(&self) -> HolderGroups {
        self.open_with(OWN, PID, self.host())
    }

    /// Returns once a question asked after this call has been answered and taken in: the next one
    /// starts only then.
    fn ask_again(&self, groups: &HolderGroups) {
        let question = format!("show {OWN}");
        for _ in 0..2 {
            let before = self.script.count(&question);
            groups.refresh();
            wait("a new question", || self.script.count(&question) > before);
        }
    }

    fn moves(&self) -> usize {
        self.moves.load(Ordering::SeqCst)
    }

    /// Every path below the setup's folder except the lock.
    fn paths(&self) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        let mut pending = vec![self.dir.path().to_path_buf()];
        while let Some(folder) = pending.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    pending.push(entry.path());
                }
                let path = entry.path();
                let relative = path.strip_prefix(self.dir.path()).unwrap();
                found.insert(relative.display().to_string());
            }
        }
        found.remove("run/airspace-jobs.lock");
        found
    }
}

fn service(main_pid: u32) -> UnitFacts {
    UnitFacts {
        load: "loaded".into(),
        active: "active".into(),
        control_group: Some("/user/airspace.service".into()),
        main_pid,
        ..UnitFacts::default()
    }
}

fn leaf(request: &str, job: &str) -> LeafId {
    LeafId {
        request: request.into(),
        job: job.into(),
    }
}

const ONE_THREAD: LeafSettings = LeafSettings {
    threads: 1,
    memory: None,
};

fn cpus(cpus: f64) -> GroupLimits {
    GroupLimits {
        cpus: Some(cpus),
        ..GroupLimits::default()
    }
}

/// The files the kernel keeps in every group with a memory controller.
fn write_usage(leaf: &Path, events: &str) {
    for (file, text) in [
        ("memory.current", "4096\n"),
        ("memory.stat", ""),
        ("memory.events", events),
        ("cpu.stat", ""),
    ] {
        fs::write(leaf.join(file), text).unwrap();
    }
}

/// Why nothing can be placed, after checking that every way to place something agrees.
fn refusal(groups: &HolderGroups) -> String {
    assert!(groups.shim_procs().is_none());
    assert!(matches!(groups.support(), Err(HostError::NoHolder(_))));
    assert!(matches!(groups.prepare(), Err(HostError::NoHolder(_))));
    assert!(matches!(
        groups.limit_jobs(Some(1.0)),
        Err(HostError::NoHolder(_))
    ));
    assert!(matches!(
        groups.limit_request("r", &cpus(1.0)),
        Err(HostError::NoHolder(_))
    ));
    assert!(matches!(
        groups.sweep(&BTreeSet::new()),
        Err(HostError::NoHolder(_))
    ));
    match groups.create_leaf(&leaf("r", "j"), &ONE_THREAD) {
        Err(HostError::NoHolder(reason)) => reason,
        other => panic!("not refused: {other:?}"),
    }
}

/// A running holder that failed a check: nothing was written and no process was moved.
fn assert_refused(setup: &Setup, host: HolderHost, reason: &str) {
    let leaf = setup.top().join("jobs/req-r/j");
    fs::create_dir_all(&leaf).unwrap();
    fs::write(leaf.join("cgroup.kill"), "").unwrap();
    let before = setup.paths();
    let groups = setup.open_with(OWN, PID, host);
    assert_eq!(groups.holder(), HolderState::Refused(reason.into()));
    assert_eq!(
        refusal(&groups),
        format!("airspace-jobs.service cannot be used: {reason}")
    );
    assert!(matches!(
        groups.kill("req-r/j"),
        Err(HostError::NoHolder(_))
    ));
    assert!(matches!(
        groups.remove("req-r/j"),
        Err(HostError::NoHolder(_))
    ));
    assert!(matches!(
        groups.limit_leaf("req-r/j", &cpus(1.0)),
        Err(HostError::NoHolder(_))
    ));
    assert!(matches!(
        groups.prefer_for_oom("req-r/j", 500),
        Err(HostError::NoHolder(_))
    ));
    assert_eq!(fs::read_to_string(leaf.join("cgroup.kill")).unwrap(), "");
    assert_eq!(setup.paths(), before);
    assert_eq!(setup.moves(), 0);
}

#[test]
fn a_verified_holder_is_ready_and_is_prepared_and_probed_once() {
    let setup = Setup::new();
    let groups = setup.open();
    assert_eq!(groups.holder(), HolderState::Ready(setup.id()));
    assert_eq!(setup.moves(), 1);
    assert!(setup.top().join("jobs/shims").is_dir());
    for group in ["", "jobs/"] {
        let enabled = setup.top().join(format!("{group}cgroup.subtree_control"));
        assert_eq!(
            fs::read_to_string(enabled).unwrap(),
            "+cpu +memory +pids",
            "{group}"
        );
    }
    let made = groups.create_leaf(&leaf("r", "j"), &ONE_THREAD).unwrap();
    assert_eq!(made.name, "req-r/j");
    assert!(setup.top().join("jobs/req-r/j").is_dir());
    let shims = groups.shim_procs().unwrap();
    assert_eq!(
        rustix::fs::fstat(&*shims).unwrap().st_ino,
        fs::metadata(setup.top().join("jobs/shims/cgroup.procs"))
            .unwrap()
            .ino()
    );

    setup.ask_again(&groups);
    assert_eq!(groups.holder(), HolderState::Ready(setup.id()));
    assert_eq!(setup.moves(), 1);
}

#[test]
fn limits_and_the_oom_preference_reach_the_verified_holders_groups() {
    let setup = Setup::new();
    let groups = setup.open();
    groups.create_leaf(&leaf("r", "j"), &ONE_THREAD).unwrap();
    groups.limit_jobs(Some(7.5)).unwrap();
    groups.limit_request("r", &cpus(2.0)).unwrap();
    groups.limit_leaf("req-r/j", &cpus(0.5)).unwrap();
    for (group, expected) in [
        ("jobs", "750000 100000"),
        ("jobs/req-r", "200000 100000"),
        ("jobs/req-r/j", "50000 100000"),
    ] {
        let file = setup.top().join(group).join("cpu.max");
        assert_eq!(fs::read_to_string(file).unwrap(), expected, "{group}");
    }

    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let procs = setup.top().join("jobs/req-r/j/cgroup.procs");
    fs::write(procs, format!("{}\n", child.id())).unwrap();
    let score = format!("/proc/{}/oom_score_adj", child.id());
    let read = || {
        fs::read_to_string(&score)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap()
    };
    let target = read() + 100;
    let preferred = groups.prefer_for_oom("req-r/j", target);
    let after = read();
    child.kill().unwrap();
    child.wait().unwrap();
    preferred.unwrap();
    assert_eq!(after, target);
}

#[test]
fn a_holder_that_is_missing_or_not_running_takes_no_job_and_is_not_written() {
    let inactive = |active: &str| UnitFacts {
        active: active.into(),
        ..Setup::new().facts()
    };
    let missing = UnitFacts {
        load: "not-found".into(),
        ..inactive("inactive")
    };
    let masked = UnitFacts {
        load: "masked".into(),
        ..inactive("inactive")
    };
    for (facts, state, reason) in [
        (
            missing,
            HolderState::Absent,
            "no job group: airspace-jobs.service is not loaded (not-found)",
        ),
        (
            masked,
            HolderState::Absent,
            "no job group: airspace-jobs.service is not loaded (masked)",
        ),
        (
            inactive("inactive"),
            HolderState::NotActive,
            "airspace-jobs.service is not active (inactive)",
        ),
        (
            inactive("activating"),
            HolderState::NotActive,
            "airspace-jobs.service is not active (activating)",
        ),
        (
            inactive("failed"),
            HolderState::NotActive,
            "airspace-jobs.service is not active (failed)",
        ),
    ] {
        let setup = Setup::new();
        setup.script.set(HOLDER, Ok(facts));
        let before = setup.paths();
        let groups = setup.open();
        assert_eq!(groups.holder(), state, "{reason}");
        assert_eq!(refusal(&groups), reason);
        assert_eq!(setup.paths(), before, "{reason}");
        assert_eq!(setup.moves(), 0, "{reason}");
    }
}

#[test]
fn a_holder_that_fails_a_check_of_identity_is_refused_by_name_and_never_written() {
    let setup = Setup::new();
    setup.script.set(
        HOLDER,
        Ok(UnitFacts {
            delegate: false,
            ..setup.facts()
        }),
    );
    assert_refused(&setup, setup.host(), "it does not have Delegate=yes");

    let setup = Setup::new();
    setup.script.set(
        HOLDER,
        Ok(UnitFacts {
            control_group: None,
            ..setup.facts()
        }),
    );
    assert_refused(
        &setup,
        setup.host(),
        "systemd names no control group for it",
    );

    for (told, shown) in [(Some(1), "1"), (None, "missing")] {
        let setup = Setup::new();
        setup.script.set(
            HOLDER,
            Ok(UnitFacts {
                inode: told,
                ..setup.facts()
            }),
        );
        let reason = format!(
            "{GROUP} is inode {}, but systemd's ControlGroupId is {shown}",
            setup.inode()
        );
        assert_refused(&setup, setup.host(), &reason);
    }

    let setup = Setup::new();
    let host = HolderHost {
        owner: user_id() + 1,
        ..setup.host()
    };
    let (is, expected) = (user_id(), user_id() + 1);
    let reason = format!("{GROUP} belongs to user {is}, not to user {expected}");
    assert_refused(&setup, host, &reason);

    let setup = Setup::new();
    let host = HolderHost {
        is_cgroup2: HolderHost::default().is_cgroup2,
        ..setup.host()
    };
    assert_refused(&setup, host, &format!("{GROUP} is not on cgroup v2"));
}

#[test]
fn a_link_in_place_of_the_folder_or_of_one_above_it_is_not_followed() {
    for (link, target) in [
        ("mount/user/airspace-jobs.service", "outside"),
        ("mount/user", "outside"),
    ] {
        let setup = Setup::new();
        fs::create_dir(setup.path("outside/airspace-jobs.service")).unwrap();
        fs::rename(setup.path(link), setup.path("moved")).unwrap();
        symlink(setup.path(target), setup.path(link)).unwrap();
        let behind = setup.top();
        let mut facts = setup.facts();
        facts.inode = Some(fs::metadata(&behind).unwrap().ino());
        setup.script.set(HOLDER, Ok(facts));
        let reason = format!(
            "its group cannot be opened: {} is outside the configured cgroup root",
            setup.path(link).display()
        );
        assert_refused(&setup, setup.host(), &reason);
        assert_eq!(setup.open().populated(), None, "{link}");
    }

    let setup = Setup::new();
    setup.script.set(
        HOLDER,
        Ok(UnitFacts {
            control_group: Some("/user/../user/airspace-jobs.service".into()),
            ..setup.facts()
        }),
    );
    assert_refused(
        &setup,
        setup.host(),
        "its group cannot be opened: /user/../user/airspace-jobs.service is outside the \
         configured cgroup root",
    );
}

#[test]
fn a_holder_whose_controllers_cannot_be_enabled_is_refused_before_any_move() {
    let setup = Setup::new();
    fs::create_dir(setup.top().join("cgroup.subtree_control")).unwrap();
    let groups = setup.open();
    let HolderState::Refused(reason) = groups.holder() else {
        panic!("{:?}", groups.holder());
    };
    assert!(
        reason.starts_with("its controllers cannot be enabled: "),
        "{reason}"
    );
    assert_eq!(setup.moves(), 0);
}

#[test]
fn a_failed_probe_move_refuses_the_holder_until_a_later_one_works() {
    let setup = Setup::new();
    setup.move_fails.store(true, Ordering::SeqCst);
    let groups = setup.open();
    let HolderState::Refused(reason) = groups.holder() else {
        panic!("{:?}", groups.holder());
    };
    assert!(
        reason.starts_with("a process cannot be moved into it: ")
            && reason.ends_with("permission denied"),
        "{reason}"
    );
    assert_eq!(
        refusal(&groups),
        format!("airspace-jobs.service cannot be used: {reason}")
    );

    setup.move_fails.store(false, Ordering::SeqCst);
    setup.ask_again(&groups);
    assert_eq!(groups.holder(), HolderState::Ready(setup.id()));
}

#[test]
fn one_daemon_at_a_time_has_the_holder_whatever_its_socket() {
    let setup = Setup::new();
    let first = setup.open();
    let running = first.create_leaf(&leaf("r", "j"), &ONE_THREAD).unwrap();
    let lock = setup.path("run/airspace-jobs.lock");
    let taken = format!(
        "another daemon already uses it and holds {}",
        lock.display()
    );
    assert!(lock.is_file());
    write_usage(&setup.top().join("jobs/req-r/j"), "");

    let before = setup.paths();
    let second = setup.open();
    assert_eq!(first.holder(), HolderState::Ready(setup.id()));
    assert_eq!(second.holder(), HolderState::Refused(taken.clone()));
    assert_eq!(
        refusal(&second),
        format!("airspace-jobs.service cannot be used: {taken}")
    );
    for write in [second.kill(&running.name), second.remove(&running.name)] {
        assert!(matches!(write, Err(HostError::NoHolder(_))), "{write:?}");
    }
    assert_eq!(second.usage(&running.name).unwrap().memory_current, 4096);
    second.start_holder();
    setup.ask_again(&second);
    assert_eq!(setup.script.count("start airspace-jobs.service"), 0);
    assert_eq!(setup.paths(), before);
    assert_eq!(setup.moves(), 1);

    drop(first);
    setup.ask_again(&second);
    assert_eq!(second.holder(), HolderState::Ready(setup.id()));
}

#[test]
fn a_stopped_daemon_frees_the_holder_while_systemd_is_still_silent() {
    let setup = Setup::new();
    let first = setup.open();
    setup.script.be_silent(true);
    let asked = setup.script.calls().len();
    first.refresh();
    wait("a question without an answer", || {
        setup.script.calls().len() > asked
    });
    drop(first);
    let lock = fs::File::open(setup.path("run/airspace-jobs.lock")).unwrap();
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
    drop(lock);
    setup.script.be_silent(false);
    assert_eq!(setup.open().holder(), HolderState::Ready(setup.id()));
}

#[test]
fn dropping_the_holder_unlocks_even_with_a_duplicate_descriptor_open() {
    let setup = Setup::new();
    let groups = setup.open();
    assert_eq!(groups.holder(), HolderState::Ready(setup.id()));
    let path = setup.path("run/airspace-jobs.lock").canonicalize().unwrap();
    let descriptor = fs::read_dir("/proc/self/fd")
        .unwrap()
        .map(|entry| entry.unwrap())
        .find(|entry| fs::read_link(entry.path()).is_ok_and(|target| target == path))
        .expect("holder lock descriptor");
    let number = descriptor.file_name().to_str().unwrap().parse().unwrap();
    // Only this holder opened the test's private lock file, and it keeps the descriptor until drop.
    let duplicate = unsafe { BorrowedFd::borrow_raw(number) }
        .try_clone_to_owned()
        .unwrap();

    let contender = fs::File::open(path).unwrap();
    let exclusive = rustix::fs::FlockOperation::NonBlockingLockExclusive;
    assert_eq!(
        rustix::fs::flock(&contender, exclusive),
        Err(rustix::io::Errno::WOULDBLOCK)
    );
    drop(groups);
    rustix::fs::flock(&contender, exclusive).expect("holder lock released on drop");
    drop(duplicate);
}

#[test]
fn a_command_started_by_the_daemon_does_not_inherit_the_lock() {
    let setup = Setup::new();
    let _groups = setup.open();
    let lock = setup.path("run/airspace-jobs.lock").display().to_string();
    let listed = |arguments: [&str; 2]| {
        let output = Command::new("/bin/ls").args(arguments).output().unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    let own = format!("/proc/{}/fd", std::process::id());
    assert!(listed(["-l", &own]).contains(&lock));
    let inherited = listed(["-l", "/proc/self/fd"]);
    assert!(inherited.contains("/proc/"), "{inherited}");
    assert!(!inherited.contains(&lock), "{inherited}");
}

#[test]
fn a_replaced_holder_is_checked_again_and_the_old_group_is_never_used_for_it() {
    let setup = Setup::new();
    let groups = setup.open();
    let old = groups.create_leaf(&leaf("r", "old"), &ONE_THREAD).unwrap();
    let old_inode = setup.inode();
    fs::rename(setup.top(), setup.path("old")).unwrap();
    fs::create_dir(setup.top()).unwrap();
    assert_ne!(setup.inode(), old_inode);

    setup.ask_again(&groups);
    let stale = format!(
        "{GROUP} is inode {}, but systemd's ControlGroupId is {old_inode}",
        setup.inode()
    );
    assert_eq!(groups.holder(), HolderState::Refused(stale));
    assert_eq!(fs::read_dir(setup.top()).unwrap().count(), 0);

    let facts = UnitFacts {
        invocation: "second".into(),
        ..setup.facts()
    };
    let replaced = HolderState::Ready(HolderId {
        invocation: "second".into(),
        ..setup.id()
    });
    setup.script.set(HOLDER, Ok(facts));
    setup.ask_again(&groups);
    assert_eq!(groups.holder(), replaced);
    assert_eq!(setup.moves(), 2);
    assert_eq!(groups.leaf_populated(&old.name), Some(false));
    let new = groups.create_leaf(&leaf("r", "new"), &ONE_THREAD).unwrap();
    assert!(setup.top().join("jobs").join(&new.name).is_dir());
    assert!(!setup.path("old/jobs").join(&new.name).exists());
}

#[test]
fn a_holder_that_ran_again_in_the_same_group_has_a_new_identity() {
    let setup = Setup::new();
    let groups = setup.open();
    setup.script.set(
        HOLDER,
        Ok(UnitFacts {
            invocation: "second".into(),
            ..setup.facts()
        }),
    );
    setup.ask_again(&groups);
    let HolderState::Ready(id) = groups.holder() else {
        panic!("{:?}", groups.holder());
    };
    assert_eq!(
        (id.inode, id.invocation.as_str()),
        (setup.inode(), "second")
    );
    assert_eq!(setup.moves(), 2);
}

#[test]
fn a_service_with_another_name_uses_its_own_holder_and_lock() {
    let setup = Setup::new();
    let live = setup.open();
    setup.script.set("airspace-x.service", Ok(service(PID)));
    let asked = setup.script.calls().len();
    let other = setup.open_with("airspace-x.service", PID, setup.host());
    assert_eq!(other.holder(), HolderState::Absent);
    assert_eq!(
        setup.script.calls()[asked..],
        ["show airspace-x.service", "show airspace-x-jobs.service"]
    );
    assert_eq!(
        refusal(&other),
        "no job group: airspace-x-jobs.service is not loaded (not-found)"
    );
    assert_eq!(live.holder(), HolderState::Ready(setup.id()));

    let top = setup.path("mount/user/airspace-x-jobs.service");
    fs::create_dir(&top).unwrap();
    let facts = UnitFacts {
        control_group: Some("/user/airspace-x-jobs.service".into()),
        inode: Some(fs::metadata(&top).unwrap().ino()),
        ..setup.facts()
    };
    setup.script.set("airspace-x-jobs.service", Ok(facts));
    drop(other);
    let other = setup.open_with("airspace-x.service", PID, setup.host());
    assert!(matches!(other.holder(), HolderState::Ready(_)));
    other.create_leaf(&leaf("r", "x"), &ONE_THREAD).unwrap();
    assert!(top.join("jobs/req-r/x").is_dir());
    assert!(!setup.top().join("jobs/req-r").exists());
}

#[test]
fn a_process_that_is_not_the_services_main_process_touches_nothing() {
    let setup = Setup::new();
    let before = setup.paths();
    let groups = setup.open_with(OWN, PID + 1, setup.host());
    groups.start_holder();
    wait("the question before a start", || {
        setup.script.calls().len() >= 3
    });
    setup.ask_again(&groups);
    assert_eq!(groups.holder(), HolderState::Absent);
    assert_eq!(
        refusal(&groups),
        "no job group: this process is not the main process of airspace.service"
    );
    assert_eq!(groups.populated(), None);
    assert_eq!(groups.leaf_populated("req-r/j"), None);
    assert_eq!(
        setup.script.count("show airspace.service"),
        setup.script.calls().len()
    );
    assert_eq!(setup.paths(), before);
    assert!(!setup.path("run/airspace-jobs.lock").exists());
}

#[test]
fn only_the_services_own_group_names_the_service() {
    for (text, unit) in [
        (
            "0::/user.slice/user@1000.service/app.slice/airspace.service\n",
            Some(OWN),
        ),
        (
            "1:name=systemd:/x\n0::/app.slice/airspace-x.service\n",
            Some("airspace-x.service"),
        ),
        ("0::/app.slice/airspace-jobs.service\n", None),
        ("0::/app.slice/airspace-jobs.service/jobs/shims\n", None),
        ("0::/app.slice/airspace-jobs.service/jobs/req-r/j\n", None),
        ("0::/app.slice/airspace.service/jobs/j-1\n", None),
        ("0::/user.slice/session-3.scope\n", None),
        ("0::/app.slice/.service\n", None),
        ("0::/\n", None),
        ("1:name=systemd:/app.slice/airspace.service\n", None),
        ("", None),
    ] {
        assert_eq!(own_service(text).as_deref(), unit, "{text:?}");
    }
}

#[test]
fn a_silent_manager_is_unknown_at_first_and_does_not_hold_up_the_start() {
    let setup = Setup::new();
    setup.script.be_silent(true);
    let host = HolderHost {
        first_wait: Duration::from_millis(1),
        ..setup.host()
    };
    let before = setup.paths();
    let groups = setup.open_with(OWN, PID, host);
    assert_eq!(groups.holder(), HolderState::Unknown);
    assert_eq!(groups.populated(), None);
    assert_eq!(groups.leaf_populated("req-r/j"), None);
    assert_eq!(
        refusal(&groups),
        "systemd has not answered about airspace-jobs.service yet"
    );
    assert_eq!(setup.paths(), before);

    setup.script.be_silent(false);
    wait("the first answer", || {
        groups.holder() == HolderState::Ready(setup.id())
    });
}

#[test]
fn no_answer_is_unknown_and_is_asked_again_without_being_told() {
    let setup = Setup::new();
    setup.script.set(HOLDER, Err(ManagerError::Timeout));
    let groups = setup.open();
    assert_eq!(groups.holder(), HolderState::Unknown);
    assert_eq!(groups.populated(), None);
    assert_eq!(
        refusal(&groups),
        "airspace-jobs.service: systemd did not answer in time"
    );
    setup.script.set(HOLDER, Ok(setup.facts()));
    wait("the retry", || {
        groups.holder() == HolderState::Ready(setup.id())
    });
}

#[test]
fn a_manager_that_goes_silent_keeps_the_last_state_and_jobs_go_on() {
    let setup = Setup::new();
    let groups = setup.open();
    setup.script.be_silent(true);
    let asked = setup.script.calls().len();
    groups.refresh();
    wait("a question without an answer", || {
        setup.script.calls().len() > asked
    });
    groups.start_holder();
    let made = groups.create_leaf(&leaf("r", "j"), &ONE_THREAD).unwrap();
    groups.kill(&made.name).unwrap();
    assert_eq!(groups.holder(), HolderState::Ready(setup.id()));
    assert_eq!(setup.script.calls().len(), asked + 1);

    setup.script.set(OWN, Err(ManagerError::Timeout));
    setup.script.be_silent(false);
    setup.ask_again(&groups);
    assert_eq!(groups.holder(), HolderState::Ready(setup.id()));
    assert!(groups.create_leaf(&leaf("r", "k"), &ONE_THREAD).is_ok());

    setup.script.set(
        HOLDER,
        Ok(UnitFacts {
            active: "inactive".into(),
            ..setup.facts()
        }),
    );
    setup.script.set(OWN, Ok(service(PID)));
    wait("the next answer", || {
        groups.holder() == HolderState::NotActive
    });
}

#[test]
fn a_change_is_noticed_without_being_asked_for() {
    let setup = Setup::new();
    let host = HolderHost {
        recheck: Duration::from_millis(1),
        ..setup.host()
    };
    let groups = setup.open_with(OWN, PID, host);
    assert_eq!(groups.holder(), HolderState::Ready(setup.id()));
    setup.script.set(
        HOLDER,
        Ok(UnitFacts {
            active: "failed".into(),
            ..setup.facts()
        }),
    );
    wait("the regular question", || {
        groups.holder() == HolderState::NotActive
    });
}

#[test]
fn starting_the_holder_starts_that_unit_only_and_then_verifies_it() {
    let setup = Setup::new();
    setup.script.set(
        HOLDER,
        Ok(UnitFacts {
            active: "inactive".into(),
            control_group: None,
            inode: None,
            ..setup.facts()
        }),
    );
    let groups = setup.open();
    assert_eq!(groups.holder(), HolderState::NotActive);
    let starts = |script: &Script| {
        let mut calls = script.calls();
        calls.retain(|call| call.starts_with("start "));
        calls
    };

    groups.start_holder();
    wait("a refused start", || starts(&setup.script).len() == 1);
    setup.ask_again(&groups);
    assert_eq!(groups.holder(), HolderState::NotActive);

    *setup.script.started.lock().unwrap() = Some(Ok(setup.facts()));
    groups.start_holder();
    wait("the started holder", || {
        groups.holder() == HolderState::Ready(setup.id())
    });
    assert_eq!(
        starts(&setup.script),
        ["start airspace-jobs.service", "start airspace-jobs.service"]
    );
}

#[test]
fn whether_a_process_is_left_is_unknown_unless_the_group_says_so_or_is_gone() {
    let setup = Setup::new();
    let groups = setup.open();
    let events = setup.top().join("jobs/cgroup.events");
    let stopped = UnitFacts {
        active: "inactive".into(),
        ..setup.facts()
    };
    for (text, answer) in [
        ("populated 1\nfrozen 0\n", Some(true)),
        ("populated 0\nfrozen 0\n", Some(false)),
        ("frozen 0\n", None),
    ] {
        fs::write(&events, text).unwrap();
        assert_eq!(groups.populated(), answer, "{text:?}");
    }

    // KillMode=process leaves the jobs running when the unit stops.
    fs::write(&events, "populated 1\n").unwrap();
    setup.script.set(HOLDER, Ok(stopped.clone()));
    setup.ask_again(&groups);
    assert_eq!(groups.holder(), HolderState::NotActive);
    assert_eq!(groups.populated(), Some(true));

    fs::rename(setup.top(), setup.path("removed")).unwrap();
    setup.ask_again(&groups);
    assert_eq!(groups.populated(), Some(false));

    setup.script.set(HOLDER, Err(ManagerError::Timeout));
    setup.ask_again(&groups);
    assert_eq!(groups.holder(), HolderState::NotActive);
    assert_eq!(groups.populated(), None);

    setup.script.set(
        HOLDER,
        Ok(UnitFacts {
            control_group: None,
            ..stopped
        }),
    );
    wait("the next answer", || groups.populated() == Some(false));
}

#[test]
fn an_id_never_names_the_shims_group_or_a_control_file() {
    let setup = Setup::new();
    let groups = setup.open();
    let long = "a".repeat(255);
    let mut names = BTreeSet::new();
    for (request, job) in [
        ("shims", "shims"),
        ("cgroup.procs", "cgroup.procs"),
        ("one\nline", "one\nline"),
        (long.as_str(), long.as_str()),
    ] {
        let made = groups
            .create_leaf(&leaf(request, job), &ONE_THREAD)
            .unwrap();
        assert!(setup.top().join("jobs").join(&made.name).is_dir());
        let (request, job) = made.name.split_once('/').unwrap();
        assert!(request.starts_with("req-"), "{request}");
        assert_ne!(job, "cgroup.procs");
        assert!(!made.name.contains('\n') && request.len() <= 255 && job.len() <= 255);
        names.insert(made.name);
    }
    assert_eq!(names.len(), 4);
    let shims = fs::read_dir(setup.top().join("jobs/shims")).unwrap();
    assert_eq!(shims.count(), 0);
}

#[test]
fn a_leaf_of_an_earlier_daemon_is_used_through_its_recorded_group_while_the_holder_is_down() {
    let setup = Setup::new();
    let made = setup
        .open()
        .create_leaf(&leaf("r", "j"), &ONE_THREAD)
        .unwrap();
    let path = setup.top().join("jobs").join(&made.name);
    fs::write(path.join("cgroup.events"), "populated 1\n").unwrap();
    write_usage(&path, "oom_kill 3\n");
    setup.script.set(
        HOLDER,
        Ok(UnitFacts {
            active: "inactive".into(),
            control_group: None,
            inode: None,
            ..setup.facts()
        }),
    );
    let groups = setup.open();
    assert_eq!(groups.holder(), HolderState::NotActive);
    assert!(groups.adopt(&made.name, &setup.id()));
    assert_eq!(groups.leaf_populated(&made.name), Some(true));
    assert_eq!(groups.usage(&made.name).unwrap().events_oom_kill, 3);
    groups.kill(&made.name).unwrap();
    assert_eq!(fs::read_to_string(path.join("cgroup.kill")).unwrap(), "1");
    groups.limit_leaf(&made.name, &cpus(1.0)).unwrap();
    let max = fs::read_to_string(path.join("cpu.max")).unwrap();
    assert_eq!(max, "100000 100000");
}

#[test]
fn a_restarted_daemon_kills_an_adopted_leaf_after_the_old_lock_is_released() {
    let setup = Setup::new();
    let name = "req-r/j";
    let path = setup.top().join("jobs").join(name);
    fs::create_dir_all(&path).unwrap();
    let kill = path.join("cgroup.kill");
    let lock = fs::File::create(setup.path("run/airspace-jobs.lock")).unwrap();
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
    setup.script.set(
        HOLDER,
        Ok(UnitFacts {
            active: "inactive".into(),
            control_group: None,
            inode: None,
            ..setup.facts()
        }),
    );

    let groups = setup.open();
    assert_eq!(groups.holder(), HolderState::NotActive);
    assert!(groups.adopt(name, &setup.id()));
    assert!(matches!(groups.kill(name), Err(HostError::NoHolder(_))));
    assert!(!kill.exists());

    drop(lock);
    wait("the daemon to retake the holder lock", || {
        match groups.kill(name) {
            Ok(()) => true,
            Err(HostError::NoHolder(_)) => {
                thread::sleep(Duration::from_millis(1));
                false
            }
            Err(err) => panic!("{err}"),
        }
    });
    assert_eq!(fs::read_to_string(kill).unwrap(), "1");
}

#[test]
fn a_recorded_group_that_is_gone_is_empty_and_one_that_cannot_be_checked_is_unknown() {
    let setup = Setup::new();
    let groups = setup.open();
    let current = groups.create_leaf(&leaf("r", "j"), &ONE_THREAD).unwrap();
    let path = setup.top().join("jobs").join(&current.name);
    let events = path.join("cgroup.events");
    fs::write(&events, "populated 1\n").unwrap();
    let recorded = |control_group: &str, inode| HolderId {
        control_group: control_group.into(),
        inode,
        invocation: "first".into(),
    };

    for gone in [recorded(GROUP, 1), recorded("/user/other.service", 1)] {
        assert!(!groups.adopt(&current.name, &gone));
        assert_eq!(groups.leaf_populated(&current.name), Some(false));
        assert!(groups.kill(&current.name).is_err());
        assert!(!path.join("cgroup.kill").exists());
    }

    symlink(setup.top(), setup.path("mount/user/link.service")).unwrap();
    let linked = recorded("/user/link.service", setup.inode());
    fs::remove_dir_all(&path).unwrap();
    assert!(!groups.adopt(&current.name, &linked));
    assert_eq!(groups.leaf_populated(&current.name), None);
    assert!(matches!(
        groups.kill(&current.name),
        Err(HostError::NoHolder(_))
    ));

    let again = groups.create_leaf(&leaf("r", "j"), &ONE_THREAD).unwrap();
    assert_eq!(again.name, current.name);
    fs::write(&events, "populated 1\n").unwrap();
    assert_eq!(groups.leaf_populated(&again.name), Some(true));
    assert!(!groups.adopt("../outside", &setup.id()));
}

#[test]
fn limits_of_both_units_are_named() {
    let setup = Setup::new();
    let limited = |facts: UnitFacts, limit: &str| UnitFacts {
        limits: vec![limit.into()],
        ..facts
    };
    setup
        .script
        .set(OWN, Ok(limited(service(PID), "MemoryMax=1024")));
    setup
        .script
        .set(HOLDER, Ok(limited(setup.facts(), "AllowedCPUs=0-3")));
    assert_eq!(
        setup.open().unit_limits(),
        [
            (OWN.to_owned(), "MemoryMax=1024".to_owned()),
            (HOLDER.to_owned(), "AllowedCPUs=0-3".to_owned())
        ]
    );
}

/// `systemctl` replaced by a shell script, which gets the same arguments.
fn systemctl(folder: &Path, script: &str, limit: Duration) -> Systemctl {
    let path = folder.join("systemctl.sh");
    fs::write(&path, script).unwrap();
    Systemctl::with_program("/bin/sh", vec![OsString::from(path)], limit)
}

const SHOWN: &str = "LoadState=loaded
ActiveState=active
Delegate=yes
ControlGroup=/user/airspace-jobs.service
ControlGroupId=4242
InvocationID=0123abcd
MainPID=77
MemoryMax=1073741824
MemoryHigh=infinity
MemorySwapMax=infinity
CPUQuotaPerSecUSec=2s
AllowedCPUs=
TasksMax=512
";

fn showing(unit: &str, default_tasks: &str) -> String {
    format!(
        "case \"$*\" in\n\
         '--user show -p DefaultTasksMax') echo DefaultTasksMax={default_tasks} ;;\n\
         '--user show -p '*' -- {HOLDER}') cat <<'END'\n{unit}END\n;;\n\
         *) echo \"unexpected: $*\" >&2; exit 9 ;;\nesac\n"
    )
}

#[test]
fn systemctl_answers_are_read_field_by_field_without_the_default_task_limit() {
    let dir = tempfile::tempdir().unwrap();
    let facts = |limits: &[&str]| UnitFacts {
        load: "loaded".into(),
        active: "active".into(),
        delegate: true,
        control_group: Some(GROUP.into()),
        inode: Some(4242),
        invocation: "0123abcd".into(),
        main_pid: 77,
        limits: limits.iter().map(|limit| (*limit).to_owned()).collect(),
    };
    let ask = |script: &str| systemctl(dir.path(), script, HANG).show(HOLDER);
    let set = ["MemoryMax=1073741824", "CPUQuotaPerSecUSec=2s"];
    assert_eq!(ask(&showing(SHOWN, "512")), Ok(facts(&set)));
    let with_tasks = [set[0], set[1], "TasksMax=512"];
    assert_eq!(ask(&showing(SHOWN, "9000")), Ok(facts(&with_tasks)));

    let stopped = SHOWN
        .replace(GROUP, "")
        .replace("4242", "0")
        .replace("Delegate=yes", "Delegate=no");
    let answer = ask(&showing(&stopped, "512")).unwrap();
    assert_eq!(
        (answer.delegate, answer.control_group, answer.inode),
        (false, None, None)
    );
}

#[test]
fn an_answer_that_is_incomplete_or_an_error_is_no_answer() {
    let dir = tempfile::tempdir().unwrap();
    let ask = |script: &str| systemctl(dir.path(), script, HANG).show(HOLDER);
    for field in ["Delegate=yes\n", "ControlGroupId=4242\n", "MainPID=77\n"] {
        let answer = ask(&showing(&SHOWN.replace(field, ""), "512"));
        assert!(matches!(answer, Err(ManagerError::Failed(_))), "{field}");
    }
    let bad_number = SHOWN.replace("MainPID=77", "MainPID=x");
    assert!(ask(&showing(&bad_number, "512")).is_err());

    let Err(ManagerError::Failed(detail)) = ask("echo 'Failed to connect' >&2; exit 1\n") else {
        panic!("an error was taken for an answer");
    };
    assert!(detail.contains("Failed to connect"), "{detail}");
    let missing = Systemctl::with_program(dir.path().join("none"), Vec::new(), HANG);
    assert!(matches!(missing.show(HOLDER), Err(ManagerError::Failed(_))));
}

#[test]
fn a_question_that_takes_too_long_is_given_up_and_its_process_is_ended() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let script = format!("echo $$ > {}\nexec sleep 60\n", pid_file.display());
    let asked = Instant::now();
    let slow = systemctl(dir.path(), &script, Duration::from_millis(300));
    assert_eq!(slow.show(HOLDER), Err(ManagerError::Timeout));
    assert!(asked.elapsed() < HANG);
    let pid = fs::read_to_string(&pid_file).unwrap();
    assert!(!Path::new("/proc").join(pid.trim()).exists());
}

#[test]
fn starting_a_unit_asks_for_exactly_that() {
    let dir = tempfile::tempdir().unwrap();
    let script = "test \"$*\" = '--user start -- airspace-jobs.service'\n";
    let manager = systemctl(dir.path(), script, HANG);
    assert_eq!(manager.start(HOLDER), Ok(()));
    assert!(manager.start(OWN).is_err());
}

#[test]
fn systemctl_is_not_given_the_daemons_notify_socket() {
    const CHILD: &str = "AIRSPACE_NOTIFY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "systemctl_is_not_given_the_daemons_notify_socket",
                "--exact",
            ])
            .env(CHILD, "1")
            .env("NOTIFY_SOCKET", "/nonexistent/notify")
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && printed.contains("1 passed"),
            "{printed}"
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let seen = dir.path().join("seen");
    let script = format!(
        "printf %s \"${{NOTIFY_SOCKET-unset}}\" > '{}'\n",
        seen.display()
    );
    systemctl(dir.path(), &script, HANG).start(HOLDER).unwrap();
    assert_eq!(fs::read_to_string(&seen).unwrap(), "unset");
}

#[test]
fn the_default_manager_is_an_absolute_path_with_two_seconds_to_answer() {
    let shown = format!("{:?}", Systemctl::default());
    assert!(shown.contains("\"/usr/bin/systemctl\""), "{shown}");
    assert!(shown.contains("limit: 2s"), "{shown}");
}

#[test]
fn the_real_probe_moves_a_child_through_the_file_it_is_given() {
    let dir = tempfile::tempdir().unwrap();
    let procs = dir.path().join("cgroup.procs");
    let host = HolderHost::default();
    (host.move_child)(fs::File::create(&procs).unwrap().into()).unwrap();
    assert_eq!(fs::read_to_string(&procs).unwrap(), "0");
    let full = fs::File::options().write(true).open("/dev/full").unwrap();
    assert!((host.move_child)(full.into()).is_err());
}
