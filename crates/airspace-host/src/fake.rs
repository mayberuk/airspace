//! Deterministic stand-ins for the host interfaces, for tests and the simulation.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use jiff::Timestamp;
use rustix::pipe::PipeFlags;

use airspace_model::{CpuList, HostFacts, HostSnapshot, PressureLine, PressureSample};

use crate::capture::ExportSlot;
use crate::cgroup::LeafName;
use crate::held::HeldShim;
use crate::holder::{HolderId, HolderState};
use crate::output_log::{Channel, LogWriter};
use crate::shim::EXIT_INTERNAL;
use crate::traits::{
    Capture, CgroupLeaf, CgroupSupport, CgroupUsage, Cgroups, Clock, CpuTimes, ExitRecord,
    GroupLimits, HeldRequest, HostError, HostProbe, JobStdio, LeafId, LeafSettings, MemInfo,
    PortProbe, Pressure, PsiLine, PsiReading, SessionUsage, Signal, SpawnRequest, Spawned, Spawner,
    StartToken,
};

pub const FAKE_BOOT_ID: &str = "fake-boot";
const TICKS_PER_READING: u32 = 1000;

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug)]
pub struct FakeClock {
    origin: SystemTime,
    elapsed_ms: AtomicU64,
}

impl FakeClock {
    pub fn new(origin: SystemTime) -> Self {
        Self {
            origin,
            elapsed_ms: AtomicU64::new(0),
        }
    }

    pub fn advance(&self, by: Duration) {
        let ms = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
        self.elapsed_ms.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Default for FakeClock {
    fn default() -> Self {
        Self::new(SystemTime::UNIX_EPOCH)
    }
}

impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.elapsed_ms.load(Ordering::SeqCst)
    }

    fn wall(&self) -> SystemTime {
        self.origin + Duration::from_millis(self.now_ms())
    }
}

/// A host whose readings follow scripted [`HostSnapshot`]s. Each [`HostProbe::cpu_times`] call
/// moves to the next scripted snapshot (keeping the last once the script runs out) and advances
/// every CPU's counters by one interval whose busy share is that snapshot's `cpu_busy`;
/// memory and pressure readings report the current snapshot. The model's pressure lines carry
/// only `avg10`, so the fake reports it for `avg60` and `avg300` too.
#[derive(Debug)]
pub struct FakeHost {
    state: Mutex<FakeHostState>,
}

#[derive(Debug)]
struct FakeHostState {
    facts: HostFacts,
    current: HostSnapshot,
    script: VecDeque<HostSnapshot>,
    counters: BTreeMap<u32, CpuTimes>,
    start_tokens: BTreeMap<u32, StartToken>,
    sessions: BTreeMap<u32, SessionUsage>,
    group: Option<MemInfo>,
}

impl FakeHost {
    pub fn new(facts: HostFacts, initial: HostSnapshot) -> Self {
        Self {
            state: Mutex::new(FakeHostState {
                facts,
                current: initial,
                script: VecDeque::new(),
                counters: BTreeMap::new(),
                start_tokens: BTreeMap::new(),
                sessions: BTreeMap::new(),
                group: None,
            }),
        }
    }

    pub fn script(&self, snapshots: impl IntoIterator<Item = HostSnapshot>) {
        locked(&self.state).script.extend(snapshots);
    }

    pub fn set_snapshot(&self, snapshot: HostSnapshot) {
        let mut state = locked(&self.state);
        state.script.clear();
        state.current = snapshot;
    }

    /// The tightest memory limit around the jobs.
    pub fn set_group_meminfo(&self, group: MemInfo) {
        locked(&self.state).group = Some(group);
    }

    pub fn set_start_token(&self, pid: u32, token: Option<StartToken>) {
        let mut state = locked(&self.state);
        match token {
            Some(token) => state.start_tokens.insert(pid, token),
            None => state.start_tokens.remove(&pid),
        };
    }

    pub fn set_session_usage(&self, sid: u32, usage: SessionUsage) {
        locked(&self.state).sessions.insert(sid, usage);
    }
}

