use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::Instant;

use airspace_decl::{SerialFile, set_machine_key};
use airspace_host::Clock;
use airspace_memory::MemoryModel;
use airspace_model::{
    ActiveProfile, MachineConfig, Profile, ProfileSource, RequestId, StartsHold, ThreadsHold,
    cpu_share, memory_share, parse_until,
};
use airspace_proto::{
    ActiveProfileDoc, Amount, AskedLimits, HistoryDoc, MaintenanceAction, Message, PendingProposal,
    ProfileDoc, ProfilesDoc, Request, RequestOptions, Response, SerialDoc, SerialProposal,
    check_reason,
};
use airspace_store::history::summarise_before;
use airspace_store::ledger::{APPLIED, CallerInfo};
use airspace_store::{LedgerRecord, RequestResult, read_or_mint_token, token_path};
use jiff::Timestamp;

use crate::engine::add_ms;
use crate::exec::atomic_write;
use crate::requests::bad;
use crate::{CallerKind, Engine, EngineError};

pub(crate) const STARTS: &str = "";
/// What the start hold's ledger rows name as their target.
pub(crate) const STARTS_TARGET: &str = "starts";

pub struct HistorySource {
    state_dir: PathBuf,
    clock: Arc<dyn Clock>,
    rule: Arc<std::sync::RwLock<airspace_model::MemoryMode>>,
}

impl HistorySource {
    pub fn read(&self, days: u32, deadline: Option<Instant>) -> Result<HistoryDoc, EngineError> {
        let mode = *self
            .rule
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        read_history(
            &self.state_dir,
            days,
            crate::engine::timestamp(self.clock.wall()),
            deadline,
            mode,
        )
    }
}

fn read_history(
    state_dir: &Path,
    days: u32,
    wall: Timestamp,
    deadline: Option<Instant>,
    mode: airspace_model::MemoryMode,
) -> Result<HistoryDoc, EngineError> {
    let end = wall
        .checked_add(jiff::SignedDuration::from_nanos(1))
        .unwrap_or(wall);
    let mut history = summarise_before(state_dir, days, end, deadline)?;
    history.to = wall.to_string();
    history.memory_rule = Some(memory_rule(mode));
    Ok(history)
}

impl Engine {
    pub fn history_source(&self) -> HistorySource {
        HistorySource {
            state_dir: self.deps.state_dir.clone(),
            clock: self.deps.clock.clone(),
            rule: Arc::clone(&self.enforcement.memory_rule),
        }
    }

    pub fn control(
        &mut self,
        message: Message,
        caller: CallerKind,
    ) -> Result<Message, EngineError> {
        let info = self
            .ledger
            .requester
            .take()
            .unwrap_or_else(|| self.own_caller());
        self.control_as(message, caller, info)
    }

    /// [`Engine::control`], recording who asked when the request is a control.
    pub fn control_as(
        &mut self,
        message: Message,
        caller: CallerKind,
        info: CallerInfo,
    ) -> Result<Message, EngineError> {
        self.control_with(message, caller, info, &RequestOptions::default())
    }

    pub fn control_with(
        &mut self,
        message: Message,
        caller: CallerKind,
        info: CallerInfo,
        options: &RequestOptions,
    ) -> Result<Message, EngineError> {
        self.refresh_time();
        let Message::Request(request) = message else {
            return Err(bad("expected a request"));
        };
        if options.limits.is_some() && !matches!(request, Request::ProfileUse { .. }) {
            return Err(bad("limits are not supported here"));
        }
        let Some((op, target)) = control_of(&request) else {
            return self.answer(request, caller, None);
        };
        self.ledger.requester = Some(info.clone());
        let reply = info
            .reason
            .as_deref()
            .map_or(Ok(()), |reason| check_reason(reason).map_err(bad))
            .and_then(|()| self.answer(request, caller, options.limits));
        self.ledger.requester = None;
        let target = if options.limits.is_some() && reply.is_ok() {
            Some(self.controls.active.name.clone())
        } else {
            target
        };
        self.record_control(op, target, caller, info, reply.as_ref().err())?;
        reply
    }

