//! The unit that holds the job groups, found through systemd and checked before anything is
//! written to it.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read as _};
use std::os::fd::{BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rustix::fs::{FlockOperation, Mode, OFlags, flock, fstat};

use crate::cgroup::{CgroupFs, LeafName, is_gone};
use crate::shim::place_in_group;
use crate::spawn::keep_starting_file_limit;
use crate::traits::{
    CgroupLeaf, CgroupSupport, CgroupUsage, Cgroups, GroupLimits, HostError, LeafId, LeafSettings,
};

const SERVICE: &str = ".service";
const HOLDER_SUFFIX: &str = "-jobs.service";
const CGROUP_MOUNT: &str = "/sys/fs/cgroup";
/// How long one question to systemd may take. A manager reload can hold an answer up for longer.
const QUERY_LIMIT: Duration = Duration::from_secs(2);
const SHOWN: &str = "LoadState,ActiveState,Delegate,ControlGroup,ControlGroupId,InvocationID,\
     MainPID,MemoryMax,MemoryHigh,MemorySwapMax,CPUQuotaPerSecUSec,AllowedCPUs,TasksMax";
const LIMITS: [&str; 6] = [
    "MemoryMax",
    "MemoryHigh",
    "MemorySwapMax",
    "CPUQuotaPerSecUSec",
    "AllowedCPUs",
    "TasksMax",
];

/// One run of the holder. The inode is systemd's `ControlGroupId`, which no later group shares
/// before the next boot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HolderId {
    pub control_group: String,
    pub inode: u64,
    pub invocation: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HolderState {
    /// This process is not the main process of a service, or that service has no holder unit.
    Absent,
    NotActive,
    /// systemd has not answered yet.
    Unknown,
    /// The holder runs but failed a check, which the text names.
    Refused(String),
    Ready(HolderId),
}

/// What `systemctl show` says about one unit.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UnitFacts {
    pub load: String,
    pub active: String,
    pub delegate: bool,
    pub control_group: Option<String>,
    pub inode: Option<u64>,
    pub invocation: String,
    pub main_pid: u32,
    /// `Property=value` for each memory, CPU or task limit set on the unit.
    pub limits: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ManagerError {
    Timeout,
    Failed(String),
}

impl fmt::Display for ManagerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("systemd did not answer in time"),
            Self::Failed(detail) => write!(f, "systemd gave no usable answer: {detail}"),
        }
    }
}

impl std::error::Error for ManagerError {}

pub trait UnitManager: Send + Sync {
    fn show(&self, unit: &str) -> Result<UnitFacts, ManagerError>;
    fn start(&self, unit: &str) -> Result<(), ManagerError>;
}

/// The service whose own group a process is in, from the text of its `/proc/<pid>/cgroup`. A
/// process below a service's group, or in a holder, is a job and gives `None`.
///
/// This does not prove that the process is the service's daemon: a command without a group of its
/// own shares the daemon's.
pub fn own_service(proc_cgroup: &str) -> Option<String> {
    let path = proc_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))?;
    let name = path.rsplit('/').next()?;
    (name.len() > SERVICE.len() && name.ends_with(SERVICE) && !name.ends_with(HOLDER_SUFFIX))
        .then(|| name.to_owned())
}

/// Asks the account's own systemd through `systemctl --user`.
#[derive(Debug)]
pub struct Systemctl {
    program: PathBuf,
    args: Vec<OsString>,
    limit: Duration,
    default_tasks: OnceLock<String>,
}

impl Default for Systemctl {
    /// An absolute path, so that `PATH` cannot choose who vouches for this process.
    fn default() -> Self {
        Self::with_program("/usr/bin/systemctl", Vec::new(), QUERY_LIMIT)
    }
}

impl Systemctl {
    pub fn with_program(program: impl Into<PathBuf>, args: Vec<OsString>, limit: Duration) -> Self {
        Self {
            program: program.into(),
            args,
            limit,
            default_tasks: OnceLock::new(),
        }
    }

