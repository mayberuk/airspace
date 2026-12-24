use std::fs::{self, File};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;

use airspace_gate::{Program, ShardKind};
use airspace_model::{JobId, RequestId, WaitReason};
use airspace_proto::{
    DoctorCheck, DoctorDoc, GateDetail, GateResult, GateState, GateSummary, GuardResult,
    HoldsStatus, HostStatus, JobKind, LogChunk, MemoryMode, Need, NeedKind, Outcome, PressureState,
    ProfileStatus, QueueEntry, ResourceInterruption, Response, RunningEntry, SerialProposal,
    SerialSummary, ShardResult, ShardState, ShardSummary, ShardTimeline, ShardWait, StartsHold,
    StatusDoc, StatusFacts, StepDetail, StepResult, StepState, StepSummary, ThreadsHold, WaitEvent,
    WaitRecord,
};
use airspace_store::RequestResult;

use crate::control::profile_source;
use crate::engine::{count, elapsed};
use crate::exec::{HookAction, Job};
use crate::requests::{Gate, RequestState, proto_outcome};
use crate::{Engine, EngineError};

impl Engine {
    pub fn status(&self) -> StatusDoc {
        let available =
            self.scheduler
                .available(&self.snapshot, &self.controls, &self.sched_running());
        let snapshot = &self.snapshot;
        let active = &self.controls.active;
        let running = self
            .jobs
            .values()
            .filter_map(running_entry)
            .collect::<Vec<_>>();
        let gates = self
            .requests
            .iter()
            .filter_map(|(id, request)| {
                let gate = request.gate.as_ref()?;
                if request.result.is_some() {
                    return None;
                }
                Some(self.gate_summary(id, request, gate, &running))
            })
            .collect();
        let serial = self
            .recent_repos
            .iter()
            .filter_map(|(repo, at)| {
                if elapsed(*at, self.time.wall) > 7 * 24 * 60 * 60 * 1000 {
                    return None;
                }
                let serial = self.serial(repo).ok()?;
                Some(SerialSummary {
                    repo: repo.clone(),
                    entries: count(serial.entries.len()),
                    proposals: serial.proposals,
                })
            })
            .collect();
        StatusDoc {
            server_version: env!("CARGO_PKG_VERSION").into(),
            proto: airspace_proto::PROTOCOL,
            mode: active.name.clone(),
            enforcement: self.enforcement.doc.clone(),
            memory_model: match self.deps.config.memory.mode {
                airspace_model::MemoryMode::Shadow => MemoryMode::Shadow,
                airspace_model::MemoryMode::Enforce => MemoryMode::Enforce,
            },
            pressure: match self.memory.pressure().state() {
                airspace_memory::PressureState::Open => PressureState::Open,
                airspace_memory::PressureState::Paused => PressureState::Paused,
                airspace_memory::PressureState::Stopping => PressureState::Stopping,
            },
            host: HostStatus {
                name: self.facts.name.clone(),
                threads: self.facts.threads,
                busy_threads: snapshot.cpu_busy.values().sum(),
                mem_total: snapshot.mem_total,
                mem_available: snapshot.mem_available,
                mem_used: snapshot.mem_total.saturating_sub(snapshot.mem_available),
                psi_mem_some_avg10: snapshot.psi_memory.some.map(|line| line.avg10),
                psi_mem_full_avg10: snapshot.psi_memory.full.map(|line| line.avg10),
            },
            running,
            queued: self.queue(),
            conflicts: self.enforcement.conflicts.clone(),
            sampled_at: snapshot.sampled_at.to_string(),
            free_threads: available.free_threads,
            kept_threads: available.kept_threads,
            margin_bytes: self.controls.profile.margin,
            profile: ProfileStatus {
                name: active.name.clone(),
                source: profile_source(active.source),
                until: active.until.map(|time| time.to_string()),
            },
            holds: HoldsStatus {
                starts: self.controls.holds.starts.map(|hold| StartsHold {
                    until: hold.until.map(|time| time.to_string()),
                }),
                threads: self
                    .controls
                    .holds
                    .threads
                    .iter()
                    .map(|(purpose, hold)| ThreadsHold {
                        purpose: purpose.clone(),
                        threads: hold.threads,
                        until: hold.until.to_string(),
                    })
                    .collect(),
            },
            gates,
            serial,
            facts: StatusFacts {
                notes: self.notes(),
            },
        }
    }