    /// [`Engine::cancel_and_wait`], recording who asked.
    pub fn cancel_and_wait_as(
        &mut self,
        request: Request,
        caller: CallerKind,
        info: CallerInfo,
    ) -> Result<Receiver<Message>, EngineError> {
        let Request::CancelSubmission {
            submission_token,
            fingerprint,
        } = &request
        else {
            self.ledger.requester = Some(info);
            let reply = self.cancel_and_wait(request, caller);
            self.ledger.requester = None;
            return reply;
        };
        if let Some(Err(refusal)) = info.reason.as_deref().map(check_reason) {
            let refusal = bad(refusal);
            self.record_control("cancel", None, caller, info, Some(&refusal))?;
            return Err(refusal);
        }
        let id = self.submission_id(submission_token, Some(fingerprint)).ok();
        // A cancel that came too late is answered with the result, so only the row says so.
        let late = id.as_ref().and_then(|id| self.check_active(id).err());
        self.ledger.requester = Some(info.clone());
        let reply = self.cancel_and_wait(request, caller);
        self.ledger.requester = None;
        let refusal = reply.as_ref().err().or(late.as_ref());
        self.record_control("cancel", id.map(|id| id.0), caller, info, refusal)?;
        reply
    }

    fn own_caller(&self) -> CallerInfo {
        if !self.deps.in_process {
            return CallerInfo::default();
        }
        CallerInfo {
            uid: fs::metadata("/proc/self").ok().map(|own| own.uid()),
            pid: Some(std::process::id()),
            client: Some("aspc".into()),
            reason: None,
        }
    }

    fn record_control(
        &mut self,
        op: &str,
        target: Option<String>,
        caller: CallerKind,
        info: CallerInfo,
        refusal: Option<&EngineError>,
    ) -> Result<(), EngineError> {
        let result = refusal.map_or_else(|| APPLIED.into(), ToString::to_string);
        self.append(LedgerRecord::Control {
            ts: self.time.wall,
            op: op.into(),
            caller: caller.name().into(),
            target,
            uid: info.uid,
            pid: info.pid,
            client: info.client,
            reason: info.reason.filter(|reason| check_reason(reason).is_ok()),
            result: Some(result),
        })
    }

    fn answer(
        &mut self,
        request: Request,
        caller: CallerKind,
        limits: Option<AskedLimits>,
    ) -> Result<Message, EngineError> {
        request.validate().map_err(bad)?;
        if caller == CallerKind::Remote
            && !airspace_proto::remote_allowed(&Message::Request(request.clone()))
        {
            return Err(EngineError::Forbidden);
        }
        let response = match request {
            Request::ProfileList {} => Response::Profiles(self.profiles()),
            Request::SerialList { repo } => Response::Serial(self.serial(&repo)?),
            Request::GateDetail { id } => {
                Response::GateDetail(Box::new(self.gate_detail(&RequestId(id))?))
            }
            Request::Log {
                id,
                step,
                shard,
                offset,
                max_bytes,
            } => {
                let id = RequestId(id);
                if caller == CallerKind::Remote && self.is_run(&id) {
                    return Err(EngineError::UnknownId(id));
                }
                Response::Log(self.log_chunk(&id, step, shard, offset, max_bytes)?)
            }
            Request::History { days } => Response::History(Box::new(read_history(
                &self.deps.state_dir,
                days,
                self.time.wall,
                None,
                self.deps.config.memory.mode,
            )?)),
            Request::Status {} => Response::Status(Box::new(self.status())),
            Request::Queue {} => Response::Queue {
                entries: self.queue(),
            },
            Request::Why { id } => {
                let request = RequestId(id.clone());
                let (waits, waits_cut) = self.all_waits(&request)?;
                Response::Why {
                    waits,
                    finish: self.finish_of(&request)?,
                    waits_cut,
                    id,
                }
            }
            Request::StatusPage {
                section,
                after,
                limit,
            } => self.status_page(section, after.as_deref(), limit)?,
            Request::WhyPage { id, after, limit } => {
                let mut id = RequestId(id);
                // A run can be given an id that reads as the handle of another request.
                let named = !id.as_str().starts_with("mcp-")
                    && (self.requests.contains_key(&id) || self.forgotten.contains_key(&id));
                if caller == CallerKind::Local
                    && !named
                    && let Some(submitted) = self.submissions.get(id.as_str())
                {
                    id = submitted.clone();
                }
                self.why_page(&id, after.as_deref(), limit)?
            }
            Request::Doctor {} => Response::Doctor(self.doctor_facts()),
            Request::DashboardToken { rotate } => {
                let token = read_or_mint_token(
                    &token_path(&self.deps.config.dashboard, &self.deps.state_dir),
                    rotate,
                )?;
                Response::Token { token }
            }
            Request::Cancel { id } => {
                self.cancel_as(&RequestId(id), caller)?;
                applied("cancel", "request cancelled")
            }
            request => self.write_control(request, limits)?,
        };
        Ok(Message::Response(response))
    }