fn psi_from(sample: PressureSample) -> PsiReading {
    let line = |line: Option<PressureLine>| {
        line.map(|line| PsiLine {
            avg10: line.avg10,
            avg60: line.avg10,
            avg300: line.avg10,
            total_us: line.total_us,
        })
    };
    PsiReading {
        some: line(sample.some),
        full: line(sample.full),
    }
}

impl HostProbe for FakeHost {
    fn facts(&self) -> Result<HostFacts, HostError> {
        Ok(locked(&self.state).facts.clone())
    }

    fn cpu_times(&self) -> Result<BTreeMap<u32, CpuTimes>, HostError> {
        let mut state = locked(&self.state);
        if let Some(next) = state.script.pop_front() {
            state.current = next;
        }
        let busy: Vec<(u32, f64)> = state
            .current
            .cpu_busy
            .iter()
            .map(|(&cpu, &busy)| (cpu, busy))
            .collect();
        for (cpu, fraction) in busy {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "the clamped product lies in 0..=1000"
            )]
            let busy_ticks =
                (fraction.clamp(0.0, 1.0) * f64::from(TICKS_PER_READING)).round() as u64;
            let counters = state.counters.entry(cpu).or_default();
            counters.user += busy_ticks;
            counters.idle += u64::from(TICKS_PER_READING) - busy_ticks;
        }
        Ok(state.counters.clone())
    }

    fn meminfo(&self) -> Result<MemInfo, HostError> {
        let state = locked(&self.state);
        Ok(MemInfo {
            total: state.current.mem_total,
            available: state.current.mem_available,
        })
    }

    fn group_meminfo(&self, _group: Option<&str>) -> Option<MemInfo> {
        locked(&self.state).group
    }

    fn pressure(&self) -> Result<Pressure, HostError> {
        let state = locked(&self.state);
        Ok(Pressure {
            memory: psi_from(state.current.psi_memory),
            cpu: psi_from(state.current.psi_cpu),
            io: PsiReading::default(),
            blocked_tasks: None,
        })
    }

    fn start_token(&self, pid: u32) -> Result<Option<StartToken>, HostError> {
        Ok(locked(&self.state).start_tokens.get(&pid).cloned())
    }

    fn boot_id(&self) -> Result<String, HostError> {
        Ok(FAKE_BOOT_ID.into())
    }

    fn session_usage(&self, sid: u32) -> Result<SessionUsage, HostError> {
        Ok(locked(&self.state)
            .sessions
            .get(&sid)
            .copied()
            .unwrap_or_default())
    }
}

/// A descriptor that a leaf or the shims group handed out. Two are equal only when they are the
/// same open file, so a test can tell which group a process was placed in.
#[derive(Clone, Debug)]
pub struct FakeProcs(Arc<OwnedFd>);

impl PartialEq for FakeProcs {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for FakeProcs {}

impl FakeProcs {
    fn open() -> Self {
        Self(Arc::new(
            File::options()
                .write(true)
                .open("/dev/null")
                .expect("/dev/null opens")
                .into(),
        ))
    }
}

/// An in-memory holder that applies the same name rules as [`crate::CgroupFs`]. Scripted usage
/// readings are returned in order, the last one repeating.
///
/// The holder is not active until a test prepares it or calls [`FakeCgroups::set_holder`].
#[derive(Debug)]
pub struct FakeCgroups {
    state: Mutex<FakeCgroupState>,
}

#[derive(Debug)]
struct FakeCgroupState {
    support: CgroupSupport,
    prepared: bool,
    holder: Option<HolderState>,
    leaves: BTreeMap<String, LeafSettings>,
    /// The inode of the holder each leaf was made under.
    made_under: BTreeMap<String, u64>,
    adopted: BTreeMap<String, u64>,
    leaf_refusals: usize,
    procs: BTreeMap<String, FakeProcs>,
    shims: FakeProcs,
    usage: BTreeMap<String, VecDeque<CgroupUsage>>,
    kills: Vec<String>,
    removed: Vec<String>,
    populated: PopulatedAnswer,
    leaf_populated: BTreeMap<String, Option<bool>>,
    leftovers: Vec<(u32, String)>,
    limits: Vec<(String, String)>,
    refreshes: usize,
    starts: usize,
    jobs_limits: Vec<Option<f64>>,
    request_limits: BTreeMap<String, GroupLimits>,
    leaf_limits: BTreeMap<String, GroupLimits>,
    oom_preferences: Vec<(String, i32)>,
}

#[derive(Debug)]
enum PopulatedAnswer {
    FromLeaves,
    Scripted(Option<bool>),
}

impl FakeCgroupState {
    fn holder(&self) -> HolderState {
        self.holder.clone().unwrap_or_else(|| {
            if self.prepared {
                HolderState::Ready(fake_holder_id())
            } else {
                HolderState::NotActive
            }
        })
    }