    fn notes(&self) -> Vec<String> {
        let jobs = self.jobs.values().filter_map(|job| {
            let running = job.running.as_ref()?;
            Some((job.spec.id.to_string(), running))
        });
        let hooks = self.hooks.iter().map(|hook| {
            let name = match &hook.action {
                HookAction::Setup { instance, .. } => format!("setup of {instance}"),
                HookAction::Teardown(teardown) => format!("teardown of {}", teardown.instance),
            };
            (name, &hook.running)
        });
        let recovered = self
            .recovered_setups
            .iter()
            .map(|(instance, running)| (format!("setup of {instance}"), running));
        let followed = jobs.chain(hooks).chain(recovered);
        let lost = followed.filter_map(|(name, running)| {
            if running.watch.shim_lost {
                Some(format!(
                    "{name}: shim lost; it counts as running until its command ends, and its exit \
                     code will be unknown"
                ))
            } else if running.watch.stale {
                Some(format!(
                    "{name}: its memory cannot be read; the last figure is shown"
                ))
            } else {
                None
            }
        });
        self.holder_note().into_iter().chain(lost).collect()
    }

    pub fn queue(&self) -> Vec<QueueEntry> {
        let mut entries = self
            .jobs
            .values()
            .filter(|job| job.finished.is_none() && job.reservation.is_none())
            .filter_map(|job| job.wait.clone())
            .collect::<Vec<_>>();
        entries.sort_by(|a, b| (a.position, &a.since, &a.job).cmp(&(b.position, &b.since, &b.job)));
        for (index, entry) in entries.iter_mut().enumerate() {
            entry.position = count(index + 1);
        }
        entries
    }

    pub fn why(&self, id: RequestId) -> Result<Vec<WaitRecord>, EngineError> {
        if !self.used_ids.contains(&id) {
            return Err(EngineError::UnknownId(id));
        }
        Ok(self.waits.get(&id).cloned().unwrap_or_default())
    }

    pub fn doctor_facts(&self) -> DoctorDoc {
        let state_permissions = fs::metadata(&self.deps.state_dir).is_ok_and(|metadata| {
            use std::os::unix::fs::PermissionsExt as _;
            metadata.permissions().mode() & 0o777 == 0o700
        });
        let check = |name: &str, ok, detail: &str| DoctorCheck {
            name: name.into(),
            ok,
            detail: detail.into(),
        };
        let mut checks = vec![
            check("versions", true, env!("CARGO_PKG_VERSION")),
            check(
                "state-dir",
                state_permissions,
                &self.deps.state_dir.display().to_string(),
            ),
            check(
                "cgroup-v2",
                self.deps.cgroups.is_some(),
                &self.enforcement.doc.reason,
            ),
            check(
                "delegation",
                self.enforcement.delegated,
                &self.enforcement.doc.reason,
            ),
            check(
                "psi",
                self.pressure.memory.some.is_some() && self.pressure.cpu.some.is_some(),
                "CPU and memory pressure",
            ),
            check("meminfo", self.snapshot.mem_total > 0, "host memory"),
            check("enforcement", true, &self.enforcement.doc.reason),
            check(
                "port-range",
                self.deps
                    .config
                    .ports
                    .range
                    .clone()
                    .any(|port| self.deps.ports.is_free(port)),
                "configured TCP port range",
            ),
            check(
                "machine-config",
                true,
                &self.deps.config_path.display().to_string(),
            ),
        ];
        checks.extend(
            self.holder_note()
                .map(|note| check("job-group", false, &note)),
        );
        checks.extend(
            self.unit_limit_notes()
                .iter()
                .map(|note| check("unit-limits", false, note)),
        );
        checks.extend(self.enforcement.conflicts.iter().map(|conflict| {
            check(
                "conflicts",
                !conflict.active,
                &format!(
                    "{} {}",
                    conflict.name,
                    if conflict.active {
                        "answers"
                    } else {
                        "inactive"
                    }
                ),
            )
        }));
        DoctorDoc { checks }
    }

