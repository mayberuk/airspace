mod deletions;
mod hooks;
pub(crate) mod relay;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt, MetadataExt as _, OpenOptionsExt, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use airspace_decl::{Substitution, render, shell_quote};
use airspace_gate::{InterruptKind, Program, ShardEnv, ShardOutcome, ShardSpec};
use airspace_host::{
    Capture, CgroupLeaf, CgroupUsage, Cgroups, ExitRecord, GroupLimits, HeldRequest, HeldShim,
    HolderId, HolderState, HostError, HostProbe, JobStdio, LeafId, LeafSettings, MemoryLimits,
    NOT_LAUNCHED, Signal, SpawnRequest, Spawned, Spawner, StartToken,
};
use airspace_memory::{
    CapVerdict, Decision, Estimate, Growth, Usage, cap_for, estimate, retry_allowed, retry_estimate,
};
use airspace_model::{
    Amounts, EnforcementMode, JobId, JobKind, JobSpec, MemoryMode, RequestId, WaitReason,
    class_key_for, fingerprint, format_size,
};
use airspace_proto::{EnforcementState, Outcome, ShardState, UseSummary};
use airspace_provision::{Acquire, Hook};
use airspace_sched::OwnLimits;
use airspace_sched::{
    Candidate, Grant, Holder, Lease, ResourceKey, ResourceKind, ResourceUse, RunningJob, unseen,
};
use airspace_store::ledger::JobGroup;
use airspace_store::{JobStartToken, LedgerRecord, RequestResult};
use jiff::Timestamp;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::rand::{GetRandomFlags, getrandom};
use serde::{Deserialize, Serialize};

use crate::engine::{JobClock, elapsed, millis, profile_note};
use crate::requests::{Inputs, inputs_lost, safe_component};
use crate::sampler::{CpuUse, EndedJob};
use crate::{Engine, EngineError};
pub(crate) use hooks::{HookAction, HookProcess, HookRecord};
use relay::{Client, InputSocket, RunOf, index_path, poll_clients, pump_clients};

/// The extensions of the files that one launch of a job has to itself.
const EXIT: &str = "exit";
const INPUT: &str = "sock";
const STOP_REASON: &str = "stop-reason";
/// Opens the reason of a job that was killed for memory.
pub(crate) const LIMIT_REASON: &str = "memory_cap:";
/// Opens the reason of such a run that ended unseen while the daemon was down.
const LOST_REASON: &str = "lost:";
/// The finish reasons of a lost shard, by which a replay knows whether it may run again.
pub(crate) const LOST: &str = "lost";
pub(crate) const LOST_UNPROVEN: &str = "lost_unproven";
/// The finish reason of a step stopped at its time limit.
pub(crate) const TIMEOUT: &str = "timeout";
/// The requeue reason of a part started again wide.
pub(crate) const GROW_RESTART: &str = "grow_restart";
/// The pause after a launch that did not happen, doubled each time up to the second one.
const RELAUNCH_MS: u64 = 100;
const RELAUNCH_MAX_MS: u64 = 30_000;
const JOB_TMP_PREFIX: &str = "as-";
const JOB_TMP_RANDOM: usize = 8;
/// 32 characters, so a random byte picks each of them equally often.
const JOB_TMP_ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
const JOB_TMP_RETRIES: u32 = 16;
/// 80 random bits.
const NONCE: usize = 16;
/// Names the folder a gate's shards share, in the gate's run folder.
const GATE_DIR_RECORD: &str = "gatedir.json";
const GATE_DIR_VAR: &str = "AIRSPACE_GATEDIR";
/// How long new output or a new input socket can go unnoticed, since neither wakes a poll.
const OUTPUT_CHECK: Duration = Duration::from_millis(20);
/// Swap for a job under the ceiling. With none, its memory cannot be swapped out and the pressure
/// lands on everything else.
const CEILING_SWAP: u64 = 8 << 30;
// `cpu.weight` for each CPU a step requests; the kernel's own default is 100.
const WEIGHT_PER_CPU: f64 = 100.0;
// Between a job's `airspace_host::JOB_OOM_SCORE` and 1000, so that when memory runs out the kernel
// takes a job that outgrew what it asked for before one that did not.
const OUTGROWN_OOM_SCORE: i32 = 600;

pub(crate) struct Job {
    pub(crate) spec: JobSpec,
    pub(crate) shard: Option<ShardSpec>,
    pub(crate) uses: Vec<ResourceUse>,
    pub(crate) queued: Timestamp,
    pub(crate) enqueued_ms: u64,
    pub(crate) ready_at: Option<Timestamp>,
    pub(crate) wait: Option<airspace_proto::QueueEntry>,
    pub(crate) wait_since: Option<Timestamp>,
    pub(crate) waits: Vec<airspace_proto::ShardWait>,
    pub(crate) reservation: Option<Candidate>,
    // A gate cap counts the grant, so only the host budget sees a larger start charge.
    host_charge: Option<u32>,
    // Provisioning reports an adjusted age to charge the requested CPU share.
    pub(crate) reserved_ms: u64,
    pub(crate) amounts: crate::requests::StepAmounts,
    provisioned_from: u64,
    pub(crate) running: Option<Running>,
    pub(crate) grow: Option<crate::grow::GrowJob>,
    /// The number a job that can grow would have been given without a narrow start.
    pub(crate) grow_most: Option<u32>,
    /// Set by the start, and kept after the end.
    pub(crate) clock: Option<JobClock>,
    pub(crate) started: Option<Timestamp>,
    /// The start a requeue cleared, which a status page cursor may still stand on.
    pub(crate) requeued_start: Option<Timestamp>,
    pub(crate) finished: Option<Finished>,
    pub(crate) used: Option<UseSummary>,
    pub(crate) estimate_ms: Option<u64>,
    pub(crate) granted_threads: Option<u32>,
    pub(crate) log: Option<PathBuf>,
    pub(crate) cap: Option<u64>,
    /// The configured ceiling, when it is what set `cap`.
    pub(crate) ceiling: Option<u64>,
    pub(crate) retry_prior: Option<u64>,
    /// The jobs, of any request, that ran at the same moment. Named so that one whose command turns
    /// out never to have run can be taken back. Not recorded, so a restart forgets them.
    beside: BTreeSet<JobId>,
    relaunch: Option<Relaunch>,
    instances: Vec<String>,
    hook_env: BTreeMap<String, String>,
    next_resource: usize,
}

impl Job {
    fn start_charge(&self, full_ms: u64) -> Option<StartCharge> {
        Some(StartCharge::new(
            self.granted_threads?,
            self.amounts.cpu?,
            full_ms,
        ))
    }

    fn set_start_threads(&mut self, threads: u32, gate_limited: bool) {
        let granted = self.granted_threads.unwrap();
        self.host_charge = (gate_limited && threads > granted).then_some(threads);
        self.reservation.as_mut().unwrap().threads = if gate_limited { granted } else { threads };
    }

    pub(crate) fn restore_instances(&mut self, instances: Vec<String>) {
        self.instances = instances;
    }

    pub(crate) fn instances(&self) -> &[String] {
        &self.instances
    }

    pub(crate) fn new(
        spec: JobSpec,
        shard: Option<ShardSpec>,
        uses: Vec<ResourceUse>,
        queued: Timestamp,
        enqueued_ms: u64,
    ) -> Self {
        Self {
            spec,
            shard,
            uses,
            queued,
            enqueued_ms,
            ready_at: None,
            wait: None,
            wait_since: None,
            waits: Vec::new(),
            reservation: None,
            host_charge: None,
            reserved_ms: 0,
            amounts: crate::requests::StepAmounts::default(),
            provisioned_from: 0,
            running: None,
            grow: None,
            grow_most: None,
            clock: None,
            started: None,
            requeued_start: None,
            finished: None,
            used: None,
            estimate_ms: None,
            granted_threads: None,
            log: None,
            cap: None,
            ceiling: None,
            retry_prior: None,
            beside: BTreeSet::new(),
            relaunch: None,
            instances: Vec::new(),
            hook_env: BTreeMap::new(),
            next_resource: 0,
        }
    }
}

/// When to try a job again that could not enter its group.
struct Relaunch {
    at: u64,
    pause: u64,
    why: String,
}

pub(crate) struct Finished {
    pub(crate) reason: Option<String>,
    pub(crate) at: Timestamp,
    pub(crate) code: i32,
    pub(crate) outcome: Outcome,
    pub(crate) duration: u64,
    pub(crate) peak: u64,
    /// For a job that failed: the profiles that came into force while it ran.
    pub(crate) profile_note: Option<String>,
}

impl Finished {
    /// The reason to tell the client of a run.
    pub(crate) fn told(&self) -> Option<String> {
        joined(self.reason.clone(), self.profile_note.as_deref())
    }
}

fn joined(reason: Option<String>, note: Option<&str>) -> Option<String> {
    match (reason, note) {
        (Some(reason), Some(note)) => Some(format!("{reason}; {note}")),
        (reason, note) => reason.or_else(|| note.map(str::to_owned)),
    }
}

#[derive(PartialEq)]
pub(crate) enum Woken {
    JobEnded,
    Otherwise,
}

pub(crate) enum ProcessState {
    Running,
    Finished(Option<ExitRecord>),
}

pub(crate) struct Running {
    pub(crate) pid: u32,
    pub(crate) token: StartToken,
    pub(crate) leaf: Option<String>,
    pub(crate) group: Option<JobGroup>,
    /// Started without enforcement: a leaf then only shares out the processor, and stopping the job
    /// gives it the grace period.
    pub(crate) advisory: bool,
    pub(crate) exit: PathBuf,
    pub(crate) started: Timestamp,
    pub(crate) resident: u64,
    pub(crate) peak: u64,
    pub(crate) stop: Option<Stop>,
    pub(crate) adopted: bool,
    pub(crate) oom_kills: u64,
    /// Times the group reached its own limit; `oom_kills` also counts kills caused above it.
    pub(crate) limit_ooms: u64,
    pub(crate) watch: Watch,
}

/// What following a process has shown so far.
#[derive(Default)]
pub(crate) struct Watch {
    /// The memory figures are from an earlier reading.
    pub(crate) stale: bool,
    /// The shim is gone without an exit record, and its command may still run.
    pub(crate) shim_lost: bool,
    /// Nothing of the command can be left: its group was seen empty, or the machine restarted.
    pub(crate) emptied: bool,
    pub(crate) cpu: JobCpu,
    /// Becomes readable when the shim ends. Dropped then, so that one end wakes the loop once.
    end: Option<OwnedFd>,
    memory_before_kill: u64,
    rank: OomRank,
}

#[derive(Default, PartialEq)]
enum OomRank {
    #[default]
    AsAnyJob,
    BeforeOtherJobs,
}

impl Watch {
    pub(crate) fn adopted(end: Option<OwnedFd>) -> Self {
        Self {
            end,
            ..Self::default()
        }
    }

    fn launched(seen: CpuUse, charge: Option<StartCharge>, end: Option<OwnedFd>) -> Self {
        Self {
            end,
            cpu: JobCpu {
                seen,
                charge,
                ..JobCpu::default()
            },
            ..Self::default()
        }
    }
}

#[derive(Default)]
pub(crate) struct JobCpu {
    seen: CpuUse,
    charge: Option<StartCharge>,
    counter: Option<u64>,
    total_usec: u64,
    peak: f64,
}

impl JobCpu {
    fn read(&mut self, now_ms: u64, window_ms: u64, counter: Option<u64>, age_ms: u64) {
        self.count(counter);
        self.seen.read(now_ms, window_ms, counter, age_ms);
        if let (Some(used), _) = self.seen.at(now_ms) {
            self.peak = self.peak.max(used);
        }
    }

    // The counter of a session steps back when one of its processes ends.
    fn count(&mut self, counter: Option<u64>) {
        let Some(counter) = counter else { return };
        let before = self.counter.replace(counter).unwrap_or(0);
        self.total_usec += counter.saturating_sub(before);
    }

    pub(crate) fn since_last(&self, now_ms: u64) -> Option<f64> {
        self.seen.since_last(now_ms)
    }

    /// Processor time the job has used so far.
    pub(crate) fn total_ms(&self) -> u64 {
        self.total_usec / 1_000
    }

    pub(crate) fn at(&self, now_ms: u64) -> (Option<f64>, u64) {
        let (used, age_ms) = self.seen.at(now_ms);
        self.charge
            .as_ref()
            .map_or((used, age_ms), |charge| charge.told(used, age_ms))
    }
}

// Match the scheduler's fading charge without changing measured use or the actual thread grant.
struct StartCharge {
    reserved: u32,
    requested: f64,
    full_ms: u64,
}

impl StartCharge {
    fn new(granted: u32, requested: f64, full_ms: u64) -> Self {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "positive CPU requests round up to whole scheduler threads"
        )]
        let reserved = granted.max(requested.ceil() as u32);
        Self {
            reserved,
            requested,
            full_ms,
        }
    }

    fn charged(&self, threads: u32, used: Option<f64>, age_ms: u64) -> f64 {
        let job = RunningJob {
            job: JobId(String::new()),
            request: RequestId(String::new()),
            threads,
            used,
            age_ms,
        };
        unseen(&job, self.full_ms)
    }

    fn told(&self, used: Option<f64>, age_ms: u64) -> (Option<f64>, u64) {
        match used {
            Some(used) => (Some(used), self.age(used, age_ms)),
            // The scheduler never fades the charge of a job it cannot read, so it must not fade here.
            None if self.charged(1, None, age_ms) > 0.0 => {
                (Some(0.0), self.age(0.0, age_ms.min(self.full_ms)))
            }
            None => (None, age_ms),
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        reason = "a share of a start charge measured in milliseconds"
    )]
    fn age(&self, used: f64, age_ms: u64) -> u64 {
        let missing = f64::from(self.reserved) - used;
        let fade = self.charged(1, Some(0.0), age_ms);
        let share = fade * (self.requested - used).max(0.0) / missing;
        if missing <= 0.0 || share >= 1.0 {
            return age_ms;
        }
        let faded_ms = self.full_ms as f64 / 2.0 * (1.0 - share);
        self.full_ms + (faded_ms.ceil() as u64).max(1)
    }
}

impl Running {
    /// Where the shim takes input; `None` for one that was started without its output captured.
    fn input_socket(&self) -> Option<PathBuf> {
        let captured = self.exit.extension() == Some(OsStr::new(EXIT));
        captured.then(|| self.exit.with_extension(INPUT))
    }

