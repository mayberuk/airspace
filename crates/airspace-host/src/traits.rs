use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use airspace_model::{CpuList, HostFacts, PressureLine, PressureSample};
use jiff::Timestamp;
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::held::HeldShim;
use crate::holder::{HolderId, HolderState};

pub use rustix::process::Signal;

pub trait Clock: Send + Sync {
    /// Milliseconds on a monotonic clock whose origin is arbitrary.
    fn now_ms(&self) -> u64;
    fn wall(&self) -> SystemTime;
}

pub trait HostProbe: Send + Sync {
    fn facts(&self) -> Result<HostFacts, HostError>;
    /// Cumulative per-CPU times keyed by CPU number, in kernel clock ticks.
    fn cpu_times(&self) -> Result<BTreeMap<u32, CpuTimes>, HostError>;
    fn meminfo(&self) -> Result<MemInfo, HostError>;
    /// The tightest memory limit on `group` or a group around it, and what is available under it.
    /// `group` is a path in the cgroup tree; without one it is this process's own.
    fn group_meminfo(&self, _group: Option<&str>) -> Option<MemInfo> {
        None
    }
    /// Makes `dir` a private folder whose files share no lock with those of its neighbours. Returns
    /// false, with nothing made, where the host cannot.
    fn create_own_tree(&self, _dir: &Path) -> bool {
        false
    }
    /// A kernel without pressure files yields empty readings rather than an error.
    fn pressure(&self) -> Result<Pressure, HostError>;
    /// `None` when no process `pid` exists.
    fn start_token(&self, pid: u32) -> Result<Option<StartToken>, HostError>;
    fn boot_id(&self) -> Result<String, HostError>;
    fn session_usage(&self, sid: u32) -> Result<SessionUsage, HostError>;
    /// Processor time in microseconds of each of these sessions. One without processes may be
    /// missing.
    fn sessions_cpu(&self, sids: &BTreeSet<u32>) -> Result<BTreeMap<u32, u64>, HostError> {
        let usage = |&sid| Ok((sid, self.session_usage(sid)?.cpu_usec));
        sids.iter().map(usage).collect()
    }
}

/// Every operation is confined to the verified holder's own `jobs/` group. A leaf is named by
/// [`CgroupLeaf::name`]; any other name, or one that resolves outside `jobs/`, is refused.
pub trait Cgroups: Send + Sync {
    fn support(&self) -> Result<CgroupSupport, HostError>;
    fn prepare(&self) -> Result<(), HostError>;
    /// Fails unless the holder is [`HolderState::Ready`].
    fn create_leaf(&self, leaf: &LeafId, settings: &LeafSettings) -> Result<CgroupLeaf, HostError>;
    fn usage(&self, name: &str) -> Result<CgroupUsage, HostError>;
    /// Kills one leaf's processes; no group above a leaf can be named.
    fn kill(&self, name: &str) -> Result<(), HostError>;
    /// Removing a leaf that does not exist succeeds. Its request's group goes with the last leaf.
    fn remove(&self, name: &str) -> Result<(), HostError>;
    /// The last answer; never blocks.
    fn holder(&self) -> HolderState;
    /// Asks for a new answer in the background.
    fn refresh(&self);
    /// Asks systemd to start the holder in the background. It cannot start while a process is left
    /// in it.
    fn start_holder(&self);
    /// Whether any process is left under `jobs/`. `None` only when that cannot be known, which is
    /// never the same as empty.
    fn populated(&self) -> Option<bool>;
    /// Whether one leaf holds a process. `None` when that cannot be read, which is never the same as
    /// empty; a leaf that does not exist is empty.
    fn leaf_populated(&self, name: &str) -> Option<bool>;
    /// Ties a leaf from an earlier daemon to the holder it was made under, and returns false when
    /// that group is gone.
    fn adopt(&self, name: &str, group: &HolderId) -> bool;
    /// Removes the empty leaves that are not in `keep`, and never kills.
    fn sweep(&self, keep: &BTreeSet<String>) -> Result<Vec<String>, HostError>;
    /// The `cgroup.procs` of the group for shims, for [`SpawnRequest::shim_procs`].
    fn shim_procs(&self) -> Option<Arc<OwnedFd>>;
    /// Process ids and command names under `jobs/`.
    fn leftovers(&self) -> Vec<(u32, String)>;
    /// A unit's name and each memory, CPU or task limit set on it, for the daemon's unit and the
    /// holder.
    fn unit_limits(&self) -> Vec<(String, String)>;
    /// The most CPUs that everything under `jobs/` may use together; `None` sets no limit.
    fn limit_jobs(&self, _cpus: Option<f64>) -> Result<(), HostError> {
        Err(cannot_limit())
    }
    /// `request` is the id as in [`LeafId::request`], and its group must exist already.
    fn limit_request(&self, _request: &str, _limits: &GroupLimits) -> Result<(), HostError> {
        Err(cannot_limit())
    }
    fn limit_leaf(&self, _name: &str, _limits: &GroupLimits) -> Result<(), HostError> {
        Err(cannot_limit())
    }
    /// Raises the `oom_score_adj` of each process now in one leaf to `adj`, and lowers none.
    fn prefer_for_oom(&self, _name: &str, _adj: i32) -> Result<(), HostError> {
        Err(cannot_limit())
    }
}