    pub(crate) fn gate_detail(&self, id: &RequestId) -> Result<GateDetail, EngineError> {
        let request = self
            .requests
            .get(id)
            .filter(|req| !req.expired)
            .ok_or_else(|| EngineError::UnknownId(id.clone()))?;
        let gate = request
            .gate
            .as_ref()
            .ok_or_else(|| EngineError::UnknownId(id.clone()))?;
        let (label, client) = request_labels(&request.request);
        let result = match &request.result {
            Some(RequestResult::Gate(result)) => Some(result.clone()),
            _ => None,
        };
        let mut detail = GateDetail {
            id: id.to_string(),
            repo: gate.repo.display().to_string(),
            gate: gate.plan.gate.clone(),
            label,
            client,
            state: gate_state(request),
            outcome: request.outcome(),
            submitted_at: request.submitted.to_string(),
            started_at: request.started.map(|ts| ts.to_string()),
            finished_at: request.finished.map(|ts| ts.to_string()),
            limit: self.controls.gate_limits.get(id).copied(),
            seed: gate.plan.seed,
            steps: Vec::new(),
            shards: Vec::new(),
            lint: gate.lint.clone(),
            proposals: self
                .proposals
                .get(&gate.repo.display().to_string())
                .into_iter()
                .flatten()
                .filter(|item| item.gate == id.as_str())
                .cloned()
                .collect(),
            result,
        };
        for step in gate.run.result().steps {
            let shards: Vec<_> = step
                .shards
                .iter()
                .map(|shard| self.timeline(gate, &step.step, shard))
                .collect();
            let threads_max = step
                .shards
                .iter()
                .filter_map(|shard| gate.run.shard(shard.id))
                .map(|shard| shard.threads.max)
                .max()
                .unwrap_or_default();
            let max_started = step
                .shards
                .iter()
                .filter_map(|shard| gate.attempts.get(&shard.id))
                .filter_map(|id| self.jobs.get(id));
            let wall_ms = step_wall(max_started);
            detail.steps.push(StepDetail {
                step: step.step,
                state: step_state(step.outcome, &shards),
                needs: step.needs,
                threads_max,
                shards_total: count(shards.len()),
                shards_done: count(
                    shards
                        .iter()
                        .filter(|item| item.finished_at.is_some())
                        .count(),
                ),
                wall_ms,
            });
            detail.shards.extend(shards);
        }
        Ok(detail)
    }

    fn timeline(
        &self,
        gate: &Gate,
        step: &str,
        shard: &airspace_gate::ShardResult,
    ) -> ShardTimeline {
        let job = gate
            .attempts
            .get(&shard.id)
            .and_then(|id| self.jobs.get(id));
        let finished = job.and_then(|job| job.finished.as_ref());
        let state = if let Some(job) = job {
            job_state(job)
        } else if let Some(outcome) = shard.outcome {
            shard_state(proto_outcome(outcome))
        } else if shard.kind == ShardKind::Guard {
            ShardState::Guard
        } else {
            ShardState::Queued
        };
        ShardTimeline {
            step: step.into(),
            shard: shard.shard,
            of: shard.of,
            serial: shard.kind == ShardKind::Serial,
            guard: shard.kind == ShardKind::Guard,
            units: shard.units.clone(),
            state,
            threads: job.and_then(|job| job.granted_threads),
            attempts: shard.attempts,
            queued_at: job.map(|job| job.queued.to_string()),
            started_at: job.and_then(|job| job.started).map(|ts| ts.to_string()),
            finished_at: finished.map(|finish| finish.at.to_string()),
            estimate_ms: job.and_then(|job| job.estimate_ms).or_else(|| {
                let spec = gate.run.shard(shard.id)?;
                Some(job.map_or_else(
                    || super::engine::millis(self.deps.config.gate.unknown_unit_duration),
                    |job| self.duration_estimate(job, spec),
                ))
            }),
            exit_code: finished.map(|finished| finished.code).or(shard.exit_code),
            log: job
                .and_then(|job| job.log.as_deref())
                .map(|path| path.display().to_string()),
            waits: job.map_or_else(Vec::new, |job| job.waits.clone()),
        }
    }

