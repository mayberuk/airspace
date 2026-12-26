pub(crate) mod relay;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt, MetadataExt as _, OpenOptionsExt, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use airspace_decl::{render, shell_quote};
use airspace_gate::{InterruptKind, Program, ShardEnv, ShardKind, ShardOutcome, ShardSpec};
use airspace_host::{
    Capture, CgroupLeaf, CgroupUsage, Cgroups, ExitRecord, HeldRequest, HeldShim, HolderId,
    HolderState, HostError, JobStdio, LeafId, LeafSettings, MemoryLimits, NOT_LAUNCHED, Signal,
    SpawnRequest, Spawned, Spawner, StartToken,
};
use airspace_memory::{
    CapVerdict, Estimate, Growth, Usage, cap_for, estimate, retry_allowed, retry_estimate,
};
use airspace_model::{
    JobId, JobKind, JobSpec, MemoryMode, class_key_for, fingerprint, format_size,
};
use airspace_proto::{EnforcementState, Outcome, ShardState};
use airspace_provision::{Acquire, Hook, HookOutput, InstanceRecord, SetupResult, Teardown};
use airspace_sched::{Candidate, Grant, Lease, ResourceUse};
use airspace_store::ledger::JobGroup;
use airspace_store::{JobStartToken, LedgerRecord, RequestResult};
use jiff::Timestamp;
use rustix::event::{Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::rand::{GetRandomFlags, getrandom};
use serde::{Deserialize, Serialize};

use crate::engine::{elapsed, millis};
use crate::requests::{Inputs, inputs_lost, safe_component};
use crate::{Engine, EngineError};
use relay::{Client, InputSocket, RunOf, index_path, poll_clients, pump_clients};

/// The extensions of the files that one launch of a job has to itself.
const EXIT: &str = "exit";
const INPUT: &str = "sock";
/// Opens the reason of a job that was killed for memory.
pub(crate) const LIMIT_REASON: &str = "memory_cap:";
/// Opens the reason of such a run that ended unseen while the daemon was down.
const LOST_REASON: &str = "lost:";
/// The finish reasons of a lost shard, by which a replay knows whether it may run again.
pub(crate) const LOST: &str = "lost";
pub(crate) const LOST_UNPROVEN: &str = "lost_unproven";
/// The finish reason of a step stopped at its time limit.
pub(crate) const TIMEOUT: &str = "timeout";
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
/// How long new output or a new input socket can go unnoticed, since neither wakes a poll.
const OUTPUT_CHECK: Duration = Duration::from_millis(20);
/// Swap for a job under the ceiling. With none, its memory cannot be swapped out and the pressure
/// lands on everything else.
const CEILING_SWAP: u64 = 8 << 30;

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
    pub(crate) running: Option<Running>,
    pub(crate) started: Option<Timestamp>,
    /// The start a requeue cleared, which a status page cursor may still stand on.
    pub(crate) requeued_start: Option<Timestamp>,
    pub(crate) finished: Option<Finished>,
    pub(crate) estimate_ms: Option<u64>,
    pub(crate) granted_threads: Option<u32>,
    pub(crate) log: Option<PathBuf>,
    pub(crate) cap: Option<u64>,
    /// The configured ceiling, when it is what set `cap`.
    pub(crate) ceiling: Option<u64>,
    pub(crate) retry_prior: Option<u64>,
    relaunch: Option<Relaunch>,
    instances: Vec<String>,
    hook_env: BTreeMap<String, String>,
    next_resource: usize,
}

impl Job {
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
            running: None,
            started: None,
            requeued_start: None,
            finished: None,
            estimate_ms: None,
            granted_threads: None,
            log: None,
            cap: None,
            ceiling: None,
            retry_prior: None,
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
#[derive(Clone, Copy, Default)]
pub(crate) struct Watch {
    /// The memory figures are from an earlier reading.
    pub(crate) stale: bool,
    /// The shim is gone without an exit record, and its command may still run.
    pub(crate) shim_lost: bool,
    /// Nothing of the command can be left: its group was seen empty, or the machine restarted.
    pub(crate) emptied: bool,
}

impl Running {
    /// Where the shim takes input; `None` for one that was started without its output captured.
    fn input_socket(&self) -> Option<PathBuf> {
        let captured = self.exit.extension() == Some(OsStr::new(EXIT));
        captured.then(|| self.exit.with_extension(INPUT))
    }

    fn count_ooms(&mut self, usage: &CgroupUsage) {
        self.oom_kills = self.oom_kills.max(usage.events_oom_kill);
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
}

#[derive(Clone, Copy)]
pub(crate) struct Stop {
    reason: StopReason,
    since: u64,
    killed: bool,
}

pub(crate) struct HookProcess {
    pub(crate) running: Running,
    pub(crate) action: HookAction,
    output: Option<SetupCapture>,
    cwd: PathBuf,
    command: String,
}

const MAX_SETUP_STDOUT: usize = 64 * 1024;

struct SetupCapture {
    reader: Option<File>,
    bytes: Vec<u8>,
    error: Option<&'static str>,
}

impl SetupCapture {
    fn pipe() -> io::Result<(Self, OwnedFd)> {
        let (reader, writer) = io::pipe()?;
        fcntl_setfl(&reader, fcntl_getfl(&reader)? | OFlags::NONBLOCK)?;
        Ok((
            Self {
                reader: Some(File::from(OwnedFd::from(reader))),
                bytes: Vec::new(),
                error: None,
            },
            writer.into(),
        ))
    }