    fn ready(&self) -> Result<HolderId, HostError> {
        match self.holder() {
            HolderState::Ready(id) => Ok(id),
            state => Err(HostError::NoHolder(format!("fake holder: {state:?}"))),
        }
    }

    /// Whether `name` is still the leaf it was: not removed, nor another one under a later holder.
    fn reaches(&self, name: &str) -> bool {
        let made = self.made_under.get(name);
        let current = match self.holder() {
            HolderState::Ready(id) => Some(id.inode),
            _ => None,
        };
        self.leaves.contains_key(name)
            && self
                .adopted
                .get(name)
                .is_none_or(|inode| made == Some(inode))
            && current.is_none_or(|inode| made == Some(&inode))
    }
}

pub const FAKE_CGROUP_ROOT: &str = "/fake-cgroup";

pub fn fake_holder_id() -> HolderId {
    HolderId {
        control_group: format!("{FAKE_CGROUP_ROOT}/airspace-jobs.service"),
        inode: 4242,
        invocation: "fake-invocation".into(),
    }
}

impl FakeCgroups {
    pub fn new(support: CgroupSupport) -> Self {
        Self {
            state: Mutex::new(FakeCgroupState {
                support,
                prepared: false,
                holder: None,
                leaves: BTreeMap::new(),
                made_under: BTreeMap::new(),
                adopted: BTreeMap::new(),
                leaf_refusals: 0,
                procs: BTreeMap::new(),
                shims: FakeProcs::open(),
                usage: BTreeMap::new(),
                kills: Vec::new(),
                removed: Vec::new(),
                populated: PopulatedAnswer::FromLeaves,
                leaf_populated: BTreeMap::new(),
                leftovers: Vec::new(),
                limits: Vec::new(),
                refreshes: 0,
                starts: 0,
                jobs_limits: Vec::new(),
                request_limits: BTreeMap::new(),
                leaf_limits: BTreeMap::new(),
                oom_preferences: Vec::new(),
            }),
        }
    }

    pub fn script_usage(&self, name: &str, readings: impl IntoIterator<Item = CgroupUsage>) {
        locked(&self.state)
            .usage
            .entry(name.to_owned())
            .or_default()
            .extend(readings);
    }

    pub fn set_holder(&self, holder: HolderState) {
        locked(&self.state).holder = Some(holder);
    }

    /// Overrides the answer that otherwise follows from the leaves.
    pub fn set_populated(&self, answer: Option<bool>) {
        locked(&self.state).populated = PopulatedAnswer::Scripted(answer);
    }

    /// Overrides the answer that otherwise follows from the leaf's presence.
    pub fn set_leaf_populated(&self, name: &str, answer: Option<bool>) {
        locked(&self.state)
            .leaf_populated
            .insert(name.to_owned(), answer);
    }

    /// Takes a leaf away as systemd would, without the engine asking for it.
    pub fn lose_leaf(&self, name: &str) {
        locked(&self.state).leaves.remove(name);
    }

    /// Puts another leaf of the same name under the holder that is ready now.
    pub fn replace_leaf(&self, name: &str) {
        let mut state = locked(&self.state);
        let holder = state.ready().expect("a ready holder").inode;
        state.made_under.insert(name.to_owned(), holder);
    }

