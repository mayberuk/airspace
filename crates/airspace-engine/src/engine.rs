use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use airspace_host::Pressure;
use airspace_memory::{Decision, MemVerdict, MemoryModel, PressureState, Victim};
use airspace_model::{HostFacts, HostSnapshot, JobId, MemoryMode, RequestId, WaitReason};
use airspace_proto::{PendingProposal, WaitRecord};
use airspace_provision::Pools;
use airspace_sched::{Controls, Lag, RunningJob, Scheduler};
use airspace_store::ledger::{JobTime, Pace, ProfileTime, TimeSpent};
use airspace_store::{
    AppendLog, DaemonOwner, Estimates, Ledger, LedgerRecord, StateDirLock, StoreError,
    lock_state_dir, read_owner, write_owner,
};
use jiff::{SignedDuration, Timestamp};

use crate::enforce::Enforcement;
use crate::exec::{HookAction, HookProcess, Job, RecordedExits, Running, StopReason, Woken};
use crate::inputs::{InputStore, Keeping};
use crate::maintenance::UPGRADING;
use crate::prune::{Pruning, mark_pruned};
use crate::reconcile::{WAIT_LOG, load_waits};
use crate::requests::{Forgotten, RequestState};
use crate::sampler::Sampler;
use crate::{EngineDeps, EngineError, Waker};

/// The most one sample may add to a time limit's clock, so that a suspended machine or a stalled
/// daemon cannot use the limit up. The sampler bounds its own times by the same amount.
pub(crate) const MAX_SAMPLE_GAP_MS: u64 = 5_000;
/// Narrow parts start on a few threads, so what they leave idle is handed out sooner.
const GROW_SAMPLE: Duration = Duration::from_millis(100);

#[derive(Default)]
pub(crate) struct EstimateWriter {
    pub(crate) dirty: bool,
    next_ms: u64,
    writing: Option<std::thread::JoinHandle<std::io::Result<()>>>,
    stack_size: Option<usize>,
}

impl EstimateWriter {
    fn save_due(
        &mut self,
        estimates: &Estimates,
        state: &Path,
        now: u64,
    ) -> Result<(), EngineError> {
        if self
            .writing
            .as_ref()
            .is_some_and(std::thread::JoinHandle::is_finished)
        {
            self.collect();
        }
        if !self.dirty || self.writing.is_some() || now < self.next_ms {
            return Ok(());
        }
        let data = estimates.to_bytes()?;
        let path = state.join("estimates.json");
        let mut writer = std::thread::Builder::new().name("estimates".into());
        if let Some(bytes) = self.stack_size {
            writer = writer.stack_size(bytes);
        }
        // A host out of threads costs one save, not the daemon: the estimates stay dirty.
        match writer.spawn(move || crate::exec::atomic_write(&path, &data)) {
            Ok(writing) => {
                self.writing = Some(writing);
                self.dirty = false;
            }
            Err(error) => eprintln!("airspace: could not save estimates: {error}"),
        }
        self.next_ms = now.saturating_add(5_000);
        Ok(())
    }