    fn record_memory(&mut self, usage: &CgroupUsage) {
        let peak = usage.memory_peak.unwrap_or(usage.memory_current);
        if usage.events_oom_kill > self.oom_kills {
            // The dying job may already have freed its memory. Only a new peak dates to this sample.
            let recent = if peak > self.peak {
                peak
            } else {
                usage.memory_current
            };
            self.watch.memory_before_kill = self.watch.memory_before_kill.max(recent);
            self.oom_kills = usage.events_oom_kill;
        } else if self.oom_kills == 0 {
            self.watch.memory_before_kill = usage.memory_current;
        }
        self.peak = self.peak.max(peak);
        self.limit_ooms = self.limit_ooms.max(usage.events_oom);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum StopReason {
    Pressure,
    Cancelled,
    Deadline,
    Timeout,
    NotAttached,
    /// A narrow start that could not grow, so it starts again wide.
    Grow,
}

#[derive(Clone, Copy)]
pub(crate) struct Stop {
    reason: StopReason,
    since: u64,
    killed: bool,
}

impl Stop {
    /// A stop that an earlier daemon began. Its grace period starts again, because how far it got
    /// is not known.
    pub(crate) fn resumed(reason: StopReason, now_ms: u64) -> Self {
        Self {
            reason,
            since: now_ms,
            killed: false,
        }
    }
}

/// Why an earlier daemon stopped the launch that writes its exit record to `exit`.
pub(crate) fn recorded_stop(exit: &Path) -> Result<Option<StopReason>, EngineError> {
    match fs::read(exit.with_extension(STOP_REASON)) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct LaunchRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    report: Option<PathBuf>,
    pub(crate) threads: u32,
    pub(crate) ports: BTreeMap<String, u16>,
    pub(crate) estimate_ms: Option<u64>,
    pub(crate) cap: Option<u64>,
    #[serde(default)]
    pub(crate) ceiling: Option<u64>,
    #[serde(default)]
    pub(crate) advisory: bool,
    pub(crate) log: PathBuf,
    pub(crate) instances: Vec<String>,
    /// Absent in records of jobs whose folder is under the per-daemon root instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tmpdir: Option<PathBuf>,
    /// Differs between two launches of one job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) nonce: Option<String>,
    /// The name of this launch's exit record. Absent in records of jobs that have only one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) exit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) grow: Option<crate::grow::GrowRecord>,
}

/// The exit record of the launch that `<job>.launch.json` in `dir` describes.
pub(crate) fn exit_path(dir: &Path, job: &str, record: Option<&LaunchRecord>) -> PathBuf {
    record
        .and_then(|record| record.exit.as_deref())
        .filter(|name| safe_component(name))
        .map_or_else(
            || dir.join(format!("{job}.exit.json")),
            |name| dir.join(name),
        )
}

/// Finds a job's last exit record under the fixed name `<job>.exit.json`.
pub(crate) struct RecordedExits(pub(crate) Arc<dyn Spawner>);

impl Spawner for RecordedExits {
    fn spawn(&self, request: SpawnRequest) -> Result<Spawned, HostError> {
        self.0.spawn(request)
    }

    fn hold(&self, request: HeldRequest) -> Result<HeldShim, HostError> {
        self.0.hold(request)
    }

    fn hold_run(&self, request: HeldRequest, argv: &[String]) -> Result<HeldShim, HostError> {
        self.0.hold_run(request, argv)
    }

    fn signal_session(&self, sid: u32, signal: Signal) -> Result<usize, HostError> {
        self.0.signal_session(sid, signal)
    }

    fn read_exit(&self, exit_file: &Path) -> Result<Option<ExitRecord>, HostError> {
        let named = exit_file.file_name().and_then(OsStr::to_str);
        let job = named.and_then(|name| name.strip_suffix(".exit.json"));
        if let (Some(dir), Some(job)) = (exit_file.parent(), job)
            && let Ok(bytes) = fs::read(dir.join(format!("{job}.launch.json")))
            && let Ok(record) = serde_json::from_slice(&bytes)
        {
            return self.0.read_exit(&exit_path(dir, job, Some(&record)));
        }
        self.0.read_exit(exit_file)
    }

    fn end_signal(&self, pid: u32) -> Option<OwnedFd> {
        self.0.end_signal(pid)
    }
}

/// Where a command and its shim are placed.
struct Placement {
    leaf: CgroupLeaf,
    group: JobGroup,
    shims: Arc<OwnedFd>,
}

/// A gate step's `mem_bytes` is its declared scheduling prior, so only a run's is a limit.
pub(crate) fn stated_limit_size(spec: &JobSpec) -> Option<u64> {
    spec.mem_bytes.filter(|_| spec.kind == JobKind::Run)
}

/// The stated size and the limit it set, for a job launched with one.
fn stated_limit(job: &Job) -> Option<(u64, u64)> {
    stated_limit_size(&job.spec).zip(job.cap)
}

/// The configured ceiling and the limit it set, for a job launched under it.
fn ceiling_limit(job: &Job) -> Option<(u64, u64)> {
    job.ceiling.zip(job.cap)
}

fn limited(job: &Job) -> bool {
    stated_limit(job).is_some() || step_limit(job).is_some() || ceiling_limit(job).is_some()
}

fn step_limit(job: &Job) -> Option<(u64, u64)> {
    job.amounts.limit.memory.zip(job.cap)
}

pub(crate) fn smaller(one: Amounts, other: Amounts) -> Amounts {
    let cpu = match (one.cpu, other.cpu) {
        (Some(one), Some(other)) => Some(one.min(other)),
        (one, other) => one.or(other),
    };
    let memory = match (one.memory, other.memory) {
        (Some(one), Some(other)) => Some(one.min(other)),
        (one, other) => one.or(other),
    };
    Amounts { cpu, memory }
}

pub(crate) fn limit_name(limits: &Amounts) -> Option<&'static str> {
    if limits.cpu.is_some() {
        Some("CPU")
    } else {
        limits.memory.map(|_| "memory")
    }
}

fn memory_limits(max_bytes: Option<u64>) -> Option<MemoryLimits> {
    max_bytes.map(|max_bytes| MemoryLimits {
        max_bytes,
        swap_max_bytes: 0,
    })
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a positive number, rounded; a cast past the range of u32 stops at its end"
)]
fn weight(cpu: f64) -> u32 {
    (cpu * WEIGHT_PER_CPU).round().max(1.0) as u32
}

fn job_noun(job: &Job) -> &'static str {
    if job.shard.is_some() { "step" } else { "run" }
}

/// The reason of a memory kill that came before the job reached `limit`, which `cap` bytes set.
fn short_of_limit(job: &Job, cap: u64, limit: &str) -> Option<String> {
    let what = job_noun(job);
    let running = job.running.as_ref()?;
    let peak = running.peak;
    let used = if peak > 0 {
        format!("; it used {} at its peak", readable_size(peak))
    } else {
        String::new()
    };
    if running.limit_ooms == 0 {
        return Some(format!(
            "{LIMIT_REASON} the kernel killed this {what} because the machine, or a cgroup above \
             the {what}, ran out of memory; the {what} had not reached its {limit}{used}"
        ));
    }
    // The group counts a kill at any limit inside it, such as one the job lowered for itself.
    // The kernel kills within a charge batch of a limit, well inside this 1/64.
    (1..cap - cap / 64).contains(&peak).then(|| {
        format!(
            "{LIMIT_REASON} the kernel killed this {what} for memory at a lower limit set inside \
             the {what}; it had not reached its {limit}{used}"
        )
    })
}

fn estimate_kill_reason(job: &Job) -> String {
    let what = job_noun(job);
    let Some(cap) = job.cap else {
        return format!(
            "{LIMIT_REASON} the kernel killed this {what} for memory; no limit of its own is \
             recorded"
        );
    };
    let limit = readable_size(cap);
    short_of_limit(job, cap, &format!("limit of {limit}")).unwrap_or_else(|| {
        format!(
            "{LIMIT_REASON} the kernel killed this {what} for memory; its limit was {limit}, set \
             from its memory estimate"
        )
    })
}

fn step_kill_reason(job: &Job, stated: u64, cap: u64) -> String {
    let limit = spaced_size(cap);
    short_of_limit(job, cap, &format!("limit of {limit}")).unwrap_or_else(|| {
        let step = job.shard.as_ref().map_or("", |shard| shard.step.as_str());
        let set_by = if cap < stated {
            format!(
                "which its request sets; [steps.{step}] allows {}",
                spaced_size(stated)
            )
        } else {
            format!("which `limit` under [steps.{step}] in airspace.toml sets")
        };
        format!(
            "{LIMIT_REASON} the kernel killed this step for memory; it reached its limit of \
             {limit}, {set_by}"
        )
    })
}

/// `format_size` prints raw bytes for a size that is not round.
fn readable_size(bytes: u64) -> String {
    const MIB: u64 = 1 << 20;
    format_size(if bytes < MIB {
        bytes
    } else {
        bytes - bytes % MIB
    })
}

fn spaced_size(bytes: u64) -> String {
    let size = readable_size(bytes);
    match size.find(|c: char| c.is_ascii_alphabetic()) {
        Some(unit) => format!("{} {}", &size[..unit], &size[unit..]),
        None => format!("{size} bytes"),
    }
}

pub(crate) fn use_path(run_dir: &Path, job: &JobId) -> PathBuf {
    run_dir.join(format!("{job}.used.json"))
}

pub(crate) fn request_use_path(run_dir: &Path) -> PathBuf {
    run_dir.join("used.json")
}

pub(crate) fn read_use(path: &Path) -> Option<UseSummary> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn write_use(path: &Path, used: &UseSummary) {
    let written = airspace_store::record_bytes(used)
        .map_err(EngineError::from)
        .and_then(|bytes| Ok(atomic_write(path, &bytes)?));
    if let Err(error) = written {
        eprintln!("airspace: warning: what a job used was not recorded: {error}");
    }
}

// A run's memory limit goes through memory_verdict so it gets the same margin as --mem.
fn leaf_limits(job: &Job, stated: Amounts) -> GroupLimits {
    let cpu_is_shared = job.shard.is_some() && job.amounts.limit.cpu.is_none();
    let memory_is_own = job.amounts.limit.memory.is_some();
    GroupLimits {
        cpus: stated.cpu.filter(|_| !cpu_is_shared),
        memory: memory_limits(stated.memory.filter(|_| memory_is_own)),
        weight: job.amounts.cpu.map(weight),
    }
}

/// The limits of a part's group after it was given more threads.
pub(crate) fn grown_limits(job: &Job, stated: Amounts) -> GroupLimits {
    let limits = leaf_limits(job, stated);
    let threads = job
        .granted_threads
        .map(|threads| weight(f64::from(threads)));
    GroupLimits {
        weight: limits.weight.or(threads),
        ..limits
    }
}

impl Engine {
    pub(crate) fn update_launch(
        &self,
        id: &JobId,
        threads: u32,
        grow: crate::grow::GrowRecord,
    ) -> Result<(), EngineError> {
        let dir = self.run_dir(&self.jobs[id].spec.request);
        let path = dir.join(format!("{id}.launch.json"));
        let mut record: LaunchRecord = serde_json::from_slice(&fs::read(&path)?)?;
        record.threads = threads;
        record.grow = Some(grow);
        atomic_write(&path, &airspace_store::record_bytes(&record)?)?;
        Ok(())
    }

    fn recorded_peaks(&self, job: &Job) -> &[u64] {
        let (mut class, _) = estimate_key(job, &self.requests[&job.spec.request].timing.key);
        let mut peaks = self.estimates.peaks(&class);
        if peaks.is_empty() {
            let checkout = job.spec.repo.as_deref().unwrap_or(&job.spec.cwd);
            class.repo = checkout.to_string_lossy().into_owned();
            peaks = self.estimates.peaks(&class);
        }
        peaks
    }

    pub(crate) fn job_estimate(&self, job: &Job) -> Estimate {
        estimate(
            self.recorded_peaks(job),
            job.retry_prior.or(job.spec.mem_bytes),
            &self.deps.config.memory,
        )
    }

    pub(crate) fn weigh_waiting(&mut self, id: &JobId) {
        let Some(job) = self.jobs.get(id) else { return };
        let recorded = self.recorded_peaks(job).iter().max().copied();
        if let Some(bytes) = recorded.max(job.spec.mem_bytes) {
            self.scheduler.set_memory(id, bytes);
        }
    }

    pub(crate) fn stated_limits(&self, job: &Job) -> Amounts {
        let request = self.requests[&job.spec.request].limits.amounts;
        smaller(request, job.amounts.limit)
    }

    fn threads_left(&self, job: &Job) -> Option<(u32, u32)> {
        let most = self.requests[&job.spec.request].limits.threads()?;
        let granted = self
            .jobs
            .values()
            .filter(|other| other.spec.request == job.spec.request)
            .filter(|other| other.reservation.is_some())
            .filter_map(|other| other.granted_threads)
            .fold(0, u32::saturating_add);
        Some((most.saturating_sub(granted), granted))
    }

    pub(crate) fn refresh_start_charges(&mut self) {
        let full_ms = millis(self.deps.config.cpu.start_charge);
        for job in self.jobs.values_mut() {
            if job.reservation.is_none() {
                continue;
            }
            let (Some(granted), Some(requested)) = (job.granted_threads, job.amounts.cpu) else {
                continue;
            };
            let charge = StartCharge::new(granted, requested, full_ms);
            let (used, age) = if let Some(running) = &job.running {
                running.watch.cpu.at(self.time.ms)
            } else {
                let age = self.time.ms.saturating_sub(job.provisioned_from);
                let adjusted = charge.age(0.0, age);
                job.reserved_ms = self.time.ms.saturating_sub(adjusted);
                (Some(0.0), adjusted)
            };
            let threads = if charge.charged(charge.reserved, used, age) > 0.0 {
                charge.reserved
            } else {
                granted
            };
            job.set_start_threads(
                threads,
                self.controls.gate_limits.contains_key(&job.spec.request),
            );
        }
    }

    fn note_use(&self, job: &Job, peak: u64, duration_ms: u64) -> Option<UseSummary> {
        let cpu = &job.running.as_ref()?.watch.cpu;
        cpu.counter?;
        let cpu_seconds = Duration::from_micros(cpu.total_usec).as_secs_f64();
        // No window was measured in a short job, nor the busiest one before a restart. The highest
        // use is never below the average.
        let average = cpu_seconds / Duration::from_millis(duration_ms.max(1)).as_secs_f64();
        let used = UseSummary {
            cpu_seconds,
            cpu_peak: cpu.peak.max(average),
            cpu_limit: self.stated_limits(job).cpu,
            memory_peak: peak,
            waited_ms: job.waits.iter().map(|wait| wait.ms).sum(),
        };
        let run_dir = self.run_dir(&job.spec.request);
        if job.shard.is_some() {
            write_use(&use_path(&run_dir, &job.spec.id), &used);
        } else {
            write_use(&request_use_path(&run_dir), &used);
        }
        Some(used)
    }

    pub(crate) fn job_use(&self, job: &Job) -> Option<UseSummary> {
        job.used
            .or_else(|| read_use(&use_path(&self.run_dir(&job.spec.request), &job.spec.id)))
    }

    pub(crate) fn memory_growth(&self) -> Vec<Growth> {
        self.jobs
            .values()
            .filter(|job| job.running.is_some())
            .map(|job| Growth {
                job: job.spec.id.clone(),
                learned: 0,
            })
            .collect()
    }