    /// Makes the next `count` calls of `create_leaf` fail.
    pub fn refuse_leaves(&self, count: usize) {
        locked(&self.state).leaf_refusals = count;
    }

    pub fn set_leftovers(&self, leftovers: Vec<(u32, String)>) {
        locked(&self.state).leftovers = leftovers;
    }

    pub fn set_unit_limits(&self, limits: Vec<(String, String)>) {
        locked(&self.state).limits = limits;
    }

    pub fn prepared(&self) -> bool {
        locked(&self.state).prepared
    }

    pub fn leaves(&self) -> BTreeMap<String, LeafSettings> {
        locked(&self.state).leaves.clone()
    }

    pub fn kills(&self) -> Vec<String> {
        locked(&self.state).kills.clone()
    }

    pub fn removed(&self) -> Vec<String> {
        locked(&self.state).removed.clone()
    }

    pub fn refreshes(&self) -> usize {
        locked(&self.state).refreshes
    }

    pub fn starts(&self) -> usize {
        locked(&self.state).starts
    }

    /// Every limit set on the jobs group, in order.
    pub fn jobs_limits(&self) -> Vec<Option<f64>> {
        locked(&self.state).jobs_limits.clone()
    }

    /// The last limits set on each request, by its id; they stay known after its group is gone.
    pub fn request_limits(&self) -> BTreeMap<String, GroupLimits> {
        locked(&self.state).request_limits.clone()
    }

    /// The last limits set on each leaf, which stay known after it is removed.
    pub fn leaf_limits(&self) -> BTreeMap<String, GroupLimits> {
        locked(&self.state).leaf_limits.clone()
    }

    pub fn oom_preferences(&self) -> Vec<(String, i32)> {
        locked(&self.state).oom_preferences.clone()
    }

    /// The leaf that handed out `procs`, which stays known after the leaf is removed.
    pub fn leaf_of(&self, procs: &FakeProcs) -> Option<String> {
        locked(&self.state)
            .procs
            .iter()
            .find(|(_, known)| *known == procs)
            .map(|(name, _)| name.clone())
    }

    pub fn is_shims_group(&self, procs: &FakeProcs) -> bool {
        locked(&self.state).shims == *procs
    }
}

fn missing_leaf(name: &str) -> HostError {
    HostError::io(
        Path::new(FAKE_CGROUP_ROOT).join("jobs").join(name),
        io::ErrorKind::NotFound.into(),
    )
}

impl Cgroups for FakeCgroups {
    fn support(&self) -> Result<CgroupSupport, HostError> {
        let state = locked(&self.state);
        if state.holder.is_some() {
            state.ready()?;
        }
        Ok(state.support)
    }

    fn prepare(&self) -> Result<(), HostError> {
        let mut state = locked(&self.state);
        if state.holder.is_some() {
            state.ready()?;
        }
        state.prepared = true;
        Ok(())
    }

    fn create_leaf(&self, leaf: &LeafId, settings: &LeafSettings) -> Result<CgroupLeaf, HostError> {
        let name = LeafName::of(leaf)?.to_string();
        let mut state = locked(&self.state);
        let holder = state.ready()?.inode;
        if state.leaf_refusals > 0 {
            state.leaf_refusals -= 1;
            return Err(missing_leaf(&name));
        }
        state.leaves.insert(name.clone(), *settings);
        state.made_under.insert(name.clone(), holder);
        state.adopted.remove(&name);
        let procs = FakeProcs::open();
        state.procs.insert(name.clone(), procs.clone());
        Ok(CgroupLeaf {
            name,
            procs: procs.0,
        })
    }

    fn usage(&self, name: &str) -> Result<CgroupUsage, HostError> {
        LeafName::parse(name)?;
        let mut state = locked(&self.state);
        if !state.reaches(name) {
            return Err(missing_leaf(name));
        }
        let Some(script) = state.usage.get_mut(name) else {
            return Ok(CgroupUsage::default());
        };
        let reading = if script.len() > 1 {
            script.pop_front()
        } else {
            script.front().copied()
        };
        Ok(reading.unwrap_or_default())
    }