    fn gate_summary(
        &self,
        id: &RequestId,
        request: &RequestState,
        gate: &Gate,
        running: &[RunningEntry],
    ) -> GateSummary {
        let (label, client) = request_labels(&request.request);
        let steps = gate
            .run
            .result()
            .steps
            .into_iter()
            .map(|step| {
                let timelines: Vec<_> = step
                    .shards
                    .iter()
                    .map(|shard| self.timeline(gate, &step.step, shard))
                    .collect();
                StepSummary {
                    step: step.step,
                    state: step_state(step.outcome, &timelines),
                    threads_max: step
                        .shards
                        .iter()
                        .filter_map(|shard| gate.run.shard(shard.id))
                        .map(|shard| shard.threads.max)
                        .max()
                        .unwrap_or_default(),
                    shards: timelines
                        .into_iter()
                        .zip(step.shards)
                        .map(|(timeline, shard)| {
                            let progress = gate
                                .attempts
                                .get(&shard.id)
                                .and_then(|id| self.jobs.get(id))
                                .and_then(|job| {
                                    let process = job.running.as_ref()?;
                                    let duration = job.estimate_ms?;
                                    Some(progress(
                                        elapsed(process.started, self.time.wall),
                                        duration,
                                    ))
                                });
                            ShardSummary {
                                shard: timeline.shard,
                                state: timeline.state,
                                progress,
                            }
                        })
                        .collect(),
                }
            })
            .collect();
        GateSummary {
            id: id.to_string(),
            repo: gate.repo.display().to_string(),
            gate: gate.plan.gate.clone(),
            label,
            client,
            state: gate_state(request),
            submitted_at: request.submitted.to_string(),
            started_at: request.started.map(|ts| ts.to_string()),
            limit: self.controls.gate_limits.get(id).copied(),
            threads: running
                .iter()
                .filter(|entry| entry.id == id.as_str())
                .map(|entry| entry.threads)
                .fold(0, u32::saturating_add),
            mem_current: running
                .iter()
                .filter(|entry| entry.id == id.as_str())
                .map(|entry| entry.mem_current)
                .fold(0, u64::saturating_add),
            steps,
        }
    }