    pub(crate) fn admit_candidate(
        &mut self,
        mut candidate: Candidate,
        estimate: Estimate,
    ) -> Result<Option<(WaitReason, String)>, EngineError> {
        let id = candidate.job.clone();
        let job = &self.jobs[&id];
        let request = &self.requests[&job.spec.request];
        if job.spec.kind == JobKind::Run
            && job.requeued_start.is_none()
            && !matches!(request.inputs, Inputs::Restored)
            && !request.clients.iter().any(Client::takes_output)
        {
            if request.fail_fast && !request.fail_fast_pending && job.ready_at.is_none() {
                self.append(LedgerRecord::Detached {
                    ts: self.time.wall,
                    id: job.spec.request.clone(),
                    told_queued: true,
                    ready: self.boot_time(self.time.ms),
                })?;
                self.jobs.get_mut(&id).unwrap().ready_at = Some(self.time.wall);
            }
            return Ok(Some((
                WaitReason::NotAttached,
                "waiting for an attached client".into(),
            )));
        }
        if let Some((resource, detail)) = self.pool_wait(&self.jobs[&id]) {
            return Ok(Some((WaitReason::Resource(resource), detail)));
        }
        // Planned grants can miss larger charges from capped gates or earlier starts in this batch.
        if self.jobs.values().any(|other| {
            other.reservation.as_ref().is_some_and(|reservation| {
                other.host_charge.is_some()
                    || (other.provisioned_from == self.time.ms
                        && Some(reservation.threads) > other.granted_threads)
            })
        }) {
            let mut running = self.sched_running();
            for entry in &mut running {
                if let Some(threads) = self.jobs[&entry.job].host_charge {
                    entry.threads = threads;
                }
            }
            let available =
                self.scheduler
                    .available(&self.snapshot, &self.controls, &running, self.lag());
            if available.threads < f64::from(job.spec.threads.min) {
                return Ok(Some((
                    WaitReason::Cpu,
                    "waiting for starting jobs to release CPUs".into(),
                )));
            }
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "the available budget covers the minimum, and grants are whole threads"
            )]
            let remaining = available.threads as u32;
            candidate.threads = candidate.threads.min(remaining);
        }
        if let Some((left, _)) = self.threads_left(job) {
            candidate.threads = candidate.threads.min(left);
        }
        let grow_most = self.scheduler.most(&id);
        self.scheduler
            .on_started(&id, candidate.threads, self.time.ms);
        self.memory.charge(&id, &estimate, self.time.ms);
        let job = self.jobs.get_mut(&id).unwrap();
        job.granted_threads = Some(candidate.threads);
        job.grow_most = grow_most;
        job.reservation = Some(candidate);
        job.reserved_ms = self.time.ms;
        job.provisioned_from = self.time.ms;
        self.refresh_start_charges();
        self.provision(&id)?;
        Ok(self.launch_wait(&id))
    }

    pub(crate) fn launch_wait(&self, id: &JobId) -> Option<(WaitReason, String)> {
        let job = self.jobs.get(id)?;
        if let Some(relaunch) = &job.relaunch
            && self.time.ms < relaunch.at
        {
            let detail = format!(
                "it could not be started and is tried again: {}",
                relaunch.why
            );
            return Some((WaitReason::Reconciling, detail));
        }
        if job.reservation.is_some() {
            return None;
        }
        self.own_limit_wait(job)
    }

    fn own_limit_wait(&self, job: &Job) -> Option<(WaitReason, String)> {
        let limits = self.stated_limits(job);
        if let Some(name) = limit_name(&limits)
            && let Some(cause) = self.no_limit_cause()
        {
            let reason = if limits.cpu.is_some() {
                WaitReason::Cpu
            } else {
                WaitReason::Memory
            };
            return Some((reason, format!("no {name} limit can be set: {cause}")));
        }
        let (left, granted) = self.threads_left(job)?;
        (left < job.spec.threads.min).then(|| {
            let allowed = self.requests[&job.spec.request].limits.cpu_rule();
            let detail = format!("{allowed}, {granted} granted");
            (WaitReason::GateLimit, detail)
        })
    }

    pub(crate) fn mem_flag_wait(&self, job: &Job) -> Option<(WaitReason, String)> {
        stated_limit_size(&job.spec)?;
        let cause = self.no_limit_cause()?;
        let detail = format!("no limit can be set for its --mem: {cause}");
        Some((WaitReason::Memory, detail))
    }

    /// Why a queued job's own limits keep it from starting.
    pub(crate) fn own_wait(&self, id: &JobId) -> Option<(WaitReason, String)> {
        let job = self.jobs.get(id)?;
        self.own_limit_wait(job).or_else(|| self.mem_flag_wait(job))
    }

    pub(crate) fn own_limits(&self) -> OwnLimits {
        let settable = self.no_limit_cause().is_none();
        let mut own = OwnLimits::default();
        for (id, job) in &self.jobs {
            if job.reservation.is_some() {
                continue;
            }
            if let Some((left, _)) = self.threads_left(job) {
                own.threads_left.insert(job.spec.request.clone(), left);
            }
            if !settable
                && (limit_name(&self.stated_limits(job)).is_some()
                    || stated_limit_size(&job.spec).is_some())
            {
                own.unsettable.insert(id.clone());
            }
        }
        own
    }

    pub(crate) fn never_limits_cause(&self) -> Option<String> {
        let cause = self.no_limit_cause()?;
        let never = self.deps.in_process
            || self.deps.config.enforcement.mode == EnforcementMode::Advisory
            || self.deps.cgroups.as_ref().is_none_or(|groups| {
                groups.holder() == HolderState::Absent
                    || groups.support().is_ok_and(|support| !support.enforceable())
            });
        never.then_some(cause)
    }

    /// Why no memory limit can be set on a job started now, or `None` when one can.
    pub(crate) fn no_limit_cause(&self) -> Option<String> {
        self.no_limit_cause_with(self.ready_holder().is_some())
    }

    fn no_limit_cause_with(&self, holder_ready: bool) -> Option<String> {
        if self.enforcement.doc.state != EnforcementState::Cgroup {
            return Some(self.enforcement.doc.reason.clone());
        }
        (!holder_ready).then(|| "the job group is not ready".into())
    }

    /// The pool that a job has to wait for although the scheduler gave it a place in it, and why.
    fn pool_wait(&self, job: &Job) -> Option<(String, String)> {
        let repo = job.spec.repo.as_ref()?.to_str()?;
        for resource in &job.uses {
            let ResourceKind::Pool(limit) = resource.kind else {
                continue;
            };
            let limit = limit as usize;
            let name = &resource.name;
            let tearing = self.hooks.iter().filter(|process| matches!(&process.action, HookAction::Teardown(t) if t.repo == repo && t.resource == *name)).count();
            let key = ResourceKey {
                repo: job.spec.repo.clone(),
                name: name.clone(),
            };
            let held = self.scheduler.resources().holders(&key).len();
            if self.is_orphaned(repo, name) || tearing > 0 && tearing + held >= limit {
                return Some((name.clone(), format!("waiting for {name} teardown")));
            }
            if self.pools.in_use(repo, name) >= limit {
                return Some((name.clone(), format!("waiting for {name}")));
            }
        }
        None
    }

    /// The pool can reuse an orphan's name until the orphan is registered for teardown.
    fn is_orphaned(&self, repo: &str, resource: &str) -> bool {
        self.orphans
            .values()
            .any(|instance| instance.repo == repo && instance.resource == resource)
    }

    fn try_request_limits(&mut self, id: &JobId) -> Result<(), HostError> {
        let job = &self.jobs[id];
        let request = &self.requests[&job.spec.request];
        let hooked = request.gate.as_ref().is_some_and(|gate| {
            let mut resources = job.uses.iter().map(|used| gate.resources.get(&used.name));
            resources.any(|decl| decl.and_then(Hook::from_decl).is_some())
        });
        if !hooked || request.limits.amounts.is_empty() {
            return Ok(());
        }
        let settings = LeafSettings {
            threads: 1,
            memory: None,
        };
        let placement = self.place(job.spec.request.as_str(), id, &settings)?;
        self.discard_leaf(placement.leaf.name);
        Ok(())
    }

    fn provision(&mut self, id: &JobId) -> Result<(), EngineError> {
        if self.jobs[id].next_resource == 0
            && let Err(error) = self.try_request_limits(id)
        {
            return self.requeue_launch(id, error.to_string());
        }
        loop {
            let job = &self.jobs[id];
            let Some(resource) = job.uses.get(job.next_resource) else {
                self.sort_instances(id);
                return self.launch_job(id);
            };
            let resource = resource.name.clone();
            let repo = job.spec.repo.as_deref().unwrap().to_string_lossy();
            let gate = self.requests[&job.spec.request].gate.as_ref();
            let hook = gate
                .and_then(|gate| gate.resources.get(&resource))
                .and_then(Hook::from_decl);
            let Some(hook) = hook else {
                self.jobs.get_mut(id).unwrap().next_resource += 1;
                continue;
            };
            if let Some(env) = self.pools.exports_for(id, &resource) {
                let env = env.to_vec();
                let job = self.jobs.get_mut(id).unwrap();
                job.hook_env.extend(env);
                job.next_resource += 1;
                continue;
            }
            if self.is_orphaned(&repo, &resource) {
                return self.requeue_unprovisioned(id);
            }
            let setup_env = self.setup_env(&job.spec.request);
            let before = self.pools.records();
            let acquired = self.pools.acquire(&repo, &resource, &hook, id, &setup_env);
            self.jobs.get_mut(id).unwrap().next_resource += 1;
            let (acquired, teardowns) = match acquired {
                Ok(acquired) => acquired,
                Err(error) => return self.setup_failed(id, error.to_string()),
            };
            self.close_dropped(before)?;
            for teardown in teardowns {
                self.start_teardown(teardown)?;
            }
            match acquired {
                Acquire::Ready { instance, env } => {
                    let job = self.jobs.get_mut(id).unwrap();
                    job.instances.push(instance);
                    job.hook_env.extend(env);
                }
                Acquire::NeedsSetup { instance, setup } => {
                    let job = self.jobs.get_mut(id).unwrap();
                    job.instances.push(instance.clone());
                    self.record_instance(&instance, id)?;
                    return self.start_setup(id, &instance, setup, true);
                }
                Acquire::Full => return self.requeue_unprovisioned(id),
            }
        }
    }

    /// A job is named after the instance of its first resource, which is not always the first one it
    /// got: after a restart it can need a new one while it has those of later resources.
    fn sort_instances(&mut self, id: &JobId) {
        let job = self.jobs.get_mut(id).unwrap();
        job.instances.sort_by_key(|instance| {
            let resource = self.pools.resource(instance);
            job.uses
                .iter()
                .position(|used| Some(used.name.as_str()) == resource)
        });
    }

    /// Puts a job back in the queue that was being given its resources. Those it already has stay
    /// set up for it.
    fn requeue_unprovisioned(&mut self, id: &JobId) -> Result<(), EngineError> {
        self.record_requeue(id)?;
        let mut job = self.jobs.remove(id).unwrap();
        let released = self.release_instances(&mut job);
        self.jobs.insert(id.clone(), job);
        released?;
        self.memory.release(id);
        self.clear_start(id);
        self.shard_event(id, ShardState::Queued, None, None, None);
        Ok(())
    }

    /// Takes a job up again that an earlier daemon was giving its resources, with what is leased to
    /// it, so that it goes on once its last setup has ended.
    pub(crate) fn resume_provisioning(
        &mut self,
        id: &JobId,
        threads: Option<u32>,
        instances: Vec<String>,
    ) {
        let job = &self.jobs[id];
        let threads = threads.unwrap_or(job.spec.threads.min);
        let estimate = self.job_estimate(job);
        self.scheduler.on_started(id, threads, self.time.ms);
        let holder = Holder {
            job: id.clone(),
            request: job.spec.request.clone(),
        };
        let mut leases = Vec::new();
        for resource in &job.uses {
            let key = ResourceKey {
                repo: job.spec.repo.clone(),
                name: resource.name.clone(),
            };
            let book = self.scheduler.resources_mut();
            // The earlier daemon has already granted all of these, so no limit applies again.
            let lease = match (resource.kind, resource.exact_base) {
                (ResourceKind::Ports(count), Some(base)) => {
                    book.lease_exact(&holder, &key, count, base, &|_| true)
                }
                (kind @ ResourceKind::Ports(_), None) => book
                    .lease(&holder, &key, kind, &|port| self.deps.ports.is_free(port))
                    .or_else(|_| book.lease(&holder, &key, kind, &|_| true)),
                (ResourceKind::Pool(_), _) => {
                    book.lease(&holder, &key, ResourceKind::Pool(u32::MAX), &|_| true)
                }
                (ResourceKind::Capacity(_), _) => {
                    book.lease(&holder, &key, ResourceKind::Capacity(u32::MAX), &|_| true)
                }
            };
            leases.extend(lease.ok());
        }
        self.memory.charge(id, &estimate, self.time.ms);
        let affinity = airspace_sched::affinity(&self.controls.profile, self.facts.threads);
        let job = self.jobs.get_mut(id).unwrap();
        job.granted_threads = Some(threads);
        job.reservation = Some(Candidate {
            job: id.clone(),
            threads,
            leases,
            affinity,
        });
        job.reserved_ms = self.time.ms;
        job.provisioned_from = self.time.ms;
        job.instances = instances;
    }

    fn launch_job(&mut self, id: &JobId) -> Result<(), EngineError> {
        match self
            .prepare_launch(id)
            .and_then(|launch| self.spawn_job(id, launch))
        {
            Ok(()) => Ok(()),
            Err(LaunchError::NotLaunched(why)) => self.requeue_launch(id, why),
            Err(LaunchError::Unrecorded(error)) => self.abandon_launch(id, &error),
            Err(LaunchError::Failed(error)) => {
                if self.jobs[id].running.is_some() {
                    return Err(error);
                }
                let explanation = error.to_string();
                self.finish_process(id, None, Some((Outcome::Error, 125, explanation)))
            }
        }
    }

    /// Ends the request of a job that must not run, because no later daemon would know that it did.
    fn abandon_launch(&mut self, id: &JobId, error: &EngineError) -> Result<(), EngineError> {
        let reason = format!("the start could not be recorded: {error}");
        let request = self.jobs[id].spec.request.clone();
        let others_started = self.jobs.values().any(|job| {
            job.spec.request == request && job.spec.id != *id && job.reservation.is_some()
        });
        if others_started {
            return self.finish_process(id, None, Some((Outcome::ResourceInterrupted, 71, reason)));
        }
        let left = self.leave_wait(id);
        let mut job = self.jobs.remove(id).unwrap();
        self.scheduler.on_finished(id);
        self.memory.release(id);
        self.remove_job_tmpdir(&job);
        let released = self.release_instances(&mut job);
        for client in &mut self.requests.get_mut(&request).unwrap().clients {
            client.abandon();
        }
        self.abandon_request(&request, reason);
        left.and(released)
    }

    /// Queues a job again whose command never ran.
    pub(crate) fn requeue_launch(&mut self, id: &JobId, why: String) -> Result<(), EngineError> {
        self.refresh_holder();
        self.record_requeue(id)?;
        self.append(LedgerRecord::JobRequeued {
            ts: self.time.wall,
            job: id.clone(),
            reason: NOT_LAUNCHED.into(),
        })?;
        let mut job = self.jobs.remove(id).unwrap();
        if let Some(leaf) = job
            .running
            .as_ref()
            .and_then(|running| running.leaf.clone())
        {
            self.retire_leaf(leaf);
        }
        self.release_instances(&mut job)?;
        let pause = job.relaunch.as_ref().map_or(RELAUNCH_MS, |last| {
            last.pause.saturating_mul(2).min(RELAUNCH_MAX_MS)
        });
        job.relaunch = Some(Relaunch {
            at: self.time.ms.saturating_add(pause),
            pause,
            why,
        });
        self.jobs.insert(id.clone(), job);
        self.memory.release(id);
        self.remove_job_tmpdir(&self.jobs[id]);
        let request = &self.jobs[id].spec.request;
        for client in &mut self.requests.get_mut(request).unwrap().clients {
            client.relaunch();
        }
        self.clear_start(id);
        self.shard_event(id, ShardState::Queued, None, None, None);
        Ok(())
    }

    /// Puts a job back in the queue as if it had not been started.
    pub(crate) fn clear_start(&mut self, id: &JobId) {
        self.scheduler.remove(id);
        self.scheduler.on_finished(id);
        let job = self.jobs.get_mut(id).unwrap();
        job.running = None;
        job.grow = None;
        job.grow_most = None;
        job.clock = None;
        job.reservation = None;
        job.requeued_start = job.started.take().or(job.requeued_start);
        job.estimate_ms = None;
        job.granted_threads = None;
        job.log = None;
        job.cap = None;
        job.ceiling = None;
        job.beside.clear();
        job.instances.clear();
        job.hook_env.clear();
        job.next_resource = 0;
        self.scheduler
            .enqueue(job.spec.clone(), job.uses.clone(), job.enqueued_ms);
        let request = job.spec.request.clone();
        self.weigh_waiting(id);
        self.mark_growable(id);
        let started = self
            .jobs
            .values()
            .filter(|job| job.spec.request == request)
            .filter_map(|job| job.started)
            .min();
        self.requests.get_mut(&request).unwrap().started = started;
        for other in self.jobs.values_mut() {
            other.beside.remove(id);
        }
    }

    fn launch_limits(
        &self,
        job: &Job,
        no_limit: Option<String>,
    ) -> Result<GroupLimits, LaunchError> {
        let stated = self.stated_limits(job);
        let any = stated_limit_size(&job.spec).is_some() || !stated.is_empty();
        match no_limit.filter(|_| any) {
            Some(cause) => Err(LaunchError::NotLaunched(cause)),
            None => Ok(leaf_limits(job, stated)),
        }
    }

    fn prepare_launch(&mut self, id: &JobId) -> Result<Launch, LaunchError> {
        let job = &self.jobs[id];
        let mut candidate = job.reservation.clone().unwrap();
        candidate.threads = job.granted_threads.unwrap();
        let dir = self.run_dir(&job.spec.request);
        private_dir(&dir)?;
        let tmpdir = new_tmpdir(&self.deps)?;
        let mut unrecorded = UnrecordedTmpdir(Some(tmpdir.clone()));
        let gate = job.shard.is_some().then(|| gate_folder(&self.deps, &dir));
        let gatedir = gate.transpose()?;
        let log = self.log_path(job);
        let nonce = random_name(NONCE)?;
        let exit = format!("{id}.{nonce}.{EXIT}");
        let mut env = job.spec.env.clone();
        let request = &self.requests[&job.spec.request];
        let (command, sub) = job_command(
            job,
            &tmpdir,
            gatedir.as_deref(),
            &candidate,
            &request.caller_env,
            &mut env,
        )?;
        let grow = self.prepare_grow(id, candidate.threads, &tmpdir, &mut env);
        let dur = job
            .shard
            .as_ref()
            .map(|shard| self.duration_estimate(job, shard));
        let mut cap = None;
        let mut ceiling = None;
        // Read once: a holder that stops between two reads would start a stated limit without one.
        let holder_ready = self.ready_holder().is_some();
        let no_limit = self.no_limit_cause_with(holder_ready);
        let advisory = no_limit.is_some();
        let limits = self.launch_limits(job, no_limit)?;
        let leaf_settings = if !holder_ready {
            None
        } else if advisory || limits.memory.is_some() {
            cap = limits.memory.map(|memory| memory.max_bytes);
            Some((candidate.threads, None))
        } else {
            let (verdict, bound_by) = self.memory_verdict(id);
            ceiling = bound_by;
            let memory = verdict.map(|verdict| {
                cap = Some(verdict.bytes);
                (
                    MemoryLimits {
                        max_bytes: verdict.bytes,
                        swap_max_bytes: if ceiling.is_some() { CEILING_SWAP } else { 0 },
                    },
                    verdict.decision,
                )
            });
            Some((candidate.threads, memory))
        };
        let record = LaunchRecord {
            report: job
                .shard
                .as_ref()
                .and_then(|shard| request.timing.reports.get(&shard.step))
                .and_then(|template| report_path(template, &sub)),
            threads: candidate.threads,
            ports: sub.port_bases,
            estimate_ms: dur,
            cap,
            ceiling,
            advisory,
            log: log.clone(),
            instances: job.instances.clone(),
            tmpdir: Some(tmpdir),
            nonce: Some(nonce),
            exit: Some(exit.clone()),
            grow: grow.as_ref().map(|grow| grow.record),
        };
        let log_cap = job.shard.as_ref().and(self.deps.config.logs.max_bytes);
        let spawn = SpawnRequest {
            command,
            cwd: job.spec.cwd.clone(),
            env,
            stdio: JobStdio::log(log, log_cap),
            exit_file: dir.join(exit),
            affinity: candidate.affinity.clone(),
            cgroup_procs: None,
            shim_procs: None,
        };
        let request = job.spec.request.clone();
        let mut launch = Launch {
            record,
            spawn,
            leaf: None,
            group: None,
        };
        self.write_launch(id, &dir, &launch)?;
        unrecorded.0 = None;
        self.start_grow(id, grow, launch.record.threads)?;
        if let Some((threads, memory)) = leaf_settings {
            self.place_leaf(&mut launch, &request, id, threads, memory)?;
            self.limit_leaf(&mut launch, limits)?;
        }
        Ok(launch)
    }

    fn write_launch(&mut self, id: &JobId, dir: &Path, launch: &Launch) -> Result<(), LaunchError> {
        self.record_manifest(id, launch)?;
        let record = airspace_store::record_bytes(&launch.record)?;
        atomic_write(&dir.join(format!("{id}.launch.json")), &record)?;
        Ok(())
    }

    fn limit_leaf(&mut self, launch: &mut Launch, limits: GroupLimits) -> Result<(), LaunchError> {
        let Some((leaf, groups)) = launch.leaf.as_ref().zip(self.deps.cgroups.as_ref()) else {
            return Ok(());
        };
        if limits == GroupLimits::default() {
            return Ok(());
        }
        let Err(error) = groups.limit_leaf(leaf, &limits) else {
            return Ok(());
        };
        if limits.cpus.is_none() && limits.memory.is_none() {
            eprintln!("airspace: warning: the CPU share of a job stays as it was: {error}");
            return Ok(());
        }
        if let Some(leaf) = launch.leaf.take() {
            self.discard_leaf(leaf);
        }
        let why = format!("its limits could not be set: {error}");
        Err(LaunchError::NotLaunched(why))
    }

    fn place_leaf(
        &mut self,
        launch: &mut Launch,
        request: &RequestId,
        id: &JobId,
        threads: u32,
        memory: Option<(MemoryLimits, Decision)>,
    ) -> Result<(), LaunchError> {
        if let Some((_, decision)) = &memory {
            self.record_decision(decision)?;
        }
        let settings = LeafSettings {
            threads,
            memory: memory.map(|(limits, _)| limits),
        };
        let placement = self
            .place(request.as_str(), id, &settings)
            .map_err(|error| LaunchError::NotLaunched(error.to_string()))?;
        // An earlier try can have left the same name to remove.
        self.retired_leaves.remove(&placement.leaf.name);
        launch.spawn.cgroup_procs = Some(placement.leaf.procs);
        launch.spawn.shim_procs = Some(placement.shims);
        launch.leaf = Some(placement.leaf.name);
        launch.group = Some(placement.group);
        Ok(())
    }

    fn refresh_holder(&self) {
        if let Some(groups) = &self.deps.cgroups {
            groups.refresh();
        }
    }

    pub(crate) fn ready_holder(&self) -> Option<(&dyn Cgroups, HolderId)> {
        let groups = self.deps.cgroups.as_deref()?;
        match groups.holder() {
            HolderState::Ready(id) => Some((groups, id)),
            _ => None,
        }
    }

    /// Makes the group for one command. Without a ready holder a command has none and stays, with
    /// its shim, in the daemon's own group.
    fn place(
        &self,
        request: &str,
        job: &JobId,
        settings: &LeafSettings,
    ) -> Result<Placement, HostError> {
        let Some((groups, holder)) = self.ready_holder() else {
            return Err(HostError::NoHolder(
                "the job group is not ready any more".into(),
            ));
        };
        let id = LeafId {
            request: request.into(),
            job: job.to_string(),
        };
        let leaf = groups.create_leaf(&id, settings)?;
        if let Some(limits) = self.shared_limits(request)
            && let Err(error) = groups.limit_request(request, &limits)
        {
            let _ = groups.remove(&leaf.name);
            return Err(HostError::InvalidRequest(format!(
                "the limits of its request could not be set: {error}"
            )));
        }
        let shims = groups.shim_procs();
        // Without the tie, a later holder's group of the same name would answer for this one.
        let Some(shims) = shims.filter(|_| groups.adopt(&leaf.name, &holder)) else {
            let _ = groups.remove(&leaf.name);
            return Err(HostError::NoHolder(
                "the job group changed while the job was placed".into(),
            ));
        };
        Ok(Placement {
            leaf,
            group: JobGroup {
                path: holder.control_group,
                inode: holder.inode,
                invocation: holder.invocation,
            },
            shims,
        })
    }

    // The request group disappears with its last job, so each launch must restore the limits.
    fn shared_limits(&self, request: &str) -> Option<GroupLimits> {
        let state = self.requests.get(&RequestId(request.into()))?;
        let limits = &state.limits.amounts;
        (state.gate.is_some() && !limits.is_empty()).then(|| GroupLimits {
            cpus: limits.cpu,
            memory: memory_limits(limits.memory),
            weight: None,
        })
    }

    /// Finds the leaf of a process from before a restart, which its name alone cannot do. Without
    /// one the process is followed by its session.
    pub(crate) fn adopt_group(&self, process: &mut Running) {
        let leaf = process.leaf.take();
        let known = leaf.zip(process.group.as_ref());
        let Some(((leaf, group), groups)) = known.zip(self.deps.cgroups.as_ref()) else {
            return;
        };
        let holder = HolderId {
            control_group: group.path.clone(),
            inode: group.inode,
            invocation: group.invocation.clone(),
        };
        if !groups.adopt(&leaf, &holder) && groups.leaf_populated(&leaf) == Some(false) {
            process.watch.emptied = true;
        } else {
            process.leaf = Some(leaf);
        }
    }

    /// The memory limit to launch a job with, and the configured ceiling when that is what set it.
    fn memory_verdict(&self, id: &JobId) -> (Option<CapVerdict>, Option<u64>) {
        let job = &self.jobs[id];
        let (mem_total, now) = (self.snapshot.mem_total, self.time.ms);
        let stated = stated_limit_size(&job.spec);
        let mut estimate = self.job_estimate(job);
        // The caller's limit follows the size they gave, not what earlier runs peaked at.
        estimate.bytes = stated.unwrap_or(estimate.bytes);
        let capped = (stated.is_some() || self.deps.config.memory.mode == MemoryMode::Enforce)
            .then(|| self.memory.cap(id, &estimate, mem_total, now));
        // Any size a job states, a gate step's `mem` included, takes it out from under the ceiling.
        let Some(configured) = self
            .deps
            .config
            .memory
            .unstated_ceiling
            .filter(|_| job.spec.mem_bytes.is_none())
        else {
            return (capped, None);
        };
        let ceiling = self
            .memory
            .ceiling(id, &estimate, configured, mem_total, now);
        match capped {
            Some(capped) if capped.bytes < ceiling.bytes => (Some(capped), None),
            _ => (Some(ceiling), Some(configured)),
        }
    }

    fn record_manifest(&mut self, id: &JobId, launch: &Launch) -> Result<(), EngineError> {
        let job = &self.jobs[id];
        if let Some(shard) = &job.shard {
            let request = self.requests.get_mut(&job.spec.request).unwrap();
            let gate = request.gate.as_mut().unwrap();
            let mut item = shard.manifest(launch.spawn.env.clone(), launch.record.ports.clone());
            item.generated_env_only = job.spec.env.is_empty()
                && job.hook_env.is_empty()
                && match &shard.env {
                    ShardEnv::Declared(values) | ShardEnv::Recorded(values) => values.is_empty(),
                };
            if !shard.kind.is_guard_work() {
                if let Some(existing) = gate
                    .manifest
                    .shards
                    .iter_mut()
                    .find(|item| item.step == shard.step && item.shard == shard.shard)
                {
                    if existing.env.is_empty() {
                        *existing = item;
                    }
                } else {
                    gate.manifest.shards.push(item);
                }
            }
            gate.manifest.write(&self.deps.state_dir)?;
        }
        Ok(())
    }

    fn spawn_job(&mut self, id: &JobId, launch: Launch) -> Result<(), LaunchError> {
        let leaf = launch.leaf.clone();
        let result = self.spawn_job_inner(id, launch);
        if result.is_err()
            && self.jobs[id].running.is_none()
            && let Some(leaf) = leaf
        {
            self.discard_leaf(leaf);
        }
        result
    }

    fn spawn_job_inner(&mut self, id: &JobId, launch: Launch) -> Result<(), LaunchError> {
        let Launch {
            record,
            spawn,
            leaf,
            group,
        } = launch;
        let request_id = self.jobs[id].spec.request.clone();
        let exit = spawn.exit_file.clone();
        create_log(&record.log)?;
        let capture = if self.jobs[id].shard.is_none() {
            Some(self.capture(&record.log, &exit)?)
        } else {
            None
        };
        if leaf.is_some() && self.ready_holder().is_none() {
            return Err(LaunchError::NotLaunched(
                "the job group is not ready any more".into(),
            ));
        }
        let request = HeldRequest {
            spawn,
            capture,
            extra: Vec::new(),
        };
        let spec = &self.jobs[id].spec;
        let held = if spec.kind == JobKind::Run {
            self.deps.spawner.hold_run(request, &spec.argv)
        } else {
            self.deps.spawner.hold(request)
        };
        let held = match held {
            Ok(held) => held,
            Err(error) if leaf.is_some() && error.is_group_refusal() => {
                return Err(LaunchError::NotLaunched(error.to_string()));
            }
            Err(error) => return Err(error.into()),
        };
        let Spawned { pid, start_token } = held.spawned.clone();
        let job = self.jobs.get_mut(id).unwrap();
        let charge = job.start_charge(millis(self.deps.config.cpu.start_charge));
        if let Some(charge) = &charge {
            job.set_start_threads(
                charge.reserved,
                self.controls.gate_limits.contains_key(&request_id),
            );
        }
        let running = Running {
            pid,
            token: start_token,
            leaf,
            group,
            advisory: record.advisory,
            exit,
            started: self.time.wall,
            resident: 0,
            peak: 0,
            stop: None,
            adopted: false,
            oom_kills: 0,
            limit_ooms: 0,
            watch: Watch::launched(
                self.sampler.launched_now(self.time.ms),
                charge,
                self.deps.spawner.end_signal(pid),
            ),
        };
        self.jobs.get_mut(id).unwrap().clock = Some(JobClock::new(self.pace()));
        self.append(self.start_row(id, &running))
            .map_err(LaunchError::Unrecorded)?;
        let job = self.jobs.get_mut(id).unwrap();
        job.running = Some(running);
        job.started = Some(self.time.wall);
        job.estimate_ms = record.estimate_ms;
        job.log = Some(record.log);
        job.cap = record.cap;
        job.ceiling = record.ceiling;
        self.note_overlap(id);
        if let Err(error) = held.release(None) {
            // It counts as running until its exit record or its group says otherwise.
            eprintln!("airspace: warning: {error}");
        }
        self.admit_wait(id)?;
        self.requests
            .get_mut(&request_id)
            .unwrap()
            .started
            .get_or_insert(self.time.wall);
        self.emit(
            &request_id,
            airspace_proto::Response::Started {
                id: request_id.to_string(),
                job: id.to_string(),
                pid,
            },
        );
        self.start_clients(&request_id);
        self.shard_event(id, ShardState::Running, None, None, None);
        Ok(())
    }

    /// The record of a job's start with the time it has used up to now.
    pub(crate) fn start_row(&self, id: &JobId, running: &Running) -> LedgerRecord {
        LedgerRecord::JobStarted {
            ts: running.started,
            job: id.clone(),
            pid: running.pid,
            start_token: JobStartToken {
                boot_id: running.token.boot_id.clone(),
                starttime: running.token.starttime,
            },
            leaf: running.leaf.as_ref().map(PathBuf::from),
            group: running.group.clone(),
            spent: Some(self.time_spent(id)),
        }
    }

    fn capture(&self, log: &Path, exit: &Path) -> Result<Capture, LaunchError> {
        let index = index_path(log);
        create_log(&index)?;
        Ok(Capture {
            log: log.to_owned(),
            index,
            input: exit.with_extension(INPUT),
            max_bytes: self.deps.config.logs.max_bytes,
        })
    }

    /// Marks the job that has just started, and all it started beside.
    fn note_overlap(&mut self, id: &JobId) {
        let running = self.jobs.values_mut().filter(|job| job.running.is_some());
        let mut others = BTreeSet::new();
        for other in running.filter(|job| job.spec.id != *id) {
            other.beside.insert(id.clone());
            others.insert(other.spec.id.clone());
        }
        self.jobs.get_mut(id).unwrap().beside.append(&mut others);
    }

    pub(crate) fn duration_estimate(&self, job: &Job, shard: &ShardSpec) -> u64 {
        let prior = millis(self.deps.config.gate.unknown_unit_duration);
        if shard.units.is_empty() {
            return prior;
        }
        shard
            .units
            .iter()
            .map(|unit| self.planned_ms(job, shard, unit))
            .fold(0, u64::saturating_add)
    }

    fn planned_ms(&self, job: &Job, shard: &ShardSpec, unit: &str) -> u64 {
        let timing = &self.requests[&job.spec.request].timing;
        timing
            .planned_ms
            .get(&shard.step)
            .and_then(|times| times.get(unit))
            .copied()
            .unwrap_or_else(|| {
                let root = job.spec.repo.as_deref().unwrap_or(&job.spec.cwd);
                self.unit_ms(&timing.key, root, &shard.step, unit)
            })
    }

    pub(crate) fn run_dir(&self, id: &airspace_model::RequestId) -> PathBuf {
        self.deps.state_dir.join("runs").join(id.as_str())
    }

    /// The root of the layout used by jobs whose launch record names no folder.
    fn job_tmp_root(&self) -> PathBuf {
        let daemon = fnv1a(self.deps.state_dir.as_os_str().as_bytes());
        let uid = airspace_host::user_id();
        self.deps
            .temp_root
            .join(format!("airspace-{uid}-{daemon:08x}"))
    }

    /// Removes the folder a gate's shards shared, once the gate has ended and none of its jobs
    /// still runs.
    pub(crate) fn remove_gate_folder(&self, id: &airspace_model::RequestId) {
        let ended = self
            .requests
            .get(id)
            .is_some_and(|request| request.result.is_some());
        let running = self
            .jobs
            .values()
            .any(|job| job.spec.request == *id && job.running.is_some());
        if !ended || running {
            return;
        }
        let record = self.run_dir(id).join(GATE_DIR_RECORD);
        let Ok(bytes) = fs::read(&record) else {
            return;
        };
        if let Ok(dir) = serde_json::from_slice::<PathBuf>(&bytes) {
            remove_recorded_tmpdir(&dir, &self.deps.temp_root);
            let found = fs::symlink_metadata(&dir);
            // The record is what lets a later start try again.
            if !matches!(found, Err(error) if error.kind() == io::ErrorKind::NotFound) {
                return;
            }
        }
        if let Err(error) = fs::remove_file(&record) {
            eprintln!(
                "airspace: warning: could not remove {}: {error}",
                record.display()
            );
        }
    }

    fn launch_record(&self, job: &Job) -> Option<LaunchRecord> {
        let record = self
            .run_dir(&job.spec.request)
            .join(format!("{}.launch.json", job.spec.id));
        fs::read(record)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<LaunchRecord>(&bytes).ok())
    }

    fn remove_job_tmpdir(&self, job: &Job) {
        let recorded = self.launch_record(job);
        match recorded
            .as_ref()
            .and_then(|record| record.tmpdir.as_deref())
        {
            Some(tmp) => remove_recorded_tmpdir(tmp, &self.deps.temp_root),
            None => self.remove_unrecorded_tmpdir(&job.spec.id),
        }
    }

    /// The folder of a job whose launch record names none.
    fn remove_unrecorded_tmpdir(&self, id: &JobId) {
        let tmp_root = self.job_tmp_root();
        // A root that fails the check holds no job of ours, and another user's refuses the removal.
        if is_private_dir(&tmp_root).unwrap_or(false) {
            remove_or_warn(&tmp_root.join(id.to_string()));
            // Succeeds only once no other job of this daemon has a directory here.
            let _ = fs::remove_dir(tmp_root);
        }
    }

    /// Stragglers are reported, not signalled: nothing here owns them any more.
    fn report_left_processes(&self, id: &JobId) {
        let Some(running) = &self.jobs[id].running else {
            return;
        };
        // Leader first: exiting between the two reads must not count it as a straggler.
        let leader = u32::from(self.same_process(running).unwrap_or(false));
        let Ok(usage) = self.deps.host.session_usage(running.pid) else {
            return;
        };
        let left = usage.processes.saturating_sub(leader);
        if left > 0 {
            eprintln!(
                "airspace: warning: job {id} finished with processes still running: {left} in session {}",
                running.pid
            );
        }
    }

    pub(crate) fn log_path(&self, job: &Job) -> PathBuf {
        let name = match &job.shard {
            Some(shard)
                if safe_component(&shard.step)
                    && !shard.kind.is_guard_work()
                    && !matches!(
                        self.requests[&job.spec.request].request,
                        airspace_proto::Request::SerialProve { .. }
                    ) =>
            {
                format!("{}-{}.log", shard.step, shard.shard)
            }
            _ => format!("{}.log", job.spec.id),
        };
        self.run_dir(&job.spec.request).join(name)
    }
}