    fn collect(&mut self) {
        if let Some(writer) = self.writing.take()
            && let Err(error) = writer
                .join()
                .unwrap_or_else(|_| Err(std::io::Error::other("writer panicked")))
        {
            eprintln!("airspace: could not save estimates: {error}");
            self.dirty = true;
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // A replacement engine must not acquire the state lock before the last rename.
        self.estimate_writer.collect();
        if self.deps.in_process
            && self.estimate_writer.dirty
            && let Err(error) = self.estimates.save()
        {
            eprintln!("airspace: could not save estimates: {error}");
        }
    }
}

pub struct Engine {
    pub(crate) deps: EngineDeps,
    pub(crate) waker: Waker,
    pub(crate) facts: HostFacts,
    pub(crate) boot_id: String,
    pub(crate) ledger: Ledger,
    pub(crate) waits_log: AppendLog,
    pub(crate) decisions_log: AppendLog,
    logged_memory_waits: BTreeSet<JobId>,
    pub(crate) utilisation_log: AppendLog,
    pub(crate) estimates: Estimates,
    pub(crate) estimate_writer: EstimateWriter,
    /// Steps of a request whose parts could not grow; theirs stay wide.
    pub(crate) grow_broken: BTreeSet<(RequestId, String)>,
    pub(crate) reports: crate::exec::Reports,
    pub(crate) deletions: crate::exec::Deletions,
    pub(crate) time: Time,
    /// Up to when the clocks of the gates and jobs count.
    pub(crate) settled: Time,
    /// A clock left time out that a later daemon would take for time that passed.
    clocks_jumped: bool,
    pub(crate) sampler: Sampler,
    pub(crate) snapshot: HostSnapshot,
    pub(crate) pressure: Pressure,
    pub(crate) scheduler: Scheduler,
    pub(crate) memory: MemoryModel,
    pub(crate) controls: Controls,
    pub(crate) profile_set_at: Option<Timestamp>,
    pub(crate) enforcement: Enforcement,
    pub(crate) requests: BTreeMap<RequestId, RequestState>,
    pub(crate) jobs: BTreeMap<JobId, Job>,
    pub(crate) pools: Pools,
    pub(crate) hooks: Vec<HookProcess>,
    pub(crate) recovered_setups: BTreeMap<String, Running>,
    pub(crate) retired_leaves: BTreeSet<String>,
    pub(crate) orphans: BTreeMap<String, airspace_provision::InstanceRecord>,
    pub(crate) proposals: BTreeMap<String, Vec<PendingProposal>>,
    pub(crate) recent_repos: BTreeMap<String, Timestamp>,
    pub(crate) waits: BTreeMap<RequestId, Vec<WaitRecord>>,
    corrupt_wait_lines: u64,
    pub(crate) submissions: BTreeMap<String, RequestId>,
    /// Requests that ended and that `requests` does not hold any more.
    pub(crate) forgotten: BTreeMap<RequestId, Forgotten>,
    pub(crate) reconciling_until: u64,
    pub(crate) replaying: bool,
    /// Set while a restart settles work: what becomes ready then may have been ready for a while.
    pub(crate) recovering: bool,
    pub(crate) last_client: u64,
    pub(crate) keeping: Keeping,
    /// What was last logged about `maintenance.json`, so that no tick repeats it.
    pub(crate) maintenance_notice: Option<String>,
    pub(crate) pruning: Pruning,
    _lock: StateDirLock,
}

#[derive(Clone, Copy)]
pub(crate) struct Time {
    pub(crate) ms: u64,
    pub(crate) wall: Timestamp,
}

impl Time {
    pub(crate) fn read(deps: &EngineDeps) -> Self {
        Self {
            ms: deps.clock.now_ms(),
            wall: timestamp(deps.clock.wall()),
        }
    }
}

pub(crate) fn timestamp(time: SystemTime) -> Timestamp {
    Timestamp::try_from(time).unwrap_or(Timestamp::MIN)
}

pub(crate) fn elapsed(start: Timestamp, end: Timestamp) -> u64 {
    u64::try_from(end.duration_since(start).as_millis()).unwrap_or_default()
}

pub(crate) fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn count(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

pub(crate) fn scheduler_config(
    config: &airspace_model::MachineConfig,
) -> airspace_model::MachineConfig {
    config.clone()
}

fn refuse_claimed(state_dir: &Path) -> Result<(), EngineError> {
    let unit = match read_owner(state_dir) {
        Ok(None) => return Ok(()),
        Ok(Some(owner)) => owner.unit,
        // The file is the claim, so one this build cannot parse still counts.
        Err(StoreError::Json(_)) => None,
        Err(error) => return Err(error.into()),
    };
    Err(EngineError::DaemonOwned {
        state_dir: state_dir.to_path_buf(),
        unit,
    })
}

fn claim(deps: &EngineDeps) -> Result<(), EngineError> {
    let pid = std::process::id();
    let boot_id = deps.host.boot_id()?;
    let starttime = deps
        .host
        .start_token(pid)?
        .map_or(0, |token| token.starttime);
    let owner = daemon_owner(pid, boot_id, starttime, Path::new("/proc/self/cgroup"));
    write_owner(&deps.state_dir, &owner)?;
    Ok(())
}

fn daemon_owner(pid: u32, boot_id: String, starttime: u64, cgroup_file: &Path) -> DaemonOwner {
    DaemonOwner {
        pid,
        boot_id,
        starttime,
        version: env!("CARGO_PKG_VERSION").into(),
        unit: std::fs::read_to_string(cgroup_file)
            .ok()
            .and_then(|cgroup| service_unit(&cgroup)),
    }
}

fn service_unit(cgroup: &str) -> Option<String> {
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    path.rsplit('/')
        .find(|part| part.ends_with(".service"))
        .map(str::to_owned)
}

pub(crate) fn add_ms(ts: Timestamp, ms: u64) -> Option<Timestamp> {
    ts.checked_add(SignedDuration::from_millis(i64::try_from(ms).ok()?))
        .ok()
}

/// How much of its time limit a job has used.
pub(crate) struct JobClock {
    pub(crate) counted: Duration,
    start: Pace,
    changes: Vec<ProfileTime>,
    /// What the job's last row says is in force.
    pub(crate) recorded: Pace,
    /// What was added since the job was last seen to run, so that it may have ended meanwhile.
    unseen: Vec<(u64, Pace)>,
}

impl JobClock {
    pub(crate) fn new(start: Pace) -> Self {
        Self {
            counted: Duration::ZERO,
            recorded: start.clone(),
            start,
            changes: Vec::new(),
            unseen: Vec::new(),
        }
    }

    pub(crate) fn restored(time: JobTime) -> Self {
        Self {
            counted: Duration::from_millis(time.counted_ms),
            start: time.start,
            changes: time.changes,
            recorded: time.now,
            unseen: Vec::new(),
        }
    }

    fn time(&self, now: Pace) -> JobTime {
        JobTime {
            counted_ms: millis(self.counted),
            start: self.start.clone(),
            now,
            changes: self.changes.clone(),
        }
    }

    pub(crate) fn add(&mut self, ms: u64, pace: &Pace) {
        self.counted += self.share(ms, pace);
        if pace.profile != self.start.profile && ms > 0 {
            match self.held(pace) {
                Some(at) => self.changes[at].ms += ms,
                None => self.changes.push(ProfileTime {
                    profile: pace.profile.clone(),
                    ms,
                }),
            }
        }
        self.unseen.push((ms, pace.clone()));
    }

    pub(crate) fn seen_running(&mut self) {
        self.unseen.clear();
    }

    /// Takes out what was added after the job had ended.
    pub(crate) fn end(&mut self, mut since_end: u64) {
        while let Some((added, pace)) = self.unseen.pop() {
            let over = since_end.min(added);
            since_end -= over;
            self.counted = self.counted.saturating_sub(self.share(over, &pace));
            if let Some(at) = self.held(&pace) {
                self.changes[at].ms -= over;
                if self.changes[at].ms == 0 {
                    self.changes.remove(at);
                }
            }
        }
    }

    fn held(&self, pace: &Pace) -> Option<usize> {
        self.changes
            .iter()
            .position(|change| change.profile == pace.profile)
    }

    /// What `ms` count for. A limit of 0 only keeps new jobs from starting, so it slows none.
    fn share(&self, ms: u64, pace: &Pace) -> Duration {
        let slowed = pace.cpu > 0.0 && pace.cpu < self.start.cpu;
        let share = if slowed {
            pace.cpu / self.start.cpu
        } else {
            1.0
        };
        Duration::from_millis(ms).mul_f64(share)
    }
}

/// `None` when the profile stayed the one that the job started under.
pub(crate) fn profile_note(changes: &[ProfileTime]) -> Option<String> {
    let held: Vec<_> = changes
        .iter()
        .map(|change| format!("{} for {}", change.profile, spell(change.ms)))
        .collect();
    (!held.is_empty()).then(|| {
        format!(
            "the profile changed to {} while this ran",
            held.join(" and ")
        )
    })
}

pub(crate) fn spell(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms} ms");
    }
    let seconds = ms / 1_000;
    [
        (seconds / 3_600, "h"),
        (seconds / 60 % 60, "m"),
        (seconds % 60, "s"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, unit)| format!("{count} {unit}"))
    .collect::<Vec<_>>()
    .join(" ")
}