    pub(crate) fn gate_result(
        &self,
        id: &RequestId,
        outcome: Outcome,
        exit_code: i32,
    ) -> GateResult {
        let request = &self.requests[id];
        let gate = request.gate.as_ref().unwrap();
        let policy = gate.run.result();
        let steps = policy
            .steps
            .into_iter()
            .filter(|_| !gate.lint_failed)
            .map(|step| {
                let jobs = step
                    .shards
                    .iter()
                    .filter_map(|shard| gate.attempts.get(&shard.id))
                    .filter_map(|id| self.jobs.get(id));
                let wall_ms = step_wall(jobs);
                StepResult {
                    step: step.step,
                    needs: step.needs,
                    wall_ms,
                    outcome: step.outcome.map_or(outcome, proto_outcome),
                    guard: step
                        .guard
                        .into_iter()
                        .map(|item| GuardResult {
                            unit: item.unit,
                            failed_in_parallel: item.failed_in_parallel,
                            passed_alone: item.passed_alone,
                        })
                        .collect(),
                    shards: step
                        .shards
                        .into_iter()
                        .map(|item| {
                            let job = gate.attempts.get(&item.id).and_then(|id| self.jobs.get(id));
                            let result = job.and_then(|job| job.finished.as_ref());
                            ShardResult {
                                shard: item.shard,
                                of: item.of,
                                serial: item.kind == ShardKind::Serial,
                                units: item.units,
                                threads: job
                                    .and_then(|job| job.granted_threads)
                                    .unwrap_or_default(),
                                attempts: item.attempts,
                                outcome: item.outcome.map_or(outcome, proto_outcome),
                                exit_code: result.map(|result| result.code).or(item.exit_code),
                                duration_ms: result.map_or(0, |result| result.duration),
                                peak_bytes: result.map_or(0, |result| result.peak),
                                log: job
                                    .and_then(|job| job.log.as_deref())
                                    .map_or_else(String::new, |log| log.display().to_string()),
                                waits: job.map_or_else(Vec::new, |job| job.waits.clone()),
                            }
                        })
                        .collect(),
                }
            })
            .collect();
        GateResult {
            proto: airspace_proto::PROTOCOL,
            id: id.to_string(),
            repo: gate.repo.display().to_string(),
            gate: gate.plan.gate.clone(),
            outcome,
            exit_code,
            submitted_at: request.submitted.to_string(),
            finished_at: self.time.wall.to_string(),
            wall_ms: elapsed(request.submitted, self.time.wall),
            waited_ms: request.wait_ms,
            steps,
            serial_proposals: policy
                .serial_proposals
                .into_iter()
                .map(|item| SerialProposal {
                    step: item.step,
                    unit: item.unit,
                    reason: item.reason,
                    evidence: item.evidence,
                    since: item.since,
                    note: item.note,
                })
                .collect(),
            serial_written: false,
            lint: gate.lint.clone(),
            resource_interruptions: policy
                .resource_interruptions
                .into_iter()
                .map(|item| ResourceInterruption {
                    step: item.step,
                    shard: item.shard,
                    kind: item.kind,
                    detail: item.detail,
                })
                .collect(),
        }
    }

    pub(crate) fn log_chunk(
        &self,
        id: &RequestId,
        step: String,
        shard: u32,
        offset: u64,
        max_bytes: u32,
    ) -> Result<LogChunk, EngineError> {
        let unknown = || EngineError::UnknownId(id.clone());
        let detail = self.gate_detail(id)?;
        let item = detail
            .shards
            .iter()
            .find(|item| item.step == step && item.shard == shard && !item.guard)
            .ok_or_else(unknown)?;
        let path = item.log.clone().ok_or_else(unknown)?;
        let mut file = File::open(&path)?;
        let size_bytes = file.metadata()?.len();
        file.seek(SeekFrom::Start(offset.min(size_bytes)))?;
        let max = u64::from(max_bytes).min(size_bytes.saturating_sub(offset));
        let mut buffer = Vec::new();
        file.take(max).read_to_end(&mut buffer)?;
        Ok(LogChunk {
            id: id.to_string(),
            step,
            shard,
            path,
            offset,
            eof: offset.saturating_add(buffer.len() as u64) >= size_bytes,
            data: String::from_utf8_lossy(&buffer).into_owned(),
            size_bytes,
        })
    }

    pub(crate) fn shard_event(
        &self,
        job_id: &JobId,
        state: ShardState,
        duration_ms: Option<u64>,
        exit_code: Option<i32>,
        reason: Option<String>,
    ) {
        let job = &self.jobs[job_id];
        if let Some(shard) = &job.shard {
            self.emit(
                &job.spec.request,
                Response::Shard {
                    id: job.spec.request.to_string(),
                    step: shard.step.clone(),
                    shard: shard.shard,
                    of: shard.of,
                    state,
                    units: shard.units.clone(),
                    log: self.log_path(job).display().to_string(),
                    duration_ms,
                    exit_code,
                    reason,
                },
            );
        }
    }
}