    fn write_control(
        &mut self,
        request: Request,
        limits: Option<AskedLimits>,
    ) -> Result<Response, EngineError> {
        let now = self.time.wall;
        let (op, detail) = match request {
            Request::ProfileUse {
                name,
                for_ms,
                until,
            } => {
                let name = self.switch_profile(name, for_ms, until.as_deref(), limits)?;
                ("profile_use", format!("using {name}"))
            }
            Request::HoldStarts { for_ms, until } => {
                let until = self.end_time(for_ms, until.as_deref())?;
                self.append(LedgerRecord::HoldSet {
                    ts: now,
                    purpose: STARTS.into(),
                    threads: 0,
                    until,
                })?;
                self.controls.holds.starts = Some(StartsHold { until });
                ("hold_starts", "starts held".into())
            }
            Request::ReleaseStarts {} => {
                self.release(STARTS)?;
                ("release_starts", "starts released".into())
            }
            Request::HoldThreads {
                purpose,
                threads,
                for_ms,
                until,
            } => {
                if purpose.trim().is_empty() || threads == 0 {
                    return Err(bad("thread hold requires a purpose and positive threads"));
                }
                let end = self
                    .end_time(for_ms, until.as_deref())?
                    .ok_or_else(|| bad("thread hold requires an end time"))?;
                self.append(LedgerRecord::HoldSet {
                    ts: now,
                    purpose: purpose.clone(),
                    threads,
                    until: Some(end),
                })?;
                self.controls.holds.threads.insert(
                    purpose.clone(),
                    ThreadsHold {
                        threads,
                        until: end,
                    },
                );
                (
                    "hold_threads",
                    format!("held {threads} threads for {purpose}"),
                )
            }
            Request::ReleaseThreads { purpose } => {
                if purpose.trim().is_empty() {
                    return Err(bad("thread hold requires a purpose"));
                }
                self.release(&purpose)?;
                ("release_threads", format!("released {purpose}"))
            }
            Request::Limit { id, threads } => {
                let id = RequestId(id);
                if self.check_active(&id)?.gate.is_none() {
                    return Err(bad("limits apply to gates"));
                }
                self.append(LedgerRecord::LimitSet {
                    ts: now,
                    id: id.clone(),
                    threads,
                })?;
                self.apply_limit(id, threads);
                ("limit", "gate thread limit updated".into())
            }
            Request::ConfigSet { key, value } => {
                self.set_config(key, value)?;
                ("config_set", "machine configuration updated".into())
            }
            Request::Maintenance {
                action,
                level,
                owner,
                reason,
                for_ms,
            } => (
                maintenance_op(action),
                self.set_maintenance(action, level, owner, reason, for_ms)?,
            ),
            Request::SerialAdd { .. }
            | Request::SerialRemove { .. }
            | Request::SerialDismiss { .. } => self.write_serial(request)?,
            _ => return Err(bad("request requires a streaming handler")),
        };
        Ok(applied(op, &detail))
    }

    fn write_serial(&mut self, request: Request) -> Result<(&'static str, String), EngineError> {
        Ok(match request {
            Request::SerialAdd {
                repo,
                step,
                unit,
                reason,
                evidence,
                note,
            } => {
                if step.is_empty() || unit.is_empty() || reason.trim().is_empty() {
                    return Err(bad("serial entry requires a step, unit and reason"));
                }
                let mut serial = load_serial(&repo)?;
                let text = format!(
                    "version = 1\n[[serial]]\nstep = {}\nunit = {}\nreason = {}\nsince = {}\n",
                    serde_json::to_string(&step)?,
                    serde_json::to_string(&unit)?,
                    serde_json::to_string(&reason)?,
                    self.today(),
                );
                let mut entry = SerialFile::parse(&text, serial.path())?.entries()[0].clone();
                entry.evidence = evidence;
                entry.note = note;
                if serial.append(&[entry])? > 0 {
                    serial.save()?;
                }
                self.resolve_proposal(&repo, &step, &unit)?;
                ("serial_add", format!("added {unit} to {step}"))
            }
            Request::SerialRemove { repo, step, unit } => {
                let mut serial = load_serial(&repo)?;
                if !serial.remove(&step, &unit) {
                    return Err(bad("serial entry not found"));
                }
                serial.save()?;
                ("serial_remove", format!("removed {unit} from {step}"))
            }
            Request::SerialDismiss { repo, step, unit } => {
                if !self.resolve_proposal(&repo, &step, &unit)? {
                    return Err(bad("pending proposal not found"));
                }
                ("serial_dismiss", format!("dismissed {unit} from {step}"))
            }
            _ => unreachable!(),
        })
    }

