use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use airspace_gate::{GuardRule, InterruptKind, ShardOutcome, ShardSpec};
use airspace_host::{NOT_LAUNCHED, StartToken};
use airspace_model::{JobId, JobSpec, RequestId, StartsHold, ThreadsHold};
use airspace_proto::{Outcome, ShardWait, WaitEvent, WaitRecord};
use airspace_provision::{HookOutput, InstanceRecord};
use airspace_sched::{Candidate, Holder, ResourceKey, ResourceKind};
use airspace_store::history::{Scan, visit_logs};
use airspace_store::ledger::{BootTime, GateTime, JobGroup, JobTime, TimeSpent};
use airspace_store::{LedgerRecord, RequestResult, RunManifest};
use jiff::Timestamp;

use crate::control::STARTS;
use crate::engine::{JobClock, MAX_SAMPLE_GAP_MS, Time, elapsed, millis, profile_note};
use crate::exec::{
    Finished, GROW_RESTART, HookAction, HookRecord, Job, LIMIT_REASON, LOST, LOST_UNPROVEN,
    LaunchRecord, ProcessState, Running, Stop, StopReason, TIMEOUT, Watch, exit_path, lost,
    recorded_stop,
};
use crate::inputs::{LaunchInputs, refill, refused};
use crate::requests::{
    Caller, Deadline, Inputs, MISSING_ENV, Submission, inputs_lost, safe_component,
};
use crate::{Engine, EngineError};

pub(crate) const WAIT_LOG: &str = "waits.jsonl";

/// The bytes to rewrite `plan.json` with, or `None` when it is already current.
pub(crate) fn clean_legacy_plan(path: &Path, bytes: &[u8]) -> Result<Option<Vec<u8>>, EngineError> {
    let value: serde_json::Value = serde_json::from_slice(bytes)?;
    let plans = std::iter::once(&value["plan"])
        .chain(value["prove"]["plans"].as_array().into_iter().flatten());
    let has_env = plans
        .flat_map(|plan| plan["steps"].as_array().into_iter().flatten())
        .flat_map(|step| step["shards"].as_array().into_iter().flatten())
        .any(|shard| shard.get("env").is_some());
    let has_declaration =
        value.get("declaration").is_some_and(|text| !text.is_null()) && !closed_to_older(&value);
    if !has_declaration && !has_env {
        return Ok(None);
    }
    let plan = stored_gate(path, value)?;
    Ok(Some(airspace_store::record_bytes(&plan)?))
}

/// Stands where the oldest plans kept the repo declaration. An older version parses a plan in full
/// before it replays anything only when this key is there. Without the guard limit that parse fails,
/// which marks the file as unreadable; found any later, the failure would stop the start.
const CLOSED_TO_OLDER: &str =
    "the guard re-ran a failed shard, which an older airspace cannot replay";

fn closed_to_older(value: &serde_json::Value) -> bool {
    let plan = &value["plan"];
    plan.get("guard_reruns").is_some() && plan.get("guard_max_units").is_none()
}

/// Plans written before resources were stored carry only the repo declaration text, so the
/// resource map is rebuilt from it here for every reader, whether or not the file is rewritten.
fn stored_gate(path: &Path, value: serde_json::Value) -> Result<StoredGate, EngineError> {
    let closed = closed_to_older(&value);
    let mut plan: StoredGate = serde_json::from_value(value)?;
    if let Some(text) = plan.declaration.take()
        && !closed
    {
        let declaration =
            airspace_decl::parse_repo(&text, &path.with_file_name(airspace_decl::REPO_FILE))?;
        plan.resources = declaration
            .resources
            .into_iter()
            .map(|(name, resource)| (name, StoredResource(resource)))
            .collect();
    }
    Ok(plan)
}

#[derive(Default)]
struct Replay {
    ready: HashMap<RequestId, Vec<ShardSpec>>,
    completed: HashMap<RequestId, Timestamp>,
    finishes: HashMap<JobId, String>,
    instances: BTreeMap<String, SavedInstance>,
    instances_created: usize,
    inputs: HashMap<RequestId, Result<LaunchInputs, String>>,
    /// The waits of the jobs of ended requests whose jobs are still shown.
    ended_waits: HashMap<JobId, Vec<ShardWait>>,
    clocks: Clocks,
}

/// The clocks of the gates that have not ended and of the jobs that run, as last recorded.
#[derive(Default)]
struct Clocks {
    gates: HashMap<RequestId, GateClock>,
    jobs: HashMap<JobId, (Moment, JobTime)>,
    gate_of: HashMap<JobId, RequestId>,
}

struct GateClock {
    time: GateTime,
    at: Moment,
    /// The last moment that the engine's clock can place.
    placed_ms: Option<u64>,
    /// Jobs that run or are being set up.
    running: BTreeSet<JobId>,
}

#[derive(Clone, Copy)]
struct Moment {
    wall: Timestamp,
    /// On the engine's clock, which setting the wall clock does not move.
    ms: Option<u64>,
}

impl Moment {
    fn since(self, earlier: Self) -> u64 {
        match (self.ms, earlier.ms) {
            (Some(now), Some(then)) => now.saturating_sub(then),
            _ => elapsed(earlier.wall, self.wall),
        }
    }
}

impl GateClock {
    fn until(&self, now: Moment) -> u64 {
        let most = now.ms.zip(self.placed_ms);
        let most = most.map_or(u64::MAX, |(now, placed)| now.saturating_sub(placed));
        now.since(self.at).min(most)
    }

    fn go_on(&mut self, to: Moment) {
        let passed = self.until(to);
        if self.running.is_empty() {
            self.time.waited_ms += passed;
        } else {
            self.time.ran_ms += passed;
        }
        self.at = to;
        self.placed_ms = to.ms.or(self.placed_ms);
    }
}

struct SavedInstance {
    repo: PathBuf,
    resource: String,
    /// The job it was set up for.
    job: Option<JobId>,
    /// Its place among all instances ever created.
    created: usize,
}

/// What a waiting shard had been given when the earlier daemon stopped.
#[derive(Default)]
struct Provisioned {
    /// The instances set up for it, with the place of each among all created.
    setups: Vec<(usize, InstanceRecord, HookRecord)>,
    reused: Vec<String>,
}