impl Engine {
    pub fn open(deps: EngineDeps) -> Result<Self, EngineError> {
        Self::open_keeping(deps, None)
    }

    /// Like [`Self::open`], but holds what queued work needs to launch in `inputs`, too.
    pub fn open_with_inputs(
        deps: EngineDeps,
        inputs: Arc<dyn InputStore>,
    ) -> Result<Self, EngineError> {
        Self::open_keeping(deps, Some(inputs))
    }

    fn open_keeping(
        mut deps: EngineDeps,
        inputs: Option<Arc<dyn InputStore>>,
    ) -> Result<Self, EngineError> {
        deps.spawner = Arc::new(RecordedExits(deps.spawner));
        if deps.in_process {
            refuse_claimed(&deps.state_dir)?;
        }
        let lock = lock_state_dir(&deps.state_dir)?;
        if deps.in_process {
            // A daemon may have claimed the folder and exited since the check above.
            refuse_claimed(&deps.state_dir)?;
        } else {
            claim(&deps)?;
        }
        let unreadable_runs = crate::legacy::clean_run_artifacts(&deps.state_dir);
        let (ledger, mut records) = Ledger::open(&deps.state_dir)?;
        let facts = deps.host.facts()?;
        let boot_id = deps.host.boot_id()?;
        let time = Time::read(&deps);
        let mut sampler = Sampler::default();
        let (snapshot, pressure) = sampler.sample(&deps, time)?;
        let controls = Controls::new(&deps.config);
        let mut memory = MemoryModel::new(&deps.config.memory, &deps.config.pressure);
        memory.set_cushion(controls.profile.margin);
        let rotate = deps.config.sampler.rotate_bytes;
        let mut waits = BTreeMap::new();
        // The append writer truncates an incomplete final row on open.
        let corrupt_wait_lines = load_waits(&deps.state_dir, &mut waits)?;
        let keeping = Keeping::new(inputs, deps.in_process);
        let mut engine = Self {
            waits_log: AppendLog::open(&deps.state_dir, WAIT_LOG, rotate)?,
            decisions_log: AppendLog::open(&deps.state_dir, "decisions.jsonl", rotate)?,
            logged_memory_waits: BTreeSet::new(),
            utilisation_log: AppendLog::open(&deps.state_dir, "utilisation.jsonl", rotate)?,
            estimates: Estimates::load_with_history_runs(
                &deps.state_dir,
                deps.config.memory.history_runs,
            )?,
            estimate_writer: EstimateWriter::default(),
            grow_broken: BTreeSet::new(),
            reports: crate::exec::Reports::default(),
            deletions: crate::exec::Deletions::under(deps.temp_root.clone()),
            scheduler: Scheduler::new(scheduler_config(&deps.config), facts.clone()),
            pools: Pools::new(deps.config.resources.idle_teardown),
            deps,
            waker: Waker::new()?,
            facts,
            boot_id,
            time,
            settled: time,
            clocks_jumped: false,
            ledger,
            sampler,
            snapshot,
            pressure,
            memory,
            controls,
            profile_set_at: None,
            enforcement: Enforcement::default(),
            requests: BTreeMap::new(),
            jobs: BTreeMap::new(),
            hooks: Vec::new(),
            recovered_setups: BTreeMap::new(),
            retired_leaves: BTreeSet::new(),
            orphans: BTreeMap::new(),
            proposals: BTreeMap::new(),
            recent_repos: BTreeMap::new(),
            waits,
            corrupt_wait_lines,
            submissions: BTreeMap::new(),
            forgotten: BTreeMap::new(),
            reconciling_until: 0,
            replaying: false,
            recovering: false,
            last_client: 0,
            keeping,
            maintenance_notice: None,
            pruning: Pruning::default(),
            _lock: lock,
        };
        let pruned = mark_pruned(&engine.deps.state_dir, &mut records);
        engine.reconcile(records, &unreadable_runs)?;
        engine.settle_pruned(&pruned);
        engine.quarantine_legacy_hooks();
        engine.reclaim_inputs();
        engine.forget_requests();
        engine.expire_controls()?;
        engine.recheck_enforcement();
        engine.update_admission_sample()?;
        for job in engine.jobs.values().filter(|job| job.reservation.is_some()) {
            if engine.disk_sensitive(job) {
                engine
                    .sampler
                    .disk
                    .record_heavy_or_unknown(job.spec.id.clone(), time.ms);
            }
        }
        engine.append(LedgerRecord::DaemonStarted {
            ts: time.wall,
            pid: std::process::id(),
        })?;
        Ok(engine)
    }