fn cannot_limit() -> HostError {
    HostError::InvalidRequest("this host cannot set limits".into())
}

pub trait Spawner: Send + Sync {
    fn spawn(&self, request: SpawnRequest) -> Result<Spawned, HostError>;
    /// Starts a shim that runs nothing until [`HeldShim::release`], so that the caller can first
    /// record which process it is.
    fn hold(&self, _request: HeldRequest) -> Result<HeldShim, HostError> {
        Err(HostError::InvalidRequest(
            "this spawner cannot hold a launch".into(),
        ))
    }
    fn hold_run(&self, request: HeldRequest, _argv: &[String]) -> Result<HeldShim, HostError> {
        self.hold(request)
    }
    /// Signals every process group of session `sid` except the leader's own, so the shim that
    /// leads the session survives to record how its command ended. Returns the groups signalled.
    fn signal_session(&self, sid: u32, signal: Signal) -> Result<usize, HostError>;
    /// `None` while the shim has not yet written the file.
    fn read_exit(&self, exit_file: &Path) -> Result<Option<ExitRecord>, HostError>;
    /// A descriptor that becomes readable when the shim with this pid ends, or `None` when it cannot
    /// be followed. Only a hint to look sooner: a pid can be reused, so it proves nothing.
    fn end_signal(&self, _pid: u32) -> Option<OwnedFd> {
        None
    }
}

pub trait PortProbe: Send + Sync {
    fn is_free(&self, port: u16) -> bool;
}

#[derive(Debug)]
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn wall(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Identifies one process incarnation: a pid alone is reused after exit and across boots.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct StartToken {
    pub boot_id: String,
    /// Field 22 of `/proc/PID/stat`: start time after boot, in clock ticks.
    pub starttime: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ExitRecord {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub ended_at: Timestamp,
    pub max_rss_kib: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_error: Option<String>,
    /// The command could not enter its group or was never released, so nothing of it ran and it can
    /// be started again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub not_launched: bool,
    /// The log could not be written, so it lacks some of the command's output.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub output_lost: bool,
}

/// The ledger's reason for queueing a job again whose command never ran.
pub const NOT_LAUNCHED: &str = "not_launched";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CpuTimes {
    pub user: u64,
    pub nice: u64,
    pub system: u64,
    pub idle: u64,
    pub iowait: u64,
    pub irq: u64,
    pub softirq: u64,
    pub steal: u64,
}

impl CpuTimes {
    pub fn total(&self) -> u64 {
        self.busy() + self.idle + self.iowait
    }

    pub fn busy(&self) -> u64 {
        self.user + self.nice + self.system + self.irq + self.softirq + self.steal
    }

    /// Busy share of the interval between `earlier` and `self`, in 0..=1; 0 for an empty interval.
    pub fn busy_fraction_since(&self, earlier: &CpuTimes) -> f64 {
        let total = self.total().saturating_sub(earlier.total());
        if total == 0 {
            return 0.0;
        }
        let busy = self.busy().saturating_sub(earlier.busy()).min(total);
        #[expect(
            clippy::cast_precision_loss,
            reason = "tick deltas stay far below 2^52"
        )]
        let fraction = busy as f64 / total as f64;
        fraction
    }
}