/// Counts the rows that cannot be read. It loads none, because only the replay of the ledger tells
/// which requests still need theirs.
pub(crate) fn load_waits(
    state_dir: &Path,
    _waits: &mut BTreeMap<RequestId, Vec<WaitRecord>>,
) -> Result<u64, EngineError> {
    let mut corrupt_lines = 0;
    for name in ["waits.jsonl.1", WAIT_LOG] {
        let file = match File::open(state_dir.join(name)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? > 0 {
            match serde_json::from_slice::<WaitRecord>(&line) {
                Ok(_) if name != WAIT_LOG || line.ends_with(b"\n") => {}
                _ => corrupt_lines += 1,
            }
            line.clear();
        }
    }
    Ok(corrupt_lines)
}

impl Engine {
    pub(crate) fn reconcile(
        &mut self,
        mut records: Vec<LedgerRecord>,
        unreadable_runs: &BTreeSet<RequestId>,
    ) -> Result<(), EngineError> {
        self.use_boot_clock();
        self.settled = self.time;
        let mut replay = Replay::default();
        let mut unrequeued = BTreeMap::new();
        for record in &mut records {
            match record {
                LedgerRecord::RequestFinished { ts, result } => {
                    let id = result_id(result);
                    // Unclaimed proposals must survive until expire_requests stores them.
                    if let RequestResult::Gate(gate) = result
                        && !self.is_retained(*ts)
                        && self.ledger.holds_finish(&id)
                    {
                        gate.steps = Vec::new();
                    }
                    replay.completed.insert(id, *ts);
                }
                LedgerRecord::JobRequeued { job, reason, .. } if reason != NOT_LAUNCHED => {
                    replay.finishes.insert(job.clone(), reason.clone());
                    unrequeued.remove(job);
                }
                LedgerRecord::JobFinished {
                    ts,
                    job,
                    requeue: Some(reason),
                    ..
                } => {
                    unrequeued.insert(job.clone(), (*ts, reason.clone()));
                }
                _ => {}
            }
        }
        for (job, (_, reason)) in &unrequeued {
            replay.finishes.insert(job.clone(), reason.clone());
        }
        replay.inputs = self.stored_inputs(&records, &replay.completed);
        self.restore_waits(&records, &mut replay)?;
        self.replaying = true;
        for record in records {
            self.replay_clocks(&record, &mut replay);
            self.replay_record(record, &mut replay, unreadable_runs)?;
        }
        self.replaying = false;
        self.mark_waiting_growable();
        for (id, clock) in &replay.clocks.gates {
            if let Some(request) = self.requests.get_mut(id) {
                request.time = clock.time;
            }
        }
        for (job, (ts, reason)) in unrequeued {
            self.append(LedgerRecord::JobRequeued { ts, job, reason })?;
        }
        self.adopt_running_groups();
        self.restore_live_leases()?;
        self.restore_instances(replay.instances)?;
        self.restore_pending(replay.ready)?;
        self.recovering = true;
        // After the cancels, which stop a gate's clock.
        let ran = self.count_downtime(replay.clocks)?;
        self.restore_running(&ran)?;
        self.reconciling_until = self.time.ms.saturating_add(30_000);
        self.dispose_orphans()?;
        self.settle_requests()?;
        self.recovering = false;
        // Last, because a job that turns out not to have run takes back its request's start.
        for id in self.active_requests() {
            self.await_client(&id);
        }
        // A daemon that died after a gate ended did not get to its folder.
        let ids: Vec<RequestId> = self.requests.keys().cloned().collect();
        for id in ids {
            self.remove_gate_folder(&id);
        }
        self.delete_left_tmpdirs();
        self.expire_requests()?;
        self.release_history();
        Ok(())
    }

    /// Loads the waits of the requests that have not ended, and of the others only what a restored
    /// job or a forgotten request shows.
    fn restore_waits(
        &mut self,
        records: &[LedgerRecord],
        replay: &mut Replay,
    ) -> Result<(), EngineError> {
        let submitted: HashMap<_, _> = records
            .iter()
            .filter_map(|record| match record {
                LedgerRecord::RequestSubmitted { id, ts, .. } => Some((id.as_str(), (id, *ts))),
                _ => None,
            })
            .collect();
        let mut profiles = BTreeMap::new();
        let mut waits = BTreeMap::<RequestId, Vec<WaitRecord>>::new();
        visit_logs(
            Scan::new(&|| false),
            &self.deps.state_dir,
            WAIT_LOG,
            |_| true,
            |row: WaitRecord| {
                let Some(&(id, start)) = submitted.get(row.id.as_str()) else {
                    return ControlFlow::Continue(());
                };
                if !self.is_own_wait(start, &row) {
                    return ControlFlow::Continue(());
                }
                if let Some(ended) = replay.completed.get(id) {
                    if let (WaitEvent::Admit | WaitEvent::Leave, Some(ms)) =
                        (row.event, row.waited_ms)
                        && self.is_retained(*ended)
                    {
                        replay
                            .ended_waits
                            .entry(JobId(row.job))
                            .or_default()
                            .push(ShardWait {
                                reason: row.reason,
                                ms,
                            });
                    }
                    profiles.insert(id.clone(), row.mode);
                } else {
                    waits.entry(id.clone()).or_default().push(row);
                }
                ControlFlow::Continue(())
            },
        )?;
        self.waits = waits;
        self.pruning.last_profiles = profiles;
        Ok(())
    }

    fn moment(&self, spent: &TimeSpent) -> Moment {
        Moment {
            wall: spent.at,
            ms: self.engine_ms(spent.boot.as_ref()),
        }
    }

    fn replay_clocks(&self, record: &LedgerRecord, replay: &mut Replay) {
        let clocks = &mut replay.clocks;
        let (ts, job, spent, runs) = match record {
            LedgerRecord::RequestSubmitted {
                ts,
                id,
                request,
                boot,
                ..
            } => {
                let is_gate = !matches!(**request, airspace_proto::Request::SubmitRun { .. });
                if is_gate && !replay.completed.contains_key(id) {
                    let ms = self.engine_ms(boot.as_ref());
                    let clock = GateClock {
                        time: GateTime::default(),
                        at: Moment { wall: *ts, ms },
                        placed_ms: ms,
                        running: BTreeSet::new(),
                    };
                    clocks.gates.insert(id.clone(), clock);
                }
                return;
            }
            LedgerRecord::JobQueued { job, .. } => {
                if clocks.gates.contains_key(&job.request) {
                    clocks.gate_of.insert(job.id.clone(), job.request.clone());
                }
                return;
            }
            // Its setup starts at once.
            LedgerRecord::InstanceCreated {
                ts, job: Some(job), ..
            } => (ts, job, None, true),
            LedgerRecord::JobStarted { ts, job, spent, .. } => (ts, job, spent.as_ref(), true),
            LedgerRecord::JobFinished { ts, job, spent, .. } => (ts, job, spent.as_ref(), false),
            LedgerRecord::JobRequeued { ts, job, reason } if reason == NOT_LAUNCHED => {
                (ts, job, None, false)
            }
            _ => return,
        };
        let at = spent.map_or(
            Moment {
                wall: *ts,
                ms: None,
            },
            |spent| self.moment(spent),
        );
        let time = spent.and_then(|spent| spent.job.clone());
        match time.filter(|_| runs) {
            Some(time) => clocks.jobs.insert(job.clone(), (at, time)),
            None => clocks.jobs.remove(job),
        };
        let gate = clocks.gate_of.get(job);
        let Some(clock) = gate.and_then(|id| clocks.gates.get_mut(id)) else {
            return;
        };
        clock.go_on(at);
        if let Some(time) = spent.and_then(|spent| spent.gate) {
            clock.time = time;
        }
        if runs {
            clock.running.insert(job.clone());
        } else {
            clock.running.remove(job);
        }
    }

    /// Goes on with the clocks from where the last rows left them, through the time that no daemon
    /// ran. Returns how long its gate had run by the end of each job that has ended.
    fn count_downtime(&mut self, clocks: Clocks) -> Result<HashMap<JobId, u64>, EngineError> {
        let now = Moment {
            wall: self.time.wall,
            ms: Some(self.time.ms),
        };
        let mut ran = HashMap::<RequestId, u64>::new();
        let mut ran_by_end = HashMap::new();
        let running: Vec<_> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.running.is_some())
            .map(|(id, job)| (id.clone(), job.spec.request.clone()))
            .collect();
        let pace = self.pace();
        for (id, request) in running {
            let mut process = self.jobs.get_mut(&id).unwrap().running.take().unwrap();
            let state = self.process_state(&mut process);
            let started = process.started;
            let job = self.jobs.get_mut(&id).unwrap();
            job.running = Some(process);
            let state = state?;
            let mut clock = if let Some((at, time)) = clocks.jobs.get(&id) {
                // A switch just before the end of the earlier daemon has no row of the job yet. A
                // default changed in the machine file is no switch, and leaves the past as it was.
                let switched = self.profile_set_at.is_some_and(|set| set >= at.wall);
                let last = if switched {
                    pace.clone()
                } else {
                    time.now.clone()
                };
                let mut clock = JobClock::restored(time.clone());
                clock.add(ran_until(&state, now.since(*at), now), &last);
                clock
            } else {
                let mut clock = JobClock::new(pace.clone());
                clock.add(ran_until(&state, elapsed(started, now.wall), now), &pace);
                clock
            };
            // Any time after the end is left out already.
            clock.seen_running();
            job.clock = Some(clock);
            if let Some(gate) = clocks.gates.get(&request) {
                let passed = ran_until(&state, gate.until(now), now);
                let longest = ran.entry(request).or_default();
                *longest = (*longest).max(passed);
                if matches!(state, ProcessState::Finished(_)) {
                    ran_by_end.insert(id, gate.time.ran_ms + passed);
                }
            }
        }
        let mut hooks = std::mem::take(&mut self.hooks);
        for hook in &mut hooks {
            let HookAction::Setup { job, .. } = &hook.action else {
                continue;
            };
            let request = &self.jobs[job].spec.request;
            if let Some(gate) = clocks.gates.get(request) {
                let state = self.process_state(&mut hook.running)?;
                let passed = ran_until(&state, gate.until(now), now);
                let longest = ran.entry(request.clone()).or_default();
                *longest = (*longest).max(passed);
            }
        }
        self.hooks = hooks;
        for (id, gate) in clocks.gates {
            let request = self.requests.get_mut(&id);
            if let Some(request) = request.filter(|request| request.cancellation.is_none()) {
                let ran = ran.remove(&id).unwrap_or(0);
                request.time.ran_ms += ran;
                request.time.waited_ms += gate.until(now).saturating_sub(ran);
            }
        }
        Ok(ran_by_end)
    }

    fn is_retained(&self, finished: Timestamp) -> bool {
        elapsed(finished, self.time.wall) < millis(self.deps.config.queue.result_retention)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the ledger variants are replayed in one match"
    )]
    fn replay_record(
        &mut self,
        record: LedgerRecord,
        replay: &mut Replay,
        unreadable_runs: &BTreeSet<RequestId>,
    ) -> Result<(), EngineError> {
        match record {
            LedgerRecord::RequestSubmitted {
                ts,
                id,
                request,
                fingerprint,
                rejoin_ms,
                inputs,
                boot,
            } => {
                let submission = Submission {
                    fingerprint,
                    rejoin_ms,
                    submitted: ts,
                    boot,
                    inputs,
                };
                self.restore_request(&id, *request, submission, replay, unreadable_runs)?;
            }
            LedgerRecord::JobQueued { ts, job, boot } => {
                self.restore_queue(*job, ts, boot.as_ref(), replay)?;
            }
            LedgerRecord::JobStarted {
                ts,
                job,
                pid,
                start_token,
                leaf,
                group,
                ..
            } => {
                // A second row of one start only has a later time.
                if self.jobs.get(&job).is_some_and(|job| job.running.is_none()) {
                    self.restore_start(
                        &job,
                        ts,
                        pid,
                        StartToken {
                            boot_id: start_token.boot_id,
                            starttime: start_token.starttime,
                        },
                        leaf.zip(group),
                    )?;
                }
            }
            LedgerRecord::JobFinished {
                ts,
                reason,
                job,
                outcome,
                exit_code,
                duration_ms,
                peak_bytes,
                spent,
                ..
            } => {
                if self.jobs.contains_key(&job) {
                    let time = spent.and_then(|spent| spent.job);
                    let finish = Finished {
                        profile_note: time
                            .filter(|_| outcome == Outcome::Failed)
                            .and_then(|time| profile_note(&time.changes)),
                        reason,
                        at: ts,
                        code: exit_code,
                        outcome,
                        duration: duration_ms,
                        peak: peak_bytes,
                    };
                    self.restore_finish(
                        &job,
                        finish,
                        replay.finishes.get(&job).map(String::as_str),
                    )?;
                }
            }
            LedgerRecord::JobRequeued { job, reason, .. } if reason == NOT_LAUNCHED => {
                if self.jobs.get(&job).is_some_and(|job| job.running.is_some()) {
                    self.clear_start(&job);
                }
            }
            LedgerRecord::RequestFinished { ts, result } => {
                let id = result_id(&result);
                if let Some(request) = self.requests.get_mut(&id) {
                    if let RequestResult::Gate(gate) = &result {
                        self.recent_repos.insert(gate.repo.clone(), ts);
                    }
                    request.result = Some(result);
                    request.finished = Some(ts);
                    self.controls.gate_limits.remove(&id);
                    // A submission that failed part way leaves queued records that nothing closes.
                    self.drop_unstarted_jobs(&id);
                }
            }
            LedgerRecord::ProfileSet {
                ts,
                name,
                source,
                until,
                custom,
            } => {
                if custom.is_some() || self.deps.config.profile(&name).is_some() {
                    self.set_profile(name, source, until, ts, custom)?;
                }
            }
            LedgerRecord::HoldSet {
                purpose,
                threads,
                until,
                ..
            } => {
                if purpose == STARTS {
                    self.controls.holds.starts = Some(StartsHold { until });
                } else if let Some(until) = until {
                    self.controls
                        .holds
                        .threads
                        .insert(purpose, ThreadsHold { threads, until });
                }
            }
            LedgerRecord::HoldReleased { purpose, .. } => self.release(&purpose)?,
            LedgerRecord::LimitSet { id, threads, .. } => self.apply_limit(id, threads),
            LedgerRecord::Attached {
                id,
                output,
                rejoin_ms,
                ..
            } => {
                if let Some(request) = self.requests.get_mut(&id) {
                    request.detached = None;
                    request.rejoin_ms = rejoin_ms.or(request.rejoin_ms);
                }
                if output {
                    self.end_ready_hold(&id);
                }
            }
            LedgerRecord::Detached {
                ts,
                id,
                told_queued,
                ready,
            } => {
                if let Some(request) = self.requests.get_mut(&id) {
                    request.caller = if told_queued {
                        Caller::ToldQueued
                    } else {
                        Caller::Known
                    };
                    request.fail_fast_pending &= !told_queued;
                    request.detached = (!told_queued).then_some(ts);
                }
                if let Some(ready) = ready {
                    self.restore_ready_hold(&id, &ready, ts);
                }
            }
            LedgerRecord::ProposalPending { repo, proposal, .. } => {
                // Older engines recorded proposals before the finished result.
                if let Some(request) = self.requests.get_mut(&RequestId(proposal.gate.clone()))
                    && request.finished.is_none()
                {
                    request.mark_proposals_handled();
                }
                self.remember_proposal(&repo.to_string_lossy(), proposal);
            }
            LedgerRecord::ProposalResolved {
                repo, step, unit, ..
            } => self.forget_proposal(&repo.to_string_lossy(), &step, &unit),
            LedgerRecord::InstanceCreated {
                name,
                repo,
                resource,
                job,
                ..
            } => {
                if safe_component(&name) {
                    let saved = SavedInstance {
                        repo,
                        resource,
                        job,
                        created: replay.instances_created,
                    };
                    replay.instances_created += 1;
                    replay.instances.insert(name, saved);
                }
            }
            LedgerRecord::InstanceDestroyed { name, .. } => {
                replay.instances.remove(&name);
            }
            _ => {}
        }
        Ok(())
    }

    fn restore_request(
        &mut self,
        id: &RequestId,
        request: airspace_proto::Request,
        submission: Submission,
        replay: &mut Replay,
        unreadable_runs: &BTreeSet<RequestId>,
    ) -> Result<(), EngineError> {
        let ts = submission.submitted;
        let retained = replay
            .completed
            .get(id)
            .is_none_or(|finished| self.is_retained(*finished));
        let finished = replay.completed.contains_key(id);
        let mut gate = if matches!(request, airspace_proto::Request::SubmitRun { .. })
            || !retained
            || (finished && (unreadable_runs.contains(id) || !self.run_dir(id).exists()))
        {
            None
        } else {
            let caller_env = match replay.inputs.get(id) {
                Some(Ok(stored)) => stored.options.caller_env.clone(),
                _ => BTreeMap::new(),
            };
            self.restore_gate(id, &request, ts, finished, &caller_env)?
        };
        let mut inputs = replay
            .inputs
            .remove(id)
            .unwrap_or_else(|| Err(MISSING_ENV.into()));
        if let (Ok(stored), Some(gate)) = (&inputs, &mut gate) {
            if refill(gate, stored) {
                gate.run = self.gate_run(&gate.plan, id, ts, gate.max_requeues);
            } else {
                inputs = Err(refused("plan"));
            }
        }
        match inputs {
            Ok(stored) => {
                self.insert_request(id.clone(), stored.request, gate, submission)?;
                let state = self.requests.get_mut(id).unwrap();
                state.inputs = Inputs::Restored;
                state.caller_env = stored.options.caller_env;
                state.repro_env = stored.repro_env.map(|repro| repro.gate);
            }
            Err(why) => {
                self.insert_request(id.clone(), request, gate, submission)?;
                if why != MISSING_ENV {
                    self.discard_inputs_of(id);
                }
                self.requests.get_mut(id).unwrap().inputs = Inputs::Lost(why);
            }
        }
        if !retained {
            self.requests.get_mut(id).unwrap().expired = true;
        }
        Ok(())
    }

    /// Takes a run that waits only for a client off the queue, as it was when it was recorded.
    fn restore_ready_hold(&mut self, id: &RequestId, since: &BootTime, recorded: Timestamp) {
        let since = self
            .engine_ms(Some(since))
            .and_then(|ms| self.wall_at(ms))
            .unwrap_or(recorded);
        for job in self.jobs.values_mut().filter(|job| job.spec.request == *id) {
            job.ready_at = Some(since);
            self.scheduler.remove(&job.spec.id);
        }
    }

    fn end_ready_hold(&mut self, id: &RequestId) {
        for job in self.jobs.values_mut().filter(|job| job.spec.request == *id) {
            if job.ready_at.take().is_some() {
                self.scheduler
                    .enqueue(job.spec.clone(), job.uses.clone(), job.enqueued_ms);
            }
        }
    }

    fn restore_instances(
        &mut self,
        instances: BTreeMap<String, SavedInstance>,
    ) -> Result<(), EngineError> {
        let holders: BTreeMap<_, _> = self
            .jobs
            .values()
            .filter(|job| job.running.is_some())
            .flat_map(|job| {
                job.instances()
                    .iter()
                    .map(|name| (name.clone(), job.spec.id.clone()))
            })
            .collect();
        let mut setups = BTreeMap::new();
        let mut reusers = BTreeMap::new();
        for (name, saved) in &instances {
            let Some(setup) = HookRecord::read(&self.setup_path(name))? else {
                continue;
            };
            if let Some(job) = &saved.job
                && !setup.requeued
                && self.is_resumable(job)
            {
                let held = setup.holds.iter().cloned();
                reusers.extend(held.map(|held| (held, job.clone())));
            }
            setups.insert(name.clone(), setup);
        }
        let mut resumed: BTreeMap<JobId, Provisioned> = BTreeMap::new();
        let mut reused = Vec::new();
        for (name, saved) in instances {
            let record = match self.inspect_instance(&name) {
                Ok(record) => record,
                Err(EngineError::Internal(_)) if !self.instance_path(&name).exists() => {
                    InstanceRecord {
                        repo: saved.repo.display().to_string(),
                        resource: saved.resource,
                        instance: name.clone(),
                        teardown: None,
                    }
                }
                Err(error) => return Err(error),
            };
            let setup = setups.remove(&name);
            if let Some(setup) = &setup {
                self.note_recorded_setup(&name, setup);
            }
            if let Some(teardown) = HookRecord::read(&self.teardown_path(&name))? {
                self.adopt_teardown(record, teardown);
                continue;
            }
            let holder = holders.get(&name).cloned();
            let requeued = setup.as_ref().is_some_and(|setup| setup.requeued);
            let waiting = saved
                .job
                .filter(|job| holder.is_none() && !requeued && self.is_resumable(job));
            if let Some(job) = waiting {
                match setup {
                    Some(setup) => {
                        let provisioned = resumed.entry(job).or_default();
                        provisioned.setups.push((saved.created, record, setup));
                    }
                    // A setup is recorded before it is released, so this one never ran.
                    None => self.destroy_instance(&name, record.repo, record.resource)?,
                }
                continue;
            }
            let set_up = match setup {
                Some(setup) => self.restore_setup(&name, setup)?,
                None => false,
            };
            if set_up
                && holder.is_none()
                && let Some(job) = reusers.remove(&name)
            {
                reused.push((job, record));
                continue;
            }
            if set_up && self.adopt_ready(&record, holder.as_ref()) {
                continue;
            }
            match holder {
                Some(job) => self.pools.adopt_busy(&record, job),
                None => {
                    self.orphans.insert(name, record);
                }
            }
        }
        for (job, record) in reused {
            let provisioned = resumed.get_mut(&job);
            if !self.adopt_ready(&record, provisioned.is_some().then_some(&job)) {
                self.orphans.insert(record.instance.clone(), record);
            } else if let Some(provisioned) = provisioned {
                provisioned.reused.push(record.instance);
            }
        }
        for (job, provisioned) in resumed {
            self.resume_setups(&job, provisioned);
        }
        Ok(())
    }

    /// Whether a job waits and can still be launched.
    fn is_resumable(&self, job: &JobId) -> bool {
        self.jobs.get(job).is_some_and(|job| {
            job.running.is_none()
                && job.finished.is_none()
                && matches!(self.requests[&job.spec.request].inputs, Inputs::Restored)
        })
    }

    /// Restores an instance with its exports. False when they are not kept, or only in the file of a
    /// request that has finished, which is released soon.
    fn adopt_ready(&mut self, record: &InstanceRecord, job: Option<&JobId>) -> bool {
        let owner = self.setup_owner(&record.instance).filter(|owner| {
            self.requests.get(owner).is_some_and(|request| {
                request.result.is_none() && matches!(request.inputs, Inputs::Restored)
            })
        });
        let Some(owner) = owner else {
            return false;
        };
        let exports = self.stored_exports(&record.instance).and_then(|stdout| {
            let exit_code = Some(0);
            HookOutput { exit_code, stdout }.into_env().ok()
        });
        let Some(env) = exports else {
            return false;
        };
        let gate_env = self.setup_env(&owner);
        self.pools
            .adopt_ready(record, job.cloned(), env, gate_env, self.time.ms);
        true
    }

    fn adopt_teardown(&mut self, record: InstanceRecord, hook: HookRecord) {
        match self.pools.orphans(std::slice::from_ref(&record)).pop() {
            Some(teardown) => self.adopt_hook(HookAction::Teardown(teardown), hook),
            None => {
                self.orphans.insert(record.instance.clone(), record);
            }
        }
    }

    /// Goes on with the setups of a waiting shard. All but the last ended well, or the last would
    /// not have been started; the last is looked at as any hook is.
    fn resume_setups(&mut self, id: &JobId, provisioned: Provisioned) {
        let Provisioned { mut setups, reused } = provisioned;
        let gate_env = self.setup_env(&self.jobs[id].spec.request);
        setups.sort_by_key(|(created, ..)| *created);
        let last = setups.last().map(|(.., setup)| setup);
        let threads = last.and_then(|setup| setup.threads);
        let grow_most = last.and_then(|setup| setup.grow_most);
        let set_up = setups.iter().map(|(_, record, _)| record.instance.clone());
        let names = reused.into_iter().chain(set_up).collect();
        self.resume_provisioning(id, threads, names);
        self.jobs.get_mut(id).unwrap().grow_most = grow_most;
        self.scheduler.set_growable(id, grow_most.is_some());
        let last = setups.len() - 1;
        for (index, (_, record, setup)) in setups.into_iter().enumerate() {
            if index < last && self.adopt_ready(&record, Some(id)) {
                continue;
            }
            self.pools
                .adopt_setup(&record, id.clone(), gate_env.clone());
            let action = HookAction::Setup {
                job: id.clone(),
                instance: record.instance,
            };
            self.adopt_hook(action, setup);
        }
    }

    /// After the whole replay, so that finished jobs from the ledger open no group.
    fn adopt_running_groups(&mut self) {
        let mut jobs = std::mem::take(&mut self.jobs);
        for process in jobs.values_mut().filter_map(|job| job.running.as_mut()) {
            self.adopt_group(process);
        }
        self.jobs = jobs;
    }

    fn restore_pending(
        &mut self,
        mut ready: HashMap<RequestId, Vec<ShardSpec>>,
    ) -> Result<(), EngineError> {
        for id in self.active_requests() {
            self.finish_queueing(&id, ready.remove(&id).unwrap_or_default())?;
            let request = &self.requests[&id];
            if let Some(why) = request.lost_inputs()
                && !self.jobs.values().any(|job| job.spec.request == id)
            {
                let why = if why == MISSING_ENV {
                    "the daemon stopped before this request's job was recorded".into()
                } else {
                    why.to_owned()
                };
                self.abandon_request(&id, why);
                continue;
            }
            let cancel = match fs::read(self.run_dir(&id).join("cancel.json")) {
                Ok(bytes) => Some(serde_json::from_slice(&bytes)?),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
            if let Some(reason) = cancel {
                self.cancel_request(&id, reason)?;
            } else {
                self.fail_unlaunchable_jobs(&id)?;
            }
        }
        Ok(())
    }

    /// Queues what the earlier daemon would have queued next: the rest of a set of shards, or all of
    /// a request it had only just accepted. They have waited as long as the request's last job, or
    /// the request.
    fn finish_queueing(
        &mut self,
        id: &RequestId,
        mut shards: Vec<ShardSpec>,
    ) -> Result<(), EngineError> {
        let state = &self.requests[id];
        let last = self
            .jobs
            .values()
            .filter(|job| job.spec.request == *id)
            .max_by_key(|job| job.enqueued_ms);
        let since = last.map_or(
            Time {
                ms: state.enqueued_ms,
                wall: state.submitted,
            },
            |job| Time {
                ms: job.enqueued_ms,
                wall: job.queued,
            },
        );
        if last.is_none() && matches!(state.inputs, Inputs::Restored) {
            if state.gate.is_none() {
                let spec = self.run_spec(id);
                return self.enqueue(Job::new(spec, None, Vec::new(), since.wall, since.ms));
            }
            let gate = self.requests.get_mut(id).unwrap().gate.as_mut().unwrap();
            if !gate.lint_failed {
                shards = gate.run.ready_shards();
            }
        }
        for shard in shards {
            self.enqueue_shard_at(id, shard, since)?;
        }
        Ok(())
    }

    fn restore_running(&mut self, ran_by_end: &HashMap<JobId, u64>) -> Result<(), EngineError> {
        let running: Vec<_> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.running.is_some())
            .map(|(id, _)| id.clone())
            .collect();
        for id in running {
            let job = self.jobs.get_mut(&id).unwrap();
            let mut process = job.running.take().unwrap();
            let state = self.process_state(&mut process);
            self.jobs.get_mut(&id).unwrap().running = Some(process);
            match state? {
                ProcessState::Running => {
                    let estimate = self.job_estimate(&self.jobs[&id]);
                    self.memory.charge(&id, &estimate, self.time.ms);
                }
                ProcessState::Finished(Some(exit)) if self.never_ran(&id, &exit) => {
                    self.requeue_unplaced(&id)?;
                }
                ProcessState::Finished(exit) => {
                    let request = self.jobs[&id].spec.request.clone();
                    let passed = exit.as_ref().zip(self.requests[&request].deadline);
                    if passed.is_some_and(|(exit, deadline)| match deadline {
                        Deadline::At(at) => exit.ended_at >= at,
                        Deadline::Running(most) => {
                            ran_by_end.get(&id).is_some_and(|ran| *ran >= most)
                        }
                    }) {
                        self.cancel_request(&request, StopReason::Deadline)?;
                    }
                    let unreadable = self.read_unwatched_group(&id);
                    let failure = unreadable.filter(|_| exit.is_none());
                    self.finish_process(&id, exit.as_ref(), failure)?;
                }
            }
        }
        Ok(())
    }

    fn settle_requests(&mut self) -> Result<(), EngineError> {
        for id in self.active_requests() {
            if self.requests[&id].gate.is_some() {
                self.dispatch_shards(&id)?;
            } else if let Some(job) = self
                .jobs
                .values()
                .find(|job| job.spec.request == id && job.finished.is_some())
            {
                let finish = job.finished.as_ref().unwrap();
                let mut result = self.run_result(
                    &id,
                    finish.outcome,
                    finish.code,
                    finish.duration,
                    finish.peak,
                );
                result.reason = finish.told();
                self.finish_request(&id, RequestResult::Run(result))?;
            }
        }
        Ok(())
    }

    fn active_requests(&self) -> Vec<RequestId> {
        self.requests
            .iter()
            .filter(|(_, request)| request.result.is_none())
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn restore_gate(
        &self,
        id: &RequestId,
        request: &airspace_proto::Request,
        submitted: Timestamp,
        finished: bool,
        caller_env: &BTreeMap<String, String>,
    ) -> Result<Option<crate::requests::Gate>, EngineError> {
        let saved = RunManifest::read(&self.deps.state_dir, id)?;
        if let Some(manifest) = &saved
            && let Some(gate) = self.load_gate_plan(id, submitted, manifest.clone())?
        {
            return Ok(Some(gate));
        }
        let seed = saved.as_ref().map_or(0, |manifest| manifest.seed);
        match self.build_gate(id, request, seed, submitted, None, caller_env) {
            Ok(mut gate) => {
                if let Some(manifest) = saved {
                    gate.manifest = manifest;
                }
                // Only an older version recorded gates without storing their plan.
                gate.plan.guard_rule = GuardRule::UnitsAlone;
                gate.run = self.gate_run(&gate.plan, id, submitted, gate.max_requeues);
                Ok(Some(gate))
            }
            Err(_) if finished => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn restore_queue(
        &mut self,
        mut spec: JobSpec,
        ts: Timestamp,
        boot: Option<&BootTime>,
        replay: &mut Replay,
    ) -> Result<(), EngineError> {
        if self.jobs.contains_key(&spec.id) || self.requests[&spec.request].expired {
            return Ok(());
        }
        let mut shard = None;
        let mut uses = Vec::new();
        let mut retry_prior = None;
        let request_id = spec.request.clone();
        if matches!(self.requests[&request_id].inputs, Inputs::Restored) {
            spec.env = self.job_env(&request_id);
        }
        if let Some(gate) = self.requests.get_mut(&request_id).unwrap().gate.as_mut() {
            let pending = replay.ready.entry(request_id.clone()).or_default();
            if pending.is_empty() {
                pending.extend(gate.run.ready_shards());
            }
            if let Some(index) = pending.iter().position(|shard| {
                Some(&shard.step) == spec.step.as_ref()
                    && Some(shard.shard) == spec.shard
                    && shard.seed == spec.seed
            }) {
                let found = pending.remove(index);
                uses = self.shard_resources(&request_id, &found);
                retry_prior = self.raised_prior(&request_id, found.id);
                let gate = self.requests.get_mut(&request_id).unwrap().gate.as_mut();
                gate.unwrap().attempts.insert(found.id, spec.id.clone());
                shard = Some(found);
            } else {
                return Err(EngineError::Internal(format!(
                    "could not restore queued shard {}",
                    spec.id
                )));
            }
        } else if spec.kind == airspace_model::JobKind::Shard {
            return Ok(());
        }
        let enqueued = self
            .engine_ms(boot)
            .unwrap_or_else(|| self.time.ms.saturating_sub(elapsed(ts, self.time.wall)));
        let mut job = Job::new(spec, shard, uses, ts, enqueued);
        job.retry_prior = retry_prior;
        if let Some(waits) = replay.ended_waits.remove(&job.spec.id) {
            job.waits = waits;
        }
        for row in self.waits.get(&request_id).into_iter().flatten() {
            if row.job == job.spec.id.as_str() {
                Self::restore_wait(&mut job, row);
            }
        }
        if let Some(request) = self.requests.get_mut(&request_id) {
            request.wait_ms = request
                .wait_ms
                .saturating_add(job.waits.iter().map(|wait| wait.ms).sum::<u64>());
        }
        self.enqueue(job)
    }

    fn restore_start(
        &mut self,
        id: &JobId,
        ts: Timestamp,
        pid: u32,
        token: StartToken,
        placed: Option<(PathBuf, JobGroup)>,
    ) -> Result<(), EngineError> {
        let job = &self.jobs[id];
        let dir = self.run_dir(&job.spec.request);
        let record = read_launch(&dir, id)?;
        let log = record
            .as_ref()
            .map_or_else(|| self.log_path(job), |record| record.log.clone());
        let threads = record
            .as_ref()
            .map_or(job.spec.threads.min, |record| record.threads);
        let request = job.spec.request.clone();
        let exit = exit_path(&dir, id.as_str(), record.as_ref());
        let stop = recorded_stop(&exit)?;
        let now_ms = self.time.ms;
        let job = self.jobs.get_mut(id).unwrap();
        job.started = Some(ts);
        job.log = Some(log);
        job.granted_threads = Some(threads);
        job.estimate_ms = record.as_ref().and_then(|record| record.estimate_ms);
        job.cap = record.as_ref().and_then(|record| record.cap);
        job.ceiling = record.as_ref().and_then(|record| record.ceiling);
        let advisory = record.as_ref().is_some_and(|record| record.advisory);
        let grow = record.as_ref().and_then(|record| {
            let tmpdir = record.tmpdir.as_ref()?;
            Some(crate::grow::GrowJob::new(record.grow?, tmpdir, now_ms))
        });
        let eligible = grow.as_ref().is_some_and(|grow| grow.record.eligible);
        job.grow = grow;
        let (leaf, group) = placed.unzip();
        job.restore_instances(record.map_or_else(Vec::new, |record| record.instances));
        job.running = Some(Running {
            pid,
            token,
            leaf: leaf.and_then(|path| path.into_os_string().into_string().ok()),
            group,
            advisory,
            exit,
            started: ts,
            resident: 0,
            peak: 0,
            stop: stop.map(|reason| Stop::resumed(reason, now_ms)),
            adopted: true,
            oom_kills: 0,
            limit_ooms: 0,
            watch: Watch::adopted(self.deps.spawner.end_signal(pid)),
        });
        job.reservation = Some(Candidate {
            job: id.clone(),
            threads,
            leases: Vec::new(),
            affinity: None,
        });
        self.scheduler.remove(id);
        self.scheduler.set_growable(id, eligible);
        self.requests
            .get_mut(&request)
            .unwrap()
            .started
            .get_or_insert(ts);
        Ok(())
    }

    fn restore_finish(
        &mut self,
        id: &JobId,
        finish: Finished,
        reason: Option<&str>,
    ) -> Result<(), EngineError> {
        let job = self.jobs.get_mut(id).unwrap();
        let shard = job.shard.as_ref().map(|shard| shard.id);
        let request = job.spec.request.clone();
        let code = finish.code;
        let outcome = finish.outcome;
        let missing = finish.reason.as_deref().is_some_and(inputs_lost);
        let told = finish.reason.clone();
        let for_memory = told
            .as_ref()
            .is_some_and(|told| told.starts_with(LIMIT_REASON));
        let unproven = finish.reason.as_deref() == Some(LOST_UNPROVEN);
        let was_lost = unproven || [finish.reason.as_deref(), reason].contains(&Some(LOST));
        job.finished = Some(finish);
        job.running = None;
        job.reservation = None;
        job.ready_at = None;
        self.scheduler.remove(id);
        self.scheduler.set_growable(id, false);
        if let Some(shard) = shard {
            let gate = self.requests.get_mut(&request).unwrap().gate.as_mut();
            let gate = gate.unwrap();
            if gate.ran_beside.contains(&shard) {
                gate.run.mark_overlapped(shard);
            }
            let result = match (outcome, reason) {
                (Outcome::Passed, _) => ShardOutcome::Passed,
                (Outcome::Preempted, Some(GROW_RESTART)) => ShardOutcome::Restarted,
                (Outcome::Preempted, _) => ShardOutcome::Stopped,
                (Outcome::Cancelled | Outcome::Deadline, _) => {
                    let gate = self
                        .requests
                        .get_mut(&request)
                        .unwrap()
                        .gate
                        .as_mut()
                        .unwrap();
                    gate.run.cancel(if outcome == Outcome::Deadline {
                        airspace_gate::CancelReason::Deadline
                    } else {
                        airspace_gate::CancelReason::Cancelled
                    });
                    ShardOutcome::Cancelled
                }
                (Outcome::Failed, _) if told.as_deref() == Some(TIMEOUT) => ShardOutcome::TimedOut,
                (Outcome::Error, _) if unproven => lost(InterruptKind::LostUnproven),
                (Outcome::Error, _) if was_lost => lost(InterruptKind::Lost),
                (Outcome::ResourceInterrupted, _) if missing => ShardOutcome::Interrupted {
                    kind: InterruptKind::Environment,
                    detail: told.unwrap_or_default(),
                },
                (Outcome::ResourceInterrupted, _) => ShardOutcome::Interrupted {
                    kind: match reason {
                        Some("memory_cap") => InterruptKind::MemoryCap,
                        None if for_memory => InterruptKind::MemoryCeiling,
                        _ => InterruptKind::Setup,
                    },
                    detail: told
                        .or_else(|| reason.map(str::to_owned))
                        .unwrap_or_else(|| "the record does not say why".into()),
                },
                _ => ShardOutcome::Failed(code),
            };
            let mut job = self.jobs.remove(id).unwrap();
            self.raise_prior(&mut job, &result);
            self.jobs.insert(id.clone(), job);
            self.on_shard_result(&request, shard, result)?;
        }
        Ok(())
    }

    fn restore_live_leases(&mut self) -> Result<(), EngineError> {
        let jobs = self.jobs.values_mut().filter(|job| job.running.is_some());
        for job in jobs {
            let candidate = job.reservation.as_mut().unwrap();
            let id = &job.spec.id;
            let path = self
                .deps
                .state_dir
                .join("runs")
                .join(job.spec.request.as_str());
            let ports = read_launch(&path, id)?.map_or_else(BTreeMap::new, |record| record.ports);
            let holder = Holder {
                job: id.clone(),
                request: job.spec.request.clone(),
            };
            for resource in &job.uses {
                let book = self.scheduler.resources_mut();
                let key = ResourceKey {
                    repo: job.spec.repo.clone(),
                    name: resource.name.clone(),
                };
                let lease = match (resource.kind, ports.get(&resource.name)) {
                    (ResourceKind::Ports(count), Some(&base)) => {
                        book.lease_exact(&holder, &key, count, base, &|_| true)
                    }
                    (ResourceKind::Ports(_), None) => continue,
                    (kind, _) => book.lease(&holder, &key, kind, &|_| true),
                };
                if let Ok(lease) = lease {
                    candidate.leases.push(lease);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn dispose_orphans(&mut self) -> Result<(), EngineError> {
        let mut pending = Vec::new();
        self.orphans.retain(|name, record| {
            if self.recovered_setups.contains_key(name) {
                return true;
            }
            pending.push(record.clone());
            false
        });
        for record in pending.iter().filter(|record| record.teardown.is_none()) {
            self.destroy_instance(
                &record.instance,
                record.repo.clone(),
                record.resource.clone(),
            )?;
        }
        for teardown in self.pools.orphans(&pending) {
            self.start_teardown(teardown)?;
        }
        Ok(())
    }
}

/// How much of the time until `now` a process ran for. One that ended unseen may have ended at any
/// moment, for example with the machine, so it counts for no more than one sample does.
fn ran_until(state: &ProcessState, passed: u64, now: Moment) -> u64 {
    match state {
        ProcessState::Running => passed,
        ProcessState::Finished(Some(exit)) => {
            passed.saturating_sub(elapsed(exit.ended_at, now.wall))
        }
        ProcessState::Finished(None) => passed.min(MAX_SAMPLE_GAP_MS),
    }
}

fn read_launch(dir: &Path, id: &JobId) -> Result<Option<LaunchRecord>, EngineError> {
    match fs::read(dir.join(format!("{id}.launch.json"))) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn result_id(result: &RequestResult) -> RequestId {
    match result {
        RequestResult::Run(result) => RequestId(result.id.clone()),
        RequestResult::Gate(result) => RequestId(result.id.clone()),
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredGate {
    #[serde(default)]
    resources: BTreeMap<String, StoredResource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    declaration: Option<String>,
    plan: StoredPlan,
    prove: Option<StoredProve>,
    lint: Vec<airspace_proto::LintFinding>,
    lint_failed: bool,
    #[serde(default)]
    lint_complete: bool,
    max_requeues: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ran_beside: Vec<u32>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredResource(#[serde(with = "ResourceFields")] airspace_decl::ResourceDecl);

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(remote = "airspace_decl::ResourceDecl")]
enum ResourceFields {
    Hooked {
        #[serde(skip)]
        setup: String,
        #[serde(skip)]
        teardown: Option<String>,
        pool: u32,
    },
    Ports {
        count: u16,
    },
    Capacity {
        limit: u32,
    },
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredProve {
    step: String,
    unit: String,
    plans: Vec<StoredPlan>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredPlan {
    gate: String,
    seed: u64,
    guard: airspace_model::Guard,
    /// Read by older versions, which re-run each unit alone. Without `guard_reruns` it marks a plan
    /// that one of them wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    guard_max_units: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    guard_reruns: Option<u32>,
    steps: Vec<StoredStep>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredStep {
    id: String,
    needs: Vec<String>,
    shards: Vec<StoredShard>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredShard(#[serde(with = "ShardFields")] ShardSpec);

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(remote = "ShardSpec")]
struct ShardFields {
    #[serde(with = "ShardIdFields")]
    id: airspace_gate::ShardId,
    step: String,
    shard: u32,
    of: u32,
    units: Vec<String>,
    #[serde(with = "ShardKindFields")]
    kind: airspace_gate::ShardKind,
    threads: airspace_model::ThreadRange,
    uses: Vec<String>,
    mem_prior: Option<u64>,
    raise_memory: bool,
    rerunnable: bool,
    timeout: std::time::Duration,
    attempt: u32,
    seed: u64,
    #[serde(with = "ProgramFields")]
    program: airspace_gate::Program,
    dir: PathBuf,
    #[serde(skip, default = "empty_env")]
    env: airspace_gate::ShardEnv,
    #[serde(with = "PortsFields")]
    ports: airspace_gate::PortLease,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grow: Option<u64>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(remote = "airspace_gate::ShardId")]
struct ShardIdFields(u32);

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(remote = "airspace_gate::ShardKind")]
enum ShardKindFields {
    Parallel,
    Serial,
    Guard,
    Split,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(remote = "airspace_gate::Program")]
enum ProgramFields {
    Shell(String),
    Argv(Vec<String>),
}

fn empty_env() -> airspace_gate::ShardEnv {
    airspace_gate::ShardEnv::Declared(BTreeMap::new())
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(remote = "airspace_gate::PortLease")]
enum PortsFields {
    Any,
    Exact(BTreeMap<String, u16>),
}

impl From<&airspace_gate::GatePlan> for StoredPlan {
    fn from(plan: &airspace_gate::GatePlan) -> Self {
        Self {
            gate: plan.gate.clone(),
            seed: plan.seed,
            guard: plan.guard,
            guard_max_units: Some(plan.guard_max_units),
            guard_reruns: (plan.guard_rule == GuardRule::Halves).then_some(plan.guard_max_units),
            steps: plan
                .steps
                .iter()
                .map(|step| StoredStep {
                    id: step.id.clone(),
                    needs: step.needs.clone(),
                    shards: step.shards.iter().cloned().map(StoredShard).collect(),
                })
                .collect(),
        }
    }
}

impl TryFrom<StoredPlan> for airspace_gate::GatePlan {
    type Error = EngineError;

    fn try_from(stored: StoredPlan) -> Result<Self, EngineError> {
        let (guard_rule, guard_max_units) = match (stored.guard_reruns, stored.guard_max_units) {
            (Some(reruns), _) => (GuardRule::Halves, reruns),
            (None, Some(units)) => (GuardRule::UnitsAlone, units),
            (None, None) => {
                return Err(EngineError::Internal(
                    "a stored plan has no guard limit".into(),
                ));
            }
        };
        Ok(Self {
            gate: stored.gate,
            seed: stored.seed,
            guard: stored.guard,
            guard_rule,
            guard_max_units,
            steps: stored
                .steps
                .into_iter()
                .map(|step| airspace_gate::StepPlan {
                    id: step.id,
                    needs: step.needs,
                    shards: step.shards.into_iter().map(|shard| shard.0).collect(),
                })
                .collect(),
        })
    }
}

impl Engine {
    pub(crate) fn save_gate_plan(
        &self,
        id: &RequestId,
        gate: &crate::requests::Gate,
    ) -> Result<(), EngineError> {
        let mut plan = StoredGate {
            declaration: None,
            resources: gate
                .resources
                .iter()
                .map(|(name, resource)| (name.clone(), StoredResource(resource.clone())))
                .collect(),
            plan: StoredPlan::from(&gate.plan),
            prove: gate.prove.as_ref().map(|prove| StoredProve {
                step: prove.step.clone(),
                unit: prove.unit.clone(),
                plans: prove.plans.iter().map(StoredPlan::from).collect(),
            }),
            lint: gate.lint.clone(),
            lint_failed: gate.lint_failed,
            lint_complete: gate.lint_complete,
            max_requeues: gate.max_requeues,
            ran_beside: gate.ran_beside.iter().map(|shard| shard.0).collect(),
        };
        if gate.closed_to_older {
            plan.declaration = Some(CLOSED_TO_OLDER.into());
            plan.plan.guard_max_units = None;
        }
        crate::exec::atomic_write(
            &self.run_dir(id).join("plan.json"),
            &airspace_store::record_bytes(&plan)?,
        )?;
        Ok(())
    }

    fn load_gate_plan(
        &self,
        id: &RequestId,
        submitted: Timestamp,
        manifest: RunManifest,
    ) -> Result<Option<crate::requests::Gate>, EngineError> {
        let path = self.run_dir(id).join("plan.json");
        let (plan, closed_to_older) = match fs::read(&path) {
            Ok(data) => {
                let value = serde_json::from_slice(&data)?;
                let closed = closed_to_older(&value);
                (stored_gate(&path, value)?, closed)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let gate_plan = plan.plan.try_into()?;
        let prove = plan
            .prove
            .map(|prove| {
                Ok::<_, EngineError>(crate::requests::ProveRun {
                    step: prove.step,
                    unit: prove.unit,
                    plans: prove
                        .plans
                        .into_iter()
                        .map(TryInto::try_into)
                        .collect::<Result<_, _>>()?,
                    index: 0,
                    failed: Vec::new(),
                })
            })
            .transpose()?;
        Ok(Some(crate::requests::Gate {
            repo: manifest.repo.clone(),
            resources: plan
                .resources
                .into_iter()
                .map(|(name, resource)| (name, resource.0))
                .collect(),
            run: self.gate_run(&gate_plan, id, submitted, plan.max_requeues),
            plan: gate_plan,
            manifest,
            attempts: BTreeMap::new(),
            lint: plan.lint,
            lint_failed: plan.lint_failed,
            lint_complete: plan.lint_complete,
            prove,
            max_requeues: plan.max_requeues,
            closed_to_older,
            ran_beside: plan
                .ran_beside
                .into_iter()
                .map(airspace_gate::ShardId)
                .collect(),
        }))
    }
}