    fn kill(&self, name: &str) -> Result<(), HostError> {
        LeafName::parse(name)?;
        let mut state = locked(&self.state);
        if !state.reaches(name) {
            return Err(missing_leaf(name));
        }
        state.kills.push(name.to_owned());
        Ok(())
    }

    fn remove(&self, name: &str) -> Result<(), HostError> {
        LeafName::parse(name)?;
        let mut state = locked(&self.state);
        if state.leaves.contains_key(name) && !state.reaches(name) {
            return Err(missing_leaf(name));
        }
        if state.leaves.remove(name).is_some() {
            state.removed.push(name.to_owned());
        }
        Ok(())
    }

    fn holder(&self) -> HolderState {
        locked(&self.state).holder()
    }

    fn refresh(&self) {
        locked(&self.state).refreshes += 1;
    }

    fn start_holder(&self) {
        locked(&self.state).starts += 1;
    }

    fn populated(&self) -> Option<bool> {
        let state = locked(&self.state);
        match state.populated {
            PopulatedAnswer::FromLeaves => Some(!state.leaves.is_empty()),
            PopulatedAnswer::Scripted(answer) => answer,
        }
    }

    fn leaf_populated(&self, name: &str) -> Option<bool> {
        LeafName::parse(name).ok()?;
        let state = locked(&self.state);
        state
            .leaf_populated
            .get(name)
            .copied()
            .unwrap_or(Some(state.reaches(name)))
    }

    fn adopt(&self, name: &str, group: &HolderId) -> bool {
        if LeafName::parse(name).is_err() {
            return false;
        }
        let mut state = locked(&self.state);
        state.adopted.insert(name.to_owned(), group.inode);
        match state.holder() {
            HolderState::Ready(id) => id.inode == group.inode,
            _ => true,
        }
    }

    fn sweep(&self, keep: &BTreeSet<String>) -> Result<Vec<String>, HostError> {
        let mut state = locked(&self.state);
        state.ready()?;
        let empty: Vec<String> = state
            .leaves
            .keys()
            .filter(|name| {
                !keep.contains(*name) && state.leaf_populated.get(*name) == Some(&Some(false))
            })
            .cloned()
            .collect();
        for name in &empty {
            state.leaves.remove(name);
        }
        state.removed.extend(empty.iter().cloned());
        Ok(empty)
    }

    fn shim_procs(&self) -> Option<Arc<OwnedFd>> {
        let state = locked(&self.state);
        state.ready().ok().map(|_| Arc::clone(&state.shims.0))
    }

    fn leftovers(&self) -> Vec<(u32, String)> {
        locked(&self.state).leftovers.clone()
    }

    fn unit_limits(&self) -> Vec<(String, String)> {
        locked(&self.state).limits.clone()
    }

    fn limit_jobs(&self, cpus: Option<f64>) -> Result<(), HostError> {
        let mut state = locked(&self.state);
        state.ready()?;
        state.jobs_limits.push(cpus);
        Ok(())
    }

    fn limit_request(&self, request: &str, limits: &GroupLimits) -> Result<(), HostError> {
        let group = LeafName::request_group(request)?;
        let mut state = locked(&self.state);
        state.ready()?;
        let prefix = format!("{group}/");
        if !state.leaves.keys().any(|name| name.starts_with(&prefix)) {
            return Err(missing_leaf(&group));
        }
        state.request_limits.insert(request.to_owned(), *limits);
        Ok(())
    }

    fn limit_leaf(&self, name: &str, limits: &GroupLimits) -> Result<(), HostError> {
        LeafName::parse(name)?;
        let mut state = locked(&self.state);
        if !state.reaches(name) {
            return Err(missing_leaf(name));
        }
        state.leaf_limits.insert(name.to_owned(), *limits);
        Ok(())
    }