/// Bytes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MemInfo {
    pub total: u64,
    pub available: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PsiLine {
    pub avg10: f64,
    pub avg60: f64,
    pub avg300: f64,
    pub total_us: u64,
}

impl From<PsiLine> for PressureLine {
    fn from(line: PsiLine) -> Self {
        Self {
            avg10: line.avg10,
            total_us: line.total_us,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PsiReading {
    pub some: Option<PsiLine>,
    pub full: Option<PsiLine>,
}

impl PsiReading {
    pub fn sample(&self) -> PressureSample {
        PressureSample {
            some: self.some.map(Into::into),
            full: self.full.map(Into::into),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Pressure {
    pub memory: PsiReading,
    pub cpu: PsiReading,
    pub io: PsiReading,
    /// Tasks now waiting for a disk, from `procs_blocked` in `/proc/stat`.
    pub blocked_tasks: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SessionUsage {
    pub processes: u32,
    pub rss_bytes: u64,
    pub cpu_usec: u64,
}

/// Which controllers `cgroup.controllers` lists.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Controllers {
    pub cpu: bool,
    pub memory: bool,
    pub pids: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CgroupSupport {
    pub controllers: Controllers,
    pub can_create_child: bool,
}

impl CgroupSupport {
    pub fn enforceable(&self) -> bool {
        let Controllers { cpu, memory, pids } = self.controllers;
        cpu && memory && pids && self.can_create_child
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LeafSettings {
    /// Granted threads; the leaf's `cpu.weight` is 100 per thread, kept within 1..=10000.
    pub threads: u32,
    /// `None` writes no memory control file at all.
    pub memory: Option<MemoryLimits>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryLimits {
    pub max_bytes: u64,
    pub swap_max_bytes: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GroupLimits {
    /// `None` removes the CPU limit.
    pub cpus: Option<f64>,
    /// `None` leaves the memory control files as they are.
    pub memory: Option<MemoryLimits>,
    /// `cpu.weight`, kept within 1..=10000; `None` leaves it as it is.
    pub weight: Option<u32>,
}

/// The least `oom_score_adj` of a job's processes, so that the kernel ends them before the
/// programs of the person using the machine.
pub const JOB_OOM_SCORE: i32 = 300;

/// The request and the job or hook that a leaf belongs to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LeafId {
    pub request: String,
    pub job: String,
}

#[derive(Clone, Debug)]
pub struct CgroupLeaf {
    /// The leaf's path below `jobs/`: `req-<request>/<job>`.
    pub name: String,
    /// The leaf's `cgroup.procs`, for [`SpawnRequest::cgroup_procs`].
    pub procs: Arc<OwnedFd>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CgroupUsage {
    pub memory_current: u64,
    /// `memory.peak` exists only on kernels from 5.19.
    pub memory_peak: Option<u64>,
    pub anon: u64,
    pub shmem: u64,
    pub events_max: u64,
    pub events_oom: u64,
    pub events_oom_kill: u64,
    pub cpu_usage_usec: u64,
}

#[derive(Debug)]
pub enum JobStdio {
    /// stdin from `/dev/null`; stdout and stderr appended to the one log file.
    Log(PathBuf),
    /// Like `Log`, with the held shim draining output after the file reaches its limit.
    CappedLog { path: PathBuf, max_bytes: u64 },
    Handed {
        stdin: OwnedFd,
        stdout: OwnedFd,
        stderr: OwnedFd,
    },
}

impl JobStdio {
    pub fn log(path: PathBuf, max_bytes: Option<u64>) -> Self {
        match max_bytes {
            Some(max_bytes) => Self::CappedLog { path, max_bytes },
            None => Self::Log(path),
        }
    }
}

#[derive(Debug)]
pub struct SpawnRequest {
    /// Run by `/bin/sh -c` under the shim.
    pub command: String,
    pub cwd: PathBuf,
    /// The complete environment; nothing is inherited from the spawner.
    pub env: BTreeMap<String, String>,
    pub stdio: JobStdio,
    pub exit_file: PathBuf,
    /// CPUs the job may run on; `None` leaves affinity unchanged.
    pub affinity: Option<CpuList>,
    /// The group the shim places the command in.
    pub cgroup_procs: Option<Arc<OwnedFd>>,
    /// The group the shim itself runs in. Unused without `cgroup_procs`: the command would stay
    /// among the shims, and one out-of-memory kill there takes them all.
    pub shim_procs: Option<Arc<OwnedFd>>,
}

#[derive(Debug)]
pub struct HeldRequest {
    /// With a `capture`, `stdio` must be [`JobStdio::Log`] and its path is not used.
    pub spawn: SpawnRequest,
    /// Lets the shim carry the command's output and input. `None` leaves both to `spawn.stdio`.
    pub capture: Option<Capture>,
    /// Kept open by the shim until the command has ended. The command does not get them.
    pub extra: Vec<OwnedFd>,
}

/// Where a shim keeps a command's output and takes its input.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capture {
    pub log: PathBuf,
    /// One [`crate::IndexRecord`] for each part of the log.
    pub index: PathBuf,
    /// The socket for [`crate::connect_input`].
    pub input: PathBuf,
    /// The most bytes of output the log stores; the rest is read and dropped. Left out when unset,
    /// because a shim of the previous version refuses a launch record with a field it does not know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Spawned {
    /// The shim's pid, which is also the job's session id.
    pub pid: u32,
    pub start_token: StartToken,
}

/// The program and leading arguments that make a process act as the shim.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShimProgram {
    pub program: PathBuf,
    pub args: Vec<OsString>,
}

impl ShimProgram {
    pub fn current_exe() -> io::Result<Self> {
        Ok(Self {
            program: std::env::current_exe()?,
            args: vec![OsString::from("__shim")],
        })
    }
}

#[derive(Debug)]
pub enum HostError {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Parse {
        path: PathBuf,
        detail: String,
    },
    InvalidName(String),
    OutsideRoot(PathBuf),
    InvalidRequest(String),
    /// Why there is no holder to work in.
    NoHolder(String),
    /// Releasing the shim `pid` failed at a point where it could have read the release already.
    MayHaveLaunched {
        pid: u32,
        source: io::Error,
    },
}

impl HostError {
    /// Whether a spawn failed because the kernel refused to move the shim into its group. The
    /// numbers are those that writing to `cgroup.procs` gives and starting a program does not.
    pub fn is_group_refusal(&self) -> bool {
        matches!(self, Self::Io { source, .. }
        if source.raw_os_error().is_some_and(|code| {
            [Errno::NODEV, Errno::BUSY, Errno::OPNOTSUPP, Errno::NOSPC]
                .iter()
                .any(|refusal| refusal.raw_os_error() == code)
        }))
    }

    pub(crate) fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    pub(crate) fn parse(path: impl Into<PathBuf>, detail: impl Into<String>) -> Self {
        Self::Parse {
            path: path.into(),
            detail: detail.into(),
        }
    }
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Parse { path, detail } => write!(f, "{}: {detail}", path.display()),
            Self::InvalidName(name) => write!(f, "invalid cgroup name {name:?}"),
            Self::OutsideRoot(path) => {
                write!(
                    f,
                    "{} is outside the configured cgroup root",
                    path.display()
                )
            }
            Self::InvalidRequest(detail) | Self::NoHolder(detail) => f.write_str(detail),
            Self::MayHaveLaunched { pid, source } => {
                write!(f, "shim {pid} may have launched its command: {source}")
            }
        }
    }
}

impl std::error::Error for HostError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } | Self::MayHaveLaunched { source, .. } => Some(source),
            _ => None,
        }
    }
}