    /// Counts malformed wait log rows and the incomplete active tail skipped at startup.
    pub fn corrupt_wait_lines(&self) -> u64 {
        self.corrupt_wait_lines
    }

    pub fn tick(&mut self) -> Result<(), EngineError> {
        self.time = Time::read(&self.deps);
        (self.snapshot, self.pressure) = self.sampler.sample(&self.deps, self.time)?;
        // Before the profile can expire, since the time until now passed under it.
        self.settle_clocks();
        self.expire_controls()?;
        self.poll_jobs()?;
        self.poll_growth()?;
        self.record_clocks();
        self.poll_reports()?;
        self.estimate_writer
            .save_due(&self.estimates, &self.deps.state_dir, self.time.ms)?;
        self.poll_relays()?;
        self.note_setups();
        let stopped = self.starts_stopped();
        self.poll_hooks(stopped)?;
        self.collect_retired_leaves();
        self.note_kept_cpus();
        self.note_emptied_jobs();
        self.dispose_orphans()?;
        self.expire_requests()?;
        self.recheck_enforcement();
        self.update_admission_sample()?;
        self.memory
            .set_profile(&self.controls.active.name, self.controls.profile.memory);
        let holder = self.ready_holder().map(|(_, id)| id.control_group);
        let host = &self.deps.host;
        let update = self
            .memory
            .pressure_mut()
            .update_in(&self.snapshot, self.time.ms, || {
                let group = host.group_meminfo(holder.as_deref())?;
                Some((group.total, group.available))
            });
        if let Some(decision) = update.decision {
            self.record_decision(&decision)?;
        }
        self.maybe_stop()?;
        self.admit(stopped)?;
        self.record_utilisation()?;
        self.release_inputs();
        self.clean_up();
        Ok(())
    }