    fn prefer_for_oom(&self, name: &str, adj: i32) -> Result<(), HostError> {
        LeafName::parse(name)?;
        let mut state = locked(&self.state);
        if !state.reaches(name) {
            return Err(missing_leaf(name));
        }
        state.oom_preferences.push((name.to_owned(), adj));
        Ok(())
    }
}

/// What [`FakeSpawner`] kept of one spawn; the descriptors for the command's stdio are dropped.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FakeSpawn {
    pub pid: u32,
    pub command: String,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub exit_file: PathBuf,
    pub affinity: Option<CpuList>,
    pub cgroup_procs: Option<FakeProcs>,
    pub shim_procs: Option<FakeProcs>,
    pub capture: Option<Capture>,
}

/// What becomes of the next release of a held shim.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FakeRelease {
    #[default]
    Delivered,
    /// The call succeeds but the shim ends without launching, as after a deadline.
    Never,
    /// The call fails although the shim got it: the job runs until [`FakeSpawner::finish`].
    Lost,
}

/// Records spawns and signals; a job runs until a test calls [`FakeSpawner::finish`]. A held job
/// starts to run when it is released.
#[derive(Debug)]
pub struct FakeSpawner {
    state: Arc<Mutex<FakeSpawnState>>,
}

#[derive(Debug)]
struct FakeSpawnState {
    next_pid: u32,
    spawns: Vec<FakeSpawn>,
    running: BTreeSet<u32>,
    /// Each closes when its job ends, which wakes who holds the other side.
    ends: BTreeMap<u32, OwnedFd>,
    held: BTreeSet<u32>,
    releases: Vec<(u32, Option<u64>)>,
    next_release: FakeRelease,
    outputs: BTreeMap<u32, LogWriter>,
    exits: BTreeMap<PathBuf, ExitRecord>,
    signals: Vec<(u32, Signal)>,
    fail_signals: bool,
    fail_next: Option<HostError>,
    next_stdout: Option<String>,
    /// The slot that a held command's stdout goes to, and that stdout.
    exports: BTreeMap<u32, (ExportSlot, String)>,
}

impl FakeSpawnState {
    fn start(
        &mut self,
        request: SpawnRequest,
        capture: Option<Capture>,
    ) -> Result<Spawned, HostError> {
        if let Some(error) = self.fail_next.take() {
            return Err(error);
        }
        self.exits.remove(&request.exit_file);
        let pid = self.next_pid;
        let output = match (&request.stdio, &capture) {
            (_, Some(capture)) => Some(LogWriter::open(
                &capture.log,
                &capture.index,
                capture.max_bytes,
            )),
            (JobStdio::CappedLog { path, max_bytes }, None) => {
                Some(LogWriter::open_merged(path, *max_bytes))
            }
            _ => None,
        };
        self.outputs.extend(output.map(|output| (pid, output)));
        if let Some(output) = self.next_stdout.take()
            && let JobStdio::Handed { stdout, .. } = request.stdio
        {
            use std::io::Write as _;
            std::fs::File::from(stdout)
                .write_all(output.as_bytes())
                .unwrap();
        }
        self.next_pid += 1;
        self.spawns.push(FakeSpawn {
            pid,
            command: request.command,
            cwd: request.cwd,
            env: request.env,
            exit_file: request.exit_file,
            affinity: request.affinity,
            cgroup_procs: request.cgroup_procs.map(FakeProcs),
            shim_procs: request.shim_procs.map(FakeProcs),
            capture,
        });
        Ok(Spawned {
            pid,
            start_token: FakeSpawner::start_token_for(pid),
        })
    }

    /// Completes the slot of a command that ended well before its record exists, as a shim does.
    fn store_exports(&mut self, pid: u32, record: ExitRecord) -> ExitRecord {
        match self.exports.remove(&pid) {
            Some((slot, stdout))
                if record.exit_code == Some(0) && slot.store(stdout.as_bytes()).is_err() =>
            {
                ExitRecord {
                    exit_code: Some(EXIT_INTERNAL),
                    output_lost: true,
                    ..record
                }
            }
            _ => record,
        }
    }