fn request_labels(request: &airspace_proto::Request) -> (Option<String>, Option<String>) {
    use airspace_proto::Request;
    match request {
        Request::SubmitGate { label, client, .. } | Request::SerialProve { label, client, .. } => {
            (label.clone(), client.clone())
        }
        Request::SubmitRepro { label, .. } | Request::SubmitRun { label, .. } => {
            (label.clone(), None)
        }
        _ => (None, None),
    }
}

fn gate_state(request: &RequestState) -> GateState {
    if request.result.is_some() {
        GateState::Finished
    } else if request.started.is_some() {
        GateState::Running
    } else {
        GateState::Queued
    }
}

fn running_entry(job: &Job) -> Option<RunningEntry> {
    let running = job.running.as_ref()?;
    let spec = &job.spec;
    Some(RunningEntry {
        id: spec.request.to_string(),
        job: spec.id.to_string(),
        kind: job_kind(job),
        repo: path_string(spec.repo.as_deref()),
        gate: spec.gate.clone(),
        step: spec.step.clone(),
        shard: spec.shard,
        of: job.shard.as_ref().map(|shard| shard.of),
        threads: job.granted_threads.unwrap_or_default(),
        started_at: running.started.to_string(),
        mem_current: running.resident,
        label: spec.label.clone(),
        argv: match job.shard.as_ref().map(|shard| &shard.program) {
            Some(Program::Shell(_)) => Vec::new(),
            _ => spec.argv.clone(),
        },
    })
}

fn job_kind(job: &Job) -> JobKind {
    match job.spec.kind {
        airspace_model::JobKind::Run => JobKind::Run,
        airspace_model::JobKind::Shard => JobKind::Shard,
    }
}

fn path_string(path: Option<&Path>) -> Option<String> {
    path.map(|path| path.display().to_string())
}

fn job_state(job: &Job) -> ShardState {
    if let Some(finished) = &job.finished {
        shard_state(finished.outcome)
    } else if job.running.is_some() {
        ShardState::Running
    } else if job.reservation.is_some() {
        ShardState::Provisioning
    } else if job.shard.as_ref().is_some_and(|shard| shard.attempt > 1) {
        ShardState::Retrying
    } else if job
        .shard
        .as_ref()
        .is_some_and(|shard| shard.kind == ShardKind::Guard)
    {
        ShardState::Guard
    } else {
        ShardState::Queued
    }
}

fn shard_state(outcome: Outcome) -> ShardState {
    match outcome {
        Outcome::Passed => ShardState::Passed,
        Outcome::Preempted | Outcome::ResourceInterrupted | Outcome::Error => {
            ShardState::Interrupted
        }
        Outcome::Queued => ShardState::Queued,
        _ => ShardState::Failed,
    }
}

fn step_state(outcome: Option<airspace_gate::Outcome>, shards: &[ShardTimeline]) -> StepState {
    match outcome.map(proto_outcome) {
        Some(Outcome::Passed) => StepState::Passed,
        Some(Outcome::Skipped) => StepState::Skipped,
        Some(_) => StepState::Failed,
        None if shards
            .iter()
            .any(|shard| shard.started_at.is_some() || shard.state == ShardState::Provisioning) =>
        {
            StepState::Running
        }
        None => StepState::Waiting,
    }
}

fn step_wall<'a>(jobs: impl Iterator<Item = &'a Job>) -> u64 {
    let mut start = None;
    let mut end = None;
    for job in jobs {
        if let Some(at) = job.started {
            start = Some(start.map_or(at, |prior| at.min(prior)));
        }
        if let Some(finished) = &job.finished {
            end = Some(end.map_or(finished.at, |prior| finished.at.max(prior)));
        }
    }
    start.zip(end).map_or(0, |(start, end)| elapsed(start, end))
}