    /// Records an applied control, unless the entry point that took it records it.
    pub(crate) fn audit(
        &mut self,
        op: &str,
        target: &RequestId,
        caller: CallerKind,
    ) -> Result<(), EngineError> {
        if op == "cancel" {
            self.drop_ended_waits();
        }
        if self.ledger.requester.is_some() {
            return Ok(());
        }
        let info = self.own_caller();
        self.record_control(op, Some(target.to_string()), caller, info, None)
    }

    fn end_time(
        &self,
        for_ms: Option<u64>,
        until: Option<&str>,
    ) -> Result<Option<Timestamp>, EngineError> {
        if let Some(ms) = for_ms {
            return add_ms(self.time.wall, ms)
                .map(Some)
                .ok_or_else(|| bad("duration is out of range"));
        }
        let now = self.time.wall.to_zoned_datetime(self.deps.zone.clone());
        until
            .map(|until| {
                parse_until(until, &now)
                    .map(|end| end.timestamp())
                    .map_err(|error| bad(error.to_string()))
            })
            .transpose()
    }

    fn switch_profile(
        &mut self,
        name: String,
        for_ms: Option<u64>,
        until: Option<&str>,
        limits: Option<AskedLimits>,
    ) -> Result<String, EngineError> {
        let base = if name.is_empty() && limits.is_some() {
            &self.controls.profile
        } else {
            self.deps
                .config
                .profile(&name)
                .ok_or_else(|| EngineError::UnknownProfile(name.clone()))?
        };
        let until = self.end_time(for_ms, until)?;
        let custom = limits
            .map(|limits| self.custom_profile(base.clone(), limits))
            .transpose()?;
        let name = if custom.is_some() {
            "custom".to_owned()
        } else {
            name
        };
        self.set_profile(
            name.clone(),
            ProfileSource::Set,
            until,
            self.time.wall,
            custom,
        )?;
        Ok(name)
    }

    fn custom_profile(
        &self,
        mut profile: Profile,
        limits: AskedLimits,
    ) -> Result<Profile, EngineError> {
        limits.validate().map_err(bad)?;
        if let Some(cpu) = limits.cpu {
            profile.cpu_stated = cpu != Amount::Auto;
            profile.cpu = match cpu {
                Amount::Auto => f64::from(self.facts.threads.saturating_sub(profile.keep_free_cpu)),
                Amount::Percent(n) => cpu_share(self.facts.threads, n),
                Amount::Exact(n) => n,
            };
        }
        if let Some(memory) = limits.memory {
            profile.memory = match memory {
                Amount::Auto => self.facts.mem_total.saturating_sub(profile.margin),
                Amount::Percent(n) => memory_share(self.facts.mem_total, n),
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                Amount::Exact(n) => n as u64,
            };
        }
        Ok(profile)
    }

    pub(crate) fn set_profile(
        &mut self,
        name: String,
        source: ProfileSource,
        until: Option<Timestamp>,
        at: Timestamp,
        custom: Option<Profile>,
    ) -> Result<(), EngineError> {
        if custom.is_some() {
            // Older readers skip an unknown profile and keep the preceding selection.
            self.append(LedgerRecord::ProfileSet {
                ts: at,
                name: self.deps.config.profile.default.clone(),
                source: ProfileSource::Default,
                until: None,
                custom: None,
            })?;
        }
        self.append(LedgerRecord::ProfileSet {
            ts: at,
            name: name.clone(),
            source,
            until,
            custom: custom.clone(),
        })?;
        let active = ActiveProfile {
            name,
            source,
            until,
        };
        if let Some(profile) = custom {
            self.controls.use_limits(active, profile);
        } else {
            self.controls
                .use_profile(&self.deps.config, active)
                .map_err(|error| EngineError::UnknownProfile(error.0))?;
        }
        self.profile_set_at = Some(at);
        self.apply_profile();
        Ok(())
    }