    fn ask(&self, args: &[&str]) -> Result<String, ManagerError> {
        let failed = |err: io::Error| ManagerError::Failed(err.to_string());
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .arg("--user")
            .args(args)
            .env("LC_ALL", "C")
            .env_remove("NOTIFY_SOCKET")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        keep_starting_file_limit(&mut command);
        let mut child = command.spawn().map_err(failed)?;
        let asked = Instant::now();
        let status = loop {
            match child.try_wait().map_err(failed)? {
                Some(status) => break status,
                None if asked.elapsed() >= self.limit => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ManagerError::Timeout);
                }
                None => thread::sleep(Duration::from_millis(5)),
            }
        };
        let mut text = String::new();
        if status.success() {
            if let Some(mut stdout) = child.stdout.take() {
                stdout.read_to_string(&mut text).map_err(failed)?;
            }
            return Ok(text);
        }
        if let Some(mut stderr) = child.stderr.take() {
            stderr.read_to_string(&mut text).map_err(failed)?;
        }
        Err(ManagerError::Failed(format!("{status}: {}", text.trim())))
    }

    /// Every unit shows the manager's default `TasksMax`, which nobody set on that unit.
    fn default_tasks(&self) -> &str {
        if let Some(known) = self.default_tasks.get() {
            return known;
        }
        let Ok(text) = self.ask(&["show", "-p", "DefaultTasksMax"]) else {
            return "";
        };
        self.default_tasks.get_or_init(|| {
            text.trim()
                .strip_prefix("DefaultTasksMax=")
                .unwrap_or_default()
                .to_owned()
        })
    }
}

impl UnitManager for Systemctl {
    fn show(&self, unit: &str) -> Result<UnitFacts, ManagerError> {
        let text = self.ask(&["show", "-p", SHOWN, "--", unit])?;
        let values: BTreeMap<&str, &str> = text
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect();
        let value = |name: &str| {
            values
                .get(name)
                .copied()
                .ok_or_else(|| ManagerError::Failed(format!("no {name} for {unit}")))
        };
        let number = |name: &str| {
            let text = value(name)?;
            text.parse::<u64>()
                .map_err(|_| ManagerError::Failed(format!("{name} of {unit} is {text:?}")))
        };
        let mut limits = Vec::new();
        for name in LIMITS {
            let set = values.get(name).copied().unwrap_or_default();
            let nobody_set_it = matches!(set, "" | "infinity")
                || (name == "TasksMax" && set == self.default_tasks());
            if !nobody_set_it {
                limits.push(format!("{name}={set}"));
            }
        }
        Ok(UnitFacts {
            load: value("LoadState")?.to_owned(),
            active: value("ActiveState")?.to_owned(),
            delegate: value("Delegate")? == "yes",
            control_group: Some(value("ControlGroup")?)
                .filter(|path| !path.is_empty())
                .map(str::to_owned),
            inode: Some(number("ControlGroupId")?).filter(|inode| *inode != 0),
            invocation: value("InvocationID")?.to_owned(),
            main_pid: u32::try_from(number("MainPID")?)
                .map_err(|_| ManagerError::Failed(format!("MainPID of {unit} is too large")))?,
            limits,
        })
    }

    fn start(&self, unit: &str) -> Result<(), ManagerError> {
        self.ask(&["start", "--", unit]).map(drop)
    }
}

type MoveChild = dyn Fn(OwnedFd) -> io::Result<()> + Send + Sync;

/// What only a mounted cgroup v2 can answer, and how long to wait. Tests replace it so that plain
/// folders can stand in for groups.
#[derive(Clone)]
pub struct HolderHost {
    /// Where `ControlGroup` paths start.
    pub mount: PathBuf,
    pub owner: u32,
    pub is_cgroup2: fn(BorrowedFd<'_>) -> io::Result<bool>,
    /// Moves a short-lived child through the given `cgroup.procs` and waits for it to end.
    pub move_child: Arc<MoveChild>,
    /// The longest [`HolderGroups`] waits for its first answer.
    pub first_wait: Duration,
    /// The pause before retrying a manager question or lock acquisition that failed.
    pub retry: Duration,
    /// The pause between regular checks.
    pub recheck: Duration,
}

impl Default for HolderHost {
    fn default() -> Self {
        Self {
            mount: CGROUP_MOUNT.into(),
            owner: crate::user_id(),
            is_cgroup2,
            move_child: Arc::new(move_child),
            first_wait: QUERY_LIMIT,
            retry: Duration::from_secs(1),
            recheck: Duration::from_secs(30),
        }
    }
}

#[cfg(target_os = "linux")]
fn is_cgroup2(folder: BorrowedFd<'_>) -> io::Result<bool> {
    const CGROUP2_SUPER_MAGIC: u64 = 0x6367_7270;
    let kind = rustix::fs::fstatfs(folder)?.f_type;
    Ok(u64::try_from(kind).is_ok_and(|kind| kind == CGROUP2_SUPER_MAGIC))
}

#[cfg(not(target_os = "linux"))]
fn is_cgroup2(_: BorrowedFd<'_>) -> io::Result<bool> {
    Ok(false)
}

fn move_child(procs: OwnedFd) -> io::Result<()> {
    let mut child = Command::new("/bin/sh");
    child
        .args(["-c", ":"])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    place_in_group(&mut child, procs);
    keep_starting_file_limit(&mut child);
    let status = child.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("the probe process: {status}")))
    }
}

