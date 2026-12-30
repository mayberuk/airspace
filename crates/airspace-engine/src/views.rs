use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom};
use std::ops::ControlFlow;
use std::path::Path;

use airspace_gate::{Program, ShardKind};
use airspace_host::{ExitRecord, NOT_LAUNCHED};
use airspace_model::{JobId, Priority, ProfileSource, RequestId, WaitReason};
use airspace_proto::{
    AcceptedState, DoctorCheck, DoctorDoc, Finish, GateDetail, GateProgress, GateResult, GateState,
    GateSummary, GuardResult, GuardSkip, HeldBy, HoldsStatus, HostStatus, JobKind, LogChunk,
    MemoryMode, Need, NeedKind, Outcome, PressureState, ProfileStatus, QueueEntry, QueuedJobStatus,
    ResourceInterruption, ResourceUse, Response, RunningEntry, SerialProposal, SerialSummary,
    ShardResult, ShardState, ShardSummary, ShardTimeline, ShardWait, StartsHold, StatusDoc,
    StatusFacts, StatusSection, StatusTotals, StepDetail, StepResult, StepState, StepSummary,
    ThreadsHold, WaitEvent, WaitRecord,
};
use airspace_store::history::{Scan, visit_logs};
use airspace_store::{LedgerRecord, RequestResult, StoreError};
use jiff::Timestamp;
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use crate::control::{STARTS_TARGET, profile_source};
use crate::engine::{count, elapsed};
use crate::exec::{
    GROW_RESTART, HookAction, Job, LIMIT_REASON, LOST, LOST_UNPROVEN, TIMEOUT, read_use,
    request_use_path,
};
use crate::maintenance::UPGRADING;
use crate::reconcile::WAIT_LOG;
use crate::requests::{Forgotten, Gate, RequestState, bad, proto_outcome};
use crate::{Engine, EngineError};

/// How long one `why` may read stored waits, since nothing else is served meanwhile.
const WAIT_SCAN_MS: u64 = 2_000;
const PAGE_BYTES: usize = 768 * 1024;

impl Engine {
    pub fn status(&self) -> StatusDoc {
        let available = self.scheduler.available(
            &self.snapshot,
            &self.controls,
            &self.sched_running(),
            self.lag(),
        );
        let snapshot = &self.snapshot;
        let active = &self.controls.active;
        let running = self
            .jobs
            .values()
            .filter_map(running_entry)
            .collect::<Vec<_>>();
        let queued = self.queue();
        let facts = self.status_facts(available, &running, &queued);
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
            memory_model: if self.deps.config.memory.mode == airspace_model::MemoryMode::Enforce {
                MemoryMode::Enforce
            } else {
                MemoryMode::Shadow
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
            queued,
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
            facts,
        }
    }

    fn status_facts(
        &self,
        available: airspace_sched::Available,
        running: &[RunningEntry],
        queued: &[QueueEntry],
    ) -> StatusFacts {
        let memory_used = running
            .iter()
            .map(|job| job.mem_current)
            .fold(0, u64::saturating_add);
        let (cpu, memory) = self.resource_use(available, memory_used);
        let running_cpu = running
            .iter()
            .filter_map(|entry| {
                let process = self.jobs.get(&JobId(entry.job.clone()))?.running.as_ref()?;
                let (used, _) = process.watch.cpu.at(self.time.ms);
                Some((entry.job.clone(), used?))
            })
            .collect();
        let gate_progress = if cpu.free_to_start >= 1.0 {
            self.gate_progress(running, queued)
        } else {
            BTreeMap::new()
        };
        StatusFacts {
            cpu: Some(cpu),
            memory: Some(memory),
            running_cpu,
            gate_progress,
            cpu_used: Some(available.jobs_used),
            memory_used: Some(memory_used),
            memory_rule: Some(crate::control::memory_rule(self.deps.config.memory.mode)),
            profile: Some(self.profile_doc(&self.controls.active.name, &self.controls.profile)),
            notes: self.notes(),
            totals: None,
            queued_jobs: BTreeMap::new(),
            held: self.holders(),
            queued_survives_restart: Some(self.restart_survival()),
        }
    }

    fn resource_use(
        &self,
        available: airspace_sched::Available,
        memory_used: u64,
    ) -> (ResourceUse<f64>, ResourceUse<u64>) {
        let profile = &self.controls.profile;
        let snapshot = &self.snapshot;
        let total_cpu = f64::from(self.facts.threads);
        let mut usable_cpu = total_cpu;
        let mut allowed_cpus = None;
        let mut usable_memory = snapshot.mem_total;
        if let Some(groups) = &self.deps.cgroups {
            let grouped = groups.shim_procs().is_some();
            for (unit, limit) in groups.unit_limits() {
                if unit.ends_with("-jobs.service") != grouped {
                    continue;
                }
                if let Some(quota) = limit
                    .strip_prefix("CPUQuotaPerSecUSec=")
                    .and_then(|value| airspace_model::parse_duration(value).ok())
                {
                    usable_cpu = usable_cpu.min(quota.as_secs_f64());
                }
                if let Some(cpus) = limit
                    .strip_prefix("AllowedCPUs=")
                    .and_then(|value| airspace_model::CpuList::parse(value).ok())
                {
                    let count = count(
                        snapshot
                            .cpu_busy
                            .keys()
                            .filter(|&&id| cpus.contains(id))
                            .count(),
                    );
                    usable_cpu = usable_cpu.min(f64::from(count));
                    allowed_cpus = Some(cpus);
                }
                if let Some(bytes) = limit
                    .strip_prefix("MemoryMax=")
                    .and_then(|value| value.parse::<u64>().ok())
                {
                    usable_memory = usable_memory.min(bytes);
                }
            }
        }
        let busy: f64 = snapshot.cpu_busy.values().sum();
        let idle_allowed: f64 = snapshot
            .cpu_busy
            .iter()
            .filter(|&(&id, _)| {
                !profile.keep_cpus.contains(id)
                    && allowed_cpus.as_ref().is_none_or(|cpus| cpus.contains(id))
            })
            .map(|(_, busy)| (1.0 - busy).clamp(0.0, 1.0))
            .sum();
        let held_cpu = f64::from(available.held_threads) + f64::from(profile.keep_free_cpu);
        let starting = available.jobs_unseen;
        let held = self.controls.holds.starts.is_some()
            || profile.new_work == airspace_model::NewWork::HoldAll;
        let cpu_free = available
            .threads
            .min(idle_allowed + available.jobs_ended - held_cpu - starting)
            .min(usable_cpu - available.jobs_used - starting)
            .max(0.0);
        let memory_debits = self.memory.debits();
        let memory_free = snapshot
            .mem_available
            .saturating_sub(profile.margin)
            .min(
                profile
                    .memory
                    .min(usable_memory)
                    .saturating_sub(memory_used),
            )
            .saturating_sub(memory_debits);
        (
            ResourceUse {
                total: total_cpu,
                usable: usable_cpu,
                limit: profile.cpu,
                reserved: held_cpu + f64::from(available.kept_threads),
                used: available.jobs_used,
                used_elsewhere: (busy - available.jobs_used).max(0.0),
                free_to_start: if held { 0.0 } else { cpu_free },
            },
            ResourceUse {
                total: snapshot.mem_total,
                usable: usable_memory,
                limit: profile.memory,
                reserved: profile.margin.saturating_add(memory_debits),
                used: memory_used,
                used_elsewhere: snapshot
                    .mem_total
                    .saturating_sub(snapshot.mem_available)
                    .saturating_sub(memory_used),
                free_to_start: if held { 0 } else { memory_free },
            },
        )
    }