    pub(crate) fn apply_profile(&mut self) {
        let profile = &self.controls.profile;
        self.memory.set_cushion(profile.margin);
        if self.replaying || self.enforcement.doc.reason.is_empty() {
            return;
        }
        let enforced = self.enforcement.doc.state == airspace_proto::EnforcementState::Cgroup;
        let limit = (enforced && profile.cpu_stated && profile.cpu > 0.0).then_some(profile.cpu);
        self.enforcement.limit_error = self
            .deps
            .cgroups
            .as_ref()
            .filter(|groups| {
                !self.deps.in_process
                    && (enforced || matches!(groups.holder(), airspace_host::HolderState::Ready(_)))
            })
            .and_then(|groups| groups.limit_jobs(limit).err())
            .map(|error| error.to_string());
        self.controls
            .set_enforced(enforced && self.enforcement.limit_error.is_none());
    }

    pub(crate) fn expire_controls(&mut self) -> Result<(), EngineError> {
        let expired = self.controls.expire(self.time.wall.as_millisecond());
        if expired.profile.is_some() {
            let name = self.controls.active.name.clone();
            self.set_profile(name, ProfileSource::Default, None, self.time.wall, None)?;
        }
        if expired.starts.is_some() {
            self.release(STARTS)?;
        }
        for (purpose, _) in expired.threads {
            self.release(&purpose)?;
        }
        Ok(())
    }

    pub(crate) fn apply_limit(&mut self, id: RequestId, threads: Option<u32>) {
        if let Some(threads) = threads {
            self.controls.gate_limits.insert(id, threads);
        } else {
            self.controls.gate_limits.remove(&id);
        }
    }

    pub(crate) fn release(&mut self, purpose: &str) -> Result<(), EngineError> {
        self.append(LedgerRecord::HoldReleased {
            ts: self.time.wall,
            purpose: purpose.into(),
        })?;
        if purpose == STARTS {
            self.controls.holds.starts = None;
        } else {
            self.controls.holds.threads.remove(purpose);
        }
        Ok(())
    }

    fn set_config(&mut self, key: String, value: String) -> Result<(), EngineError> {
        let path = &self.deps.config_path;
        let old = match fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let edited = set_machine_key(old.as_deref(), &key, &value, &self.facts)?;
        let config = MachineConfig::resolve_with_state_dir(
            Some(&edited),
            &self.facts,
            &self.deps.state_dir,
        )?;
        atomic_write(path, edited.as_bytes())?;
        self.append(LedgerRecord::ConfigSet {
            ts: self.time.wall,
            key,
            value,
        })?;
        let memory_changed = config.memory != self.deps.config.memory
            || config.pressure != self.deps.config.pressure;
        let reset_profile = self.controls.active.source == ProfileSource::Default
            && self.controls.active.name != config.profile.default;
        let replaced = self.controls.reconfigure(&config).is_some();
        self.scheduler
            .set_config(crate::engine::scheduler_config(&config));
        self.deps.config = config;
        if reset_profile || replaced {
            let name = self.deps.config.profile.default.clone();
            self.set_profile(name, ProfileSource::Default, None, self.time.wall, None)?;
        }
        if memory_changed {
            self.memory = MemoryModel::new(&self.deps.config.memory, &self.deps.config.pressure);
            for job in self.jobs.values().filter(|job| job.reservation.is_some()) {
                self.memory
                    .charge(&job.spec.id, &self.job_estimate(job), self.time.ms);
            }
        }
        self.enforcement.next_check = 0;
        self.recheck_enforcement();
        Ok(())
    }

    pub(crate) fn profiles(&self) -> ProfilesDoc {
        let active = &self.controls.active;
        let limited = self.controls.limits_in_force();
        ProfilesDoc {
            active: ActiveProfileDoc {
                name: active.name.clone(),
                source: profile_source(active.source),
                until: active.until.map(|until| until.to_string()),
                set_at: self.profile_set_at.map(|at| at.to_string()),
            },
            default: self.deps.config.profile.default.clone(),
            profiles: self
                .deps
                .config
                .profiles
                .iter()
                .filter(|(name, _)| !limited || **name != active.name)
                .chain(limited.then_some((&active.name, &self.controls.profile)))
                .map(|(name, profile)| self.profile_doc(name, profile))
                .collect(),
        }
    }