pub(crate) enum LaunchError {
    /// The command did not run and is to be queued again; the text says why.
    NotLaunched(String),
    /// The ledger did not take the start, so the held command was dropped.
    Unrecorded(EngineError),
    Failed(EngineError),
}

impl<E: Into<EngineError>> From<E> for LaunchError {
    fn from(error: E) -> Self {
        Self::Failed(error.into())
    }
}

type ReportTimes = BTreeMap<String, Duration>;
type ReportResult = Result<ReportTimes, &'static str>;
type ReportTask = (Report, std::sync::mpsc::Sender<ReportResult>);

struct Report {
    root: PathBuf,
    dir: PathBuf,
    path: PathBuf,
    started: Timestamp,
    units: Vec<String>,
}

impl Report {
    fn read(&self) -> ReportResult {
        use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};

        const LIMIT: u64 = 32 * 1024 * 1024;
        const LARGE: &str = "report exceeds 32 MiB";
        const OUTSIDE: &str = "report is outside the repository or a symlink";
        const UNREADABLE: &str = "report could not be read";

        let root = rustix::fs::open(
            &self.root,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| UNREADABLE)?;
        let path = if self.path.is_absolute() {
            self.path
                .strip_prefix(&self.root)
                .map_err(|_| OUTSIDE)?
                .to_path_buf()
        } else {
            self.dir.join(&self.path)
        };
        let open = |flags| {
            openat2(
                &root,
                &path,
                flags,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS,
            )
        };
        let entry = open(OFlags::PATH | OFlags::CLOEXEC).map_err(|error| match error {
            rustix::io::Errno::NOENT => "report is missing",
            rustix::io::Errno::XDEV | rustix::io::Errno::LOOP => OUTSIDE,
            _ => UNREADABLE,
        })?;
        let before = File::from(entry).metadata().map_err(|_| UNREADABLE)?;
        let file =
            crate::requests::open_regular(&before, open).map_err(|error| match error.kind() {
                io::ErrorKind::InvalidInput => "report is not a regular file",
                io::ErrorKind::CrossesDevices => OUTSIDE,
                _ => UNREADABLE,
            })?;
        let meta = file.metadata().map_err(|_| UNREADABLE)?;
        if meta.len() > LIMIT {
            return Err(LARGE);
        }
        if crate::engine::timestamp(meta.modified().map_err(|_| UNREADABLE)?) <= self.started {
            return Err("report is older than the shard or unchanged at its start");
        }
        let mut reader = io::BufReader::new(file.take(LIMIT + 1));
        let times =
            airspace_store::read_junit(&mut reader, &self.units, &self.root.join(&self.dir));
        if reader.get_ref().limit() == 0 {
            return Err(LARGE);
        }
        let times = times.map_err(|_| "report contains invalid XML or test times")?;
        if times.is_empty() {
            return Err("report has no matching file times");
        }
        Ok(times)
    }
}