    fn end(&mut self, pid: u32, record: ExitRecord) -> bool {
        let Some(spawn) = self.spawns.iter().find(|spawn| spawn.pid == pid) else {
            return false;
        };
        self.exits.insert(spawn.exit_file.clone(), record);
        true
    }
}

/// Ends the shim as a real one ends when its control socket closes without a release.
#[derive(Debug)]
struct FakeControl {
    state: Arc<Mutex<FakeSpawnState>>,
    pid: u32,
}

impl FakeControl {
    fn release(&self, not_after_boot_ms: Option<u64>) -> Result<(), HostError> {
        let lost = || HostError::MayHaveLaunched {
            pid: self.pid,
            source: io::ErrorKind::BrokenPipe.into(),
        };
        let mut state = locked(&self.state);
        if !state.held.contains(&self.pid) {
            return Err(lost());
        }
        let release = std::mem::take(&mut state.next_release);
        if release == FakeRelease::Never {
            return Ok(());
        }
        state.held.remove(&self.pid);
        state.running.insert(self.pid);
        state.releases.push((self.pid, not_after_boot_ms));
        match release {
            FakeRelease::Lost => Err(lost()),
            _ => Ok(()),
        }
    }
}

impl Drop for FakeControl {
    fn drop(&mut self) {
        let mut state = locked(&self.state);
        if state.held.remove(&self.pid) {
            state.end(
                self.pid,
                ExitRecord {
                    exit_code: None,
                    signal: None,
                    ended_at: Timestamp::UNIX_EPOCH,
                    max_rss_kib: 0,
                    launch_error: None,
                    not_launched: true,
                    output_lost: false,
                },
            );
        }
    }
}

pub const FAKE_FIRST_PID: u32 = 1000;

impl Default for FakeSpawner {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeSpawnState {
                next_pid: FAKE_FIRST_PID,
                spawns: Vec::new(),
                running: BTreeSet::new(),
                ends: BTreeMap::new(),
                held: BTreeSet::new(),
                releases: Vec::new(),
                next_release: FakeRelease::default(),
                outputs: BTreeMap::new(),
                exits: BTreeMap::new(),
                signals: Vec::new(),
                fail_signals: false,
                fail_next: None,
                next_stdout: None,
                exports: BTreeMap::new(),
            })),
        }
    }
}

impl FakeSpawner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spawns(&self) -> Vec<FakeSpawn> {
        locked(&self.state).spawns.clone()
    }

    pub fn running(&self) -> Vec<u32> {
        locked(&self.state).running.iter().copied().collect()
    }

    /// Shims that were neither released nor dropped yet.
    pub fn held(&self) -> Vec<u32> {
        locked(&self.state).held.iter().copied().collect()
    }

    /// Every release that reached its shim, with its deadline.
    pub fn releases(&self) -> Vec<(u32, Option<u64>)> {
        locked(&self.state).releases.clone()
    }

    pub fn set_next_release(&self, release: FakeRelease) {
        locked(&self.state).next_release = release;
    }

    /// Writes to the job's log and returns whether all of its output has been kept.
    pub fn push_output(&self, pid: u32, channel: Channel, bytes: &[u8]) -> bool {
        let mut state = locked(&self.state);
        let Some(output) = state.outputs.get_mut(&pid) else {
            return false;
        };
        output.append(channel, bytes);
        !output.lost()
    }

    pub fn signals(&self) -> Vec<(u32, Signal)> {
        locked(&self.state).signals.clone()
    }

    /// While set, signals are still recorded in [`FakeSpawner::signals`] but report an error.
    pub fn fail_signals(&self, fail: bool) {
        locked(&self.state).fail_signals = fail;
    }

    pub fn set_next_stdout(&self, output: &str) {
        locked(&self.state).next_stdout = Some(output.into());
    }

    /// Makes the command of `pid` print `output` before it ends; false when its stdout does not go
    /// to a slot.
    pub fn print_to_slot(&self, pid: u32, output: &str) -> bool {
        let mut state = locked(&self.state);
        let exports = state.exports.get_mut(&pid);
        exports
            .map(|(_, stdout)| output.clone_into(stdout))
            .is_some()
    }

    pub fn fail_next_spawn(&self, message: impl Into<String>) {
        locked(&self.state).fail_next = Some(HostError::InvalidRequest(message.into()));
    }

    /// Makes the next spawn fail as when the shims' group was removed.
    pub fn refuse_next_shim(&self) {
        locked(&self.state).fail_next =
            Some(HostError::io("/fake-shim", rustix::io::Errno::NODEV.into()));
    }

    /// Ends the shim of job `pid` without an exit record.
    pub fn lose_shim(&self, pid: u32) -> bool {
        let mut state = locked(&self.state);
        state.ends.remove(&pid);
        state.held.remove(&pid) || state.running.remove(&pid)
    }

    /// Ends job `pid` with `record`; false when `pid` is not a running fake job.
    pub fn finish(&self, pid: u32, record: ExitRecord) -> bool {
        let mut state = locked(&self.state);
        state.running.remove(&pid) && {
            let mut record = state.store_exports(pid, record);
            let output = state.outputs.remove(&pid);
            record.output_lost |= output.is_some_and(|output| output.lost());
            state.ends.remove(&pid);
            state.end(pid, record)
        }
    }

    pub fn start_token_for(pid: u32) -> StartToken {
        StartToken {
            boot_id: FAKE_BOOT_ID.into(),
            starttime: u64::from(pid),
        }
    }
}