#[expect(
    clippy::cast_precision_loss,
    reason = "process durations measured in milliseconds"
)]
fn progress(elapsed: u64, estimate: u64) -> f64 {
    (elapsed as f64 / estimate.max(1) as f64).min(1.0)
}

impl Engine {
    pub(crate) fn record_wait(
        &mut self,
        id: &JobId,
        reason: &WaitReason,
        detail: Option<String>,
        position: u32,
        depth: u32,
        need: Option<airspace_sched::Need>,
    ) -> Result<(), EngineError> {
        let code = reason.to_string();
        if self.jobs[id]
            .wait
            .as_ref()
            .is_some_and(|wait| wait.reason != code)
        {
            self.end_wait(id, WaitEvent::Leave)?;
        }
        let job = &self.jobs[id];
        let changed = job.wait.is_none();
        let since = job.wait_since.unwrap_or(self.time.wall);
        let need = make_need(need, reason, job, self.snapshot.mem_available);
        let detail = detail.unwrap_or_else(|| match (&need.name, need.need, need.free) {
            (Some(name), Some(wanted), Some(free)) => format!("{name}: need {wanted}, {free} free"),
            (None, Some(wanted), Some(free)) => format!("need {wanted}, {free} free"),
            _ => code.clone(),
        });
        let entry = QueueEntry {
            position,
            id: job.spec.request.to_string(),
            job: id.to_string(),
            kind: job_kind(job),
            repo: path_string(job.spec.repo.as_deref()),
            gate: job.spec.gate.clone(),
            step: job.spec.step.clone(),
            shard: job.spec.shard,
            since: since.to_string(),
            reason: code,
            detail,
            need,
        };
        if changed {
            let request_id = job.spec.request.clone();
            self.append_wait(&request_id, &entry, WaitEvent::Wait, depth, None)?;
            self.emit(
                &request_id,
                Response::Queued {
                    id: entry.id.clone(),
                    position,
                    of: depth,
                    reason: entry.reason.clone(),
                    detail: entry.detail.clone(),
                },
            );
        }
        let job = self.jobs.get_mut(id).unwrap();
        job.wait_since = Some(since);
        job.wait = Some(entry);
        Ok(())
    }

    pub(crate) fn admit_wait(&mut self, id: &JobId) -> Result<(), EngineError> {
        self.end_wait(id, WaitEvent::Admit)
    }

    pub(crate) fn leave_wait(&mut self, id: &JobId) -> Result<(), EngineError> {
        self.end_wait(id, WaitEvent::Leave)
    }

    fn end_wait(&mut self, id: &JobId, event: WaitEvent) -> Result<(), EngineError> {
        let job = &self.jobs[id];
        let Some(entry) = job.wait.clone() else {
            return Ok(());
        };
        let since = job.wait_since.unwrap_or(self.time.wall);
        let waited = elapsed(since, self.time.wall);
        let request = job.spec.request.clone();
        let depth = count(
            self.jobs
                .values()
                .filter(|job| job.finished.is_none() && job.running.is_none())
                .count(),
        )
        .max(1);
        self.append_wait(&request, &entry, event, depth, Some(waited))?;
        let job = self.jobs.get_mut(id).unwrap();
        job.wait = None;
        job.wait_since = None;
        job.waits.push(ShardWait {
            reason: entry.reason,
            ms: waited,
        });
        let request = self.requests.get_mut(&request).unwrap();
        request.wait_ms = request.wait_ms.saturating_add(waited);
        Ok(())
    }