struct PendingReport {
    job: JobId,
    result: std::sync::mpsc::Receiver<ReportResult>,
}

pub(crate) use deletions::Deletions;

#[derive(Default)]
pub(crate) struct Reports {
    reader: Option<std::sync::mpsc::Sender<ReportTask>>,
    pending: std::collections::VecDeque<PendingReport>,
}

impl Reports {
    fn submit(&mut self, report: Report, job: JobId) {
        use std::sync::mpsc;

        if self.reader.is_none() {
            let (tx, rx) = mpsc::channel::<ReportTask>();
            if std::thread::Builder::new()
                .name("junit".into())
                .spawn(move || {
                    for (report, send) in rx {
                        let _ = send.send(report.read());
                    }
                })
                .is_ok()
            {
                self.reader = Some(tx);
            }
        }
        let (send, result) = mpsc::channel();
        if let Some(reader) = &self.reader
            && reader.send((report, send)).is_err()
        {
            self.reader = None;
        }
        self.pending.push_back(PendingReport { job, result });
    }
}

struct Launch {
    record: LaunchRecord,
    spawn: SpawnRequest,
    leaf: Option<String>,
    group: Option<JobGroup>,
}

fn argv_command(argv: &[String]) -> String {
    format!(
        "exec {}",
        argv.iter()
            .map(|arg| shell_quote(arg))
            .collect::<Vec<_>>()
            .join(" ")
    )
}

fn report_path(template: &str, sub: &Substitution) -> Option<PathBuf> {
    let mut path = String::new();
    let mut start = 0;
    for (at, field) in template.match_indices("{units}") {
        let prefix = &template[start..at];
        let braces = prefix.len() - prefix.trim_end_matches('{').len();
        if !braces.is_multiple_of(2) {
            continue;
        }
        path.push_str(&render(prefix, sub).ok()?);
        path.push_str(&sub.units.as_ref()?.join(" "));
        start = at + field.len();
    }
    path.push_str(&render(&template[start..], sub).ok()?);
    Some(path.into())
}

fn job_command(
    job: &Job,
    tmpdir: &Path,
    gatedir: Option<&str>,
    candidate: &Candidate,
    caller_env: &BTreeMap<String, String>,
    env: &mut BTreeMap<String, String>,
) -> Result<(String, Substitution), EngineError> {
    if let (Some(shard), Some(gatedir)) = (&job.shard, gatedir) {
        return shard_command(job, shard, tmpdir, gatedir, candidate, caller_env, env);
    }
    env.insert("AIRSPACE_JOB_ID".into(), job.spec.id.to_string());
    env.entry("AIRSPACE_THREADS".into())
        .or_insert_with(|| candidate.threads.to_string());
    Ok((argv_command(&job.spec.argv), Substitution::default()))
}

fn shard_command(
    job: &Job,
    shard: &ShardSpec,
    tmpdir: &Path,
    gatedir: &str,
    candidate: &Candidate,
    caller_env: &BTreeMap<String, String>,
    env: &mut BTreeMap<String, String>,
) -> Result<(String, Substitution), EngineError> {
    let repo = job.spec.repo.as_deref().unwrap();
    let mut sub = shard.substitution(repo);
    sub.threads = Some(candidate.threads);
    sub.tmpdir = Some(tmpdir.to_path_buf());
    sub.gatedir = Some(gatedir.to_owned());
    sub.name = Some(
        job.instances
            .first()
            .cloned()
            .unwrap_or_else(|| job_name(&job.spec.id)),
    );
    let mut first = None;
    for lease in &candidate.leases {
        if let Lease {
            resource,
            grant: Grant::Ports { base, count },
        } = lease
        {
            first.get_or_insert((*base, *count));
            sub.port_bases.insert(resource.clone(), *base);
        }
    }
    sub.port_base = first.map(|(base, _)| base);
    match &shard.env {
        ShardEnv::Declared(values) => {
            *env = over_caller_env(caller_env, &job.spec.env);
            for (key, value) in values {
                env.insert(key.clone(), render(value, &sub)?);
            }
            env.extend(job.hook_env.clone());
        }
        ShardEnv::Recorded(values) => {
            let mut values = values.clone();
            // Recorded values were rendered with the folder of the gate being repeated.
            if let Some(old) = values
                .get(GATE_DIR_VAR)
                .cloned()
                .filter(|old| !old.is_empty())
            {
                for value in values.values_mut() {
                    *value = value.replace(&old, gatedir);
                }
            }
            *env = over_caller_env(caller_env, &values);
        }
    }
    for (key, value) in [
        ("AIRSPACE_JOB_ID", job.spec.id.to_string()),
        ("AIRSPACE_GATE_ID", job.spec.request.to_string()),
        ("AIRSPACE_STEP", shard.step.clone()),
        ("AIRSPACE_SHARD", shard.shard.to_string()),
        ("AIRSPACE_SHARDS", shard.of.to_string()),
        ("AIRSPACE_THREADS", candidate.threads.to_string()),
        ("AIRSPACE_NAME", sub.name.clone().unwrap()),
        ("AIRSPACE_SEED", shard.seed.to_string()),
        ("AIRSPACE_TMPDIR", tmpdir.display().to_string()),
        ("TMPDIR", tmpdir.display().to_string()),
        (GATE_DIR_VAR, gatedir.to_owned()),
    ] {
        env.insert(key.into(), value);
    }
    if let Some((base, count)) = first {
        env.insert("AIRSPACE_PORT_BASE".into(), base.to_string());
        env.insert("AIRSPACE_PORT_COUNT".into(), count.to_string());
    }
    for (name, base) in &sub.port_bases {
        env.insert(
            format!(
                "AIRSPACE_PORT_BASE_{}",
                name.to_ascii_uppercase().replace('-', "_")
            ),
            base.to_string(),
        );
    }
    let command = match &shard.program {
        Program::Shell(template) => render(template, &sub)?,
        Program::Argv(argv) => argv_command(argv),
    };
    Ok((command, sub))
}

pub(crate) fn over_caller_env(
    caller_env: &BTreeMap<String, String>,
    env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut all = caller_env.clone();
    all.extend(env.clone());
    all
}

fn job_name(id: &JobId) -> String {
    id.as_str()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .take(48)
        .collect()
}

fn estimate_key(job: &Job, repo: &str) -> (airspace_model::ClassKey, u64) {
    let spec = &job.spec;
    let shard = job.shard.as_ref();
    if let Some(ShardSpec {
        program: Program::Shell(program),
        ..
    }) = shard
    {
        let argv = [String::from(
            program.split_whitespace().next().unwrap_or_default(),
        )];
        (
            class_key_for(&argv, repo),
            fingerprint(repo, std::slice::from_ref(program)),
        )
    } else {
        (
            class_key_for(&spec.argv, repo),
            fingerprint(repo, &spec.argv),
        )
    }
}

pub(crate) fn private_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

fn random_tmp_name() -> io::Result<String> {
    Ok(format!("{JOB_TMP_PREFIX}{}", random_name(JOB_TMP_RANDOM)?))
}

fn random_name(length: usize) -> io::Result<String> {
    let mut bytes = vec![0_u8; length];
    let mut filled = 0;
    while filled < bytes.len() {
        match getrandom(&mut bytes[filled..], GetRandomFlags::empty()) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => filled += count,
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(bytes
        .iter()
        .map(|byte| char::from(JOB_TMP_ALPHABET[usize::from(*byte) % JOB_TMP_ALPHABET.len()]))
        .collect())
}

fn create_log(path: &Path) -> io::Result<()> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .map(drop)
}

fn new_tmpdir(deps: &crate::EngineDeps) -> io::Result<PathBuf> {
    create_job_tmpdir(&*deps.host, &deps.temp_root, random_tmp_name)
}

/// A new folder directly under `root`, never an existing one. Not under the state directory: tools
/// under test refuse paths with a hidden component, and Unix socket paths stop at 108 bytes. Mode
/// 0711 lets another user, such as one inside a container, pass through without listing it.
fn create_job_tmpdir(
    host: &dyn HostProbe,
    root: &Path,
    mut name: impl FnMut() -> io::Result<String>,
) -> io::Result<PathBuf> {
    let mode = fs::metadata(root)?.mode();
    if mode & 0o022 != 0 && mode & 0o1000 == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} can be written by others and has no sticky bit",
                root.display()
            ),
        ));
    }
    for _ in 0..=JOB_TMP_RETRIES {
        let dir = root.join(name()?);
        let created = if host.create_own_tree(&dir) {
            Ok(())
        } else {
            fs::DirBuilder::new().mode(0o700).create(&dir)
        };
        match created {
            Ok(()) => {
                // A second step, because the umask narrows the mode given to `mkdir`.
                if let Err(error) = fs::set_permissions(&dir, fs::Permissions::from_mode(0o711)) {
                    let _ = fs::remove_dir(&dir);
                    return Err(error);
                }
                return Ok(dir);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("no unused temp folder name in {}", root.display()),
    ))
}

/// The folder every shard of the gate with run folder `run` shares, made on first use.
fn gate_folder(deps: &crate::EngineDeps, run: &Path) -> io::Result<String> {
    let record = run.join(GATE_DIR_RECORD);
    match fs::read(&record) {
        Ok(bytes) => {
            let dir: String = serde_json::from_slice(&bytes)?;
            let ours = is_job_tmpdir(Path::new(&dir), &deps.temp_root, airspace_host::user_id());
            if matches!(ours, Ok(true)) {
                return Ok(dir);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let made = new_tmpdir(deps)?;
    let mut unrecorded = UnrecordedTmpdir(Some(made.clone()));
    let dir = made
        .into_os_string()
        .into_string()
        .map_err(|_| io::Error::other("the temp folder's path is not UTF-8"))?;
    atomic_write(&record, &serde_json::to_vec(&dir)?)?;
    unrecorded.0 = None;
    Ok(dir)
}

/// Removes a folder no launch record names yet: cleanup would never find it.
struct UnrecordedTmpdir(Option<PathBuf>);

impl Drop for UnrecordedTmpdir {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = fs::remove_dir(dir);
        }
    }
}

fn is_job_tmpdir(dir: &Path, root: &Path, uid: u32) -> io::Result<bool> {
    let found = fs::symlink_metadata(dir)?;
    let named = dir
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.strip_prefix(JOB_TMP_PREFIX))
        .is_some_and(|random| {
            random.len() == JOB_TMP_RANDOM
                && random.bytes().all(|byte| JOB_TMP_ALPHABET.contains(&byte))
        });
    Ok(named && dir.parent() == Some(root) && found.is_dir() && found.uid() == uid)
}

fn log_slow_finish(id: &JobId, total: Duration, [records, cleanup, gate]: [Duration; 3]) {
    if total > deletions::SLOW {
        eprintln!(
            "airspace: finishing job {id} took {} ms: record writes {} ms, process and cgroup cleanup {} ms, gate folder {} ms",
            total.as_millis(),
            records.as_millis(),
            cleanup.as_millis(),
            gate.as_millis()
        );
    }
}

/// The path comes from a file, so it is checked before anything under it is removed.
fn remove_recorded_tmpdir(dir: &Path, root: &Path) {
    match is_job_tmpdir(dir, root, airspace_host::user_id()) {
        Ok(true) => remove_or_warn(dir),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        _ => eprintln!(
            "airspace: warning: skipped {}: not a job temp folder of this user",
            dir.display()
        ),
    }
}

/// Never an engine error: that stops the daemon, and every request on the host with it.
fn remove_or_warn(dir: &Path) {
    if let Err(error) = remove_job_tree(dir) {
        eprintln!(
            "airspace: warning: could not remove {}: {error}",
            dir.display()
        );
    }
}