    /// Ends the wait in [`Self::run_loop`], so that it looks at its stop flag at once.
    pub fn waker(&self) -> Waker {
        self.waker.clone()
    }

    /// A sample for admission only, between two ticks: the processors' busy time, what each job used
    /// of it and what the add-ons say. Memory, pressure and disk readings stay those of the last tick.
    pub fn tick_admission(&mut self) -> Result<(), EngineError> {
        self.time = Time::read(&self.deps);
        self.settle_clocks();
        self.snapshot.cpu_busy = self.sampler.cpu_busy_now(&self.deps, self.time)?;
        self.refresh_job_cpu();
        self.poll_growth()?;
        let stopped = self.starts_stopped();
        self.admit(stopped)
    }

    /// How long until the next admission-only sample, while a part that can grow waits or runs.
    pub(crate) fn admission_interval(&self) -> Option<Duration> {
        self.scheduler.any_growable().then_some(GROW_SAMPLE)
    }

    /// Ticks at each sample and at once when a job ends.
    pub fn run_loop(&mut self, stop: &AtomicBool) -> Result<(), EngineError> {
        while !stop.load(Ordering::Acquire) {
            self.tick()?;
            let interval = self.time_to_sample();
            let sampled = Instant::now();
            while !stop.load(Ordering::Acquire) {
                let remaining = interval.saturating_sub(sampled.elapsed());
                if remaining.is_zero() {
                    break;
                }
                let between = self.admission_interval().filter(|&each| each < remaining);
                if self.wait(between.unwrap_or(remaining))? == Woken::JobEnded {
                    break;
                }
                if between.is_some() && sampled.elapsed() < interval {
                    self.tick_admission()?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn append(&mut self, record: LedgerRecord) -> Result<(), EngineError> {
        if self.replaying {
            return Ok(());
        }
        // Both are recorded before the limit they set applies.
        if matches!(
            record,
            LedgerRecord::ProfileSet { .. } | LedgerRecord::ConfigSet { .. }
        ) {
            self.settle_clocks();
        }
        self.ledger.append(record)?;
        Ok(())
    }

    pub(crate) fn pace(&self) -> Pace {
        Pace {
            profile: self.controls.active.name.clone(),
            cpu: self.controls.profile.cpu,
        }
    }

    /// Brings the clocks of all gates and jobs up to now. Has to come before anything ends a job or
    /// changes the profile, since what runs and the limit now are taken to have held since the last
    /// time.
    pub(crate) fn settle_clocks(&mut self) {
        let before = std::mem::replace(&mut self.settled, self.time);
        let passed = self.time.ms.saturating_sub(before.ms);
        let shown = self.time.wall.duration_since(before.wall).as_millis();
        self.clocks_jumped |= passed > MAX_SAMPLE_GAP_MS
            || shown.abs_diff(i128::from(passed)) > u128::from(MAX_SAMPLE_GAP_MS);
        let gap = passed.min(MAX_SAMPLE_GAP_MS);
        if gap == 0 {
            return;
        }
        let pace = self.pace();
        let mut ran: BTreeMap<&RequestId, u64> = BTreeMap::new();
        for job in self.jobs.values_mut().filter(|job| job.running.is_some()) {
            if let Some(clock) = &mut job.clock {
                clock.add(gap, &pace);
            }
        }
        for job in self.jobs.values().filter(|job| job.running.is_some()) {
            ran.insert(&job.spec.request, gap);
        }
        for hook in &self.hooks {
            let HookAction::Setup { job, .. } = &hook.action else {
                continue;
            };
            // During an upgrade a setup that ended stays in the list until the next daemon.
            let exit = self.deps.spawner.read_exit(&hook.running.exit);
            let since_end = exit
                .ok()
                .flatten()
                .map_or(0, |exit| elapsed(exit.ended_at, self.time.wall));
            if let Some(job) = self.jobs.get(job) {
                let longest = ran.entry(&job.spec.request).or_default();
                *longest = (*longest).max(gap.saturating_sub(since_end));
            }
        }
        for (id, request) in &mut self.requests {
            if request.gate.is_some() && request.result.is_none() && request.cancellation.is_none()
            {
                let ran = ran.get(id).copied().unwrap_or(0);
                request.time.ran_ms += ran;
                request.time.waited_ms += gap - ran;
            }
        }
    }

    /// Writes down the clock of each running job that a later daemon could not work out from its
    /// last row and the time since.
    fn record_clocks(&mut self) {
        let jumped = self.clocks_jumped;
        let pace = self.pace();
        let due: Vec<JobId> = self
            .jobs
            .iter()
            .filter(|(_, job)| {
                let changed = |clock: &JobClock| jumped || clock.recorded != pace;
                let running = job.running.as_ref();
                running.is_some_and(|run| !run.watch.emptied)
                    && job.clock.as_ref().is_some_and(changed)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            let running = self.jobs[&id].running.as_ref().unwrap();
            let row = self.start_row(&id, running);
            if let Err(error) = self.append(row) {
                eprintln!("airspace: warning: a restart may count time wrongly: {error}");
                return;
            }
            let clock = self.jobs.get_mut(&id).unwrap().clock.as_mut();
            clock.unwrap().recorded = pace.clone();
        }
        self.clocks_jumped = false;
    }

    pub(crate) fn time_spent(&self, id: &JobId) -> TimeSpent {
        let job = &self.jobs[id];
        let request = &self.requests[&job.spec.request];
        TimeSpent {
            at: self.time.wall,
            boot: self.boot_time(self.time.ms),
            job: job.clock.as_ref().map(|clock| clock.time(self.pace())),
            gate: request.gate.is_some().then_some(request.time),
        }
    }

    pub(crate) fn lag(&self) -> Lag {
        Lag {
            ended: self.sampler.ended_use(self.time.ms),
        }
    }

    pub(crate) fn sched_running(&self) -> Vec<RunningJob> {
        self.jobs
            .values()
            .filter_map(|job| {
                let threads = job.reservation.as_ref()?.threads;
                let (used, age_ms) = match &job.running {
                    Some(running) => running.watch.cpu.at(self.time.ms),
                    // Its resources are still being set up, so it is known to use nothing.
                    None => (Some(0.0), self.time.ms.saturating_sub(job.reserved_ms)),
                };
                Some(RunningJob {
                    job: job.spec.id.clone(),
                    request: job.spec.request.clone(),
                    threads,
                    used,
                    age_ms,
                })
            })
            .collect()
    }

    pub(crate) fn record_decision(&mut self, d: &Decision) -> Result<(), EngineError> {
        let job = d.job.as_ref().and_then(|id| self.jobs.get(id));
        self.decisions_log.append(&serde_json::json!({
            "ts": self.time.wall, "kind": d.kind.code(), "job": d.job, "would": d.would.code(),
            "enforced": d.enforced, "mem_available": d.mem_available, "cushion": d.cushion,
            "growth_sum": d.growth_sum, "estimate": d.estimate, "psi_some": d.psi_some,
            "psi_full": d.psi_full, "detail": d.detail, "memory_rule": self.deps.config.memory.mode,
            "repo": job.and_then(|job| job.spec.repo.as_ref()),
            "step": job.and_then(|job| job.spec.step.as_ref()),
        }))?;
        Ok(())
    }

    fn maybe_stop(&mut self) -> Result<(), EngineError> {
        let victims: Vec<_> = self
            .jobs
            .values()
            .filter_map(|job| {
                let running = job.running.as_ref()?;
                if running.stop.is_some() {
                    return None;
                }
                Some(Victim {
                    job: job.spec.id.clone(),
                    rerunnable: job.spec.rerunnable,
                    preemptible: job.spec.preemptible,
                    resident: running.resident,
                    elapsed_ms: elapsed(running.started, self.time.wall),
                })
            })
            .collect();
        if let Some(stop) = self
            .memory
            .pressure_mut()
            .pick_victim(&victims, self.time.ms)
        {
            self.record_decision(&stop.decision)?;
            if self.deps.config.memory.mode == MemoryMode::Enforce {
                self.stop_job(&stop.job, StopReason::Pressure)?;
            } else {
                self.memory.pressure_mut().victim_exited(&stop.job);
            }
        }
        Ok(())
    }

    fn admit(&mut self, stopped: bool) -> Result<(), EngineError> {
        let reconciling = self.time.ms < self.reconciling_until
            && (!self.recovered_setups.is_empty()
                || self
                    .jobs
                    .values()
                    .any(|job| job.running.as_ref().is_some_and(|running| running.adopted)));
        let held = if stopped {
            Some((WaitReason::Hold, UPGRADING))
        } else {
            reconciling.then_some((WaitReason::Reconciling, "waiting for restarted jobs"))
        };
        self.logged_memory_waits
            .retain(|id| self.jobs.get(id).is_some_and(|job| job.wait.is_some()));
        let mut deferred = BTreeMap::new();
        let mut positions = BTreeMap::new();
        let waits = loop {
            self.charge_growth();
            let running = self.sched_running();
            self.controls.own_limits = self.own_limits();
            // Nothing that holds new starts back lets a running job widen either.
            let may_grow = held.is_none()
                && self.sampler.disk_wait.is_none()
                && self.memory.pressure().state() == PressureState::Open;
            let growing = if may_grow { self.growing() } else { Vec::new() };
            let plan = self.scheduler.plan_growing(
                &self.snapshot,
                self.time.ms,
                &self.controls,
                &running,
                self.lag(),
                &|port| self.deps.ports.is_free(port),
                &growing,
            );
            if positions.is_empty() {
                for wait in &plan.waits {
                    positions.insert(wait.job.clone(), wait.position);
                }
                let depth = count(plan.waits.len() + plan.candidates.len());
                let mut candidate_positions = (1..=depth)
                    .filter(|position| !plan.waits.iter().any(|wait| wait.position == *position));
                for candidate in &plan.candidates {
                    positions.insert(
                        candidate.job.clone(),
                        candidate_positions.next().unwrap_or(depth),
                    );
                }
            }
            let mut rejected = false;
            for candidate in plan.candidates {
                let id = candidate.job.clone();
                // A start that could not be recorded ends its whole request.
                if !self.jobs.contains_key(&id) {
                    continue;
                }
                if let Some(wait) = self.candidate_wait(candidate, held.as_ref())? {
                    self.scheduler.remove(&id);
                    deferred.insert(id, wait);
                    rejected = true;
                }
            }
            if !rejected || held.is_some() || plan.waits.is_empty() {
                for (id, threads) in plan.growth {
                    self.give_threads(&id, threads);
                }
                break plan.waits;
            }
        };

        let mut remaining = Vec::with_capacity(deferred.len() + waits.len());
        for wait in waits {
            let (reason, detail, need) = match &held {
                Some((reason, detail)) => {
                    (reason.clone(), stopped.then(|| String::from(*detail)), None)
                }
                None => match (wait.reason == WaitReason::GateLimit)
                    .then(|| self.own_wait(&wait.job))
                    .flatten()
                {
                    Some((reason, detail)) => (reason, Some(detail), None),
                    None => (wait.reason, wait.detail, Some(wait.need)),
                },
            };
            remaining.push((wait.job, reason, detail, need));
        }
        for (id, (reason, detail)) in deferred {
            let Some(job) = self.jobs.get(&id) else {
                continue;
            };
            if job.ready_at.is_none() {
                self.scheduler
                    .enqueue(job.spec.clone(), job.uses.clone(), job.enqueued_ms);
            }
            remaining.push((id, reason, Some(detail), None));
        }
        remaining.retain(|(id, ..)| self.jobs.contains_key(id));
        remaining.sort_by_key(|(id, ..)| positions.get(id).copied());
        let depth = count(remaining.len());
        for (index, (id, reason, detail, need)) in remaining.into_iter().enumerate() {
            self.record_wait(&id, &reason, detail, count(index + 1), depth, need)?;
        }
        self.send_fail_fast();
        Ok(())
    }

    fn disk_sensitive(&self, job: &Job) -> bool {
        let heavy = self.deps.config.memory.heavy;
        if airspace_sched::is_heavy(&job.spec, heavy, self.facts.threads) {
            return true;
        }
        let repo = &self.requests[&job.spec.request].timing.key;
        let root = job
            .spec
            .repo
            .as_deref()
            .unwrap_or(&job.spec.cwd)
            .to_string_lossy();
        let mut class = match job.shard.as_ref().map(|shard| &shard.program) {
            Some(airspace_gate::Program::Shell(program)) => {
                let tool = program.split_whitespace().next().unwrap_or_default();
                airspace_model::class_key_for(&[tool.to_owned()], repo)
            }
            _ => airspace_model::class_key_for(&job.spec.argv, repo),
        };
        let mut peaks = self.estimates.peaks(&class);
        if peaks.is_empty() {
            class.repo = root.to_string();
            peaks = self.estimates.peaks(&class);
        }
        if let Some(peak) = peaks.iter().max() {
            return *peak >= heavy;
        }
        !job.shard.as_ref().is_some_and(|shard| {
            shard.units.iter().any(|unit| {
                self.estimates
                    .stored_unit(repo, &shard.step, unit)
                    .is_some()
                    || self
                        .estimates
                        .stored_unit(&root, &shard.step, unit)
                        .is_some()
            })
        })
    }

    fn candidate_wait(
        &mut self,
        candidate: airspace_sched::Candidate,
        held: Option<&(WaitReason, &str)>,
    ) -> Result<Option<(WaitReason, String)>, EngineError> {
        if let Some((reason, detail)) = held {
            return Ok(Some((reason.clone(), String::from(*detail))));
        }
        let id = &candidate.job;
        if let Some(wait) = self.launch_wait(id) {
            return Ok(Some(wait));
        }
        if let Some(wait) = self.mem_flag_wait(&self.jobs[id]) {
            return Ok(Some(wait));
        }
        let sensitive = self.disk_sensitive(&self.jobs[id]);
        if sensitive
            && self
                .sampler
                .disk
                .holds_heavy_or_unknown(self.time.ms, millis(self.deps.config.disk.heavy_gap))
            && let Some(detail) = self.sampler.disk_wait.clone()
        {
            return Ok(Some((WaitReason::Pressure, detail)));
        }
        let estimate = self.job_estimate(&self.jobs[id]);
        let assessment = self.memory.assess(
            id,
            &estimate,
            &self.snapshot,
            &self.memory_growth(),
            &[],
            self.time.ms,
        );
        if let MemVerdict::Wait { reason, detail } = assessment.verdict
            && assessment.decision.enforced
        {
            if !self.logged_memory_waits.contains(id) {
                self.record_decision(&assessment.decision)?;
                self.logged_memory_waits.insert(id.clone());
            }
            return Ok(Some((reason, detail)));
        }
        self.record_decision(&assessment.decision)?;
        let id = id.clone();
        let wait = self.admit_candidate(candidate, estimate)?;
        if sensitive
            && self
                .jobs
                .get(&id)
                .is_some_and(|job| job.reservation.is_some())
        {
            self.sampler.disk.record_heavy_or_unknown(id, self.time.ms);
        }
        Ok(wait)
    }
}

#[cfg(test)]
mod tests {
    use super::{EstimateWriter, Estimates, daemon_owner, service_unit};

    #[test]
    fn a_writer_thread_that_cannot_start_leaves_the_estimates_to_be_saved_again() {
        let state = tempfile::tempdir().unwrap();
        let estimates = Estimates::load(state.path()).unwrap();
        let mut writer = EstimateWriter {
            dirty: true,
            // No host can map a stack this large, so the start fails as it does out of threads.
            stack_size: Some(usize::MAX / 2),
            ..EstimateWriter::default()
        };
        writer.save_due(&estimates, state.path(), 0).unwrap();
        assert!(writer.dirty);
        writer.stack_size = None;
        writer.save_due(&estimates, state.path(), 5_000).unwrap();
        writer.collect();
        assert!(state.path().join("estimates.json").is_file());
    }

    #[test]
    fn the_daemon_record_names_the_unit_in_its_cgroup_file() {
        let dir = tempfile::tempdir().unwrap();
        let cgroup = dir.path().join("cgroup");
        std::fs::write(&cgroup, "0::/app.slice/airspace-x.service\n").unwrap();

        let owner = daemon_owner(1, "boot".into(), 2, &cgroup);

        assert_eq!(owner.unit.as_deref(), Some("airspace-x.service"));
    }

    #[test]
    fn the_unit_is_the_last_service_in_the_cgroup_path() {
        for (cgroup, unit) in [
            (
                "0::/user.slice/user@1000.service/app.slice/airspace.service\n",
                Some("airspace.service"),
            ),
            (
                "0::/user.slice/user@1000.service/app.slice/x.service/daemon\n",
                Some("x.service"),
            ),
            ("0::/user.slice/session-2.scope\n", None),
            ("1:name=systemd:/a.service\n", None),
        ] {
            assert_eq!(service_unit(cgroup).as_deref(), unit, "{cgroup}");
        }
    }
}