/// The job groups of the service this process is the daemon of.
///
/// A worker thread does all the asking, so no call here waits for systemd except the first
/// answer, which [`HolderGroups::for_service`] waits for within a limit.
pub struct HolderGroups {
    shared: Arc<Shared>,
    asks: mpsc::Sender<Ask>,
}

enum Ask {
    Refresh,
    Start,
}

struct Shared {
    own_unit: String,
    holder_unit: String,
    own_pid: u32,
    lock_path: PathBuf,
    manager: Arc<dyn UnitManager>,
    host: HolderHost,
    state: Mutex<State>,
    answered: Condvar,
}

struct State {
    holder: HolderState,
    /// One sentence on `holder`, for the reason shown to people.
    detail: String,
    /// The holder's folder, once one was opened. Only for reading: it may have failed a check.
    groups: Option<CgroupFs>,
    /// The last folder that passed every check, the only one of the two to write through.
    verified: Option<CgroupFs>,
    /// What the last answer said about the holder's group.
    group: Group,
    /// Held from the first moment this process is known to be the service's daemon.
    lock: Option<OwnedFd>,
    adopted: BTreeMap<String, Adopted>,
    limits: Vec<(String, String)>,
    asked: bool,
    closed: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Group {
    Unknown,
    None,
    Open,
}

enum Adopted {
    Open(CgroupFs),
    Gone,
    /// Its group exists but failed a check, which the text names.
    Refused(String),
}

/// One complete answer about the holder.
struct Seen {
    holder: HolderState,
    detail: String,
    groups: Option<CgroupFs>,
    group: Group,
    limits: Vec<(String, String)>,
    check_after: Duration,
}

impl State {
    fn warn(&self, detail: &str) {
        if !self.closed && self.detail != detail {
            eprintln!("airspace: warning: {detail}");
        }
    }
}

impl HolderGroups {
    /// `own_unit` is a name from [`own_service`]. Until systemd names `own_pid` as that unit's main
    /// process there is no holder, and nothing is locked, made or started.
    pub fn for_service(
        own_unit: &str,
        own_pid: u32,
        lock_dir: &Path,
        manager: Arc<dyn UnitManager>,
    ) -> Self {
        Self::with_host(own_unit, own_pid, lock_dir, manager, HolderHost::default())
    }

    pub fn with_host(
        own_unit: &str,
        own_pid: u32,
        lock_dir: &Path,
        manager: Arc<dyn UnitManager>,
        host: HolderHost,
    ) -> Self {
        let stem = own_unit.strip_suffix(SERVICE).unwrap_or(own_unit);
        let holder_unit = format!("{stem}{HOLDER_SUFFIX}");
        let first_wait = host.first_wait;
        let shared = Arc::new(Shared {
            lock_path: lock_dir.join(format!("{stem}-jobs.lock")),
            state: Mutex::new(State {
                holder: HolderState::Unknown,
                detail: format!("systemd has not answered about {holder_unit} yet"),
                groups: None,
                verified: None,
                group: Group::Unknown,
                lock: None,
                adopted: BTreeMap::new(),
                limits: Vec::new(),
                asked: false,
                closed: false,
            }),
            own_unit: own_unit.to_owned(),
            holder_unit,
            own_pid,
            manager,
            host,
            answered: Condvar::new(),
        });
        let (asks, pending) = mpsc::channel();
        thread::spawn({
            let shared = Arc::clone(&shared);
            move || shared.work(&pending)
        });
        let first = shared.state();
        drop(
            shared
                .answered
                .wait_timeout_while(first, first_wait, |state| !state.asked)
                .unwrap_or_else(PoisonError::into_inner),
        );
        Self { shared, asks }
    }