/// Jobs leave read-only directories behind: Go writes its module cache that way.
fn remove_job_tree(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            make_writable(dir);
            fs::remove_dir_all(dir)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Changes directories only, and never through a link, so nothing outside `dir` is touched.
fn make_writable(dir: &Path) {
    let Ok(found) = fs::symlink_metadata(dir) else {
        return;
    };
    if !found.is_dir() {
        return;
    }
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(found.mode() | 0o700));
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            make_writable(&entry.path());
        }
    }
}

fn is_private_dir(dir: &Path) -> io::Result<bool> {
    let found = fs::symlink_metadata(dir)?;
    Ok(found.is_dir() && found.uid() == airspace_host::user_id() && found.mode() & 0o777 == 0o700)
}

fn fnv1a(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0x811c_9dc5, |hash, byte| {
        (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
    })
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    private_dir(parent)?;
    let mut temporary;
    let mut file = loop {
        let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        temporary = parent.join(format!(".airspace-{}-{seq}.tmp", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
        {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            result => break result?,
        }
    };
    let result = file
        .write_all(data)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result?;
    File::open(parent)?.sync_all()
}

impl Engine {
    pub(crate) fn poll_jobs(&mut self) -> Result<(), EngineError> {
        let ids: Vec<_> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.running.is_some())
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.poll_job(&id)?;
        }
        self.refresh_start_charges();
        self.note_request_use();
        Ok(())
    }

    /// Reads only the processor time of running jobs. The host's busy time read at the same moment
    /// holds it, and a job's older figure would have the difference charged a second time.
    pub(crate) fn refresh_job_cpu(&mut self) {
        let window_ms = millis(self.deps.config.cpu.window);
        let running = self.jobs.values().filter_map(|job| job.running.as_ref());
        let sessions = running
            .filter(|running| running.leaf.is_none())
            .map(|running| running.pid)
            .collect();
        let sessions = self.deps.host.sessions_cpu(&sessions).unwrap_or_default();
        for job in self.jobs.values_mut() {
            let Some(running) = job.running.as_mut() else {
                continue;
            };
            let counter = match (&running.leaf, &self.deps.cgroups) {
                (Some(leaf), Some(groups)) => {
                    groups.usage(leaf).ok().map(|usage| usage.cpu_usage_usec)
                }
                (Some(_), None) => None,
                (None, _) => sessions.get(&running.pid).copied(),
            };
            if let Some(counter) = counter {
                let seen = &mut running.watch.cpu.seen;
                seen.refresh(self.time.ms, window_ms, counter);
            }
        }
        self.refresh_start_charges();
    }

    fn note_request_use(&mut self) {
        let mut together = BTreeMap::<&RequestId, (f64, u64)>::new();
        for job in self.jobs.values() {
            if let Some(running) = &job.running {
                let (cpu, memory) = together.entry(&job.spec.request).or_default();
                *cpu += running.watch.cpu.seen.at(self.time.ms).0.unwrap_or(0.0);
                *memory = memory.saturating_add(running.resident);
            }
        }
        for (id, (cpu, memory)) in together {
            let peak = &mut self.requests.get_mut(id).unwrap().use_peak;
            *peak = (peak.0.max(cpu), peak.1.max(memory));
        }
    }

    pub(crate) fn record_gate_use(&self, id: &RequestId) {
        let request = &self.requests[id];
        let jobs = self.jobs.values().filter(|job| job.spec.request == *id);
        let used: Vec<_> = jobs.filter_map(|job| self.job_use(job)).collect();
        if used.is_empty() {
            return;
        }
        let (cpu_peak, memory_peak) = used.iter().fold(request.use_peak, |peak, job| {
            (peak.0.max(job.cpu_peak), peak.1.max(job.memory_peak))
        });
        let summary = UseSummary {
            cpu_seconds: used.iter().map(|job| job.cpu_seconds).sum(),
            cpu_peak,
            cpu_limit: request.limits.amounts.cpu,
            memory_peak,
            waited_ms: request.wait_ms,
        };
        write_use(&request_use_path(&self.run_dir(id)), &summary);
    }

    pub(crate) fn poll_completed_jobs(
        &mut self,
        request: &airspace_model::RequestId,
    ) -> Result<(), EngineError> {
        let running: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.spec.request == *request && job.running.is_some())
            .map(|job| job.spec.id.clone())
            .collect();
        for id in running {
            let process = self.jobs[&id].running.as_ref().unwrap();
            if self.deps.spawner.read_exit(&process.exit)?.is_some() {
                self.poll_job(&id)?;
            }
        }
        Ok(())
    }

    fn poll_job(&mut self, id: &JobId) -> Result<(), EngineError> {
        let mut running = self.jobs.get_mut(id).unwrap().running.take().unwrap();
        let poll = self.poll_process(id, &mut running);
        self.jobs.get_mut(id).unwrap().running = Some(running);
        match poll? {
            ProcessState::Running => Ok(()),
            ProcessState::Finished(Some(exit)) if self.never_ran(id, &exit) => {
                self.requeue_unplaced(id)
            }
            ProcessState::Finished(exit) => self.finish_process(id, exit.as_ref(), None),
        }
    }

    /// Whether this record means the job has to be started again rather than finished.
    pub(crate) fn never_ran(&self, id: &JobId, exit: &ExitRecord) -> bool {
        let job = &self.jobs[id];
        exit.not_launched
            && job.running.as_ref().is_some_and(|run| run.stop.is_none())
            && self.requests[&job.spec.request].cancellation.is_none()
    }

    pub(crate) fn requeue_unplaced(&mut self, id: &JobId) -> Result<(), EngineError> {
        let job = &self.jobs[id];
        let request = job.spec.request.clone();
        self.requeue_launch(id, "its group refused the command".into())?;
        self.fail_unlaunchable_jobs(&request)
    }

    /// Follows a process by its exit record, then its shim, then its group.
    pub(crate) fn process_state(&self, running: &mut Running) -> Result<ProcessState, EngineError> {
        if let Some(exit) = self.deps.spawner.read_exit(&running.exit)? {
            return Ok(ProcessState::Finished(Some(exit)));
        }
        if self.same_process(running)? {
            return Ok(ProcessState::Running);
        }
        // The shim can write its record and end between the two checks above.
        if let Some(exit) = self.deps.spawner.read_exit(&running.exit)? {
            return Ok(ProcessState::Finished(Some(exit)));
        }
        if running.token.boot_id != self.boot_id {
            running.watch.emptied = true;
        }
        if running.watch.emptied {
            return Ok(ProcessState::Finished(None));
        }
        let Some((leaf, groups)) = running.leaf.as_ref().zip(self.deps.cgroups.as_ref()) else {
            return Ok(ProcessState::Finished(None));
        };
        if groups.leaf_populated(leaf) == Some(false) {
            running.watch.emptied = true;
            return Ok(ProcessState::Finished(None));
        }
        if !running.watch.shim_lost {
            running.watch.shim_lost = true;
            // An earlier stop went to the session, which cannot be verified without its shim.
            if let Some(stop) = &mut running.stop {
                stop.killed = false;
            }
        }
        Ok(ProcessState::Running)
    }

    fn poll_process(
        &mut self,
        id: &JobId,
        running: &mut Running,
    ) -> Result<ProcessState, EngineError> {
        if running.adopted && running.watch.cpu.counter.is_none() {
            running.watch.cpu.charge =
                self.jobs[id].start_charge(millis(self.deps.config.cpu.start_charge));
        }
        if let Some(sample) = self.observe_process(running)? {
            self.memory.observe(id, sample, self.time.ms);
            self.prefer_outgrown(id, running);
        }
        let state = self.process_state(running)?;
        if matches!(state, ProcessState::Finished(_)) {
            self.recount_ooms(running)?;
            return Ok(state);
        }
        if let Some(clock) = &mut self.jobs.get_mut(id).unwrap().clock {
            clock.seen_running();
        }
        let job = &self.jobs[id];
        let timeout = job
            .shard
            .as_ref()
            .zip(job.clock.as_ref())
            .is_some_and(|(shard, clock)| clock.counted >= shard.timeout);
        if timeout && running.stop.is_none() {
            self.signal_stop(running, StopReason::Timeout)?;
        }
        self.escalate(running)?;
        Ok(ProcessState::Running)
    }

    fn prefer_outgrown(&self, id: &JobId, running: &mut Running) {
        if running.watch.rank == OomRank::BeforeOtherJobs {
            return;
        }
        let Some((leaf, groups)) = running.leaf.as_ref().zip(self.deps.cgroups.as_ref()) else {
            return;
        };
        let job = &self.jobs[id];
        let learned = || self.recorded_peaks(job).iter().max().copied();
        let Some(expected) = job.spec.mem_bytes.or_else(learned) else {
            return;
        };
        if running.resident > expected && groups.prefer_for_oom(leaf, OUTGROWN_OOM_SCORE).is_ok() {
            running.watch.rank = OomRank::BeforeOtherJobs;
        }
    }

    /// The kernel can count the kill that ended a command after the reading before its exit record.
    fn recount_ooms(&self, running: &mut Running) -> Result<(), EngineError> {
        if running.leaf.is_some() {
            self.observe_process(running)?;
        }
        Ok(())
    }

    /// Reads what a job's group counted while no daemon polled it. Returns the result to report for
    /// a limited run that has no exit record and whose group cannot be read.
    pub(crate) fn read_unwatched_group(&mut self, id: &JobId) -> Option<(Outcome, i32, String)> {
        let running = self.jobs.get_mut(id)?.running.as_mut()?;
        let usage = running
            .leaf
            .as_ref()
            .zip(self.deps.cgroups.as_ref())
            .and_then(|(leaf, groups)| groups.usage(leaf).ok());
        if let Some(usage) = usage {
            running.record_memory(&usage);
            running.watch.cpu.count(Some(usage.cpu_usage_usec));
            return None;
        }
        let job = &self.jobs[id];
        let limit = if let Some((stated, cap)) = stated_limit(job) {
            format!(
                "its memory limit was {} ({})",
                readable_size(cap),
                self.stated_as(job, stated)
            )
        } else {
            let (_, cap) = ceiling_limit(job)?;
            format!(
                "its memory ceiling, for a job that states no size, was {}",
                readable_size(cap)
            )
        };
        // A step keeps the lost-shard handling; failing it here would report a test failure.
        if job.shard.is_some() {
            return None;
        }
        let detail = format!(
            "{LOST_REASON} the daemon was down when this run ended and its cgroup cannot be read; \
             {limit}"
        );
        Some((Outcome::Error, 70, detail))
    }

    fn stated_as(&self, job: &Job, stated: u64) -> String {
        let by_limit = self.requests[&job.spec.request].limits.amounts.memory == Some(stated);
        let option = if by_limit { "limit" } else { "--mem" };
        format!("stated {option} {}", readable_size(stated))
    }

    fn hit_shared_limit(&self, job: &Job) -> Option<u64> {
        let shared = self.requests[&job.spec.request].limits.amounts.memory?;
        let running = job.running.as_ref()?;
        if job.shard.is_none() || running.oom_kills == 0 || running.limit_ooms != 0 {
            return None;
        }
        // A leaf counts machine-wide kills too. Only charge a shared limit near the same
        // kernel charge-batch margin used by short_of_limit.
        let together = self
            .jobs
            .values()
            .filter(|other| other.spec.request == job.spec.request && other.spec.id != job.spec.id)
            .filter_map(|other| other.running.as_ref())
            .filter(|other| !other.watch.stale)
            .fold(running.watch.memory_before_kill, |sum, other| {
                sum.saturating_add(other.watch.memory_before_kill)
            });
        (together >= shared - shared / 64).then_some(shared)
    }

    fn kill_reason(&self, job: &Job) -> String {
        if let Some(shared) = self.hit_shared_limit(job) {
            format!(
                "{LIMIT_REASON} the kernel killed this step for memory below any limit of its own; \
                 the jobs of its request may use {} together ({}), and either they reached that or \
                 the machine ran out",
                spaced_size(shared),
                self.requests[&job.spec.request].limits.memory_rule()
            )
        } else if let Some((stated, cap)) = step_limit(job) {
            step_kill_reason(job, stated, cap)
        } else if let Some((stated, cap)) = stated_limit(job) {
            self.stated_kill_reason(job, stated, cap)
        } else if let Some((configured, cap)) = ceiling_limit(job) {
            self.ceiling_kill_reason(job, configured, cap)
        } else {
            estimate_kill_reason(job)
        }
    }

    fn ceiling_kill_reason(&self, job: &Job, configured: u64, cap: u64) -> String {
        let ceiling = readable_size(cap);
        if let Some(reason) = short_of_limit(job, cap, &format!("ceiling of {ceiling}")) {
            return reason;
        }
        let what = job_noun(job);
        let peak = job.running.as_ref().map_or(0, |run| run.peak);
        let peaked = if peak > 0 {
            format!(
                "; its memory peaked at {}, swap not counted",
                readable_size(peak)
            )
        } else {
            String::new()
        };
        let swap = readable_size(CEILING_SWAP);
        let cut = cap < configured;
        let most = if cut {
            ", the most this machine allows,"
        } else {
            ""
        };
        let advice = if cut {
            String::new()
        } else if let Some(shard) = &job.shard {
            let effect = if self.deps.config.memory.mode == MemoryMode::Enforce {
                "limits that step by its memory estimate instead"
            } else {
                "leaves that step with no memory limit"
            };
            format!(
                "; to allow more, set `mem` under [steps.{}] in airspace.toml, which {effect}",
                shard.step
            )
        } else {
            // A stated size gets no swap, so it has to cover what the swap held too.
            format!(
                "; to allow more, run it again with --mem SIZE of at least {}",
                readable_size(cap.saturating_add(CEILING_SWAP))
            )
        };
        format!(
            "{LIMIT_REASON} the kernel killed this {what} for memory; it states no size, so its \
             ceiling was {ceiling}{most} plus {swap} of swap{peaked}{advice}"
        )
    }

    fn stated_kill_reason(&self, job: &Job, stated: u64, cap: u64) -> String {
        let sizes = format!("{} ({})", readable_size(cap), self.stated_as(job, stated));
        if let Some(reason) = short_of_limit(job, cap, &format!("limit of {sizes}")) {
            return reason;
        }
        let mut estimate = self.job_estimate(job);
        estimate.bytes = stated;
        let with_full_margin = cap_for(&estimate, &self.deps.config.memory, u64::MAX, 0);
        let advice = if cap < with_full_margin {
            ", the most this machine allows"
        } else {
            "; to allow more, run it again with a larger --mem SIZE"
        };
        format!(
            "{LIMIT_REASON} the kernel killed this run for memory; its limit was \
             {sizes}{advice}"
        )
    }

    pub(crate) fn retire_leaf(&mut self, leaf: String) {
        self.retired_leaves.insert(leaf);
    }

    /// Removes a leaf that no command entered.
    fn discard_leaf(&mut self, leaf: String) {
        if let Some(groups) = &self.deps.cgroups
            && groups.remove(&leaf).is_err()
        {
            self.retire_leaf(leaf);
        }
    }

    pub(crate) fn collect_retired_leaves(&mut self) {
        let Some(groups) = &self.deps.cgroups else {
            return;
        };
        self.retired_leaves
            .retain(|leaf| match groups.remove(leaf) {
                Ok(()) => false,
                Err(HostError::NoHolder(_)) => true,
                Err(HostError::Io { source, .. })
                    if matches!(
                        source.kind(),
                        io::ErrorKind::ResourceBusy | io::ErrorKind::DirectoryNotEmpty
                    ) =>
                {
                    true
                }
                Err(HostError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                    false
                }
                Err(error) => {
                    eprintln!("airspace: warning: a finished job's group stays: {error}");
                    false
                }
            });
    }

    fn observe_process(&self, running: &mut Running) -> Result<Option<Usage>, EngineError> {
        let reading = if let Some(leaf) = &running.leaf {
            let groups = self.deps.cgroups.as_ref();
            groups
                .and_then(|groups| groups.usage(leaf).ok())
                .map(|usage| {
                    let sample = Usage::Leaf {
                        anon: usage.anon,
                        shmem: usage.shmem,
                    };
                    (usage, sample)
                })
        } else if self.same_process(running)? {
            let usage = self.deps.host.session_usage(running.pid).ok();
            usage.map(|usage| {
                let rss = usage.rss_bytes;
                let group = CgroupUsage {
                    cpu_usage_usec: usage.cpu_usec,
                    memory_current: rss,
                    ..CgroupUsage::default()
                };
                (group, Usage::Session { rss })
            })
        } else {
            None
        };
        running.watch.stale = reading.is_none();
        running.watch.cpu.read(
            self.time.ms,
            millis(self.deps.config.cpu.window),
            reading.as_ref().map(|(group, ..)| group.cpu_usage_usec),
            elapsed(running.started, self.time.wall),
        );
        let Some((group, usage)) = reading else {
            return Ok(None);
        };
        running.record_memory(&group);
        running.resident = usage.resident();
        Ok(Some(usage))
    }

    pub(crate) fn same_process(&self, running: &Running) -> Result<bool, EngineError> {
        Ok(running.token.boot_id == self.boot_id
            && self.deps.host.start_token(running.pid)?.as_ref() == Some(&running.token))
    }

    pub(crate) fn stop_job(&mut self, id: &JobId, reason: StopReason) -> Result<(), EngineError> {
        let mut running = self.jobs.get_mut(id).unwrap().running.take();
        if let Some(process) = &mut running {
            let result = self.signal_stop(process, reason);
            self.jobs.get_mut(id).unwrap().running = running;
            result?;
        } else {
            let mut hooks = std::mem::take(&mut self.hooks);
            let mut stopped = None;
            for hook in &mut hooks {
                if matches!(&hook.action, HookAction::Setup { job, .. } if job == id) {
                    let result = self.signal_stop(&mut hook.running, reason);
                    stopped = Some(stopped.unwrap_or(Ok(())).and(result));
                }
            }
            self.hooks = hooks;
            if let Some(result) = stopped {
                return result;
            }
            let (outcome, code) = stop_outcome(reason);
            if reason == StopReason::NotAttached {
                self.record_wait(id, &WaitReason::NotAttached, None, 1, 1, None)?;
            }
            self.finish_process(id, None, Some((outcome, code, stop_detail(reason).into())))?;
        }
        Ok(())
    }

    fn signal_stop(&self, running: &mut Running, reason: StopReason) -> Result<(), EngineError> {
        if running.stop.is_some() {
            return Ok(());
        }
        // Written first, or a later daemon takes a stopped command for one that ended by itself; a
        // failed write must not leave it running. Other reasons are in `cancel.json` by now.
        if matches!(
            reason,
            StopReason::Pressure | StopReason::Timeout | StopReason::Grow
        ) && let Err(error) = airspace_store::record_bytes(&reason)
            .map_err(EngineError::from)
            .and_then(|bytes| {
                Ok(atomic_write(
                    &running.exit.with_extension(STOP_REASON),
                    &bytes,
                )?)
            })
        {
            eprintln!("airspace: warning: a restart will not know why a job was stopped: {error}");
        }
        let shim_lost = running.watch.shim_lost;
        let killed = (shim_lost || !running.advisory) && self.kill_leaf(running);
        if !killed && !shim_lost {
            // A shell can trap TERM and exit successfully while its children ignore the signal.
            let _ = File::create_new(airspace_host::stop_marker(&running.exit));
            self.signal_owned_session(running, Signal::TERM)?;
        }
        running.stop = Some(Stop {
            reason,
            since: self.time.ms,
            killed,
        });
        Ok(())
    }

    /// False when the job has no group that this daemon can write to.
    fn kill_leaf(&self, running: &Running) -> bool {
        let group = running.leaf.as_ref().zip(self.deps.cgroups.as_ref());
        group.is_some_and(|(leaf, groups)| groups.kill(leaf).is_ok())
    }

    fn escalate(&self, running: &mut Running) -> Result<(), EngineError> {
        let Some(stop) = running.stop else {
            return Ok(());
        };
        if stop.killed {
            // The command enters the group after the shim starts, so a kill can find it empty.
            if !running.advisory
                && !running.watch.shim_lost
                && let Some((leaf, groups)) = running.leaf.as_ref().zip(self.deps.cgroups.as_ref())
                && groups.leaf_populated(leaf) != Some(false)
            {
                let _ = groups.kill(leaf);
            }
            return Ok(());
        }
        let grace = millis(self.deps.config.stop.grace);
        let killed = if running.watch.shim_lost {
            self.kill_leaf(running)
        } else {
            self.time.ms.saturating_sub(stop.since) >= grace
                && self.signal_owned_session(running, Signal::KILL)?
        };
        running.stop = Some(Stop { killed, ..stop });
        Ok(())
    }

    /// False when the signal was not delivered to the session.
    fn signal_owned_session(&self, running: &Running, signal: Signal) -> Result<bool, EngineError> {
        if !self.same_process(running)? {
            return Ok(false);
        }
        // Advisory enforcement accepts the brief risk of group ID reuse between the host's session listing and signal.
        if let Err(error) = self.deps.spawner.signal_session(running.pid, signal) {
            eprintln!("airspace: warning: could not stop a job: {error}");
            return Ok(false);
        }
        Ok(true)
    }

    pub(crate) fn finish_process(
        &mut self,
        id: &JobId,
        exit: Option<&ExitRecord>,
        failure: Option<(Outcome, i32, String)>,
    ) -> Result<(), EngineError> {
        let started = Instant::now();
        self.report_left_processes(id);
        self.note_grow_end(id, exit);
        let mut cleanup_took = started.elapsed();
        self.settle_clocks();
        let finished_at = exit.map_or(self.time.wall, |exit| exit.ended_at);
        if let Some(clock) = &mut self.jobs.get_mut(id).unwrap().clock {
            clock.end(elapsed(finished_at, self.time.wall));
        }
        let spent = self.time_spent(id);
        let job = &self.jobs[id];
        let running = job.running.as_ref();
        let leaf = running.and_then(|run| run.leaf.clone());
        let stop = running.and_then(|run| run.stop).map(|stop| stop.reason);
        let mut peak = running.map_or(0, |run| run.peak);
        let duration = job
            .started
            .map_or(0, |started| elapsed(started, finished_at));
        if let Some(exit) = exit.filter(|_| leaf.is_none()) {
            peak = peak.max(exit.max_rss_kib.saturating_mul(1024));
        }
        let records_from = Instant::now();
        let used = self.note_use(job, peak, duration);
        let (outcome, code, shard_outcome, reason) = self.classify_job(job, stop, exit, failure);
        let told = recorded_reason(job, outcome, &shard_outcome, reason.as_deref(), exit);
        let changes = spent.job.as_ref().map(|job| job.changes.as_slice());
        let note = changes
            .filter(|_| outcome == Outcome::Failed)
            .and_then(profile_note);
        let requeue = job
            .shard
            .as_ref()
            .and_then(|_| requeue_reason(&shard_outcome, reason.as_deref()))
            .map(str::to_owned);
        self.append(LedgerRecord::JobFinished {
            reason: told.clone(),
            ts: finished_at,
            job: id.clone(),
            outcome,
            exit_code: code,
            duration_ms: duration,
            peak_bytes: peak,
            requeue: requeue.clone(),
            spent: Some(spent),
        })?;
        if let Some(reason) = requeue {
            self.append(LedgerRecord::JobRequeued {
                ts: finished_at,
                job: id.clone(),
                reason,
            })?;
        }
        let request_id = self.jobs[id].spec.request.clone();
        self.leave_wait(id)?;
        let records_took = records_from.elapsed();
        let cleanup_from = Instant::now();
        self.scheduler.remove(id);
        self.scheduler.on_finished(id);
        self.memory.release(id);
        self.memory.pressure_mut().victim_exited(id);
        if let Some(leaf) = leaf {
            self.retire_leaf(leaf);
        }

        let mut job = self.jobs.remove(id).unwrap();
        self.release_finished(&mut job)?;
        job.used = used;
        job.finished = Some(Finished {
            reason: told,
            at: finished_at,
            code,
            outcome,
            duration,
            peak,
            profile_note: note.clone(),
        });
        let launch = self.delete_job_tmpdir(&job);
        cleanup_took += cleanup_from.elapsed();
        if job.shard.is_some() {
            self.raise_prior(&mut job, &shard_outcome);
        }
        self.jobs.insert(id.clone(), job);
        let gate_from = Instant::now();
        self.remove_gate_folder(&request_id);
        let gate_took = gate_from.elapsed();
        if exit.is_some()
            && stop.is_none()
            && outcome != Outcome::Error
            && !matches!(shard_outcome, ShardOutcome::Interrupted { .. })
        {
            self.learn_or_read_report(id, &request_id, launch);
        }
        let reason = joined(reason, note.as_deref());
        let dispatched = self.dispatch_finish(id, &request_id, shard_outcome, reason);
        log_slow_finish(
            id,
            started.elapsed(),
            [records_took, cleanup_took, gate_took],
        );
        dispatched
    }

    fn release_finished(&mut self, job: &mut Job) -> Result<(), EngineError> {
        for client in &mut self.requests.get_mut(&job.spec.request).unwrap().clients {
            client.finish();
        }
        self.release_instances(job)?;
        if let Some(running) = job.running.take() {
            let ended = EndedJob::new(running.watch.cpu.seen, running.leaf, running.pid);
            self.sampler.job_ended(ended);
        }
        job.reservation = None;
        Ok(())
    }

    /// A daemon that died after a job ended may not have got to its folder.
    pub(crate) fn delete_left_tmpdirs(&mut self) {
        let ended = self.jobs.values().filter(|job| job.finished.is_some());
        let left: Vec<PathBuf> = ended
            .filter_map(|job| self.launch_record(job)?.tmpdir)
            .filter(|dir| fs::symlink_metadata(dir).is_ok())
            .collect();
        for dir in left {
            self.deletions.delete(&dir);
        }
    }

    /// Hands the recorded folder to the deletion thread; one with no record is removed here.
    fn delete_job_tmpdir(&mut self, job: &Job) -> Option<LaunchRecord> {
        let recorded = self.launch_record(job);
        match recorded
            .as_ref()
            .and_then(|record| record.tmpdir.as_deref())
        {
            Some(tmp) => self.deletions.delete(tmp),
            None => self.remove_unrecorded_tmpdir(&job.spec.id),
        }
        recorded
    }

    fn learn_or_read_report(
        &mut self,
        id: &JobId,
        request: &airspace_model::RequestId,
        launch: Option<LaunchRecord>,
    ) {
        if let Some(report) = self.job_report(id, launch) {
            self.reports.submit(report, id.clone());
            self.requests.get_mut(request).unwrap().pending_reports += 1;
        } else {
            self.learn_job(id, &ReportTimes::new());
        }
    }

    /// Gives a shard killed at the limit of its estimate a higher one for its next attempt.
    pub(crate) fn raise_prior(&self, job: &mut Job, outcome: &ShardOutcome) {
        let ShardOutcome::Interrupted {
            kind: InterruptKind::MemoryCap,
            ..
        } = outcome
        else {
            return;
        };
        let stated = step_limit(job).map(|(_, cap)| cap);
        let raised = retry_estimate(
            // Raising from the ceiling would reserve more than any job under it can use.
            job.cap
                .filter(|_| job.ceiling.is_none())
                .unwrap_or_default(),
            job.finished.as_ref().map_or(0, |finished| finished.peak),
            &self.deps.config.memory,
        );
        job.retry_prior = Some(stated.map_or(raised, |limit| raised.min(limit)));
    }

    fn release_instances(&mut self, job: &mut Job) -> Result<(), EngineError> {
        for instance in std::mem::take(&mut job.instances) {
            let before = self.pools.records();
            let teardown = self.pools.release(&instance, true, self.time.ms);
            self.close_dropped(before)?;
            if let Some(teardown) = teardown {
                self.start_teardown(teardown)?;
            }
        }
        Ok(())
    }

    fn dispatch_finish(
        &mut self,
        id: &JobId,
        request_id: &airspace_model::RequestId,
        shard_outcome: ShardOutcome,
        reason: Option<String>,
    ) -> Result<(), EngineError> {
        let finished = self.jobs[id].finished.as_ref().unwrap();
        let (outcome, code, duration, peak) = (
            finished.outcome,
            finished.code,
            finished.duration,
            finished.peak,
        );
        if self.jobs[id].shard.is_some() {
            let state = if outcome == Outcome::Passed {
                ShardState::Passed
            } else if matches!(
                outcome,
                Outcome::Preempted | Outcome::ResourceInterrupted | Outcome::Error
            ) {
                ShardState::Interrupted
            } else {
                ShardState::Failed
            };
            self.shard_event(id, state, Some(duration), Some(code), reason);
            let shard_id = self.jobs[id].shard.as_ref().unwrap().id;
            if !self.jobs[id].beside.is_empty() {
                let gate = self.requests.get_mut(request_id).unwrap().gate.as_mut();
                gate.unwrap().run.mark_overlapped(shard_id);
            }
            self.on_shard_result(request_id, shard_id, shard_outcome)?;
        } else {
            if outcome == Outcome::Preempted {
                self.emit(
                    request_id,
                    airspace_proto::Response::Preempted {
                        id: request_id.to_string(),
                        reason: "pressure".into(),
                    },
                );
            }
            let mut result = self.run_result(request_id, outcome, code, duration, peak);
            result.reason = finished.told();

            self.finish_request(request_id, RequestResult::Run(result))?;
        }
        Ok(())
    }

    fn classify_job(
        &self,
        job: &Job,
        stop: Option<StopReason>,
        exit: Option<&ExitRecord>,
        failure: Option<(Outcome, i32, String)>,
    ) -> (Outcome, i32, ShardOutcome, Option<String>) {
        // Killing the session is as much proof as an exit record. Without either, or an empty
        // group, a stopped shard would run a second time beside what is left of the first.
        let unproven = job.shard.is_some()
            && exit.is_none()
            && job
                .running
                .as_ref()
                .is_some_and(|run| !run.watch.emptied && !run.stop.is_some_and(|stop| stop.killed));
        let stop = stop.or(self.requests[&job.spec.request].cancellation);
        if let Some(reason) = stop.filter(|reason| {
            !unproven
                || !matches!(
                    reason,
                    StopReason::Pressure | StopReason::Timeout | StopReason::Grow
                )
        }) {
            let (outcome, code) = stop_outcome(reason);
            let shard = match reason {
                StopReason::Pressure => ShardOutcome::Stopped,
                StopReason::Timeout => ShardOutcome::TimedOut,
                StopReason::Grow => ShardOutcome::Restarted,
                _ => ShardOutcome::Cancelled,
            };
            return (outcome, code, shard, Some(stop_detail(reason).into()));
        }
        if let Some((outcome, code, detail)) = failure {
            let shard = if outcome == Outcome::ResourceInterrupted {
                ShardOutcome::Interrupted {
                    kind: if inputs_lost(&detail) {
                        InterruptKind::Environment
                    } else {
                        InterruptKind::Setup
                    },
                    detail: detail.clone(),
                }
            } else {
                ShardOutcome::Failed(code)
            };
            return (outcome, code, shard, Some(detail));
        }
        // A group without a limit counts kills the job did not ask for. A stated limit or a ceiling
        // kills the whole group with SIGKILL, so a command that ended otherwise outlived that kill.
        let by_request = self.hit_shared_limit(job).is_some();
        let ended_itself = exit.is_some_and(|exit| {
            job.cap.is_none() && !by_request
                || (limited(job) || by_request) && exit.signal != Some(Signal::KILL.as_raw())
        });
        if let Some(running) = job
            .running
            .as_ref()
            .filter(|running| running.oom_kills > 0 && !ended_itself && !unproven)
        {
            let reason = self.kill_reason(job);
            let retry = retry_allowed(
                u32::from(job.shard.as_ref().is_some_and(|shard| shard.raise_memory)),
                &self.deps.config.memory,
            );
            let kept = ceiling_limit(job).is_some() || step_limit(job).is_some();
            let kind = if by_request || kept && running.limit_ooms > 0 {
                InterruptKind::MemoryCeiling
            } else if retry || job.shard.as_ref().is_some_and(|shard| shard.raise_memory) {
                InterruptKind::MemoryCap
            } else {
                InterruptKind::Setup
            };
            let shard = ShardOutcome::Interrupted {
                kind,
                detail: reason.clone(),
            };
            return (Outcome::ResourceInterrupted, 71, shard, Some(reason));
        }
        let Some(exit) = exit else {
            let kind = if unproven {
                InterruptKind::LostUnproven
            } else {
                InterruptKind::Lost
            };
            return (Outcome::Error, 70, lost(kind), Some(LOST.into()));
        };
        let code = exit
            .exit_code
            .or_else(|| exit.signal.map(|signal| 128_i32.saturating_add(signal)))
            .unwrap_or(70);
        if let Some(reason) = &exit.launch_error
            && job.spec.kind == JobKind::Run
        {
            return (
                Outcome::Error,
                code,
                ShardOutcome::Failed(code),
                Some(reason.clone()),
            );
        }
        if code == 0 {
            (Outcome::Passed, 0, ShardOutcome::Passed, None)
        } else {
            (Outcome::Failed, code, ShardOutcome::Failed(code), None)
        }
    }

    fn job_report(&mut self, id: &JobId, launch: Option<LaunchRecord>) -> Option<Report> {
        let job = &self.jobs[id];
        let shard = job.shard.as_ref()?;
        let Some(path) = launch.and_then(|record| record.report) else {
            if self.requests[&job.spec.request]
                .timing
                .reports
                .contains_key(&shard.step)
            {
                self.report_warning(id, "report path unavailable");
            }
            return None;
        };
        Some(Report {
            root: job.spec.repo.clone()?,
            dir: shard.dir.clone(),
            path,
            started: job.started?,
            units: shard.units.clone(),
        })
    }

    pub(crate) fn poll_reports(&mut self) -> Result<(), EngineError> {
        use std::sync::mpsc::TryRecvError;

        while let Some(pending) = self.reports.pending.front() {
            let result = match pending.result.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => Err("report worker unavailable"),
            };
            let pending = self.reports.pending.pop_front().unwrap();
            let id = pending.job;
            let request = self.jobs[&id].spec.request.clone();
            let times = result.unwrap_or_else(|why| {
                self.report_warning(&id, why);
                ReportTimes::new()
            });
            self.learn_job(&id, &times);
            let state = self.requests.get_mut(&request).unwrap();
            state.pending_reports -= 1;
            if state.pending_reports == 0 && state.result.is_none() {
                if let Some((outcome, code)) = state.deferred_verdict.take() {
                    self.finish_gate(&request, outcome, code)?;
                } else {
                    self.dispatch_shards(&request)?;
                }
            }
        }
        Ok(())
    }

    fn report_warning(&mut self, id: &JobId, why: &str) {
        let spec = &self.jobs[id].spec;
        let row = airspace_proto::WaitRecord {
            ts: self.time.wall.to_string(),
            event: airspace_proto::WaitEvent::Leave,
            id: spec.request.to_string(),
            job: id.to_string(),
            kind: airspace_proto::JobKind::Shard,
            repo: spec.repo_name.clone(),
            gate: spec.gate.clone(),
            step: spec.step.clone(),
            shard: spec.shard,
            reason: "report".into(),
            detail: format!("{why}, using the shard's wall time"),
            position: 0,
            queue_depth: 0,
            busy_threads: self.snapshot.cpu_busy.values().sum(),
            threads: self.facts.threads,
            mem_available: self.snapshot.mem_available,
            mode: self.controls.active.name.clone(),
            waited_ms: None,
        };
        if let Err(error) = self.waits_log.append(&row) {
            eprintln!("airspace: could not log report warning: {error}");
        }
        self.waits
            .entry(spec.request.clone())
            .or_default()
            .push(row);
    }

    fn learn_job(&mut self, id: &JobId, times: &ReportTimes) {
        let job = &self.jobs[id];
        let repo = &self.requests[&job.spec.request].timing.key;
        let finished = job.finished.as_ref().unwrap();
        let measured = finished.peak > 0;
        if measured {
            let (class, fingerprint) = estimate_key(job, repo);
            self.estimates
                .record_peak(&class, fingerprint, finished.peak);
            self.estimate_writer.dirty = true;
        }
        self.learn_durations(id, times);
        if measured {
            let waiting: Vec<_> = self
                .scheduler
                .queued()
                .map(|spec| spec.id.clone())
                .collect();
            for waiting in waiting {
                self.weigh_waiting(&waiting);
            }
        }
    }

    fn learn_durations(&mut self, id: &JobId, times: &ReportTimes) {
        let job = &self.jobs[id];
        let repo = &self.requests[&job.spec.request].timing.key;
        let finished = job.finished.as_ref().unwrap();
        let Some(shard) = &job.shard else { return };
        if shard.units.is_empty() {
            return;
        }
        let duration = finished.duration;
        let remaining = times
            .values()
            .fold(duration, |left, &time| left.saturating_sub(millis(time)));
        let mut planned = 0_u128;
        let mut count = 0;
        for unit in &shard.units {
            if !times.contains_key(unit) {
                planned += u128::from(self.planned_ms(job, shard, unit));
                count += 1;
            }
        }
        for unit in &shard.units {
            let exact = times
                .get(unit)
                .copied()
                .map(millis)
                .or_else(|| (shard.units.len() == 1).then_some(duration));
            if let Some(ms) = exact {
                self.estimates.record_exact(repo, &shard.step, unit, ms);
            } else {
                let weight = u128::from(self.planned_ms(job, shard, unit));
                let unit_ms = match (u128::from(remaining) * weight).checked_div(planned) {
                    Some(ms) => u64::try_from(ms).unwrap_or(u64::MAX),
                    None => remaining / count,
                };
                self.estimates
                    .record_unit_duration(repo, &shard.step, unit, unit_ms);
                if times.is_empty() && u128::from(duration) > planned.saturating_mul(2) {
                    self.estimates.mark_alone(repo, &shard.step, unit);
                }
            }
        }
        self.estimate_writer.dirty = true;
    }

    pub(crate) fn poll_relays(&mut self) -> Result<bool, EngineError> {
        let mut progress = false;
        let mut drained = Vec::new();
        for job in self.jobs.values().filter(|job| job.shard.is_none()) {
            let id = &job.spec.request;
            let request = self.requests.get_mut(id).unwrap();
            if request.clients.is_empty() {
                continue;
            }
            let running = job.running.as_ref();
            let path = running.and_then(Running::input_socket);
            let leaf = running.and_then(|running| running.leaf.as_deref());
            let groups = self.deps.cgroups.as_ref();
            let command_entered = || {
                leaf.zip(groups)
                    .is_none_or(|(leaf, groups)| groups.leaf_populated(leaf) != Some(false))
            };
            let input = path.as_deref().map(|path| InputSocket {
                path,
                command_entered: &command_entered,
            });
            let run = RunOf {
                id,
                job: job.spec.id.as_str(),
            };
            progress |= pump_clients(&mut request.clients, run, input.as_ref());
            if request.result.is_some() && request.clients.iter().any(Client::drained) {
                drained.push(id.clone());
            }
        }
        for request in drained {
            self.deliver_result(&request)?;
        }
        Ok(progress)
    }

    /// Waits up to `remaining`, and carries input and output for attached clients meanwhile.
    pub(crate) fn wait(&mut self, remaining: Duration) -> Result<Woken, EngineError> {
        let mut fds = vec![PollFd::new(&self.waker, PollFlags::IN)];
        let mut watched = Vec::new();
        for (id, job) in &self.jobs {
            if let Some(end) = job.running.as_ref().and_then(|run| run.watch.end.as_ref()) {
                watched.push(id.clone());
                fds.push(PollFd::new(end, PollFlags::IN));
            }
        }
        let mut busy = false;
        for job in self.jobs.values().filter(|job| job.shard.is_none()) {
            let running = job.running.as_ref();
            let takes_input = running.is_some_and(|running| running.input_socket().is_some());
            let clients = &self.requests[&job.spec.request].clients;
            busy |= poll_clients(clients, takes_input, &mut fds);
        }
        let timeout = if busy {
            remaining.min(OUTPUT_CHECK)
        } else {
            remaining
        };
        let timeout = Timespec::try_from(timeout).ok();
        match poll(&mut fds, timeout.as_ref()) {
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => return Ok(Woken::Otherwise),
            Err(error) => return Err(io::Error::from(error).into()),
        }
        let ready: Vec<bool> = fds.iter().map(|fd| !fd.revents().is_empty()).collect();
        let (waker, rest) = ready.split_at(1);
        let (ends, clients) = rest.split_at(watched.len());
        if waker[0] {
            self.waker.clear();
        }
        for (id, _) in watched.iter().zip(ends).filter(|(_, ended)| **ended) {
            if let Some(run) = self.jobs.get_mut(id).and_then(|job| job.running.as_mut()) {
                run.watch.end = None;
            }
        }
        if ends.contains(&true) {
            return Ok(Woken::JobEnded);
        }
        if busy && !self.poll_relays()? && clients.contains(&true) {
            // A terminal can report writable while flow control prevents a write.
            std::thread::sleep(remaining.min(Duration::from_millis(1)));
        }
        Ok(Woken::Otherwise)
    }
}