impl Spawner for FakeSpawner {
    fn spawn(&self, request: SpawnRequest) -> Result<Spawned, HostError> {
        let mut state = locked(&self.state);
        let spawned = state.start(request, None)?;
        state.running.insert(spawned.pid);
        Ok(spawned)
    }

    fn hold(&self, request: HeldRequest) -> Result<HeldShim, HostError> {
        let mut state = locked(&self.state);
        let slot = ExportSlot::find(&request.extra)
            .transpose()
            .map_err(|err| HostError::io("/fake-slot", err))?;
        let exports = slot.map(|slot| (slot, state.next_stdout.take().unwrap_or_default()));
        let spawned = state.start(request.spawn, request.capture)?;
        let pid = spawned.pid;
        state.exports.extend(exports.map(|exports| (pid, exports)));
        state.held.insert(pid);
        let control = FakeControl {
            state: Arc::clone(&self.state),
            pid,
        };
        Ok(HeldShim::new(spawned, move |not_after_boot_ms| {
            control.release(not_after_boot_ms)
        }))
    }

    fn signal_session(&self, sid: u32, signal: Signal) -> Result<usize, HostError> {
        let mut state = locked(&self.state);
        state.signals.push((sid, signal));
        if state.fail_signals {
            return Err(HostError::InvalidRequest("signal refused".into()));
        }
        Ok(usize::from(state.running.contains(&sid)))
    }

    fn read_exit(&self, exit_file: &Path) -> Result<Option<ExitRecord>, HostError> {
        Ok(locked(&self.state).exits.get(exit_file).cloned())
    }

    fn end_signal(&self, pid: u32) -> Option<OwnedFd> {
        let (signal, held_open) = rustix::pipe::pipe_with(PipeFlags::CLOEXEC).ok()?;
        let mut state = locked(&self.state);
        if state.running.contains(&pid) || state.held.contains(&pid) {
            state.ends.insert(pid, held_open);
        }
        Some(signal)
    }
}

#[derive(Debug, Default)]
pub struct FakePorts {
    busy: Mutex<BTreeSet<u16>>,
}

impl FakePorts {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn occupy(&self, port: u16) {
        locked(&self.busy).insert(port);
    }

    pub fn release(&self, port: u16) {
        locked(&self.busy).remove(&port);
    }
}

impl PortProbe for FakePorts {
    fn is_free(&self, port: u16) -> bool {
        port != 0 && !locked(&self.busy).contains(&port)
    }
}