    /// The holder's folder, only while it is ready to take jobs.
    fn ready(&self) -> Result<CgroupFs, HostError> {
        let state = self.shared.state();
        match (&state.holder, &state.groups) {
            (HolderState::Ready(_), Some(groups)) => Ok(groups.clone()),
            _ => Err(HostError::NoHolder(state.detail.clone())),
        }
    }

    /// The folder a leaf is in, which stays usable while the holder unit is down.
    fn folder_of(&self, name: &str, write: bool) -> Result<CgroupFs, HostError> {
        let state = self.shared.state();
        if write && state.lock.is_none() {
            return Err(HostError::NoHolder(state.detail.clone()));
        }
        match state.adopted.get(name) {
            Some(Adopted::Open(groups)) => Ok(groups.clone()),
            Some(Adopted::Gone) => Err(HostError::io(name, io::ErrorKind::NotFound.into())),
            Some(Adopted::Refused(reason)) => Err(HostError::NoHolder(reason.clone())),
            None => if write {
                &state.verified
            } else {
                &state.groups
            }
            .clone()
            .ok_or_else(|| HostError::NoHolder(state.detail.clone())),
        }
    }
}

impl Drop for HolderGroups {
    fn drop(&mut self) {
        let mut state = self.shared.state();
        state.closed = true;
        // Closing alone leaves the lock held by a child between fork and exec.
        if let Some(lock) = state.lock.take() {
            let _ = flock(&lock, FlockOperation::Unlock);
        }
    }
}

impl Cgroups for HolderGroups {
    fn support(&self) -> Result<CgroupSupport, HostError> {
        self.ready()?.support()
    }

    fn prepare(&self) -> Result<(), HostError> {
        self.ready()?.prepare()
    }

    fn create_leaf(&self, leaf: &LeafId, settings: &LeafSettings) -> Result<CgroupLeaf, HostError> {
        let made = self.ready()?.create_leaf(leaf, settings)?;
        self.shared.state().adopted.remove(&made.name);
        Ok(made)
    }

    fn usage(&self, name: &str) -> Result<CgroupUsage, HostError> {
        self.folder_of(name, false)?.usage(name)
    }

    fn kill(&self, name: &str) -> Result<(), HostError> {
        self.folder_of(name, true)?.kill(name)
    }

    fn remove(&self, name: &str) -> Result<(), HostError> {
        self.folder_of(name, true)?.remove(name)?;
        self.shared.state().adopted.remove(name);
        Ok(())
    }

    fn holder(&self) -> HolderState {
        self.shared.state().holder.clone()
    }

    fn refresh(&self) {
        let _ = self.asks.send(Ask::Refresh);
    }

    fn start_holder(&self) {
        let _ = self.asks.send(Ask::Start);
    }

    fn populated(&self) -> Option<bool> {
        let state = self.shared.state();
        let groups = match state.group {
            Group::Unknown => return None,
            Group::None => return Some(false),
            Group::Open => state.groups.clone()?,
        };
        drop(state);
        groups.populated()
    }

    fn leaf_populated(&self, name: &str) -> Option<bool> {
        let state = self.shared.state();
        let groups = match state.adopted.get(name) {
            Some(Adopted::Gone) => return Some(false),
            Some(Adopted::Refused(_)) => return None,
            Some(Adopted::Open(groups)) => groups.clone(),
            None => match (&state.groups, state.group) {
                (Some(groups), _) => groups.clone(),
                (None, Group::None) => return Some(false),
                (None, _) => return None,
            },
        };
        drop(state);
        groups.leaf_populated(name)
    }

    fn adopt(&self, name: &str, group: &HolderId) -> bool {
        if LeafName::parse(name).is_err() {
            return false;
        }
        let path = &group.control_group;
        let found = match self.shared.open(path) {
            Ok((groups, inode)) if inode == group.inode => {
                match self.shared.check_owner(&groups, path) {
                    Ok(()) => Adopted::Open(groups),
                    Err(reason) => Adopted::Refused(reason),
                }
            }
            Ok(_) => Adopted::Gone,
            Err(err) if is_gone(&err) => Adopted::Gone,
            Err(err) => Adopted::Refused(err.to_string()),
        };
        let open = matches!(found, Adopted::Open(_));
        self.shared.state().adopted.insert(name.to_owned(), found);
        open
    }