    pub(crate) fn profile_doc(&self, name: &str, profile: &Profile) -> ProfileDoc {
        let built_in = matches!(name, "desk" | "gaming" | "server");
        ProfileDoc {
            name: name.into(),
            built_in,
            builtin: built_in,
            cpu: profile.cpu,
            memory_bytes: profile.memory,
            keep_free_cpu: profile.keep_free_cpu,
            enforced: name == self.controls.active.name && self.controls.enforced(),
            keep_cpus: profile.keep_cpus.to_string(),
            max_threads: profile.whole_cpus(),
            margin_bytes: profile.margin,
            new_work: match profile.new_work {
                airspace_model::NewWork::Start => airspace_proto::NewWork::Start,
                airspace_model::NewWork::HoldHeavy => airspace_proto::NewWork::HoldHeavy,
                airspace_model::NewWork::HoldAll => airspace_proto::NewWork::HoldAll,
            },
            priority: profile
                .priority
                .iter()
                .map(|(client, priority)| {
                    (
                        client.clone(),
                        match priority {
                            airspace_model::Priority::Low => airspace_proto::Priority::Low,
                            airspace_model::Priority::Normal => airspace_proto::Priority::Normal,
                            airspace_model::Priority::High => airspace_proto::Priority::High,
                        },
                    )
                })
                .collect(),
        }
    }

    pub(crate) fn serial(&self, repo: &str) -> Result<SerialDoc, EngineError> {
        let file = load_serial(repo)?;
        Ok(SerialDoc {
            repo: repo.into(),
            entries: file
                .entries()
                .iter()
                .map(|entry| SerialProposal {
                    step: entry.step.clone(),
                    unit: entry.unit.clone(),
                    reason: entry.reason.clone(),
                    evidence: entry.evidence.clone().unwrap_or_default(),
                    since: entry.since.to_string(),
                    note: entry.note.clone(),
                })
                .collect(),
            proposals: self
                .proposals
                .get(repo)
                .into_iter()
                .flatten()
                .filter(|item| !file.contains(&item.step, &item.unit))
                .cloned()
                .collect(),
        })
    }

    pub(crate) fn store_proposals(
        &mut self,
        id: &RequestId,
        result: &airspace_proto::GateResult,
    ) -> Result<(), EngineError> {
        if result.serial_written || result.serial_proposals.is_empty() {
            return Ok(());
        }
        let repo = &result.repo;
        let serial = load_serial(repo)?;
        let observed_at = self.requests[id].finished.unwrap_or(self.time.wall);
        for item in &result.serial_proposals {
            if serial.contains(&item.step, &item.unit)
                || self.proposals.get(repo).is_some_and(|pending| {
                    pending.iter().any(|proposal| {
                        proposal.step == item.step
                            && proposal.unit == item.unit
                            && (proposal.gate == id.as_str()
                                || proposal
                                    .observed_at
                                    .parse::<Timestamp>()
                                    .is_ok_and(|at| at > observed_at))
                    })
                })
            {
                continue;
            }
            let proposal = PendingProposal {
                step: item.step.clone(),
                unit: item.unit.clone(),
                gate: id.to_string(),
                observed_at: result.finished_at.clone(),
                failed_in_parallel: true,
                passed_alone: true,
            };
            self.append(LedgerRecord::ProposalPending {
                ts: self.time.wall,
                repo: repo.into(),
                proposal: proposal.clone(),
            })?;
            self.remember_proposal(repo, proposal);
        }
        Ok(())
    }

    pub(crate) fn remember_proposal(&mut self, repo: &str, proposal: PendingProposal) {
        let pending = self.proposals.entry(repo.into()).or_default();
        pending.retain(|item| item.step != proposal.step || item.unit != proposal.unit);
        pending.push(proposal);
        if pending.len() > 50 {
            pending.remove(0);
        }
    }

    fn resolve_proposal(
        &mut self,
        repo: &str,
        step: &str,
        unit: &str,
    ) -> Result<bool, EngineError> {
        let exists = self.proposals.get(repo).is_some_and(|items| {
            items
                .iter()
                .any(|item| item.step == step && item.unit == unit)
        });
        if exists {
            self.append(LedgerRecord::ProposalResolved {
                ts: self.time.wall,
                repo: repo.into(),
                step: step.into(),
                unit: unit.into(),
            })?;
            self.forget_proposal(repo, step, unit);
        }
        Ok(exists)
    }