    fn drain(&mut self) {
        let Some(reader) = &mut self.reader else {
            return;
        };
        let remaining = MAX_SETUP_STDOUT + 1 - self.bytes.len();
        match reader.take(remaining as u64).read_to_end(&mut self.bytes) {
            Ok(_) => self.reader = None,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => {
                self.reader = None;
                self.error = Some("unreadable setup output");
            }
        }
        if self.bytes.len() > MAX_SETUP_STDOUT {
            self.reader = None;
            self.error = Some("setup stdout exceeds 64 KiB");
        }
    }

    fn finish(self) -> Result<String, &'static str> {
        if let Some(error) = self.error {
            return Err(error);
        }
        String::from_utf8(self.bytes).map_err(|_| "unreadable setup output")
    }
}

pub(crate) enum HookAction {
    Setup { job: JobId, instance: String },
    Teardown(Teardown),
}

#[derive(Serialize, Deserialize)]
pub(crate) struct LaunchRecord {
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
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SetupRecord {
    pub(crate) pid: u32,
    pub(crate) token: JobStartToken,
    pub(crate) leaf: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) group: Option<JobGroup>,
    #[serde(default)]
    pub(crate) advisory: bool,
    pub(crate) exit: PathBuf,
    pub(crate) started: Timestamp,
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
    stated_limit(job).is_some() || ceiling_limit(job).is_some()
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

/// `format_size` prints raw bytes for a size that is not round.
fn readable_size(bytes: u64) -> String {
    const MIB: u64 = 1 << 20;
    format_size(if bytes < MIB {
        bytes
    } else {
        bytes - bytes % MIB
    })
}

impl Engine {
    pub(crate) fn job_estimate(&self, job: &Job) -> Estimate {
        let (class, _) = estimate_key(&job.spec, job.shard.as_ref());
        estimate(
            self.estimates.peaks(&class),
            job.retry_prior.or(job.spec.mem_bytes),
            &self.deps.config.memory,
        )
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
        candidate: Candidate,
        estimate: Estimate,
    ) -> Result<Option<(airspace_model::WaitReason, String)>, EngineError> {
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
                airspace_model::WaitReason::NotAttached,
                "waiting for an attached client".into(),
            )));
        }
        if let Some(resource) = self.pool_wait(&self.jobs[&id]) {
            return Ok(Some((
                airspace_model::WaitReason::Resource(resource.clone()),
                format!("waiting for {resource} teardown"),
            )));
        }
        self.scheduler
            .on_started(&id, candidate.threads, self.time.ms);
        self.memory.charge(&id, &estimate, self.time.ms);
        let job = self.jobs.get_mut(&id).unwrap();
        job.granted_threads = Some(candidate.threads);
        job.reservation = Some(candidate);
        self.provision(&id)?;
        Ok(self.launch_wait(&id))
    }

    /// Why a job that did not enter its group is not started right now.
    pub(crate) fn launch_wait(&self, id: &JobId) -> Option<(airspace_model::WaitReason, String)> {
        let relaunch = self.jobs.get(id)?.relaunch.as_ref()?;
        (self.time.ms < relaunch.at).then(|| {
            let detail = format!(
                "it could not enter its group and is tried again: {}",
                relaunch.why
            );
            (airspace_model::WaitReason::Reconciling, detail)
        })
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

    fn pool_wait(&self, job: &Job) -> Option<String> {
        let repo = job.spec.repo.as_ref()?.to_str()?;
        for resource in &job.uses {
            let airspace_sched::ResourceKind::Pool(limit) = resource.kind else {
                continue;
            };
            // The pool can reuse an orphan's name until the orphan is registered for teardown.
            if self
                .orphans
                .values()
                .any(|instance| instance.repo == repo && instance.resource == resource.name)
            {
                return Some(resource.name.clone());
            }
            let tearing = self.hooks.iter().filter(|process| matches!(&process.action, HookAction::Teardown(t) if t.repo == repo && t.resource == resource.name)).count();
            if tearing == 0 {
                continue;
            }
            let key = airspace_sched::ResourceKey {
                repo: job.spec.repo.clone(),
                name: resource.name.clone(),
            };
            let held = self.scheduler.resources().holders(&key).len();
            if tearing + held >= limit as usize {
                return Some(resource.name.clone());
            }
        }
        None
    }

    fn provision(&mut self, id: &JobId) -> Result<(), EngineError> {
        loop {
            let job = &self.jobs[id];
            let Some(resource) = job.uses.get(job.next_resource) else {
                return self.launch_job(id);
            };
            let resource = resource.name.clone();
            let repo = job.spec.repo.as_deref().unwrap();
            let gate = self.requests[&job.spec.request].gate.as_ref();
            let hook = gate
                .and_then(|gate| gate.resources.get(&resource))
                .and_then(Hook::from_decl);
            let setup_env =
                over_caller_env(&self.requests[&job.spec.request].caller_env, &job.spec.env);
            let acquired = hook.as_ref().map(|hook| {
                self.pools
                    .acquire(&repo.to_string_lossy(), &resource, hook, id, &setup_env)
            });
            self.jobs.get_mut(id).unwrap().next_resource += 1;
            let acquired = match acquired {
                Some(Ok((acquired, teardowns))) => {
                    for teardown in teardowns {
                        self.start_teardown(teardown)?;
                    }
                    Some(Ok(acquired))
                }
                Some(Err(error)) => Some(Err(error)),
                None => None,
            };
            match acquired {
                None => {}
                Some(Ok(Acquire::Ready { instance, env })) => {
                    let job = self.jobs.get_mut(id).unwrap();
                    job.instances.push(instance);
                    job.hook_env.extend(env);
                }
                Some(Ok(Acquire::NeedsSetup { instance, setup })) => {
                    let job = self.jobs.get_mut(id).unwrap();
                    job.instances.push(instance.clone());
                    let path = job.spec.repo.clone().unwrap();
                    self.record_instance(&instance, id)?;
                    return self.start_setup(id, &instance, &path, setup, true);
                }
                Some(Ok(Acquire::Full)) => {
                    return self.setup_failed(id, format!("resource {resource} pool is full"));
                }
                Some(Err(error)) => return self.setup_failed(id, error.to_string()),
            }
        }
    }

    fn record_instance(&mut self, name: &str, job: &JobId) -> Result<(), EngineError> {
        let record = self
            .pools
            .records()
            .into_iter()
            .find(|record| record.instance == name)
            .unwrap();
        // A name is used again, and a record left behind would answer for the new setup.
        remove_if_present(&self.setup_path(name))?;
        let path = self.instance_path(name);
        atomic_write(
            &path,
            &airspace_store::record_bytes(&(&record.repo, &record.resource, &record.teardown))?,
        )?;
        self.append(LedgerRecord::InstanceCreated {
            ts: self.time.wall,
            repo: record.repo.into(),
            resource: record.resource,
            name: name.into(),
            job: Some(job.clone()),
        })
    }

    pub(crate) fn instance_path(&self, name: &str) -> PathBuf {
        self.deps
            .state_dir
            .join("instances")
            .join(format!("{name}.json"))
    }

    pub(crate) fn setup_path(&self, instance: &str) -> PathBuf {
        self.instance_path(instance).with_extension("setup.json")
    }

    fn record_setup(&self, instance: &str, process: &Running) -> Result<(), EngineError> {
        let record = SetupRecord {
            pid: process.pid,
            token: JobStartToken {
                boot_id: process.token.boot_id.clone(),
                starttime: process.token.starttime,
            },
            leaf: process.leaf.clone(),
            group: process.group.clone(),
            advisory: process.advisory,
            exit: process.exit.clone(),
            started: process.started,
        };
        atomic_write(
            &self.setup_path(instance),
            &airspace_store::record_bytes(&record)?,
        )?;
        Ok(())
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
        job.reservation = None;
        job.requeued_start = job.started.take().or(job.requeued_start);
        job.estimate_ms = None;
        job.granted_threads = None;
        job.log = None;
        job.cap = None;
        job.ceiling = None;
        job.instances.clear();
        job.hook_env.clear();
        job.next_resource = 0;
        self.scheduler
            .enqueue(job.spec.clone(), job.uses.clone(), job.enqueued_ms);
        let request = job.spec.request.clone();
        let started = self
            .jobs
            .values()
            .filter(|job| job.spec.request == request)
            .filter_map(|job| job.started)
            .min();
        self.requests.get_mut(&request).unwrap().started = started;
    }

    fn prepare_launch(&mut self, id: &JobId) -> Result<Launch, LaunchError> {
        let job = &self.jobs[id];
        let candidate = job.reservation.as_ref().unwrap();
        let dir = self.run_dir(&job.spec.request);
        private_dir(&dir)?;
        let tmpdir = create_job_tmpdir(&std::env::temp_dir(), random_tmp_name)?;
        let mut unrecorded = UnrecordedTmpdir(Some(tmpdir.clone()));
        let log = self.log_path(job);
        let nonce = random_name(NONCE)?;
        let exit = format!("{id}.{nonce}.{EXIT}");
        let mut env = job.spec.env.clone();
        let caller_env = &self.requests[&job.spec.request].caller_env;
        let (command, ports) = job_command(job, &tmpdir, candidate, caller_env, &mut env)?;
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
        if stated_limit_size(&job.spec).is_some()
            && let Some(cause) = no_limit
        {
            return Err(LaunchError::NotLaunched(cause));
        }
        let leaf_settings = if !holder_ready {
            None
        } else if advisory {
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
            threads: candidate.threads,
            ports,
            estimate_ms: dur,
            cap,
            ceiling,
            advisory,
            log: log.clone(),
            instances: job.instances.clone(),
            tmpdir: Some(tmpdir),
            nonce: Some(nonce),
            exit: Some(exit.clone()),
        };
        let spawn = SpawnRequest {
            command,
            cwd: job.spec.cwd.clone(),
            env,
            stdio: JobStdio::Log(log.clone()),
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
        self.record_manifest(id, &launch)?;
        atomic_write(
            &dir.join(format!("{id}.launch.json")),
            &airspace_store::record_bytes(&launch.record)?,
        )?;
        unrecorded.0 = None;
        if let Some((threads, memory)) = leaf_settings {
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
        }
        Ok(launch)
    }

    fn refresh_holder(&self) {
        if let Some(groups) = &self.deps.cgroups {
            groups.refresh();
        }
    }

    fn ready_holder(&self) -> Option<(&dyn Cgroups, HolderId)> {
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
            if shard.kind != ShardKind::Guard {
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
            let index = index_path(&record.log);
            create_log(&index)?;
            Some(Capture {
                log: record.log.clone(),
                index,
                input: exit.with_extension(INPUT),
            })
        } else {
            None
        };
        if leaf.is_some() && self.ready_holder().is_none() {
            return Err(LaunchError::NotLaunched(
                "the job group is not ready any more".into(),
            ));
        }
        let held = self.deps.spawner.hold(HeldRequest {
            spawn,
            capture,
            extra: Vec::new(),
        });
        let held = match held {
            Ok(held) => held,
            Err(error) if leaf.is_some() && error.is_group_refusal() => {
                return Err(LaunchError::NotLaunched(error.to_string()));
            }
            Err(error) => return Err(error.into()),
        };
        let Spawned { pid, start_token } = held.spawned.clone();
        self.append(LedgerRecord::JobStarted {
            ts: self.time.wall,
            job: id.clone(),
            pid,
            start_token: JobStartToken {
                boot_id: start_token.boot_id.clone(),
                starttime: start_token.starttime,
            },
            leaf: leaf.as_ref().map(PathBuf::from),
            group: group.clone(),
        })
        .map_err(LaunchError::Unrecorded)?;
        let job = self.jobs.get_mut(id).unwrap();
        job.running = Some(Running {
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
            watch: Watch::default(),
        });
        job.started = Some(self.time.wall);
        job.estimate_ms = record.estimate_ms;
        job.log = Some(record.log);
        job.cap = record.cap;
        job.ceiling = record.ceiling;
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

    pub(crate) fn duration_estimate(&self, job: &Job, shard: &ShardSpec) -> u64 {
        let prior = millis(self.deps.config.gate.unknown_unit_duration);
        let repo = job
            .spec
            .repo
            .as_deref()
            .unwrap_or(&job.spec.cwd)
            .to_string_lossy();
        if shard.units.is_empty() {
            return prior;
        }
        shard
            .units
            .iter()
            .map(|unit| {
                self.estimates
                    .unit_duration(&repo, &shard.step, unit)
                    .unwrap_or(prior)
            })
            .fold(0, u64::saturating_add)
    }

    pub(crate) fn run_dir(&self, id: &airspace_model::RequestId) -> PathBuf {
        self.deps.state_dir.join("runs").join(id.as_str())
    }

    /// The root of the layout used by jobs whose launch record names no folder.
    fn job_tmp_root(&self) -> PathBuf {
        let daemon = fnv1a(self.deps.state_dir.as_os_str().as_bytes());
        let uid = airspace_host::user_id();
        std::env::temp_dir().join(format!("airspace-{uid}-{daemon:08x}"))
    }

    fn remove_job_tmpdir(&self, job: &Job) {
        let id = &job.spec.id;
        let record = self
            .run_dir(&job.spec.request)
            .join(format!("{id}.launch.json"));
        let recorded = fs::read(record)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<LaunchRecord>(&bytes).ok())
            .and_then(|record| record.tmpdir);
        if let Some(tmp) = recorded {
            remove_recorded_tmpdir(&tmp);
            return;
        }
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
                    && shard.kind != ShardKind::Guard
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

enum LaunchError {
    /// The command could not enter its group and did not run; the text says why.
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

fn job_command(
    job: &Job,
    tmpdir: &Path,
    candidate: &Candidate,
    caller_env: &BTreeMap<String, String>,
    env: &mut BTreeMap<String, String>,
) -> Result<(String, BTreeMap<String, u16>), EngineError> {
    if let Some(shard) = &job.shard {
        return shard_command(job, shard, tmpdir, candidate, caller_env, env);
    }
    env.insert("AIRSPACE_JOB_ID".into(), job.spec.id.to_string());
    env.entry("AIRSPACE_THREADS".into())
        .or_insert_with(|| candidate.threads.to_string());
    Ok((argv_command(&job.spec.argv), BTreeMap::new()))
}

fn shard_command(
    job: &Job,
    shard: &ShardSpec,
    tmpdir: &Path,
    candidate: &Candidate,
    caller_env: &BTreeMap<String, String>,
    env: &mut BTreeMap<String, String>,
) -> Result<(String, BTreeMap<String, u16>), EngineError> {
    let repo = job.spec.repo.as_deref().unwrap();
    let mut sub = shard.substitution(repo);
    sub.threads = Some(candidate.threads);
    sub.tmpdir = Some(tmpdir.to_path_buf());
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
            *env = over_caller_env(caller_env, values);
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
    Ok((command, sub.port_bases))
}

fn over_caller_env(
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

fn estimate_key(spec: &JobSpec, shard: Option<&ShardSpec>) -> (airspace_model::ClassKey, u64) {
    let repo = spec.repo.as_deref().unwrap_or(&spec.cwd).to_string_lossy();
    if let Some(ShardSpec {
        program: Program::Shell(program),
        ..
    }) = shard
    {
        let argv = [String::from(
            program.split_whitespace().next().unwrap_or_default(),
        )];
        (
            class_key_for(&argv, &repo),
            fingerprint(&repo, std::slice::from_ref(program)),
        )
    } else {
        (
            class_key_for(&spec.argv, &repo),
            fingerprint(&repo, &spec.argv),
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

/// A new folder directly under `root`, never an existing one. Not under the state directory: tools
/// under test refuse paths with a hidden component, and Unix socket paths stop at 108 bytes. Mode
/// 0711 lets another user, such as one inside a container, pass through without listing it.
fn create_job_tmpdir(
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
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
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

/// The path comes from a file, so it is checked before anything under it is removed.
fn remove_recorded_tmpdir(dir: &Path) {
    match is_job_tmpdir(dir, &std::env::temp_dir(), airspace_host::user_id()) {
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
        Ok(())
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
        if let Some((usage, sample)) = self.observe_process(running)? {
            self.memory.observe(id, sample, self.time.ms);
            running.count_ooms(&usage);
        }
        let state = self.process_state(running)?;
        if matches!(state, ProcessState::Finished(_)) {
            self.recount_ooms(running)?;
            return Ok(state);
        }
        let timeout = self.jobs[id]
            .shard
            .as_ref()
            .is_some_and(|shard| elapsed(running.started, self.time.wall) >= millis(shard.timeout));
        if timeout && running.stop.is_none() {
            self.signal_stop(running, StopReason::Timeout)?;
        }
        self.escalate(running)?;
        Ok(ProcessState::Running)
    }

    /// The kernel can count the kill that ended a command after the reading before its exit record.
    fn recount_ooms(&self, running: &mut Running) -> Result<(), EngineError> {
        if running.leaf.is_some()
            && let Some((usage, _)) = self.observe_process(running)?
        {
            running.count_ooms(&usage);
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
            running.count_ooms(&usage);
            running.peak = running
                .peak
                .max(usage.memory_peak.unwrap_or(usage.memory_current));
            return None;
        }
        let job = &self.jobs[id];
        let limit = if let Some((stated, cap)) = stated_limit(job) {
            format!(
                "its memory limit was {} (stated --mem {})",
                readable_size(cap),
                readable_size(stated)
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

    fn kill_reason(&self, job: &Job) -> String {
        if let Some((stated, cap)) = stated_limit(job) {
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
            let effect = match self.deps.config.memory.mode {
                MemoryMode::Shadow => "leaves that step with no memory limit",
                MemoryMode::Enforce => "limits that step by its memory estimate instead",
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
        let sizes = format!(
            "{} (stated --mem {})",
            readable_size(cap),
            readable_size(stated)
        );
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

    fn observe_process(
        &self,
        running: &mut Running,
    ) -> Result<Option<(CgroupUsage, Usage)>, EngineError> {
        let reading = if let Some(leaf) = &running.leaf {
            let groups = self.deps.cgroups.as_ref();
            groups
                .and_then(|groups| groups.usage(leaf).ok())
                .map(|usage| {
                    let peak = usage.memory_peak.unwrap_or(usage.memory_current);
                    let sample = Usage::Leaf {
                        anon: usage.anon,
                        shmem: usage.shmem,
                    };
                    (usage, sample, peak)
                })
        } else if self.same_process(running)? {
            let usage = self.deps.host.session_usage(running.pid).ok();
            usage.map(|usage| {
                let rss = usage.rss_bytes;
                (CgroupUsage::default(), Usage::Session { rss }, rss)
            })
        } else {
            None
        };
        running.watch.stale = reading.is_none();
        let Some((group, usage, peak)) = reading else {
            return Ok(None);
        };
        running.peak = running.peak.max(peak);
        running.resident = usage.resident();
        Ok(Some((group, usage)))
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
            if let Some(index) = self
                .hooks
                .iter()
                .position(|hook| matches!(&hook.action, HookAction::Setup { job, .. } if job == id))
            {
                let mut hook = self.hooks.swap_remove(index);
                let result = self.signal_stop(&mut hook.running, reason);
                self.hooks.push(hook);
                return result;
            }
            let (outcome, code) = stop_outcome(reason);
            if reason == StopReason::NotAttached {
                self.record_wait(
                    id,
                    &airspace_model::WaitReason::NotAttached,
                    None,
                    1,
                    1,
                    None,
                )?;
            }
            self.finish_process(id, None, Some((outcome, code, stop_detail(reason).into())))?;
        }
        Ok(())
    }

    fn signal_stop(&self, running: &mut Running, reason: StopReason) -> Result<(), EngineError> {
        if running.stop.is_some() {
            return Ok(());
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
        let leaf = self.jobs[id]
            .running
            .as_ref()
            .and_then(|running| running.leaf.clone());
        let stop = self.jobs[id]
            .running
            .as_ref()
            .and_then(|running| running.stop)
            .map(|stop| stop.reason);
        self.report_left_processes(id);
        let finished_at = exit.map_or(self.time.wall, |exit| exit.ended_at);
        let job = &self.jobs[id];
        let mut peak = job.running.as_ref().map_or(0, |running| running.peak);
        let duration = job
            .started
            .map_or(0, |started| elapsed(started, finished_at));
        if let Some(exit) = &exit
            && leaf.is_none()
        {
            peak = peak.max(exit.max_rss_kib.saturating_mul(1024));
        }
        let (outcome, code, shard_outcome, reason) = self.classify_job(job, stop, exit, failure);
        let told = lost_mark(&shard_outcome)
            .filter(|_| job.shard.is_some())
            .or_else(|| {
                let cut_short = matches!(
                    shard_outcome,
                    ShardOutcome::Interrupted { .. } | ShardOutcome::TimedOut
                );
                reason.as_deref().filter(|r| {
                    job.shard.is_some() && cut_short
                        || inputs_lost(r)
                        || r.starts_with(LIMIT_REASON)
                        || r.starts_with(LOST_REASON)
                })
            })
            .map(str::to_owned);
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
        self.scheduler.remove(id);
        self.scheduler.on_finished(id);
        self.memory.release(id);
        self.memory.pressure_mut().victim_exited(id);
        if let Some(leaf) = leaf {
            self.retire_leaf(leaf);
        }

        let mut job = self.jobs.remove(id).unwrap();
        for client in &mut self.requests.get_mut(&request_id).unwrap().clients {
            client.finish();
        }
        self.release_instances(&mut job)?;
        job.running = None;
        job.reservation = None;
        job.finished = Some(Finished {
            reason: told,
            at: finished_at,
            code,
            outcome,
            duration,
            peak,
        });
        self.remove_job_tmpdir(&job);
        if job.shard.is_some() {
            self.raise_prior(&mut job, &shard_outcome);
        }
        if exit.is_some()
            && stop.is_none()
            && !matches!(shard_outcome, ShardOutcome::Interrupted { .. })
        {
            self.learn_job(&job, duration, peak)?;
        }
        self.jobs.insert(id.clone(), job);
        self.dispatch_finish(id, &request_id, shard_outcome, reason)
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
        job.retry_prior = Some(retry_estimate(
            // Raising from the ceiling would reserve more than any job under it can use.
            job.cap
                .filter(|_| job.ceiling.is_none())
                .unwrap_or_default(),
            job.finished.as_ref().map_or(0, |finished| finished.peak),
            &self.deps.config.memory,
        ));
    }

    fn release_instances(&mut self, job: &mut Job) -> Result<(), EngineError> {
        let instances = std::mem::take(&mut job.instances);
        if job.running.as_ref().is_some_and(|running| running.adopted) {
            for record in self.pools.records() {
                if record.teardown.is_none() && instances.contains(&record.instance) {
                    self.destroy_instance(&record.instance, record.repo, record.resource)?;
                }
            }
        }
        for instance in instances {
            if let Some(teardown) = self.pools.release(&instance, true, self.time.ms) {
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
            result.reason.clone_from(&finished.reason);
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
            !unproven || !matches!(reason, StopReason::Pressure | StopReason::Timeout)
        }) {
            let (outcome, code) = stop_outcome(reason);
            let shard = match reason {
                StopReason::Pressure => ShardOutcome::Stopped,
                StopReason::Timeout => ShardOutcome::TimedOut,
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
        // A group without a cap counts kills the job did not ask for. A stated limit or a ceiling
        // kills the whole group with SIGKILL, so a command that ended otherwise outlived that kill.
        let ended_itself = exit.is_some_and(|exit| {
            job.cap.is_none() || limited(job) && exit.signal != Some(Signal::KILL.as_raw())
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
            let kind = if ceiling_limit(job).is_some() && running.limit_ooms > 0 {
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
        if code == 0 {
            (Outcome::Passed, 0, ShardOutcome::Passed, None)
        } else {
            (Outcome::Failed, code, ShardOutcome::Failed(code), None)
        }
    }

    fn learn_job(&mut self, job: &Job, duration: u64, peak: u64) -> Result<(), EngineError> {
        if peak > 0 {
            let (class, fingerprint) = estimate_key(&job.spec, job.shard.as_ref());
            self.estimates.record_peak(&class, fingerprint, peak);
        }
        if let Some(shard) = &job.shard
            && !shard.units.is_empty()
        {
            let repo = job.spec.repo.as_ref().unwrap().to_string_lossy();
            let per_unit = duration / u64::try_from(shard.units.len()).unwrap_or(u64::MAX);
            for unit in &shard.units {
                self.estimates
                    .record_unit_duration(&repo, &shard.step, unit, per_unit);
            }
        }
        self.estimates.save()?;
        Ok(())
    }

    /// `grouped` is false for a hook that was refused by its group: it has no limit to lose, and its
    /// job or instance waits for it.
    fn spawn_hook(
        &mut self,
        action: HookAction,
        cwd: &Path,
        command: String,
        grouped: bool,
    ) -> Result<HookProcess, EngineError> {
        let id = self.deps.ids.job_id(JobKind::Shard);
        if !safe_component(id.as_str()) {
            return Err(io::Error::other("invalid hook id").into());
        }
        let dir = self.deps.state_dir.join("hooks");
        private_dir(&dir)?;
        let exit = dir.join(format!("{id}.exit.json"));
        let (stdio, output) = match action {
            HookAction::Setup { .. } => {
                let (capture, stdout) = SetupCapture::pipe()?;
                let stdio = JobStdio::Handed {
                    stdin: File::open("/dev/null")?.into(),
                    stdout,
                    stderr: io::stderr().as_fd().try_clone_to_owned()?,
                };
                (stdio, Some(capture))
            }
            HookAction::Teardown(_) => {
                (JobStdio::Log(dir.join(format!("{id}.teardown.log"))), None)
            }
        };
        let request = match &action {
            HookAction::Setup { job, .. } => self.jobs[job].spec.request.to_string(),
            // A teardown outlives every request that used the instance.
            HookAction::Teardown(_) => id.to_string(),
        };
        let settings = LeafSettings {
            threads: 1,
            memory: None,
        };
        let placement = if grouped && self.ready_holder().is_some() {
            let placement = self.place(&request, &id, &settings).ok();
            if placement.is_none() {
                self.refresh_holder();
            }
            placement
        } else {
            None
        };
        let env = match &action {
            HookAction::Setup { job, .. } => {
                let spec = &self.jobs[job].spec;
                over_caller_env(&self.requests[&spec.request].caller_env, &spec.env)
            }
            HookAction::Teardown(teardown) => self.teardown_env(&teardown.instance),
        };
        let request = SpawnRequest {
            command: command.clone(),
            cwd: cwd.to_path_buf(),
            env,
            stdio,
            exit_file: exit.clone(),
            affinity: airspace_sched::affinity(&self.controls.profile, self.facts.threads),
            cgroup_procs: placement
                .as_ref()
                .map(|placement| Arc::clone(&placement.leaf.procs)),
            shim_procs: placement
                .as_ref()
                .map(|placement| Arc::clone(&placement.shims)),
        };
        let (leaf, group) = placement
            .map(|placement| (placement.leaf.name, placement.group))
            .unzip();
        match self.deps.spawner.spawn(request) {
            Ok(spawn) => Ok(HookProcess {
                running: Running {
                    pid: spawn.pid,
                    token: spawn.start_token,
                    leaf,
                    group,
                    advisory: self.enforcement.doc.state != EnforcementState::Cgroup,
                    exit,
                    started: self.time.wall,
                    resident: 0,
                    peak: 0,
                    stop: None,
                    adopted: false,
                    oom_kills: 0,
                    limit_ooms: 0,
                    watch: Watch::default(),
                },
                action,
                output,
                cwd: cwd.to_path_buf(),
                command,
            }),
            Err(error) => {
                let refused = leaf.is_some() && error.is_group_refusal();
                if let Some(leaf) = leaf {
                    self.discard_leaf(leaf);
                }
                if refused {
                    self.refresh_holder();
                    return self.spawn_hook(action, cwd, command, false);
                }
                Err(error.into())
            }
        }
    }

    /// The rest of the setup environment is the gate's own, which a teardown does not get.
    fn teardown_env(&self, instance: &str) -> BTreeMap<String, String> {
        let setup_env = self.pools.gate_env(instance).into_iter().flatten();
        setup_env
            .filter(|(name, _)| matches!(name.as_str(), "HOME" | "PATH"))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    }

    fn start_setup(
        &mut self,
        job: &JobId,
        instance: &str,
        cwd: &Path,
        command: String,
        grouped: bool,
    ) -> Result<(), EngineError> {
        let action = HookAction::Setup {
            job: job.clone(),
            instance: instance.to_owned(),
        };
        match self.spawn_hook(action, cwd, command, grouped) {
            Ok(hook) => {
                let saved = self.record_setup(instance, &hook.running);
                self.hooks.push(hook);
                saved?;
                self.shard_event(job, ShardState::Provisioning, None, None, None);
                Ok(())
            }
            Err(error) => {
                let output = HookOutput {
                    exit_code: Some(125),
                    stdout: String::new(),
                };
                self.finish_setup(job, instance, output, Some(error.to_string()))
            }
        }
    }

    /// While `stopped`, keeps each setup whose end would start a job or another hook.
    pub(crate) fn poll_hooks(&mut self, stopped: bool) -> Result<(), EngineError> {
        let instances: Vec<_> = self.recovered_setups.keys().cloned().collect();
        for instance in instances {
            let mut process = self.recovered_setups.remove(&instance).unwrap();
            let state = self.poll_hook(&mut process, self.deps.config.resources.setup_timeout);
            if matches!(state, Ok(ProcessState::Finished(_))) {
                if let Some(leaf) = process.leaf {
                    self.retire_leaf(leaf);
                }
            } else {
                self.recovered_setups.insert(instance, process);
            }
            state?;
        }
        for mut hook in std::mem::take(&mut self.hooks) {
            let process = &mut hook.running;
            let timeout = match hook.action {
                HookAction::Setup { .. } => self.deps.config.resources.setup_timeout,
                HookAction::Teardown(_) => self.deps.config.resources.teardown_timeout,
            };
            let state = self.poll_hook(process, timeout)?;
            if let Some(output) = &mut hook.output {
                output.drain();
            }
            let ProcessState::Finished(exit) = state else {
                self.hooks.push(hook);
                continue;
            };
            // Decided on the one reading above: a hook can end between two.
            if stopped
                && matches!(hook.action, HookAction::Setup { .. })
                && process.stop.is_none()
                && exit
                    .as_ref()
                    .is_some_and(|exit| exit.not_launched || exit.exit_code == Some(0))
            {
                self.hooks.push(hook);
                continue;
            }
            if let Some(leaf) = &process.leaf {
                self.retire_leaf(leaf.clone());
            }
            if process.stop.is_none() && exit.as_ref().is_some_and(|exit| exit.not_launched) {
                match hook.action {
                    HookAction::Setup { job, instance } => {
                        self.start_setup(&job, &instance, &hook.cwd, hook.command, false)?;
                    }
                    HookAction::Teardown(teardown) => self.run_teardown(teardown, false)?,
                }
                continue;
            }
            match hook.action {
                HookAction::Setup { job, instance } => {
                    let mut stop = process.stop.map(|stop| stop_detail(stop.reason).into());
                    let stdout =
                        hook.output
                            .expect("setup output")
                            .finish()
                            .unwrap_or_else(|error| {
                                stop.get_or_insert_with(|| error.into());
                                String::new()
                            });
                    let output = HookOutput {
                        exit_code: exit.as_ref().and_then(|exit| exit.exit_code),
                        stdout,
                    };
                    self.finish_setup(&job, &instance, output, stop)?;
                }
                HookAction::Teardown(teardown) => {
                    self.pools.teardown_finished(&teardown.instance);
                    self.destroy_instance(&teardown.instance, teardown.repo, teardown.resource)?;
                }
            }
        }
        for teardown in self.pools.idle_expired(self.time.ms) {
            self.start_teardown(teardown)?;
        }
        Ok(())
    }

    fn poll_hook(
        &self,
        process: &mut Running,
        timeout: std::time::Duration,
    ) -> Result<ProcessState, EngineError> {
        let state = self.process_state(process)?;
        if matches!(state, ProcessState::Finished(_)) {
            return Ok(state);
        }
        if elapsed(process.started, self.time.wall) >= millis(timeout) {
            self.signal_stop(process, StopReason::Timeout)?;
        }
        self.escalate(process)?;
        Ok(ProcessState::Running)
    }

    fn finish_setup(
        &mut self,
        job: &JobId,
        instance: &str,
        mut output: HookOutput,
        reason: Option<String>,
    ) -> Result<(), EngineError> {
        if reason.is_some() {
            output.exit_code = None;
        }
        match self.pools.setup_finished(instance, output) {
            Some(SetupResult::Ready { env }) => {
                self.jobs.get_mut(job).unwrap().hook_env.extend(env);
                self.provision(job)
            }
            Some(SetupResult::Failed { error, teardown }) => {
                if let Some(teardown) = teardown {
                    self.start_teardown(teardown)?;
                } else {
                    let spec = &self.jobs[job].spec;
                    let repo = spec.repo.as_ref().unwrap().to_string_lossy().into_owned();
                    let resource = self.jobs[job].uses[self.jobs[job].next_resource - 1]
                        .name
                        .clone();
                    self.destroy_instance(instance, repo, resource)?;
                }
                self.setup_failed(job, reason.unwrap_or_else(|| error.to_string()))
            }
            None => Ok(()),
        }
    }

    fn setup_failed(&mut self, id: &JobId, detail: String) -> Result<(), EngineError> {
        self.finish_process(id, None, Some((Outcome::ResourceInterrupted, 71, detail)))
    }

    pub(crate) fn start_teardown(&mut self, teardown: Teardown) -> Result<(), EngineError> {
        self.run_teardown(teardown, true)
    }

    fn run_teardown(&mut self, teardown: Teardown, grouped: bool) -> Result<(), EngineError> {
        let cwd = PathBuf::from(&teardown.repo);
        let command = teardown.command.clone();
        let (instance, repo, resource) = (
            teardown.instance.clone(),
            teardown.repo.clone(),
            teardown.resource.clone(),
        );
        match self.spawn_hook(HookAction::Teardown(teardown), &cwd, command, grouped) {
            Ok(hook) => {
                self.hooks.push(hook);
                Ok(())
            }
            Err(error) => {
                eprintln!("airspace: warning: could not tear down {instance}: {error}");
                self.pools.teardown_finished(&instance);
                self.destroy_instance(&instance, repo, resource)
            }
        }
    }

    pub(crate) fn destroy_instance(
        &mut self,
        name: &str,
        repo: String,
        resource: String,
    ) -> Result<(), EngineError> {
        self.append(LedgerRecord::InstanceDestroyed {
            ts: self.time.wall,
            repo: repo.into(),
            resource,
            name: name.into(),
        })?;
        // Removed only after the row, or a restart reads a completed setup as unfinished.
        remove_if_present(&self.setup_path(name))?;
        remove_if_present(&self.instance_path(name))?;
        Ok(())
    }

    pub(crate) fn inspect_instance(&self, name: &str) -> Result<InstanceRecord, EngineError> {
        let (repo, resource, teardown) =
            serde_json::from_slice(&fs::read(self.instance_path(name))?)?;
        Ok(InstanceRecord {
            repo,
            resource,
            instance: name.to_owned(),
            teardown,
        })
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

    pub(crate) fn service_relays(&mut self, remaining: Duration) -> Result<bool, EngineError> {
        let mut fds = Vec::new();
        let mut busy = false;
        for job in self.jobs.values().filter(|job| job.shard.is_none()) {
            let running = job.running.as_ref();
            let takes_input = running.is_some_and(|running| running.input_socket().is_some());
            let clients = &self.requests[&job.spec.request].clients;
            busy |= poll_clients(clients, takes_input, &mut fds);
        }
        if !busy {
            std::thread::park_timeout(remaining);
            return Ok(false);
        }
        // A thread unpark cannot interrupt poll, so this also bounds how long shutdown can wait.
        let timeout = remaining.min(OUTPUT_CHECK);
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: timeout.subsec_nanos().into(),
        };
        match poll(&mut fds, Some(&timeout)) {
            Ok(count) => {
                if !self.poll_relays()? && count > 0 {
                    // A terminal can report writable while flow control prevents a write.
                    std::thread::park_timeout(remaining.min(Duration::from_millis(1)));
                }
            }
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(io::Error::from(error).into()),
        }
        Ok(true)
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
        StopReason::Pressure => (Outcome::Preempted, 76),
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_taken_temp_folder_name_is_never_adopted_and_another_is_drawn() {
        for (collisions, made) in [(16, true), (17, false)] {
            let root = tempfile::tempdir().unwrap();
            let taken = root.path().join("as-taken234");
            fs::create_dir(&taken).unwrap();
            fs::write(taken.join("theirs"), "kept").unwrap();
            fs::set_permissions(&taken, fs::Permissions::from_mode(0o750)).unwrap();
            let mut drawn = 0;
            let result = create_job_tmpdir(root.path(), || {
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