    fn sweep(&self, keep: &BTreeSet<String>) -> Result<Vec<String>, HostError> {
        self.ready()?.sweep(keep)
    }

    fn shim_procs(&self) -> Option<Arc<OwnedFd>> {
        self.ready()
            .and_then(|groups| groups.shim_procs())
            .ok()
            .map(Arc::new)
    }

    fn leftovers(&self) -> Vec<(u32, String)> {
        let groups = self.shared.state().groups.clone();
        groups.map(|groups| groups.leftovers()).unwrap_or_default()
    }

    fn unit_limits(&self) -> Vec<(String, String)> {
        self.shared.state().limits.clone()
    }

    fn limit_jobs(&self, cpus: Option<f64>) -> Result<(), HostError> {
        self.ready()?.limit_jobs(cpus)
    }

    fn limit_request(&self, request: &str, limits: &GroupLimits) -> Result<(), HostError> {
        self.ready()?.limit_request(request, limits)
    }

    fn limit_leaf(&self, name: &str, limits: &GroupLimits) -> Result<(), HostError> {
        self.folder_of(name, true)?.limit_leaf(name, limits)
    }

    fn prefer_for_oom(&self, name: &str, adj: i32) -> Result<(), HostError> {
        self.folder_of(name, true)?.prefer_for_oom(name, adj)
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn work(&self, asks: &mpsc::Receiver<Ask>) {
        let mut pause = self.ask();
        loop {
            let first = match asks.recv_timeout(pause) {
                Ok(ask) => Some(ask),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            };
            // Questions that piled up during a slow answer are one question.
            let start = first
                .into_iter()
                .chain(asks.try_iter())
                .filter(|ask| matches!(ask, Ask::Start))
                .count()
                > 0;
            if start {
                self.start();
            }
            pause = self.ask();
        }
    }

    /// Asks once, keeps the last state when there is no answer, and returns the pause before the
    /// next time.
    fn ask(&self) -> Duration {
        let answer = self.look();
        let mut state = self.state();
        state.asked = true;
        let pause = match answer {
            Ok(seen) => {
                if !matches!(seen.holder, HolderState::Ready(_)) {
                    state.warn(&seen.detail);
                }
                state.holder = seen.holder;
                state.detail = seen.detail;
                state.group = seen.group;
                state.limits = seen.limits;
                if matches!(state.holder, HolderState::Ready(_)) {
                    state.verified.clone_from(&seen.groups);
                }
                if seen.groups.is_some() {
                    state.groups = seen.groups;
                }
                seen.check_after
            }
            Err(error) => {
                if matches!(state.holder, HolderState::Unknown) {
                    let detail = format!("{}: {error}", self.holder_unit);
                    state.warn(&detail);
                    state.detail = detail;
                } else if !matches!(state.holder, HolderState::Ready(_)) {
                    // An open folder still answers by itself; without one the last answer is old.
                    state.group = Group::Unknown;
                }
                self.host.retry
            }
        };
        drop(state);
        self.answered.notify_all();
        pause
    }

    fn start(&self) {
        let own = self.manager.show(&self.own_unit);
        if !own.is_ok_and(|own| own.main_pid == self.own_pid) || self.lock().is_err() {
            return;
        }
        if let Err(error) = self.manager.start(&self.holder_unit) {
            eprintln!(
                "airspace: warning: cannot start {}: {error}",
                self.holder_unit
            );
        }
    }

    fn look(&self) -> Result<Seen, ManagerError> {
        let own = self.manager.show(&self.own_unit)?;
        let unit = &self.holder_unit;
        let mut seen = Seen {
            holder: HolderState::Absent,
            detail: String::new(),
            groups: None,
            group: Group::Unknown,
            limits: named(&self.own_unit, own.limits),
            check_after: self.host.recheck,
        };
        if own.main_pid != self.own_pid {
            seen.detail = format!(
                "no job group: this process is not the main process of {}",
                self.own_unit
            );
            return Ok(seen);
        }
        let facts = self.manager.show(unit)?;
        seen.limits.extend(named(unit, facts.limits.clone()));
        let locked = self.lock();
        if locked.is_err() {
            seen.check_after = self.host.retry;
        }
        let opened = facts.control_group.as_ref().map(|path| self.open(path));
        seen.group = match &opened {
            None => Group::None,
            Some(Ok((groups, _))) => {
                seen.groups = Some(groups.clone());
                Group::Open
            }
            Some(Err(err)) if is_gone(err) => Group::None,
            Some(Err(_)) => Group::Unknown,
        };
        if facts.load != "loaded" {
            seen.detail = format!("no job group: {unit} is not loaded ({})", facts.load);
            return Ok(seen);
        }
        if facts.active != "active" {
            seen.holder = HolderState::NotActive;
            seen.detail = format!("{unit} is not active ({})", facts.active);
            return Ok(seen);
        }
        match locked.and_then(|()| self.verify(&facts, opened)) {
            Ok(id) => {
                seen.detail = format!("{unit} is ready");
                seen.holder = HolderState::Ready(id);
            }
            Err(reason) => {
                seen.detail = format!("{unit} cannot be used: {reason}");
                seen.holder = HolderState::Refused(reason);
            }
        }
        Ok(seen)
    }

    /// Runs with the lock held. Nothing is written before every check of identity has passed.
    fn verify(
        &self,
        facts: &UnitFacts,
        opened: Option<Result<(CgroupFs, u64), HostError>>,
    ) -> Result<HolderId, String> {
        if !facts.delegate {
            return Err("it does not have Delegate=yes".into());
        }
        let (Some(control_group), Some(opened)) = (&facts.control_group, opened) else {
            return Err("systemd names no control group for it".into());
        };
        let (groups, inode) = opened.map_err(|err| format!("its group cannot be opened: {err}"))?;
        self.check_owner(&groups, control_group)?;
        if facts.inode != Some(inode) {
            return Err(format!(
                "{control_group} is inode {inode}, but systemd's ControlGroupId is {}",
                facts
                    .inode
                    .map_or_else(|| "missing".into(), |id| id.to_string())
            ));
        }
        let id = HolderId {
            control_group: control_group.clone(),
            inode,
            invocation: facts.invocation.clone(),
        };
        if self.state().holder == HolderState::Ready(id.clone()) {
            return Ok(id);
        }
        groups
            .prepare()
            .map_err(|err| format!("its controllers cannot be enabled: {err}"))?;
        groups
            .prove_move(self.host.move_child.as_ref())
            .map_err(|err| format!("a process cannot be moved into it: {err}"))?;
        Ok(id)
    }

    fn check_owner(&self, groups: &CgroupFs, control_group: &str) -> Result<(), String> {
        match (self.host.is_cgroup2)(groups.fd()) {
            Ok(true) => {}
            Ok(false) => return Err(format!("{control_group} is not on cgroup v2")),
            Err(err) => return Err(format!("{control_group}: {err}")),
        }
        let owner = fstat(groups.fd())
            .map_err(|err| format!("{control_group}: {err}"))?
            .st_uid;
        if owner == self.host.owner {
            Ok(())
        } else {
            Err(format!(
                "{control_group} belongs to user {owner}, not to user {}",
                self.host.owner
            ))
        }
    }

    fn open(&self, control_group: &str) -> Result<(CgroupFs, u64), HostError> {
        let groups = CgroupFs::open_group(&self.host.mount, control_group)?;
        let stat = fstat(groups.fd()).map_err(|err| HostError::io(control_group, err.into()))?;
        Ok((groups, stat.st_ino))
    }

    /// One daemon at a time owns a holder, whatever its socket or state folder.
    fn lock(&self) -> Result<(), String> {
        let mut state = self.state();
        if state.closed {
            return Err("this daemon is stopping".into());
        }
        if state.lock.is_some() {
            return Ok(());
        }
        let path = self.lock_path.display();
        let flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = rustix::fs::open(&self.lock_path, flags, Mode::from_raw_mode(0o600))
            .map_err(|err| format!("{path}: {err}"))?;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {
                state.lock = Some(file);
                Ok(())
            }
            Err(rustix::io::Errno::WOULDBLOCK) => {
                Err(format!("another daemon already uses it and holds {path}"))
            }
            Err(err) => Err(format!("{path}: {err}")),
        }
    }
}

fn named(unit: &str, limits: Vec<String>) -> Vec<(String, String)> {
    limits
        .into_iter()
        .map(|limit| (unit.to_owned(), limit))
        .collect()
}