    pub(crate) fn forget_proposal(&mut self, repo: &str, step: &str, unit: &str) {
        if let Some(items) = self.proposals.get_mut(repo) {
            items.retain(|item| item.step != step || item.unit != unit);
        }
        for request in self
            .requests
            .values_mut()
            .filter(|request| request.writes_serial())
        {
            if let Some(RequestResult::Gate(gate)) = &mut request.result
                && gate.repo == repo
                && !gate.serial_written
            {
                gate.serial_proposals
                    .retain(|item| item.step != step || item.unit != unit);
            }
        }
    }

    pub(crate) fn apply_prove(&self, id: &RequestId) -> Result<(), EngineError> {
        let gate = self.requests[id].gate.as_ref().unwrap();
        let prove = gate.prove.as_ref().unwrap();
        let mut serial = SerialFile::load(&gate.repo)?;
        if prove.failed.is_empty() {
            if serial.remove(&prove.step, &prove.unit) {
                serial.save()?;
            }
        } else if let Some(entry) = serial
            .entries()
            .iter()
            .find(|item| item.step == prove.step && item.unit == prove.unit)
        {
            let seeds = prove
                .failed
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let suffix = format!(
                " | prove {}: failed {}/{} (seeds {seeds})",
                self.today(),
                prove.failed.len(),
                prove.plans.len()
            );
            let evidence = entry.evidence.clone().unwrap_or_default() + &suffix;
            if serial.set_evidence(&prove.step, &prove.unit, &evidence) {
                serial.save()?;
            }
        }
        Ok(())
    }

    fn today(&self) -> String {
        self.time
            .wall
            .to_zoned_datetime(self.deps.zone.clone())
            .date()
            .to_string()
    }
}

pub(crate) fn memory_rule(mode: airspace_model::MemoryMode) -> String {
    serde_json::to_value(mode)
        .expect("memory mode serializes")
        .as_str()
        .expect("memory mode is a string")
        .to_owned()
}

pub(crate) const fn profile_source(source: ProfileSource) -> airspace_proto::ProfileSource {
    match source {
        ProfileSource::Default => airspace_proto::ProfileSource::Default,
        ProfileSource::Set => airspace_proto::ProfileSource::Set,
    }
}

const fn maintenance_op(action: MaintenanceAction) -> &'static str {
    match action {
        MaintenanceAction::Block => "maintenance_block",
        MaintenanceAction::Open => "maintenance_open",
        MaintenanceAction::Show => "maintenance_show",
    }
}

fn load_serial(repo: &str) -> Result<SerialFile, EngineError> {
    let path = Path::new(repo);
    if !path.is_absolute() {
        return Err(bad("repository must be an absolute path"));
    }
    Ok(SerialFile::load(path)?)
}

fn applied(op: &str, detail: &str) -> Response {
    Response::Applied {
        op: op.into(),
        detail: detail.into(),
    }
}

/// The operation and target a control's ledger row names; none for a query or a submission.
fn control_of(request: &Request) -> Option<(&'static str, Option<String>)> {
    let (op, target) = match request {
        Request::Cancel { id } => ("cancel", id.clone()),
        Request::ProfileUse { name, .. } => ("profile_use", name.clone()),
        Request::HoldStarts { .. } => ("hold_starts", STARTS_TARGET.into()),
        Request::ReleaseStarts {} => ("release_starts", STARTS_TARGET.into()),
        Request::HoldThreads { purpose, .. } => ("hold_threads", purpose.clone()),
        Request::ReleaseThreads { purpose } => ("release_threads", purpose.clone()),
        Request::Limit { id, .. } => ("limit", id.clone()),
        Request::ConfigSet { key, .. } => ("config_set", key.clone()),
        Request::SerialAdd { unit, .. } => ("serial_add", unit.clone()),
        Request::SerialRemove { unit, .. } => ("serial_remove", unit.clone()),
        Request::SerialDismiss { unit, .. } => ("serial_dismiss", unit.clone()),
        Request::Maintenance {
            action: action @ (MaintenanceAction::Block | MaintenanceAction::Open),
            owner,
            ..
        } => (maintenance_op(*action), owner.clone()),
        Request::DashboardToken { .. } => return Some(("dashboard_token", None)),
        _ => return None,
    };
    Some((op, Some(target)))
}