    fn append_wait(
        &mut self,
        request: &RequestId,
        entry: &QueueEntry,
        event: WaitEvent,
        queue_depth: u32,
        waited_ms: Option<u64>,
    ) -> Result<(), EngineError> {
        let row = WaitRecord {
            ts: self.time.wall.to_string(),
            event,
            id: entry.id.clone(),
            job: entry.job.clone(),
            kind: entry.kind,
            repo: entry.repo.clone(),
            gate: entry.gate.clone(),
            step: entry.step.clone(),
            shard: entry.shard,
            reason: entry.reason.clone(),
            detail: entry.detail.clone(),
            position: entry.position,
            queue_depth,
            busy_threads: self.snapshot.cpu_busy.values().sum(),
            threads: self.facts.threads,
            mem_available: self.snapshot.mem_available,
            mode: self.controls.active.name.clone(),
            waited_ms,
        };
        if !self.replaying {
            self.waits_log.append(&row)?;
            self.waits.entry(request.clone()).or_default().push(row);
        }
        Ok(())
    }

    pub(crate) fn restore_wait(job: &mut Job, row: &WaitRecord) {
        match row.event {
            WaitEvent::Wait => {
                let reason = match row.reason.as_str() {
                    "hold" => WaitReason::Hold,
                    "held" => WaitReason::Held,
                    "profile" => WaitReason::Profile,
                    "gate_limit" => WaitReason::GateLimit,
                    "memory" | "pressure" | "start_burst" => WaitReason::Memory,
                    "reconciling" => WaitReason::Reconciling,
                    "not_attached" => WaitReason::NotAttached,
                    reason => reason
                        .strip_prefix("resource:")
                        .map_or(WaitReason::Cpu, |name| WaitReason::Resource(name.into())),
                };
                job.wait_since = row.ts.parse().ok();
                job.wait = Some(QueueEntry {
                    position: row.position,
                    id: row.id.clone(),
                    job: row.job.clone(),
                    kind: row.kind,
                    repo: row.repo.clone(),
                    gate: row.gate.clone(),
                    step: row.step.clone(),
                    shard: row.shard,
                    since: row.ts.clone(),
                    reason: row.reason.clone(),
                    detail: row.detail.clone(),
                    need: make_need(None, &reason, job, row.mem_available),
                });
            }
            WaitEvent::Admit | WaitEvent::Leave => {
                job.wait_since = None;
                job.wait = None;
                if let Some(ms) = row.waited_ms {
                    job.waits.push(ShardWait {
                        reason: row.reason.clone(),
                        ms,
                    });
                }
            }
        }
    }
}

fn make_need(
    need: Option<airspace_sched::Need>,
    reason: &WaitReason,
    job: &Job,
    available: u64,
) -> Need {
    if let Some(need) = need {
        return Need {
            kind: match need.kind {
                airspace_sched::NeedKind::Threads => NeedKind::Threads,
                airspace_sched::NeedKind::Resource => NeedKind::Resource,
                airspace_sched::NeedKind::Profile => NeedKind::Profile,
                airspace_sched::NeedKind::Hold => NeedKind::Hold,
                airspace_sched::NeedKind::GateLimit => NeedKind::GateLimit,
            },
            name: need.name,
            need: Some(need.need),
            free: Some(need.free),
            total: Some(need.total),
            holder: need.holder.map(|id| id.to_string()),
            eta_ms: None,
        };
    }
    let (kind, name, need, free) = match reason {
        WaitReason::Memory | WaitReason::Pressure | WaitReason::StartBurst => {
            (NeedKind::Memory, None, job.spec.mem_bytes, Some(available))
        }
        WaitReason::Resource(resource) => (NeedKind::Resource, Some(resource.clone()), None, None),
        WaitReason::Profile => (NeedKind::Profile, None, None, None),
        WaitReason::Hold | WaitReason::Held => (NeedKind::Hold, None, None, None),
        WaitReason::GateLimit => (NeedKind::GateLimit, None, None, None),
        _ => (
            NeedKind::Threads,
            None,
            Some(u64::from(job.spec.threads.min)),
            None,
        ),
    };
    Need {
        kind,
        name,
        need,
        free,
        total: None,
        holder: None,
        eta_ms: None,
    }
}