/// The result of a shard whose shim ended without an exit record.
pub(crate) fn lost(kind: InterruptKind) -> ShardOutcome {
    let mut detail = String::from("shim disappeared without an exit record");
    if kind == InterruptKind::LostUnproven {
        detail.push_str("; its command may still run, so it is not started again");
    }
    ShardOutcome::Interrupted { kind, detail }
}

/// What a `JobRequeued` row says of a shard that ended this way, if it gets one.
fn requeue_reason<'a>(outcome: &ShardOutcome, reason: Option<&'a str>) -> Option<&'a str> {
    match outcome {
        ShardOutcome::Stopped => Some(reason.unwrap_or_default()),
        ShardOutcome::Restarted => Some(GROW_RESTART),
        // Programs from before the finish reason told the two apart know only this word.
        ShardOutcome::Interrupted {
            kind: InterruptKind::Lost | InterruptKind::LostUnproven,
            ..
        } => Some(LOST),
        // Programs from before the ceiling replay only this exact word as a step to run again.
        ShardOutcome::Interrupted {
            kind: InterruptKind::MemoryCap,
            ..
        } => Some("memory_cap"),
        _ => None,
    }
}

/// The part of a job's reason that its row in the ledger keeps.
fn recorded_reason(
    job: &Job,
    outcome: Outcome,
    shard_outcome: &ShardOutcome,
    reason: Option<&str>,
    exit: Option<&ExitRecord>,
) -> Option<String> {
    lost_mark(shard_outcome)
        .filter(|_| job.shard.is_some())
        .or_else(|| {
            let cut_short = matches!(
                shard_outcome,
                ShardOutcome::Interrupted { .. } | ShardOutcome::TimedOut
            );
            reason.filter(|r| {
                job.shard.is_some() && cut_short
                    || job.spec.kind == JobKind::Run
                        && outcome == Outcome::Error
                        && exit.is_some_and(|exit| exit.launch_error.is_some())
                    || inputs_lost(r)
                    || r.starts_with(LIMIT_REASON)
                    || r.starts_with(LOST_REASON)
            })
        })
        .map(str::to_owned)
}