    fn gate_progress(
        &self,
        running: &[RunningEntry],
        queued: &[QueueEntry],
    ) -> BTreeMap<String, GateProgress> {
        let waiting: std::collections::BTreeSet<_> = queued.iter().map(|job| &job.id).collect();
        let mut progress = BTreeMap::<String, GateProgress>::new();
        for entry in running
            .iter()
            .filter(|row| row.kind == JobKind::Shard && !waiting.contains(&row.id))
        {
            let remaining = self.jobs.get(&JobId(entry.job.clone())).and_then(|job| {
                let (elapsed, estimate) = planned_time(job, self.time.wall)?;
                estimate.checked_sub(elapsed).filter(|&ms| ms > 0)
            });
            let gate = progress.entry(entry.id.clone()).or_insert(GateProgress {
                running: 0,
                remaining_ms: Some(0),
            });
            gate.running += 1;
            gate.remaining_ms = gate.remaining_ms.zip(remaining).map(|(a, b)| a.max(b));
        }
        progress
    }

    /// How a finished request ended, from the ledger and its run folder, so it survives a restart.
    pub(crate) fn finish_of(&self, id: &RequestId) -> Result<Option<Box<Finish>>, EngineError> {
        let held = self.requests.get(id);
        if held.is_some_and(|request| request.result.is_none()) {
            return Ok(None);
        }
        let (trails, recorded) = self.trails_of(id)?;
        let result = match (held, self.forgotten.get(id)) {
            // Memory holds an expired result without its steps.
            (Some(request), _) => recorded
                .as_ref()
                .filter(|_| request.expired)
                .map(|(_, result)| result)
                .or(request.result.as_ref()),
            (None, Some(request)) if trails.is_empty() => {
                return Ok(Some(Box::new(self.finish_without_jobs(id, request))));
            }
            (None, Some(_)) => recorded.as_ref().map(|(_, result)| result),
            (None, None) => None,
        };
        let Some(result) = result else {
            return Ok(None);
        };
        let ended = recorded.as_ref().map(|(ts, _)| *ts);

        let run_dir = self.run_dir(id);
        let cancelled_by = self.canceller(id);
        let run_dir_gone = !run_dir.is_dir();
        let part = |job: JobTrail<'_>, outcome, exit_code, log| {
            // A removed folder took its exit records with it.
            let exit = job.filter(|_| !run_dir_gone).and_then(|((_, job), _)| {
                let file = run_dir.join(format!("{job}.exit.json"));
                self.deps.spawner.read_exit(&file).ok().flatten()
            });
            let trail = job.map(|(_, trail)| trail);
            let reason = trail.and_then(|trail| trail.reason.as_deref());
            Finish {
                step: None,
                shard: None,
                outcome,
                cause: cause(&Ending {
                    outcome,
                    reason,
                    started: trail.is_some_and(|trail| trail.started.is_some()),
                    exit_code,
                    exit: exit.as_ref(),
                    run_dir_gone,
                    cancelled_by: cancelled_by.as_deref(),
                    unlaunched: trail.is_some_and(Trail::unlaunched),
                }),
                exit_code,
                signal: exit.as_ref().and_then(|exit| exit.signal),
                log,
                run_dir: run_dir.display().to_string(),
                run_dir_gone,
                started_at: trail
                    .and_then(|trail| trail.started)
                    .map(|ts| ts.to_string()),
                ended_at: trail.and_then(|trail| trail.ended).map(|ts| ts.to_string()),
                used: None,
                shards: Vec::new(),
                more_shards: 0,
            }
        };
        let finish = match result {
            RequestResult::Run(run) => {
                let job = trails.last_key_value();
                let log = job
                    .map(|((_, job), _)| run_dir.join(format!("{job}.log")).display().to_string());
                let mut finish = part(job, run.outcome, Some(run.exit_code), log);
                finish.ended_at = ended.map(|ts| ts.to_string()).or(finish.ended_at);
                finish.used = run.used;
                finish
            }
            RequestResult::Gate(gate) => {
                let mut finish = gate_finish(gate, &trails, cancelled_by.as_deref(), part);
                finish.ended_at = ended.map(|ts| ts.to_string());
                finish.used = read_use(&request_use_path(&run_dir));
                finish
            }
        };
        Ok(Some(Box::new(finish)))
    }

    /// For a request whose job records are not in the ledger any more.
    fn finish_without_jobs(&self, id: &RequestId, request: &Forgotten) -> Finish {
        let run_dir = self.run_dir(id);
        let cause = match request.outcome {
            Outcome::Cancelled => cancelled_cause(self.canceller(id).as_deref()),
            Outcome::Deadline => DEADLINE.into(),
            _ => {
                let waited = request.profile.as_ref().map_or_else(String::new, |name| {
                    format!(" after a wait under profile {name}")
                });
                format!(
                    "ended with code {}{waited}; the ledger and its archives hold what else is known",
                    request.exit_code
                )
            }
        };
        Finish {
            step: None,
            shard: None,
            outcome: request.outcome,
            cause,
            exit_code: Some(request.exit_code),
            signal: None,
            log: None,
            run_dir_gone: !run_dir.is_dir(),
            run_dir: run_dir.display().to_string(),
            started_at: None,
            ended_at: Some(request.finished.to_string()),
            used: None,
            shards: Vec::new(),
            more_shards: 0,
        }
    }

    /// The request's jobs in submission order, and its recorded end.
    fn trails_of(&self, id: &RequestId) -> Result<(Trails, Option<Recorded>), EngineError> {
        let mut trails = Trails::new();
        let mut ended = None;
        for record in self.ledger.request_records(id)? {
            match record {
                LedgerRecord::JobQueued { job, .. } => {
                    trails.insert(
                        id_order(&job.id),
                        Trail {
                            step: job.step,
                            shard: job.shard,
                            ..Trail::default()
                        },
                    );
                }
                LedgerRecord::JobStarted { ts, job, .. } => {
                    if let Some(trail) = trails.get_mut(&id_order(&job)) {
                        trail.started = Some(ts);
                    }
                }
                LedgerRecord::JobRequeued { job, reason, .. } if reason == NOT_LAUNCHED => {
                    if let Some(trail) = trails.get_mut(&id_order(&job)) {
                        trail.started = None;
                    }
                }
                LedgerRecord::JobFinished {
                    ts,
                    job,
                    reason,
                    outcome,
                    exit_code,
                    ..
                } => {
                    if let Some(trail) = trails.get_mut(&id_order(&job)) {
                        trail.ended = Some(ts);
                        trail.reason = reason;
                        trail.finished = Some((outcome, exit_code));
                    }
                }
                LedgerRecord::RequestFinished { ts, result } => ended = Some((ts, result)),
                _ => {}
            }
        }
        Ok((trails, ended))
    }

    fn canceller(&self, id: &RequestId) -> Option<String> {
        let LedgerRecord::Control {
            caller,
            client,
            pid,
            reason,
            ..
        } = self.ledger.last_applied("cancel", id.as_str())?
        else {
            return None;
        };
        let client = client.as_deref().unwrap_or(caller);
        Some(who(client, *pid, reason.as_deref()))
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn status_page(
        &self,
        section: Option<StatusSection>,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Response, EngineError> {
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let mut doc = self.status();
        doc.running
            .sort_by_cached_key(|row| self.jobs.get(&JobId(row.job.clone())).map(running_key));
        let Some(section) = section else {
            doc.facts.totals = Some(StatusTotals {
                running: count(doc.running.len()),
                queued: count(doc.queued.len()),
                gates: count(doc.gates.len()),
                serial: count(doc.serial.len()),
            });
            doc.running.truncate(limit);
            doc.queued.truncate(limit);
            doc.facts.queued_jobs = doc
                .queued
                .iter()
                .filter_map(|row| {
                    let job = self.jobs.get(&JobId(row.job.clone()))?;
                    let mut label = job.spec.label.clone().filter(|label| !label.is_empty());
                    if let Some(label) = &mut label {
                        cut_status_text(label);
                    }
                    let mut argv = match &label {
                        None => status_argv(job),
                        Some(_) => Vec::new(),
                    };
                    cut_argv(&mut argv);
                    let threads = job.spec.threads.min;
                    Some((
                        row.job.clone(),
                        QueuedJobStatus {
                            label,
                            argv,
                            threads,
                        },
                    ))
                })
                .collect();
            doc.gates.truncate(limit);
            doc.serial.truncate(limit);
            doc.facts
                .running_cpu
                .retain(|id, _| doc.running.iter().any(|row| &row.job == id));
            doc.facts
                .gate_progress
                .retain(|id, _| doc.gates.iter().any(|row| &row.id == id));
            doc.running
                .iter_mut()
                .for_each(|row| cut_argv(&mut row.argv));
            doc.queued
                .iter_mut()
                .for_each(|row| cut_argv(&mut row.command));
            return Ok(Response::Status(Box::new(doc)));
        };
        let cursor_job = |after: &str| {
            self.jobs
                .get(&JobId(after.to_owned()))
                .ok_or_else(|| bad(format!("after: no job {after}")))
        };
        let (rows, next) = match section {
            StatusSection::Running => {
                if let Some(after) = after {
                    let last = cursor_job(after)?;
                    if last.started.or(last.requeued_start).is_none() {
                        return Err(bad(format!("after: job {after} never ran")));
                    }
                    let last = running_key(last);
                    doc.running.retain(|row| {
                        self.jobs
                            .get(&JobId(row.job.clone()))
                            .is_some_and(|job| running_key(job) > last)
                    });
                }
                page(&doc.running, limit, |row| &row.job)?
            }
            StatusSection::Queued => {
                let ages = self.request_ages();
                let key = |job: &Job| self.queue_key(job, &ages);
                doc.queued
                    .sort_by_cached_key(|row| self.jobs.get(&JobId(row.job.clone())).map(key));
                if let Some(after) = after {
                    let last = key(cursor_job(after)?);
                    doc.queued.retain(|row| {
                        self.jobs
                            .get(&JobId(row.job.clone()))
                            .is_some_and(|job| key(job) > last)
                    });
                }
                page(&doc.queued, limit, |row| &row.job)?
            }
            StatusSection::Gates => {
                doc.gates
                    .retain(|row| after.is_none_or(|after| row.id.as_str() > after));
                page(&doc.gates, limit, |row| &row.id)?
            }
            StatusSection::Serial => {
                doc.serial
                    .retain(|row| after.is_none_or(|after| row.repo.as_str() > after));
                page(&doc.serial, limit, |row| &row.repo)?
            }
        };
        Ok(Response::StatusPage {
            section,
            rows,
            next,
        })
    }

    fn request_ages(&self) -> RequestAges<'_> {
        let mut ages = RequestAges::new();
        for job in self.jobs.values() {
            ages.entry(&job.spec.request).or_default().push(age(job));
        }
        for ages in ages.values_mut() {
            ages.sort();
        }
        ages
    }

    /// The order queued pages follow: priority, then each request's k-th job before any request's
    /// k+1-th, then age. It counts started and finished jobs too, so no row moves between pages.
    fn queue_key(&self, job: &Job, ages: &RequestAges<'_>) -> QueueKey {
        let own = age(job);
        let rank = ages
            .get(&job.spec.request)
            .map_or(0, |ages| ages.partition_point(|other| *other < own));
        let priority = airspace_sched::priority_of(&self.controls.profile, &job.spec);
        (
            Reverse(priority),
            rank,
            job.enqueued_ms,
            id_order(&job.spec.id),
        )
    }

    /// `held by aspc (pid 4121) 12 min ago: testing`, from the last applied `op` on `target`.
    fn held_by(&self, op: &str, target: &str) -> Option<String> {
        let LedgerRecord::Control {
            ts,
            caller,
            client,
            pid,
            reason,
            ..
        } = self.ledger.last_applied(op, target)?
        else {
            return None;
        };
        let who = who(client.as_deref().unwrap_or(caller), *pid, None);
        let ago = ago(elapsed(*ts, self.time.wall));
        let reason = reason
            .as_ref()
            .map_or_else(String::new, |reason| format!(": {reason}"));
        Some(format!("held by {who} {ago}{reason}"))
    }

    fn holders(&self) -> Vec<HeldBy> {
        let holds = &self.controls.holds;
        let starts = holds
            .starts
            .and_then(|_| self.held_by("hold_starts", STARTS_TARGET))
            .map(|by| HeldBy { purpose: None, by });
        let threads = holds.threads.keys().filter_map(|purpose| {
            Some(HeldBy {
                purpose: Some(purpose.clone()),
                by: self.held_by("hold_threads", purpose)?,
            })
        });
        starts.into_iter().chain(threads).collect()
    }

    /// Who set the control that keeps this entry waiting.
    fn wait_holder(&self, entry: &QueueEntry) -> Option<String> {
        let holds = &self.controls.holds;
        match entry.reason.as_str() {
            "hold" if holds.starts.is_some() && entry.detail != UPGRADING => {
                self.held_by("hold_starts", STARTS_TARGET)
            }
            "held" => {
                let by: Vec<_> = holds
                    .threads
                    .keys()
                    .filter_map(|purpose| self.held_by("hold_threads", purpose))
                    .collect();
                (!by.is_empty()).then(|| by.join("; "))
            }
            "gate_limit"
                if self
                    .controls
                    .gate_limits
                    .contains_key(&RequestId(entry.id.clone())) =>
            {
                self.held_by("limit", &entry.id)
            }
            "profile" if self.controls.active.source == ProfileSource::Set => {
                self.held_by("profile_use", &self.controls.active.name)
            }
            _ => None,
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
        let limit = match &self.enforcement.limit_error {
            Some(error) => Some(format!("limits starts only: {error}")),
            None if self.controls.profile.cpu_stated && !self.controls.enforced() => {
                Some("limits starts only".to_owned())
            }
            None => None,
        };
        self.maintenance_note()
            .into_iter()
            .chain(self.holder_note())
            .chain(limit)
            .chain(lost)
            .collect()
    }

    pub fn queue(&self) -> Vec<QueueEntry> {
        let mut entries = self
            .jobs
            .values()
            .filter(|job| job.finished.is_none() && job.reservation.is_none())
            .filter_map(waiting_entry)
            .collect::<Vec<_>>();
        entries.sort_by(|a, b| (a.position, &a.since, &a.job).cmp(&(b.position, &b.since, &b.job)));
        for (index, entry) in entries.iter_mut().enumerate() {
            entry.position = count(index + 1);
            if let Some(by) = self.wait_holder(entry) {
                entry.detail = format!("{}; {by}", entry.detail);
            }
        }
        entries
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "callers pass the id by value"
    )]
    pub fn why(&self, id: RequestId) -> Result<Vec<WaitRecord>, EngineError> {
        Ok(self.all_waits(&id)?.0)
    }

    /// Every wait of the request, and whether the time to read them ran out first.
    pub(crate) fn all_waits(&self, id: &RequestId) -> Result<(Vec<WaitRecord>, bool), EngineError> {
        if self.waits_are_stored(id)? {
            let mut waits = Vec::new();
            let cut = self.visit_stored_waits(id, 0, |row| {
                waits.push(row);
                ControlFlow::Continue(())
            })?;
            Ok((waits, cut))
        } else {
            Ok((self.held_waits(id), false))
        }
    }

    fn waits_are_stored(&self, id: &RequestId) -> Result<bool, EngineError> {
        match self.requests.get(id) {
            Some(request) => Ok(request.result.is_some()),
            None if self.forgotten.contains_key(id) => Ok(false),
            None => Err(EngineError::UnknownId(id.clone())),
        }
    }

    fn visit_stored_waits(
        &self,
        id: &RequestId,
        mut skip: usize,
        mut visit: impl FnMut(WaitRecord) -> ControlFlow<()>,
    ) -> Result<bool, EngineError> {
        let clock = &self.deps.clock;
        let deadline = clock.now_ms().saturating_add(WAIT_SCAN_MS);
        let out_of_time = || clock.now_ms() >= deadline;
        let quoted = serde_json::to_string(id.as_str())?;
        let submitted = self.requests[id].submitted;
        let scanned = visit_logs(
            Scan::new(&out_of_time),
            &self.deps.state_dir,
            WAIT_LOG,
            |line| std::str::from_utf8(line).is_ok_and(|line| line.contains(&quoted)),
            |row: WaitRecord| {
                if row.id != id.as_str() || !self.is_own_wait(submitted, &row) {
                    return ControlFlow::Continue(());
                }
                if skip > 0 {
                    skip -= 1;
                    return ControlFlow::Continue(());
                }
                visit(row)
            },
        );
        match scanned {
            Ok(()) => Ok(false),
            Err(StoreError::Io(error)) if error.kind() == ErrorKind::TimedOut => Ok(true),
            Err(error) => Err(error.into()),
        }
    }

    /// False for a wait of an earlier request with the same id. A chosen id can be taken again once
    /// the ledger names none of its jobs, but the log still holds their waits.
    pub(crate) fn is_own_wait(&self, submitted: Timestamp, row: &WaitRecord) -> bool {
        self.ledger.names_job(&JobId(row.job.clone()))
            || row.ts.parse::<Timestamp>().is_ok_and(|ts| ts >= submitted)
    }

    fn held_waits(&self, id: &RequestId) -> Vec<WaitRecord> {
        let mut waits = self.waits.get(id).cloned().unwrap_or_default();
        for job in self.jobs.values().filter(|job| job.spec.request == *id) {
            let Some(entry) = &job.wait else {
                continue;
            };
            if let Some(by) = self.wait_holder(entry)
                && let Some(last) = waits.iter_mut().rev().find(|wait| wait.job == entry.job)
            {
                last.detail = format!("{}; {by}", last.detail);
            }
        }
        waits
    }

    /// The finish rides on the first page, so that joined pages carry it once.
    pub(crate) fn why_page(
        &self,
        request: &RequestId,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Response, EngineError> {
        let stored = self.waits_are_stored(request)?;
        // Records are only ever appended, so a record's position is a stable cursor.
        let from = match after {
            None => 0,
            Some(after) => after
                .parse::<usize>()
                .map_err(|_| bad(format!("after: no wait record {after}")))?,
        };
        let state = self
            .requests
            .get(request)
            .map_or(AcceptedState::Finished, |held| {
                held.accepted(self.is_ready(request))
            });
        let finish = match after {
            None => self.finish_of(request)?,
            Some(_) => None,
        };
        let mut bytes = match &finish {
            Some(finish) => serde_json::to_vec(finish)?.len(),
            None => 0,
        };
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let mut waits = Vec::new();
        let mut next = None;
        let collect = |row: WaitRecord| {
            if waits.len() < limit {
                bytes += serde_json::to_vec(&row)
                    .expect("serializable wait record")
                    .len();
            }
            if waits.len() == limit || (bytes > PAGE_BYTES && !waits.is_empty()) {
                next = Some((from + waits.len()).to_string());
                return ControlFlow::Break(());
            }
            waits.push(row);
            ControlFlow::Continue(())
        };
        let waits_cut = if stored {
            self.visit_stored_waits(request, from, collect)?
        } else {
            let _ = self
                .held_waits(request)
                .into_iter()
                .skip(from)
                .try_for_each(collect);
            false
        };
        Ok(Response::WhyPage {
            id: request.to_string(),
            state: Some(state),
            waits,
            finish,
            next,
            waits_cut,
        })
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
        let survival = self.restart_survival();
        // Never a failure: the daemon works without a store, and only loses work when restarted.
        let survival = survival
            .reason
            .map_or_else(|| "yes".into(), |reason| format!("no: {reason}"));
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
            check("queued_survives_restart", true, &survival),
        ];
        checks.extend(
            self.holder_note()
                .map(|note| check("job-group", false, &note)),
        );
        if self.pruning.unexplained > 0 {
            checks.push(check(
                "run-folders",
                true,
                &format!(
                    "{} folders in {} are kept, because the ledger does not name their run",
                    self.pruning.unexplained,
                    self.deps.state_dir.join("runs").display()
                ),
            ));
        }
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
            guard: match request.request {
                airspace_proto::Request::SubmitGate { guard, .. } => Some(guard),
                _ => None,
            },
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
        } else if shard.kind.is_guard_work() {
            ShardState::Guard
        } else {
            ShardState::Queued
        };
        ShardTimeline {
            step: step.into(),
            shard: shard.shard,
            of: shard.of,
            serial: shard.kind == ShardKind::Serial,
            guard: shard.kind.is_guard_work(),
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
            used: job
                .filter(|job| job.finished.is_some())
                .and_then(|job| self.job_use(job)),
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
                                    let (elapsed, estimate) = planned_time(job, self.time.wall)?;
                                    Some(progress(elapsed, estimate))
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
                    guard_skips: step.guard_skips.into_iter().map(wire_skip).collect(),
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
                                used: job
                                    .filter(|job| job.finished.is_some())
                                    .and_then(|job| self.job_use(job)),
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
        let mut chunk = LogChunk {
            id: id.to_string(),
            path: self.log_of(id, &step, shard)?.unwrap_or_default(),
            step,
            shard,
            offset,
            data: String::new(),
            eof: true,
            size_bytes: 0,
        };
        if chunk.path.is_empty() {
            return Ok(chunk);
        }
        // The job can put anything in place of its log, and this thread also schedules.
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let gone = || EngineError::LogGone(id.clone());
        let mut file = match rustix::fs::open(&chunk.path, flags, Mode::empty()) {
            Ok(file) => File::from(file),
            Err(Errno::NOENT | Errno::LOOP | Errno::NXIO) => return Err(gone()),
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(gone());
        }
        let size = metadata.len();
        let wanted = u64::from(max_bytes).min(size.saturating_sub(offset));
        file.seek(SeekFrom::Start(offset.min(size)))?;
        let mut buffer = Vec::new();
        let read = file.take(wanted).read_to_end(&mut buffer)? as u64;
        // A file that shrank meanwhile ends where the read did.
        chunk.size_bytes = if read < wanted { offset + read } else { size };
        chunk.eof = offset.saturating_add(read) >= chunk.size_bytes;
        chunk.data = String::from_utf8_lossy(&buffer).into_owned();
        Ok(chunk)
    }

    /// `None` when the run or shard has not been launched, so that it has no log.
    fn log_of(
        &self,
        id: &RequestId,
        step: &str,
        shard: u32,
    ) -> Result<Option<String>, EngineError> {
        if self.requests.get(id).is_some_and(|held| !held.expired) && self.is_run(id) {
            if !step.is_empty() || shard != 0 {
                return Err(EngineError::UnknownShard(format!(
                    "{id} is a run, which has no steps or shards"
                )));
            }
            let log = self.run_job(id).and_then(|job| job.log.as_deref());
            return Ok(log.map(|path| path.display().to_string()));
        }
        let detail = self.gate_detail(id)?;
        if step.is_empty() {
            return Err(bad(format!("{id} is a gate; name the step to read")));
        }
        if !detail.steps.iter().any(|item| item.step == step) {
            return Err(EngineError::UnknownShard(format!(
                "gate {id} has no step {step}"
            )));
        }
        let mut shards = detail
            .shards
            .into_iter()
            .filter(|item| item.step == step && !item.guard);
        let of = shards.clone().map(|item| item.of).max().unwrap_or_default();
        shards
            .find(|item| item.shard == shard)
            .map(|item| item.log)
            .ok_or_else(|| {
                let has = match of {
                    0 => "it has none".into(),
                    of => format!("its shards are 1 to {of}"),
                };
                EngineError::UnknownShard(format!(
                    "step {step} of gate {id} has no shard {shard}; {has}"
                ))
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

fn wire_skip(skip: airspace_gate::GuardSkip) -> GuardSkip {
    GuardSkip {
        shard: skip.shard,
        units: skip.units,
        reason: skip.reason,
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
        argv: status_argv(job),
    })
}

fn waiting_entry(job: &Job) -> Option<QueueEntry> {
    let mut entry = job.wait.clone()?;
    let spec = &job.spec;
    entry.threads = Some(spec.threads.min);
    if job.shard.is_none() {
        entry.label.clone_from(&spec.label);
        entry.command.clone_from(&spec.argv);
    }
    Some(entry)
}

fn status_argv(job: &Job) -> Vec<String> {
    match job.shard.as_ref().map(|shard| &shard.program) {
        Some(Program::Shell(_)) => Vec::new(),
        _ => job.spec.argv.clone(),
    }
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
        .is_some_and(|shard| shard.kind.is_guard_work())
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

fn planned_time(job: &Job, now: Timestamp) -> Option<(u64, u64)> {
    Some((
        elapsed(job.running.as_ref()?.started, now),
        job.estimate_ms?,
    ))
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
        // A job the scheduler chose and the engine kept back was just queued anew.
        let deferred = need.is_none();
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
            label: None,
            command: Vec::new(),
            threads: None,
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
        if deferred {
            self.weigh_waiting(id);
        }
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
                    label: None,
                    command: Vec::new(),
                    threads: None,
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

type QueueKey = (Reverse<Priority>, usize, u64, (usize, String));
type Age = (u64, Option<u32>, (usize, String));
type RequestAges<'a> = BTreeMap<&'a RequestId, Vec<Age>>;

fn age(job: &Job) -> Age {
    let shard = job.spec.shard;
    (job.enqueued_ms, shard, id_order(&job.spec.id))
}

/// Ids count upwards and only grow longer past their padding, so this is their order of creation.
fn id_order(id: &JobId) -> (usize, String) {
    (id.as_str().len(), id.to_string())
}

/// Newest first.
fn running_key(job: &Job) -> (Reverse<Option<Timestamp>>, (usize, String)) {
    let started = job
        .running
        .as_ref()
        .map(|running| running.started)
        .or(job.started)
        .or(job.requeued_start);
    (Reverse(started), id_order(&job.spec.id))
}

fn cut_argv(argv: &mut Vec<String>) {
    const ARGS: usize = 12;
    argv.truncate(ARGS);
    argv.iter_mut().for_each(cut_status_text);
}

fn cut_status_text(text: &mut String) {
    const BYTES: usize = 200;
    if text.len() > BYTES {
        let mut end = BYTES - '…'.len_utf8();
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push('…');
    }
}

type Page = (Vec<serde_json::Value>, Option<String>);

fn page<T: serde::Serialize>(
    all: &[T],
    limit: usize,
    cursor: impl Fn(&T) -> &String,
) -> Result<Page, EngineError> {
    let mut bytes = 0;
    let mut rows = Vec::new();
    for row in all.iter().take(limit) {
        let value = serde_json::to_value(row)?;
        bytes += serde_json::to_vec(&value)?.len();
        if bytes > PAGE_BYTES && !rows.is_empty() {
            break;
        }
        rows.push(value);
    }
    let next = (rows.len() < all.len()).then(|| cursor(&all[rows.len() - 1]).clone());
    Ok((rows, next))
}

fn who(client: &str, pid: Option<u32>, reason: Option<&str>) -> String {
    let pid = pid.map_or_else(String::new, |pid| format!(" (pid {pid})"));
    let reason = reason.map_or_else(String::new, |reason| format!(": {reason}"));
    format!("{client}{pid}{reason}")
}

fn ago(ms: u64) -> String {
    match ms / 1000 {
        secs @ ..60 => format!("{secs} s ago"),
        secs @ ..3600 => format!("{} min ago", secs / 60),
        secs @ ..86_400 => format!("{} h ago", secs / 3600),
        secs => format!("{} d ago", secs / 86_400),
    }
}

const FINISH_SHARDS: usize = 20;
/// Opens the finish reason of a run that ended unseen while the daemon was down.
const LOST_MARK: &str = "lost:";
const NO_EXIT_RECORD: &str = "ended without an exit record";
const DEADLINE: &str = "past its deadline";
const TIME_LIMIT: &str = "stopped by airspace at its time limit";
const STARTED_AGAIN_WIDE: &str =
    "stopped by airspace to start again with more threads, as it could not grow";
const STOPPED_FOR_MEMORY: &str = "stopped by airspace for memory";
/// The status a step stopped at its timeout is recorded with.
const TIMED_OUT: i32 = 124;
/// The status of a job whose launch failed.
const NOT_LAUNCHABLE: i32 = 125;
/// What gates recorded by older programs say of a memory kill at an estimate's limit.
const UNSTATED_LIMIT: &str = "shard hit its memory cap";

/// What the ledger holds about one job.
#[derive(Default)]
struct Trail {
    step: Option<String>,
    shard: Option<u32>,
    started: Option<Timestamp>,
    ended: Option<Timestamp>,
    reason: Option<String>,
    finished: Option<(Outcome, i32)>,
}

impl Trail {
    fn unlaunched(&self) -> bool {
        self.started.is_none() && self.finished == Some((Outcome::Error, NOT_LAUNCHABLE))
    }
}

type Recorded = (Timestamp, RequestResult);
type Trails = BTreeMap<(usize, String), Trail>;
type JobTrail<'a> = Option<(&'a (usize, String), &'a Trail)>;

/// `part` describes one job, or with no job the gate itself.
fn gate_finish(
    gate: &GateResult,
    trails: &Trails,
    cancelled_by: Option<&str>,
    part: impl Fn(JobTrail<'_>, Outcome, Option<i32>, Option<String>) -> Finish,
) -> Finish {
    let failed: Vec<_> = gate
        .steps
        .iter()
        .flat_map(|step| (0..step.shards.len()).map(move |index| (step, index)))
        .filter(|&(step, index)| {
            matches!(
                step.shards[index].outcome,
                Outcome::Failed
                    | Outcome::Error
                    | Outcome::ResourceInterrupted
                    | Outcome::Preempted
            )
        })
        .collect();
    let total: usize = gate.steps.iter().map(|step| step.shards.len()).sum();
    // A serial prove's result lists only its last run, so earlier ones show in the jobs alone.
    let failed_jobs = trails
        .values()
        .filter(|trail| {
            trail
                .finished
                .is_some_and(|(outcome, _)| outcome != Outcome::Passed)
        })
        .count();
    let mut finish = part(None, gate.outcome, Some(gate.exit_code), None);
    finish.cause = match gate.outcome {
        Outcome::Cancelled => cancelled_cause(cancelled_by),
        Outcome::Deadline => gate_deadline_cause(gate),
        _ if !failed.is_empty() => format!("{} of {total} shards failed", failed.len()),
        Outcome::Passed => "every shard passed".into(),
        Outcome::Failed if gate.steps.is_empty() && !gate.lint.is_empty() => {
            "lint failed, so no step ran; the gate result lists the findings".into()
        }
        Outcome::Failed if failed_jobs > 0 => {
            format!("earlier shard runs that failed: {failed_jobs}")
        }
        _ => "the record does not say why".into(),
    };
    finish.started_at = trails
        .values()
        .filter_map(|trail| trail.started)
        .min()
        .map(|ts| ts.to_string());
    finish.more_shards = count(failed.len().saturating_sub(FINISH_SHARDS));
    finish.shards = failed
        .iter()
        .take(FINISH_SHARDS)
        .map(|&(step, index)| {
            let shard = &step.shards[index];
            let same = |other: &&ShardResult| other.shard == shard.shard;
            let of_shard = |trail: &Trail| {
                trail.step.as_ref() == Some(&step.step) && trail.shard == Some(shard.shard)
            };
            // Guard re-runs carry the shard's step and number. Their logs are named after their
            // jobs, which parts of one shard that ran side by side cannot be told apart without.
            let named = Path::new(&shard.log)
                .file_stem()
                .map(|name| id_order(&JobId(name.to_string_lossy().into_owned())))
                .and_then(|key| trails.get_key_value(&key))
                .filter(|(_, trail)| of_shard(trail));
            // They are queued after all of the shard's own attempts, so its own last job is found
            // by counting back over theirs.
            let later: u32 = step.shards[index + 1..]
                .iter()
                .filter(same)
                .map(|other| other.attempts)
                .sum();
            let job = named
                .or_else(|| {
                    trails
                        .iter()
                        .rev()
                        .filter(|(_, trail)| of_shard(trail))
                        .nth(usize::try_from(later).unwrap_or(usize::MAX))
                })
                .filter(|_| shard.attempts > 0);
            let mut finish = part(job, shard.outcome, shard.exit_code, Some(shard.log.clone()));
            finish.step = Some(step.step.clone());
            finish.shard = Some(shard.shard);
            finish.used = shard.used;
            // A shard's memory kill or failed setup is told only in the gate result.
            if shard.outcome == Outcome::ResourceInterrupted {
                let earlier = step.shards[..index]
                    .iter()
                    .filter(same)
                    .filter(|other| other.outcome == Outcome::ResourceInterrupted)
                    .count();
                let interruption = gate
                    .resource_interruptions
                    .iter()
                    .filter(|i| i.step == step.step && i.shard == shard.shard)
                    .nth(earlier);
                if let Some(interruption) = interruption {
                    finish.cause =
                        interrupted_cause(interruption, finish.started_at.is_some(), finish.cause);
                }
            }
            finish
        })
        .collect();
    finish
}

fn gate_deadline_cause(gate: &GateResult) -> String {
    gate.resource_interruptions
        .iter()
        .find(|note| note.kind == "deadline")
        .map_or_else(
            || DEADLINE.into(),
            |note| format!("{DEADLINE}: {}", note.detail),
        )
}

struct Ending<'a> {
    outcome: Outcome,
    reason: Option<&'a str>,
    started: bool,
    exit_code: Option<i32>,
    exit: Option<&'a ExitRecord>,
    run_dir_gone: bool,
    cancelled_by: Option<&'a str>,
    unlaunched: bool,
}

/// One sentence from what is recorded; nothing is inferred from what is not.
fn cause(end: &Ending<'_>) -> String {
    let reason = end.reason.filter(|r| *r != LOST && *r != LOST_UNPROVEN);
    if let Some(limit) = reason.and_then(|r| r.strip_prefix(LIMIT_REASON)) {
        return memory_cause(limit);
    }
    if let Some(lost) = reason.and_then(|r| r.strip_prefix(LOST_MARK)) {
        return format!("lost in a restart: {}", lost.trim());
    }
    match end.outcome {
        Outcome::Cancelled => return cancelled_cause(end.cancelled_by),
        Outcome::Deadline => return DEADLINE.into(),
        Outcome::Preempted if reason == Some(GROW_RESTART) => return STARTED_AGAIN_WIDE.into(),
        Outcome::Preempted => return STOPPED_FOR_MEMORY.into(),
        Outcome::Failed if reason == Some(TIMEOUT) => return TIME_LIMIT.into(),
        _ => {}
    }
    let launch_failed = end.outcome == Outcome::Error
        && end
            .exit_code
            .is_some_and(|code| (125..=127).contains(&code));
    if let Some(reason) = reason.filter(|_| !end.started || launch_failed) {
        return format!("refused before it started: {reason}");
    }
    if end.unlaunched || launch_failed {
        return "refused before it started: it could not be launched, and the record does not \
                hold the error"
            .into();
    }
    // A command's own status is recorded as it is, so `TIMED_OUT` beside another is airspace's.
    let status = |exit: &ExitRecord| exit.exit_code.or(exit.signal.map(|signal| 128 + signal));
    if end.outcome == Outcome::Failed
        && end.exit_code == Some(TIMED_OUT)
        && end
            .exit
            .and_then(status)
            .is_some_and(|own| own != TIMED_OUT)
    {
        return TIME_LIMIT.into();
    }
    if let Some(signal) = end.exit.and_then(|exit| exit.signal) {
        return format!("killed by {}", signal_name(signal));
    }
    if let Some(code) = end.exit.and_then(|exit| exit.exit_code) {
        return format!("the command exited with code {code}");
    }
    let ran = matches!(end.outcome, Outcome::Passed | Outcome::Failed) && end.started;
    let lost = reason != end.reason || end.outcome == Outcome::Error;
    match end.exit_code {
        // Only the exit record tells a signal or a time limit from the command's own status.
        Some(code) if ran && (code == TIMED_OUT || code > 128) => format!(
            "ended with code {code}; its exit record is gone, so what stopped it is unknown"
        ),
        Some(code) if ran => format!("the command exited with code {code}"),
        _ if end.run_dir_gone && !lost => {
            "its exit record is gone, so what stopped it is unknown".into()
        }
        _ => NO_EXIT_RECORD.into(),
    }
}

fn cancelled_cause(by: Option<&str>) -> String {
    by.map_or_else(
        || "cancelled; the record does not say by whom".into(),
        |by| format!("cancelled by {by}"),
    )
}

fn memory_cause(detail: &str) -> String {
    let detail = detail.trim();
    let over = detail == UNSTATED_LIMIT
        || [
            "its limit was ",
            "its ceiling was ",
            "it reached its limit of ",
        ]
        .iter()
        .any(|limit| detail.contains(limit));
    if over {
        format!("over its memory limit: {detail}")
    } else {
        format!("killed for memory: {detail}")
    }
}

fn interrupted_cause(
    interruption: &ResourceInterruption,
    started: bool,
    otherwise: String,
) -> String {
    let detail = &interruption.detail;
    // A kill for memory that is not retried can be recorded as kind `setup`.
    if let Some(limit) = detail.strip_prefix(LIMIT_REASON) {
        return memory_cause(limit);
    }
    match interruption.kind.as_str() {
        "memory_cap" | "memory_ceiling" => memory_cause(detail),
        "setup" if detail == UNSTATED_LIMIT => memory_cause(detail),
        "setup" | "environment" if !started => format!("refused before it started: {detail}"),
        "pressure" => STOPPED_FOR_MEMORY.into(),
        _ => otherwise,
    }
}

fn signal_name(signal: i32) -> String {
    let name = match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        6 => "SIGABRT",
        7 => "SIGBUS",
        8 => "SIGFPE",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        _ => return format!("signal {signal}"),
    };
    name.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::requests::sim_support::{Sim, control};
    use airspace_proto::Request;

    #[test]
    fn status_summary_pages_include_waiting_job_names_and_minimum_threads() {
        let sim = Sim::new("[cpu]\nstart_charge = '0s'\nwindow = '1ms'\n", None);
        let mut engine = sim.open();
        control(
            &mut engine,
            Request::HoldStarts {
                for_ms: Some(1_000),
                until: None,
            },
        );
        let mut named = sim.run(2, 3, false, true);
        let Request::SubmitRun { label, .. } = &mut named else {
            unreachable!()
        };
        *label = Some("check".into());
        let named = engine.submit_run(named, sim.stdio()).unwrap();
        let plain = engine
            .submit_run(sim.run(1, 2, false, true), sim.stdio())
            .unwrap();
        for id in [&named, &plain] {
            engine.attach(id.clone(), None).unwrap();
        }
        sim.tick(&mut engine, 2);

        let Response::Status(doc) = control(
            &mut engine,
            Request::StatusPage {
                section: None,
                after: None,
                limit: 2,
            },
        ) else {
            panic!("expected a status summary")
        };
        let job = |id: &RequestId| {
            doc.queued
                .iter()
                .find(|row| row.id == id.as_str())
                .unwrap()
                .job
                .clone()
        };
        assert_eq!(
            doc.facts.queued_jobs,
            BTreeMap::from([
                (
                    job(&named),
                    QueuedJobStatus {
                        label: Some("check".into()),
                        argv: vec![],
                        threads: 2
                    }
                ),
                (
                    job(&plain),
                    QueuedJobStatus {
                        label: None,
                        argv: vec![
                            "printf".into(),
                            "%s".into(),
                            "two words".into(),
                            String::new()
                        ],
                        threads: 1
                    }
                ),
            ])
        );
    }

    #[test]
    fn a_gate_failed_by_lint_says_so() {
        let gate = GateResult {
            proto: airspace_proto::PROTOCOL,
            id: "g-0001".into(),
            repo: "/repo".into(),
            gate: "default".into(),
            outcome: Outcome::Failed,
            exit_code: 1,
            submitted_at: String::new(),
            finished_at: String::new(),
            wall_ms: 0,
            waited_ms: 0,
            steps: Vec::new(),
            serial_proposals: Vec::new(),
            serial_written: false,
            lint: vec![airspace_proto::LintFinding {
                path: "a_test.go".into(),
                line: 1,
                col: 1,
                rule: "fixed-port".into(),
                severity: airspace_proto::Severity::Error,
                message: "fixed port".into(),
            }],
            resource_interruptions: Vec::new(),
        };
        let finish = gate_finish(&gate, &Trails::new(), None, |_, outcome, exit_code, log| {
            Finish {
                step: None,
                shard: None,
                outcome,
                cause: NO_EXIT_RECORD.into(),
                exit_code,
                signal: None,
                log,
                run_dir: String::new(),
                run_dir_gone: false,
                started_at: None,
                ended_at: None,
                used: None,
                shards: Vec::new(),
                more_shards: 0,
            }
        });
        assert_eq!(
            finish.cause,
            "lint failed, so no step ran; the gate result lists the findings"
        );
    }
}