fn lost_mark(outcome: &ShardOutcome) -> Option<&'static str> {
    match outcome {
        ShardOutcome::Interrupted {
            kind: InterruptKind::Lost,
            ..
        } => Some(LOST),
        ShardOutcome::Interrupted {
            kind: InterruptKind::LostUnproven,
            ..
        } => Some(LOST_UNPROVEN),
        _ => None,
    }
}

fn stop_outcome(reason: StopReason) -> (Outcome, i32) {
    match reason {
        StopReason::Pressure | StopReason::Grow => (Outcome::Preempted, 76),
        StopReason::Deadline => (Outcome::Deadline, 124),
        StopReason::Timeout => (Outcome::Failed, 124),
        StopReason::Cancelled | StopReason::NotAttached => (Outcome::Cancelled, 130),
    }
}

fn stop_detail(reason: StopReason) -> &'static str {
    match reason {
        StopReason::Pressure => "pressure",
        StopReason::Cancelled => "cancelled",
        StopReason::Deadline => "deadline",
        StopReason::Timeout => TIMEOUT,
        StopReason::NotAttached => "not_attached",
        StopReason::Grow => GROW_RESTART,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::requests::sim_support::{GIB, Sim};
    use airspace_proto::Guard;

    #[test]
    fn checkout_peaks_apply_until_the_repository_has_its_own_sample() {
        let sim = Sim::new(
            "[memory]\nunknown_estimate = '1GiB'\nestimate_margin = '25%'\n",
            None,
        );
        fs::create_dir(sim.repo.join("tests")).unwrap();
        sim.declaration(
            "version = 1\n[steps.unit]\nrun = 'test'\ndir = 'tests'\n[gates]\ndefault = ['unit']\n",
        );
        let mut previous = airspace_store::Estimates::load(&sim.state).unwrap();
        for tool in ["test", "printf"] {
            let class = class_key_for(&[tool.into()], &sim.repo.to_string_lossy());
            previous.record_peak(&class, 1, 4 * GIB);
        }
        previous.save().unwrap();

        let mut engine = sim.open();
        engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        let _run = sim.submit_run(&mut engine, 1, 1);
        assert_eq!(engine.jobs.len(), 2);
        for job in engine.jobs.values() {
            assert_eq!(engine.job_estimate(job).bytes, 5 * GIB);
            let (class, fingerprint) = estimate_key(job, &airspace_decl::repo_key(&sim.repo));
            engine.estimates.record_peak(&class, fingerprint, 2 * GIB);
            assert_eq!(engine.job_estimate(job).bytes, 5 * GIB / 2);
        }
    }

    fn pending_report(sim: &Sim, engine: &mut Engine) -> (RequestId, ReportTask) {
        sim.declaration(
            "version = 1\n[steps.unit]\nrun = 'test {units}'\nunits = ['*.case']\n\
             report = '{{units}}-{shard}-{units}.xml'\n\
             [steps.next]\nrun = 'true'\nneeds = ['unit']\n[gates]\ndefault = ['unit', 'next']\n",
        );
        fs::write(sim.repo.join("kid's {shard}.case"), "").unwrap();
        let (reader, tasks) = std::sync::mpsc::channel();
        engine.reports.reader = Some(reader);
        let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        sim.tick(engine, 1);
        sim.finish(sim.spawner.running()[0], 0);
        sim.tick(engine, 1);
        (id, tasks.try_recv().unwrap())
    }

    #[test]
    fn a_late_report_cannot_dispatch_the_next_step_of_an_abandoned_gate() {
        let sim = Sim::new("", None);
        let mut engine = sim.open();
        let (id, (_, send)) = pending_report(&sim, &mut engine);
        engine.abandon_request(&id, "could not record a start".into());
        assert!(engine.requests[&id].result.is_some());

        send.send(Ok(ReportTimes::new())).unwrap();
        engine.poll_reports().unwrap();
        assert_eq!(engine.requests[&id].pending_reports, 0);
        assert_eq!(engine.jobs.len(), 1);
    }

    #[test]
    fn report_paths_keep_literal_unit_names_while_commands_quote_them() {
        let sim = Sim::new("", None);
        let mut engine = sim.open();
        let (_, (report, _send)) = pending_report(&sim, &mut engine);
        assert_eq!(
            sim.spawner.spawns()[0].command,
            r"test 'kid'\''s {shard}.case'"
        );
        assert_eq!(report.path, Path::new("{units}-1-kid's {shard}.case.xml"));
    }

    #[test]
    fn a_taken_temp_folder_name_is_never_adopted_and_another_is_drawn() {
        for (collisions, made) in [(16, true), (17, false)] {
            let host = Sim::new("", None).host;
            let root = tempfile::tempdir().unwrap();
            let taken = root.path().join("as-taken234");
            fs::create_dir(&taken).unwrap();
            fs::write(taken.join("theirs"), "kept").unwrap();
            fs::set_permissions(&taken, fs::Permissions::from_mode(0o750)).unwrap();
            let mut drawn = 0;
            let result = create_job_tmpdir(&*host, root.path(), || {
                drawn += 1;
                Ok(if drawn <= collisions {
                    "as-taken234"
                } else {
                    "as-free2345"
                }
                .into())
            });
            if made {
                assert_eq!(result.unwrap(), root.path().join("as-free2345"));
            } else {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
                assert!(!root.path().join("as-free2345").exists());
            }
            assert_eq!(drawn, 17);
            assert_eq!(fs::read_to_string(taken.join("theirs")).unwrap(), "kept");
            assert_eq!(fs::metadata(&taken).unwrap().mode() & 0o7777, 0o750);
        }
    }

    #[test]
    fn a_job_temp_folder_of_another_user_is_not_ours_to_remove() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("as-abcd2345");
        fs::create_dir(&dir).unwrap();
        let uid = airspace_host::user_id();
        assert!(is_job_tmpdir(&dir, root.path(), uid).unwrap());
        assert!(!is_job_tmpdir(&dir, root.path(), uid + 1).unwrap());
    }
}
