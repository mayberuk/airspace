use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io::Read as _;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};

use airspace_decl::{CallerGo, LintGate, ResourceDecl, SerialFile, load_repo};
use airspace_gate::{
    CancelReason, GateOptions, GatePlan, GateRun, GateSource, PortLease, Program, Prove, Room,
    RunContext, ShardId, ShardKind, ShardOutcome, ShardSpec, SplitMix64, UnitTime, plan_prove,
    plan_repro,
};
use airspace_model::{
    Amounts, JobId, JobKind, JobSpec, MachineConfig, RequestId, RequestKind, ThreadRange,
    fingerprint,
};
use airspace_proto::{
    AcceptedState, Amount, AskedLimits, GateResult, Guard, LintFinding, Message, Outcome,
    PARENT_JOB_OP, Request, RequestOptions, ResourceInterruption, Response, RunResult, ShardState,
    write_line,
};
use airspace_sched::{
    Grant, Holder, ResourceBook, ResourceKey, ResourceKind, ResourceUse, thread_ceiling,
};
use airspace_store::ledger::{BootTime, GateTime};
use airspace_store::{Ledger, LedgerRecord, RequestResult, RunManifest};
use jiff::Timestamp;
use rustix::fs::{Mode, OFlags};

use crate::engine::{Time, add_ms, elapsed, millis, spell};
use crate::exec::relay::{Client, Follow, Output, OutputFiles, RunOf};
use crate::exec::{Job, StopReason, atomic_write, limit_name, read_use, request_use_path, smaller};
use crate::{CallerKind, Engine, EngineError, FollowFiles, Stdio};

const MAX_PROVE_RUNS: u32 = 100;
const MAX_REJOIN_MS: u64 = 30 * 60 * 1000;

pub(crate) const MISSING_ENV: &str = "launch environment lost on restart, resubmit the request";
/// Opens the reason of a request whose stored launch inputs are not its own.
pub(crate) const REFUSED_INPUTS: &str = "stored launch environment refused";

/// Whether a job that ended for this reason had no launch environment.
pub(crate) fn inputs_lost(reason: &str) -> bool {
    reason == MISSING_ENV || reason.starts_with(REFUSED_INPUTS)
}

/// Whether a request still has the environment to launch its jobs with.
pub(crate) enum Inputs {
    Submitted,
    /// Taken over from an earlier daemon. The request needs no client to start.
    Restored,
    /// Nothing more can be launched, for this reason.
    Lost(String),
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Caller {
    /// Gone from the moment in `RequestState::detached`, if any.
    Known,
    /// Told with exit 75 that the request is queued, so nobody is expected back.
    ToldQueued,
    /// Not back since the restart. The request may have started without a client, so starting does
    /// not keep it from being cancelled as abandoned.
    Unseen,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Timing {
    pub(crate) key: String,
    pub(crate) reports: BTreeMap<String, String>,
    pub(crate) planned_ms: BTreeMap<String, BTreeMap<String, u64>>,
    /// False for a gate accepted by a version whose deadlines counted from the submission.
    #[serde(default)]
    deadline_counts_running: bool,
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct StepAmounts {
    pub(crate) cpu: Option<f64>,
    pub(crate) limit: Amounts,
}

type Steps = BTreeMap<String, StepAmounts>;

const LIMITS_FILE: &str = "limits.json";
const LIMIT_FORMS: &str =
    "a run or a gate takes exact limits, such as 4 CPUs or 2GiB, not a percentage or auto";

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct RequestLimits {
    pub(crate) amounts: Amounts,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    steps: Steps,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cpu_from: Option<JobId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_from: Option<JobId>,
}

impl RequestLimits {
    fn asked(limits: Option<AskedLimits>) -> Result<Self, EngineError> {
        let limits = limits.unwrap_or_default();
        limits.validate().map_err(bad)?;
        let number = |amount: Option<Amount>| match amount {
            None => Ok(None),
            Some(Amount::Exact(number)) => Ok(Some(number)),
            Some(Amount::Auto | Amount::Percent(_)) => Err(bad(LIMIT_FORMS)),
        };
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "validated as a whole number of bytes that a u64 holds"
        )]
        let memory = number(limits.memory)?.map(|bytes| bytes as u64);
        Ok(Self {
            amounts: Amounts {
                cpu: number(limits.cpu)?,
                memory,
            },
            ..Self::default()
        })
    }

    fn inside(mut self, job: &JobId, allowed: Amounts) -> Self {
        let own = self.amounts;
        self.amounts = smaller(own, allowed);
        if self.amounts.cpu != own.cpu {
            self.cpu_from = Some(job.clone());
        }
        if self.amounts.memory != own.memory {
            self.memory_from = Some(job.clone());
        }
        self
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a positive number; a cast past the range of u32 stops at its end"
    )]
    pub(crate) fn threads(&self) -> Option<u32> {
        self.amounts.cpu.map(|cpu| (cpu as u32).max(1))
    }

    pub(crate) fn cpu_rule(&self) -> String {
        let cpu = self.amounts.cpu.unwrap_or_default();
        format!("{} allows {cpu} CPUs", setter(self.cpu_from.as_ref()))
    }

    pub(crate) fn memory_rule(&self) -> String {
        format!("set by {}", setter(self.memory_from.as_ref()))
    }

    fn check_threads(&self, what: &str, need: u32) -> Result<(), EngineError> {
        if self.threads().is_some_and(|most| need > most) {
            return Err(bad(format!(
                "{what} needs {need} threads, and {}",
                self.cpu_rule()
            )));
        }
        Ok(())
    }
}

fn setter(job: Option<&JobId>) -> String {
    job.map_or_else(
        || "the request".into(),
        |job| format!("job {job} around it"),
    )
}

#[derive(Clone, Copy)]
pub(crate) enum Deadline {
    At(Timestamp),
    /// Milliseconds that the gate's jobs and setup hooks may run.
    Running(u64),
}

pub(crate) struct RequestState {
    pub(crate) timing: Timing,
    pub(crate) limits: RequestLimits,

    pub(crate) use_peak: (f64, u64),
    pub(crate) pending_reports: usize,
    pub(crate) deferred_verdict: Option<(Outcome, i32)>,
    pub(crate) inputs: Inputs,
    pub(crate) caller: Caller,
    /// The gate environment that a resumed repro took from its original.
    pub(crate) repro_env: Option<BTreeMap<String, String>>,
    pub(crate) fingerprints: Fingerprints,
    /// The job that an accepted gate was submitted from inside. Not recorded, so a restart ends
    /// the walk up through the jobs around a later gate here.
    parent: Option<JobId>,
    queued_reply: Option<Response>,
    pub(crate) request: Request,
    /// The submitting client's HOME and PATH. Held in memory only, never stored.
    pub(crate) caller_env: BTreeMap<String, String>,
    pub(crate) submitted: Timestamp,
    /// The submission on the engine's clock.
    pub(crate) enqueued_ms: u64,
    pub(crate) started: Option<Timestamp>,
    pub(crate) finished: Option<Timestamp>,
    pub(crate) detached: Option<Timestamp>,
    pub(crate) deadline: Option<Deadline>,
    /// Stops when the gate is cancelled, for its deadline or otherwise.
    pub(crate) time: GateTime,
    /// The waits of all its jobs together.
    pub(crate) wait_ms: u64,
    pub(crate) fail_fast: bool,
    pub(crate) fail_fast_pending: bool,
    pub(crate) clients: Vec<Client>,
    /// Replaces the configured `client_grace`.
    pub(crate) rejoin_ms: Option<u64>,
    pub(crate) result: Option<RequestResult>,
    pub(crate) gate: Option<Box<Gate>>,
    pub(crate) cancellation: Option<StopReason>,
    cancel_waiters: Vec<(Sender<Message>, Option<Response>)>,
    pub(crate) expired: bool,
    proposals: ProposalState,
}

/// What tells a repeated submission from another one that uses its token.
#[derive(Default)]
pub(crate) struct Fingerprints {
    recorded: Option<String>,
    /// Sent by clients that joined although no `caller_env` was recorded.
    joined_as: BTreeSet<String>,
}

impl Fingerprints {
    pub(crate) fn recorded(&self) -> Option<&str> {
        self.recorded.as_deref()
    }

    fn know(&self, sent: &str) -> bool {
        self.recorded() == Some(sent) || self.joined_as.contains(sent)
    }

    /// Also accepts a client that now sends a `caller_env` for a submission recorded without one.
    fn join(&mut self, request: &Request, options: &RequestOptions) -> Result<(), EngineError> {
        let sent = request.fingerprint_with(options);
        if self.recorded != sent {
            let without_env = RequestOptions {
                caller_env: BTreeMap::new(),
                ..options.clone()
            };
            if self.recorded != request.fingerprint_with(&without_env) {
                return Err(EngineError::SubmissionConflict);
            }
            self.joined_as.extend(sent);
        }
        Ok(())
    }
}

/// What stays in memory of a request that ended, so that its token starts no second job and `why`
/// can still name the outcome.
pub(crate) struct Forgotten {
    pub(crate) token: Option<String>,
    fingerprints: Fingerprints,
    pub(crate) finished: Timestamp,
    pub(crate) outcome: Outcome,
    pub(crate) exit_code: i32,
    /// The profile it last waited under.
    pub(crate) profile: Option<String>,
}

/// What the ledger keeps of a submission beside the request itself.
pub(crate) struct Submission {
    pub(crate) fingerprint: Option<String>,
    pub(crate) rejoin_ms: Option<u64>,
    pub(crate) submitted: Timestamp,
    pub(crate) boot: Option<BootTime>,
    pub(crate) inputs: Option<String>,
}

/// What an attached client reads, and the number by which it leaves.
#[derive(Debug)]
pub struct Follower {
    pub client: u64,
    pub events: Receiver<Message>,
    /// Holds one for each `output` event of a client that asked to follow.
    pub files: Receiver<FollowFiles>,
}

#[derive(PartialEq, Eq)]
enum ProposalState {
    AwaitingClient,
    Handled,
}

pub(crate) struct Gate {
    pub(crate) repo: PathBuf,
    pub(crate) resources: BTreeMap<String, ResourceDecl>,
    pub(crate) run: GateRun,
    pub(crate) plan: GatePlan,
    pub(crate) manifest: RunManifest,
    pub(crate) attempts: BTreeMap<ShardId, JobId>,
    pub(crate) lint: Vec<LintFinding>,
    pub(crate) lint_failed: bool,
    pub(crate) lint_complete: bool,
    pub(crate) max_requeues: u32,
    pub(crate) prove: Option<ProveRun>,
    /// The stored plan is one that an older version counts as unreadable.
    pub(crate) closed_to_older: bool,
    /// The stored `GateRun::proposed_beside`, as overlap itself does not outlive the daemon.
    pub(crate) ran_beside: BTreeSet<ShardId>,
}

pub(crate) struct ProveRun {
    pub(crate) step: String,
    pub(crate) unit: String,
    pub(crate) plans: Vec<GatePlan>,
    pub(crate) index: usize,
    pub(crate) failed: Vec<u64>,
}

struct GateLocation<'a> {
    repo: PathBuf,
    original_manifest: Option<RunManifest>,
    fallback: Option<&'a [String]>,
}

impl RequestState {
    pub(crate) fn lost_inputs(&self) -> Option<&str> {
        match &self.inputs {
            Inputs::Lost(why) => Some(why),
            Inputs::Submitted | Inputs::Restored => None,
        }
    }

    pub(crate) fn writes_serial(&self) -> bool {
        matches!(
            self.request,
            Request::SubmitGate {
                guard: Guard::Write,
                ..
            }
        )
    }

    fn unclaimed_proposals(&self) -> Option<&GateResult> {
        match self.result.as_ref()? {
            RequestResult::Gate(result)
                if self.writes_serial()
                    && self.proposals == ProposalState::AwaitingClient
                    && !result.serial_written
                    && !result.serial_proposals.is_empty() =>
            {
                Some(result)
            }
            _ => None,
        }
    }

    pub(crate) fn mark_proposals_handled(&mut self) {
        self.proposals = ProposalState::Handled;
    }

    pub(crate) fn outcome(&self) -> Option<Outcome> {
        match self.result.as_ref() {
            Some(RequestResult::Run(run)) => Some(run.outcome),
            Some(RequestResult::Gate(gate)) => Some(gate.outcome),
            None => self.deferred_verdict.map(|(outcome, _)| outcome),
        }
    }

    /// `None` while the request has not ended.
    pub(crate) fn forget(self, profile: Option<String>) -> Option<Forgotten> {
        Some(Forgotten {
            outcome: self.outcome()?,
            exit_code: match self.result.as_ref()? {
                RequestResult::Run(run) => run.exit_code,
                RequestResult::Gate(gate) => gate.exit_code,
            },
            token: self.request.submission_token().map(str::to_owned),
            finished: self.finished?,
            fingerprints: self.fingerprints,
            profile,
        })
    }

    pub(crate) fn accepted(&self, ready: bool) -> AcceptedState {
        if self.result.is_some() {
            AcceptedState::Finished
        } else if ready {
            AcceptedState::Ready
        } else if self.started.is_some() {
            AcceptedState::Running
        } else {
            AcceptedState::Queued
        }
    }
}

pub(crate) fn safe_component(value: &str) -> bool {
    matches!(Path::new(value).components().next(), Some(Component::Normal(part)) if part == value)
        && !value.contains('\0')
}

pub(crate) fn proto_outcome(outcome: airspace_gate::Outcome) -> Outcome {
    match outcome {
        airspace_gate::Outcome::Passed => Outcome::Passed,
        airspace_gate::Outcome::Failed => Outcome::Failed,
        airspace_gate::Outcome::ResourceInterrupted => Outcome::ResourceInterrupted,
        airspace_gate::Outcome::Cancelled => Outcome::Cancelled,
        airspace_gate::Outcome::Deadline => Outcome::Deadline,
        airspace_gate::Outcome::Skipped => Outcome::Skipped,
    }
}

fn terminal(result: &RequestResult) -> Response {
    match result {
        RequestResult::Gate(result) => Response::GateFinished {
            id: result.id.clone(),
            result: Box::new(result.clone()),
        },
        RequestResult::Run(r) => Response::RunFinished {
            id: r.id.clone(),
            outcome: r.outcome,
            exit_code: r.exit_code,
            waited_ms: r.waited_ms,
            wall_ms: r.wall_ms,
            peak_bytes: r.peak_bytes,
            reason: r.reason.clone(),
        },
    }
}

impl Engine {
    fn terminal_reply(&self, id: &RequestId, result: &RequestResult) -> Message {
        let reply = Message::Response(terminal(result));
        if !self.deps.in_process
            && self.requests[id].writes_serial()
            && matches!(result, RequestResult::Gate(gate)
                if !gate.serial_written && !gate.serial_proposals.is_empty())
            && write_line(&mut std::io::sink(), &reply).is_err()
        {
            return Message::Response(Response::Error {
                code: "result_truncated".into(),
                message: format!(
                    "gate {id}: result truncated, proposals not applied. See request_finished in {}",
                    self.deps.state_dir.join("ledger.jsonl").display()
                ),
            });
        }
        reply
    }

    pub fn submission_id(
        &self,
        token: &str,
        fingerprint: Option<&str>,
    ) -> Result<RequestId, EngineError> {
        let id = self
            .submissions
            .get(token)
            .ok_or_else(|| EngineError::UnknownId(RequestId(token.to_owned())))?;
        let fingerprints = match (self.requests.get(id), self.forgotten.get(id)) {
            (Some(state), _) => &state.fingerprints,
            (None, Some(forgotten)) => &forgotten.fingerprints,
            (None, None) => return Err(EngineError::UnknownId(id.clone())),
        };
        if fingerprint.is_some_and(|fingerprint| !fingerprints.know(fingerprint)) {
            return Err(EngineError::SubmissionConflict);
        }
        Ok(id.clone())
    }

    /// For an id that came from a client.
    fn request(&self, id: &RequestId) -> Result<&RequestState, EngineError> {
        self.requests
            .get(id)
            .ok_or_else(|| EngineError::UnknownId(id.clone()))
    }

    /// The ledger is asked, too: a record that names an id would be replayed as one of the request
    /// that took the id again.
    fn is_taken(&self, id: &RequestId) -> bool {
        self.requests.contains_key(id)
            || self.forgotten.contains_key(id)
            || self.ledger.names_request(id)
    }

    pub fn existing_submission(
        &mut self,
        request: &Request,
    ) -> Result<Option<RequestId>, EngineError> {
        self.existing_submission_with(request, &RequestOptions::default())
    }

    /// Also finds a submission recorded without a `caller_env`, as a daemon that did not know the
    /// option records it, for a client that now sends one. A token is found for 30 days after its
    /// request ended.
    pub fn existing_submission_with(
        &mut self,
        request: &Request,
        options: &RequestOptions,
    ) -> Result<Option<RequestId>, EngineError> {
        let Some(id) = request
            .submission_token()
            .and_then(|token| self.submissions.get(token))
        else {
            return Ok(None);
        };
        let fingerprints = match (self.requests.get_mut(id), self.forgotten.get_mut(id)) {
            (Some(state), _) => &mut state.fingerprints,
            (None, Some(forgotten)) => &mut forgotten.fingerprints,
            (None, None) => return Err(EngineError::UnknownId(id.clone())),
        };
        fingerprints.join(request, options)?;
        Ok(Some(id.clone()))
    }

    pub fn queued_retry(&self, id: &RequestId) -> Option<Receiver<Message>> {
        let state = self.requests.get(id)?;
        if state.started.is_some() || state.result.is_some() {
            return None;
        }
        let reply = state.queued_reply.as_ref()?;
        let (send, receive) = mpsc::channel();
        let _ = send.send(Message::Response(Response::Accepted {
            id: id.to_string(),
            state: AcceptedState::Queued,
            run: self.is_run(id),
        }));
        let _ = send.send(Message::Response(reply.clone()));
        Some(receive)
    }

    pub fn is_run(&self, id: &RequestId) -> bool {
        self.requests
            .get(id)
            .is_some_and(|state| matches!(state.request, Request::SubmitRun { .. }))
    }

    pub fn submit_run(&mut self, request: Request, stdio: Stdio) -> Result<RequestId, EngineError> {
        self.submit_run_with(request, &RequestOptions::default(), Some(stdio))
    }

    pub fn submit_run_with(
        &mut self,
        request: Request,
        options: &RequestOptions,
        stdio: Option<Stdio>,
    ) -> Result<RequestId, EngineError> {
        self.refresh_time();
        request.validate().map_err(bad)?;
        let rejoin_ms = rejoin_ms(options)?;
        let Request::SubmitRun {
            id,
            argv,
            cwd,
            threads,
            ..
        } = &request
        else {
            return Err(bad("expected submit_run"));
        };
        if let Some(id) = self.existing_submission_with(&request, options)? {
            return Ok(id);
        }
        if argv.first().is_none_or(String::is_empty)
            || argv.iter().any(|arg| arg.contains('\0'))
            || !Path::new(cwd).is_absolute()
        {
            return Err(bad(
                "run requires an executable and an absolute working directory",
            ));
        }
        let explicit = id.as_ref().map(|id| RequestId(id.clone()));
        if let Some(id) = &explicit {
            if !safe_component(id.as_str()) {
                return Err(bad("invalid request id"));
            }
            if let Some(existing) = self.requests.get(id) {
                if existing.lost_inputs().is_some()
                    || existing.request != request
                    || existing.expired
                {
                    return Err(bad("request id already used"));
                }
                if existing.result.is_none()
                    && let Some(stdio) = stdio
                {
                    let id = id.clone();
                    let files = self.output_files(&id)?;
                    // `add_client` ends a ready hold, so an `attach` after it has none to record.
                    if self.run_job(&id).is_some_and(|job| job.ready_at.is_some()) {
                        self.append(LedgerRecord::Attached {
                            ts: self.time.wall,
                            id: id.clone(),
                            output: true,
                            rejoin_ms: None,
                        })?;
                    }
                    self.add_client(&id, None, Output::Waiting(stdio), files)?;
                }
                return Ok(id.clone());
            }
            if self.is_taken(id) {
                return Err(bad("request id already used"));
            }
        }
        Self::check_run_threads(&self.deps.config, self.facts.threads, threads.min)?;
        let limits = RequestLimits::asked(options.limits)?;
        limits.check_threads("the run", threads.min)?;
        self.refuse_unlimitable(&limits.amounts)?;
        let id = explicit.unwrap_or_else(|| self.request_id(RequestKind::Run));
        let inputs = self.keep_inputs(&request, options, None, &options.caller_env)?;
        let submission = Submission {
            fingerprint: request.fingerprint_with(options),
            rejoin_ms,
            submitted: self.time.wall,
            boot: self.boot_time(self.time.ms),
            inputs: inputs.clone(),
        };
        self.store_limits(&id, &limits)
            .and_then(|()| self.insert_request(id.clone(), request, None, submission))
            .inspect_err(|_| self.discard_inputs(inputs.as_deref()))?;
        if let Some(stdio) = stdio {
            self.add_client(&id, None, Output::Waiting(stdio), None)?;
        }
        let spec = self.run_spec(&id);
        let queued = self.enqueue(Job::new(
            spec,
            None,
            Vec::new(),
            self.time.wall,
            self.time.ms,
        ));
        self.or_abandon(id, queued)
    }

    /// The ledger, for tests that inject write failures.
    #[doc(hidden)]
    pub fn ledger_mut(&mut self) -> &mut Ledger {
        &mut self.ledger
    }

    fn refuse_unlimitable(&self, limits: &Amounts) -> Result<(), EngineError> {
        let refused = limit_name(limits).zip(self.never_limits_cause());
        refused.map_or(Ok(()), |(name, cause)| {
            Err(bad(format!(
                "this machine cannot enforce a {name} limit: {cause}"
            )))
        })
    }

    // Written before the request is recorded, so that no later daemon starts its jobs without them.
    fn store_limits(&self, id: &RequestId, limits: &RequestLimits) -> Result<(), EngineError> {
        if !limits.amounts.is_empty() || !limits.steps.is_empty() {
            let path = self.run_dir(id).join(LIMITS_FILE);
            atomic_write(&path, &airspace_store::record_bytes(limits)?)?;
        }
        Ok(())
    }

    fn stored_limits(&self, id: &RequestId) -> Result<RequestLimits, EngineError> {
        match fs::read(self.run_dir(id).join(LIMITS_FILE)) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(RequestLimits::default())
            }
            Err(error) => Err(error.into()),
        }
    }

    fn or_abandon(
        &mut self,
        id: RequestId,
        submitted: Result<(), EngineError>,
    ) -> Result<RequestId, EngineError> {
        let Err(error) = submitted else {
            return Ok(id);
        };
        let reason = format!("the submission could not be recorded: {error}");
        self.abandon_request(&id, reason);
        self.discard_inputs_of(&id);
        Err(EngineError::Internal(error.to_string()))
    }

    pub(crate) fn drop_unstarted_jobs(&mut self, id: &RequestId) {
        let jobs: Vec<_> = self
            .jobs
            .values()
            .filter(|job| {
                job.spec.request == *id && job.running.is_none() && job.finished.is_none()
            })
            .map(|job| job.spec.id.clone())
            .collect();
        for job in jobs {
            self.scheduler.remove(&job);
            self.jobs.remove(&job);
        }
    }

    /// Ends a request that was accepted but not queued in full, so that no `attach` waits for it.
    /// None of its jobs may have started.
    pub(crate) fn abandon_request(&mut self, id: &RequestId, reason: String) {
        self.drop_unstarted_jobs(id);
        let result = if self.requests[id].gate.is_some() {
            let mut result = self.gate_result(id, Outcome::Error, 70);
            result.resource_interruptions.push(ResourceInterruption {
                step: String::new(),
                shard: 0,
                kind: "submission".into(),
                detail: reason,
            });
            RequestResult::Gate(result)
        } else {
            let mut result = self.run_result(id, Outcome::Error, 70, 0, 0);
            result.reason = Some(reason);
            RequestResult::Run(result)
        };
        if self.finish_request(id, result.clone()).is_err() {
            // Unrecorded, so the next start finds no finish and closes it again.
            self.mark_finished(id, result);
            if let Err(error) = self.deliver_result(id) {
                eprintln!("airspace: warning: {id}: {error}");
            }
        }
    }

    pub fn submit_gate(&mut self, request: Request) -> Result<RequestId, EngineError> {
        self.submit_gate_with(request, &RequestOptions::default())
    }

    pub fn submit_gate_with(
        &mut self,
        request: Request,
        options: &RequestOptions,
    ) -> Result<RequestId, EngineError> {
        if !matches!(request, Request::SubmitGate { .. }) {
            return Err(bad("expected submit_gate"));
        }
        self.submit_planned(request, options, None)
    }

    pub fn submit_linted_gate(
        &mut self,
        request: Request,
        lint: GateLint,
    ) -> Result<RequestId, EngineError> {
        self.submit_linted_gate_with(request, &RequestOptions::default(), lint)
    }

    pub fn submit_linted_gate_with(
        &mut self,
        request: Request,
        options: &RequestOptions,
        lint: GateLint,
    ) -> Result<RequestId, EngineError> {
        if !matches!(&request, Request::SubmitGate { repo, base: Some(base), .. }
            if Path::new(repo) == lint.repo && base == &lint.base)
        {
            return Err(bad("lint does not match gate repository and base"));
        }
        self.submit_planned(request, options, Some(lint))
    }

    pub fn submit_prove(&mut self, request: Request) -> Result<RequestId, EngineError> {
        self.submit_prove_as(request, CallerKind::Local)
    }

    pub fn submit_prove_as(
        &mut self,
        request: Request,
        caller: CallerKind,
    ) -> Result<RequestId, EngineError> {
        self.submit_prove_as_with(request, &RequestOptions::default(), caller)
    }

    pub fn submit_prove_as_with(
        &mut self,
        request: Request,
        options: &RequestOptions,
        caller: CallerKind,
    ) -> Result<RequestId, EngineError> {
        let Request::SerialProve { runs, .. } = request else {
            return Err(bad("expected serial_prove"));
        };
        if runs > MAX_PROVE_RUNS {
            return Err(bad(format!("prove allows at most {MAX_PROVE_RUNS} runs")));
        }
        if let Some(id) = self.existing_submission_with(&request, options)? {
            return Ok(id);
        }
        let id = self.submit_planned(request, options, None)?;
        self.audit("serial_prove", &id, caller)?;
        Ok(id)
    }

    pub fn submit_repro(&mut self, request: Request) -> Result<RequestId, EngineError> {
        self.submit_repro_with(request, &RequestOptions::default())
    }

    pub fn submit_repro_with(
        &mut self,
        request: Request,
        options: &RequestOptions,
    ) -> Result<RequestId, EngineError> {
        if !matches!(request, Request::SubmitRepro { .. }) {
            return Err(bad("expected submit_repro"));
        }
        self.submit_planned(request, options, None)
    }

    fn submit_planned(
        &mut self,
        request: Request,
        options: &RequestOptions,
        lint: Option<GateLint>,
    ) -> Result<RequestId, EngineError> {
        self.refresh_time();
        request.validate().map_err(bad)?;
        let rejoin_ms = rejoin_ms(options)?;
        if let Some(id) = self.existing_submission_with(&request, options)? {
            return Ok(id);
        }
        let id = if let Request::SubmitGate { id: Some(id), .. } = &request {
            if !id.starts_with("g-") || !safe_component(id) {
                return Err(bad("invalid gate request id"));
            }
            let id = RequestId(id.clone());
            if self.is_taken(&id) {
                return Err(bad("request id already used"));
            }
            id
        } else {
            self.request_id(RequestKind::Gate)
        };
        let seed = SplitMix64::new(fingerprint(id.as_str(), &[])).next_u64();
        let original = match &request {
            Request::SubmitRepro { id, .. } => self
                .root_request(&RequestId(id.clone()))
                .map(|root| &root.caller_env)
                .filter(|env| !env.is_empty()),
            _ => None,
        };
        let caller_env = original.unwrap_or(&options.caller_env).clone();
        if options.limits.is_some() && !matches!(request, Request::SubmitGate { .. }) {
            return Err(bad("only a run or a gate takes limits"));
        }
        let mut limits = RequestLimits::asked(options.limits)?;
        let (gate, timing, steps) =
            self.prepare_gate(&id, &request, seed, self.time.wall, lint, &caller_env)?;
        let parent = options.parent_job.as_ref().map(|job| JobId(job.clone()));
        let parent = parent.filter(|job| self.unfinished_job(job).is_some());
        if let Some(parent) = &parent {
            self.refuse_nested(parent, &gate)?;
            limits = limits.inside(parent, self.stated_limits(&self.jobs[parent]));
        }
        self.refuse_unlimitable(&limits.amounts)?;
        for shard in gate.plan.steps.iter().flat_map(|step| &step.shards) {
            limits.check_threads(&format!("step {}", shard.step), shard.threads.min)?;
        }
        for step in steps.values() {
            self.refuse_unlimitable(&step.limit)?;
        }
        limits.steps = steps;
        // Launch inputs refuse unknown fields, so an installed daemon could not read this one.
        let kept = RequestOptions {
            parent_job: None,
            ..options.clone()
        };
        let inputs = self.keep_inputs(&request, &kept, Some(&gate), &caller_env)?;
        let submission = Submission {
            fingerprint: request.fingerprint_with(options),
            rejoin_ms,
            submitted: self.time.wall,
            boot: self.boot_time(self.time.ms),
            inputs: inputs.clone(),
        };
        gate.manifest
            .write(&self.deps.state_dir)
            .map_err(EngineError::from)
            .and_then(|()| self.save_gate_plan(&id, &gate))
            .and_then(|()| {
                atomic_write(
                    &self.run_dir(&id).join("timing.json"),
                    &airspace_store::record_bytes(&timing)?,
                )?;
                self.store_limits(&id, &limits)?;
                self.insert_timed_request(id.clone(), request, Some(gate), submission, timing)
            })
            .inspect_err(|_| self.discard_inputs(inputs.as_deref()))?;
        if let Some(state) = self.requests.get_mut(&id) {
            state.caller_env = caller_env;
            state.parent = parent;
        }
        let dispatched = self.dispatch_shards(&id);
        self.or_abandon(id, dispatched)
    }

    pub fn check_run_threads(
        config: &MachineConfig,
        host_threads: u32,
        minimum: u32,
    ) -> Result<(), EngineError> {
        let most = most_threads(config, host_threads);
        if minimum > most {
            return Err(bad(format!(
                "{minimum} threads can never be free here: this machine gives a job at most {most}"
            )));
        }
        Ok(())
    }

    fn unfinished_job(&self, id: &JobId) -> Option<&Job> {
        self.jobs.get(id).filter(|job| job.finished.is_none())
    }

    /// Refuses a gate with a shard that cannot start while `parent` and the jobs around it run,
    /// as each of them waits for this gate and so keeps what it holds. Memory is left out, as an
    /// estimate can change while they run.
    fn refuse_nested(&self, parent: &JobId, gate: &Gate) -> Result<(), EngineError> {
        let around: Vec<&Job> = std::iter::successors(self.unfinished_job(parent), |job| {
            let parent = self.requests.get(&job.spec.request)?.parent.as_ref()?;
            self.unfinished_job(parent)
        })
        .collect();
        let held: u32 = around.iter().filter_map(|job| job.granted_threads).sum();
        let most = most_threads(&self.deps.config, self.facts.threads);
        let free_port = |_: u16| true;
        let mut book = ResourceBook::new(self.deps.config.ports.range.clone());
        let mut port_holders = Vec::new();
        for job in &around {
            let holder = Holder {
                job: job.spec.id.clone(),
                request: job.spec.request.clone(),
            };
            for lease in self.scheduler.resources().leases_of(&job.spec.id) {
                let key = ResourceKey {
                    repo: job.spec.repo.clone(),
                    name: lease.resource,
                };
                // The scheduler granted these together, so they fit into an empty book again.
                let _ = match lease.grant {
                    Grant::Capacity => {
                        let any = ResourceKind::Capacity(u32::MAX);
                        book.lease(&holder, &key, any, &free_port)
                    }
                    Grant::Pool => {
                        book.lease(&holder, &key, ResourceKind::Pool(u32::MAX), &free_port)
                    }
                    Grant::Ports { base, count } => {
                        let lease = book.lease_exact(&holder, &key, count, base, &free_port);
                        if lease.is_ok() {
                            port_holders.push((port_block(base, count), &job.spec.id));
                        }
                        lease
                    }
                };
            }
        }
        let name = &gate.plan.gate;
        let shard_holder = Holder {
            job: JobId(String::new()),
            request: RequestId(String::new()),
        };
        for shard in gate.plan.steps.iter().flat_map(|step| &step.shards) {
            let step = &shard.step;
            let need = shard.threads.min;
            if need > most.saturating_sub(held) {
                return Err(bad(format!(
                    "gate {name} can never start inside job {parent}: step {step} needs {need} \
                     threads and the jobs around it hold {held} of {most}. Run it outside that \
                     job, or start that job with fewer threads."
                )));
            }
            let mut trial = book.clone();
            for wanted in resource_uses(&gate.resources, shard) {
                let key = ResourceKey {
                    repo: Some(gate.repo.clone()),
                    name: wanted.name,
                };
                let leased = match (wanted.kind, wanted.exact_base) {
                    (ResourceKind::Ports(count), Some(base)) => {
                        trial.lease_exact(&shard_holder, &key, count, base, &free_port)
                    }
                    (kind, _) => trial.lease(&shard_holder, &key, kind, &free_port),
                };
                let Err(refusal) = leased else {
                    continue;
                };
                if refusal.never_fits {
                    continue;
                }
                let holder = match wanted.kind {
                    ResourceKind::Ports(count) => {
                        let exact = wanted.exact_base.map(|base| port_block(base, count));
                        port_holders.iter().find_map(|(block, job)| {
                            exact
                                .as_ref()
                                .is_none_or(|exact| {
                                    block.start < exact.end && exact.start < block.end
                                })
                                .then_some(*job)
                        })
                    }
                    _ => book.holders(&key).first().map(|holder| &holder.job),
                };
                // Without a holder around it, the refusal is not the nesting's doing.
                if let Some(holder) = holder {
                    let resource = key.name;
                    return Err(bad(format!(
                        "gate {name} can never start inside job {parent}: step {step} needs \
                         {resource}, which job {holder} holds until it ends. Run it outside that \
                         job."
                    )));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn refresh_time(&mut self) {
        self.time = crate::engine::Time::read(&self.deps);
    }

    fn request_id(&self, kind: RequestKind) -> RequestId {
        loop {
            let id = self.deps.ids.request_id(kind);
            if safe_component(id.as_str()) && !self.is_taken(&id) {
                return id;
            }
        }
    }

    fn job_id(&self, kind: JobKind) -> JobId {
        loop {
            let id = self.deps.ids.job_id(kind);
            if safe_component(id.as_str())
                && !self.jobs.contains_key(&id)
                && !self.ledger.names_job(&id)
            {
                return id;
            }
        }
    }

    pub(crate) fn insert_request(
        &mut self,
        id: RequestId,
        request: Request,
        gate: Option<Gate>,
        submission: Submission,
    ) -> Result<(), EngineError> {
        let timing = if let Some(gate) = &gate {
            fs::read(self.run_dir(&id).join("timing.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_else(|| Timing {
                    key: airspace_decl::repo_key(&gate.repo),
                    ..Timing::default()
                })
        } else if let Request::SubmitRun { cwd, .. } = &request {
            Timing {
                key: airspace_decl::repo_key(Path::new(cwd)),
                ..Timing::default()
            }
        } else {
            Timing::default()
        };
        self.insert_timed_request(id, request, gate, submission, timing)
    }

    fn insert_timed_request(
        &mut self,
        id: RequestId,
        request: Request,
        gate: Option<Gate>,
        submission: Submission,
        timing: Timing,
    ) -> Result<(), EngineError> {
        let Submission {
            fingerprint,
            rejoin_ms,
            submitted,
            boot,
            inputs,
        } = submission;
        let enqueued_ms = self.engine_ms(boot.as_ref());
        // The wall clock may have been set since the submission.
        let from = enqueued_ms
            .and_then(|ms| self.wall_at(ms))
            .unwrap_or(submitted);
        let (fail_fast, deadline) = match &request {
            Request::SubmitRun { fail_fast, .. } => (*fail_fast, None),
            Request::SubmitGate {
                fail_fast,
                deadline_ms,
                ..
            } => {
                let deadline = deadline_ms
                    .map(|ms| {
                        let at = add_ms(from, ms).ok_or_else(|| bad("deadline is out of range"))?;
                        Ok::<_, EngineError>(if timing.deadline_counts_running {
                            Deadline::Running(ms)
                        } else {
                            Deadline::At(at)
                        })
                    })
                    .transpose()?;
                (*fail_fast, deadline)
            }
            _ => (false, None),
        };
        let limits = self.stored_limits(&id)?;
        // The time before the submission is not a wait of this request.
        self.settle_clocks();
        self.append(LedgerRecord::RequestSubmitted {
            ts: submitted,
            id: id.clone(),
            request: Box::new(request.clone()),
            fingerprint: fingerprint.clone(),
            rejoin_ms,
            inputs: inputs.clone(),
            boot,
        })?;
        if let Some(name) = inputs {
            self.keeping.record(id.clone(), name);
        }
        if let Some(gate) = &gate {
            self.recent_repos
                .insert(gate.repo.to_string_lossy().into_owned(), submitted);
        }
        if let Some(token) = request.submission_token() {
            self.submissions.insert(token.to_owned(), id.clone());
        }
        self.requests.insert(
            id,
            RequestState {
                timing,
                limits,
                use_peak: (0.0, 0),
                pending_reports: 0,
                deferred_verdict: None,
                fingerprints: Fingerprints {
                    recorded: fingerprint,
                    joined_as: BTreeSet::new(),
                },
                caller_env: BTreeMap::new(),
                parent: None,
                queued_reply: None,
                inputs: Inputs::Submitted,
                caller: Caller::Known,
                repro_env: None,
                request,
                submitted,
                enqueued_ms: enqueued_ms.unwrap_or(self.time.ms),
                started: None,
                finished: None,
                detached: None,
                deadline,
                time: GateTime::default(),
                wait_ms: 0,
                fail_fast,
                fail_fast_pending: fail_fast,
                clients: Vec::new(),
                rejoin_ms,
                result: None,
                gate: gate.map(Box::new),
                cancellation: None,
                cancel_waiters: Vec::new(),
                expired: false,
                proposals: ProposalState::AwaitingClient,
            },
        );
        Ok(())
    }

    pub(crate) fn run_spec(&self, id: &RequestId) -> JobSpec {
        let Request::SubmitRun {
            argv,
            cwd,
            env,
            threads,
            mem_bytes,
            label,
            preemptible,
            ..
        } = &self.requests[id].request
        else {
            unreachable!()
        };
        JobSpec {
            id: self.job_id(JobKind::Run),
            request: id.clone(),
            kind: JobKind::Run,
            argv: argv.clone(),
            cwd: cwd.into(),
            env: env.clone(),
            threads: ThreadRange {
                min: threads.min,
                max: threads.max,
            },
            // A limit on the whole of a run is the size it states, as `--mem` is.
            mem_bytes: smaller(
                self.requests[id].limits.amounts,
                Amounts {
                    cpu: None,
                    memory: *mem_bytes,
                },
            )
            .memory,
            preemptible: *preemptible,
            rerunnable: *preemptible,
            label: label.clone(),
            client: None,
            repo: None,
            repo_name: None,
            gate: None,
            step: None,
            shard: None,
            seed: 0,
        }
    }

    pub(crate) fn build_gate(
        &self,
        id: &RequestId,
        request: &Request,
        seed: u64,
        submitted: Timestamp,
        lint: Option<GateLint>,
        caller_env: &BTreeMap<String, String>,
    ) -> Result<Gate, EngineError> {
        self.prepare_gate(id, request, seed, submitted, lint, caller_env)
            .map(|(gate, _, _)| gate)
    }

    fn prepare_gate(
        &self,
        id: &RequestId,
        request: &Request,
        seed: u64,
        submitted: Timestamp,
        lint: Option<GateLint>,
        caller_env: &BTreeMap<String, String>,
    ) -> Result<(Gate, Timing, Steps), EngineError> {
        let GateLocation {
            repo,
            original_manifest,
            fallback,
        } = self.gate_location(request)?;
        if !repo.is_absolute() {
            return Err(bad("repository must be an absolute path"));
        }
        let declaration = load_repo(&repo)?;
        let serial = SerialFile::load(&repo)?;
        let source = GateSource {
            repo_root: &repo,
            decl: declaration.as_ref(),
            fallback_argv: fallback,
            go: &CallerGo {
                go: self.deps.go.as_ref(),
                env: caller_env,
            },
        };
        let key = airspace_decl::repo_key(&repo);
        let (plan, prove) = self.plan_gate(
            request,
            seed,
            &source,
            &serial,
            original_manifest.as_ref(),
            &key,
        )?;
        let timing = self.gate_timing(key, &source, &plan);
        let mut steps = Steps::new();
        for step in &plan.steps {
            if let Some(decl) = source.decl.and_then(|repo| repo.steps.get(&step.id))
                && (decl.request.cpu.is_some() || !decl.limit.is_empty())
            {
                steps.insert(
                    step.id.clone(),
                    StepAmounts {
                        cpu: decl.request.cpu,
                        limit: decl.limit,
                    },
                );
            }
        }
        let lint = match request {
            Request::SubmitGate {
                base: Some(base), ..
            } if !self.replaying => {
                let mut findings = match lint {
                    Some(lint) => lint.findings,
                    None => lint_changed(&repo, base, !self.deps.in_process)?,
                };
                if let Some(decl) = &declaration {
                    findings.retain(|finding| !decl.lint.allow.contains(&finding.rule));
                }
                findings
            }
            _ => Vec::new(),
        };
        let lint_failed = declaration
            .as_ref()
            .is_some_and(|decl| decl.lint.gate == LintGate::Fail)
            && lint
                .iter()
                .any(|finding| finding.severity == airspace_proto::Severity::Error);
        let max_requeues = self.deps.config.queue.max_requeues;
        let run = self.gate_run(&plan, id, submitted, max_requeues);
        let manifest = RunManifest {
            id: id.clone(),
            repo: repo.clone(),
            gate: plan.gate.clone(),
            seed: plan.seed,
            shards: plan.manifest(),
        };
        Ok((
            Gate {
                repo,
                resources: declaration.map(|decl| decl.resources).unwrap_or_default(),
                run,
                plan,
                manifest,
                attempts: BTreeMap::new(),
                lint,
                lint_failed,
                lint_complete: !self.replaying,
                max_requeues,
                prove,
                closed_to_older: false,
                ran_beside: BTreeSet::new(),
            },
            timing,
            steps,
        ))
    }

    fn gate_location<'a>(&'a self, request: &'a Request) -> Result<GateLocation<'a>, EngineError> {
        let fallback;
        let original_manifest;
        let repo = match request {
            Request::SubmitGate {
                repo,
                fallback_argv,
                ..
            } => {
                fallback = fallback_argv.as_deref();
                original_manifest = None;
                PathBuf::from(repo)
            }
            Request::SerialProve { repo, .. } => {
                fallback = None;
                original_manifest = None;
                PathBuf::from(repo)
            }
            Request::SubmitRepro { id, .. } => {
                let id = RequestId(id.clone());
                if !safe_component(id.as_str()) {
                    return Err(EngineError::UnknownId(id));
                }
                let manifest = match self.requests.get(&id).and_then(|r| r.gate.as_ref()) {
                    Some(gate) => gate.manifest.clone(),
                    None => RunManifest::read(&self.deps.state_dir, &id)?
                        .ok_or(EngineError::UnknownId(id.clone()))?,
                };
                fallback = self.fallback_command(&id);
                let repo = manifest.repo.clone();
                original_manifest = Some(manifest);
                repo
            }
            _ => return Err(bad("expected a gate request")),
        };
        Ok(GateLocation {
            repo,
            original_manifest,
            fallback,
        })
    }

    pub(crate) fn root_request(&self, id: &RequestId) -> Option<&RequestState> {
        let mut state = self.requests.get(id)?;
        while let Request::SubmitRepro { id, .. } = &state.request {
            state = self.requests.get(&RequestId(id.clone()))?;
        }
        Some(state)
    }

    fn fallback_command(&self, id: &RequestId) -> Option<&[String]> {
        if let Request::SubmitGate { fallback_argv, .. } = &self.root_request(id)?.request {
            fallback_argv.as_deref()
        } else {
            None
        }
    }

    fn room(&self) -> Room {
        let host_threads = self.facts.threads;
        let headroom = self.deps.config.cpu.headroom_threads;
        Room {
            host_threads,
            usable_threads: thread_ceiling(&self.controls.profile, host_threads, headroom),
        }
    }

    fn gate_timing(&self, key: String, source: &GateSource<'_>, plan: &GatePlan) -> Timing {
        let mut timing = Timing {
            key,
            deadline_counts_running: true,
            ..Timing::default()
        };
        for step in &plan.steps {
            if let Some(report) = source
                .decl
                .and_then(|decl| decl.steps.get(&step.id))
                .and_then(|step| step.report.as_ref())
            {
                timing.reports.insert(step.id.clone(), report.clone());
            }
            let times = timing.planned_ms.entry(step.id.clone()).or_default();
            for unit in step.shards.iter().flat_map(|shard| &shard.units) {
                let ms = self.unit_ms(&timing.key, source.repo_root, &step.id, unit);
                times.insert(unit.clone(), ms);
            }
        }
        timing
    }

    pub(crate) fn unit_ms(&self, key: &str, root: &Path, step: &str, unit: &str) -> u64 {
        let time = self
            .unit_time(key, root, step, unit)
            .map_or(self.deps.config.gate.unknown_unit_duration, |value| {
                value.time
            });
        millis(time)
    }

    fn unit_time(&self, key: &str, root: &Path, step: &str, unit: &str) -> Option<UnitTime> {
        self.estimates
            .stored_unit(key, step, unit)
            .or_else(|| {
                self.estimates
                    .stored_unit(&root.to_string_lossy(), step, unit)
            })
            .map(|value| UnitTime {
                time: value.time,
                alone: value.alone,
            })
    }

    fn plan_gate(
        &self,
        request: &Request,
        seed: u64,
        source: &GateSource<'_>,
        serial: &SerialFile,
        original_manifest: Option<&RunManifest>,
        key: &str,
    ) -> Result<(GatePlan, Option<ProveRun>), EngineError> {
        let durations = |step: &str, unit: &str| self.unit_time(key, source.repo_root, step, unit);
        let config = &self.deps.config.gate;
        let room = self.room();
        let mut prove = None;
        let plan = match request {
            Request::SubmitGate {
                gate, steps, guard, ..
            } => {
                let guard = match guard {
                    Guard::Off => airspace_model::Guard::Off,
                    Guard::Report => airspace_model::Guard::Report,
                    Guard::Write => airspace_model::Guard::Write,
                };
                GatePlan::build(
                    source,
                    serial,
                    gate,
                    &GateOptions {
                        seed,
                        steps: steps.clone(),
                        guard: Some(guard),
                    },
                    &durations,
                    config,
                    room,
                )
                .map_err(plan_error)?
            }
            Request::SerialProve {
                step,
                unit,
                runs,
                seed: specified,
                ..
            } => {
                if *runs == 0 {
                    return Err(bad("prove requires at least one run"));
                }
                if !serial.contains(step, unit) && !self.replaying {
                    return Err(bad("unit is not in the serial lane"));
                }
                let base_seed = specified.unwrap_or(seed);
                let plans = (0..*runs)
                    .map(|run| {
                        plan_prove(
                            source,
                            serial,
                            &Prove {
                                step,
                                unit,
                                run,
                                base_seed,
                            },
                            &durations,
                            config,
                            room,
                        )
                        .map_err(plan_error)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let plan = plans.first().expect("at least one prove run").clone();
                prove = Some(ProveRun {
                    step: step.clone(),
                    unit: unit.clone(),
                    plans,
                    index: 0,
                    failed: Vec::new(),
                });
                plan
            }
            Request::SubmitRepro {
                id, step, shard, ..
            } => {
                let manifest = original_manifest.expect("repro manifest loaded");
                let mut matching = manifest.shards.iter().filter(|item| {
                    item.shard == *shard && step.as_ref().is_none_or(|step| &item.step == step)
                });
                let unknown = || EngineError::UnknownId(RequestId(id.clone()));
                let shard = matching.next().ok_or_else(unknown)?;
                if matching.next().is_some() {
                    return Err(unknown());
                }
                let inputs_held = !shard.env.is_empty()
                    && self
                        .root_request(&RequestId(id.clone()))
                        .is_some_and(|root| root.lost_inputs().is_none());
                if !inputs_held && !shard.generated_env_only {
                    return Err(bad(
                        "original shard environment unavailable, resubmit the gate",
                    ));
                }
                plan_repro(source, &manifest.gate, shard, config, room).map_err(plan_error)?
            }
            _ => unreachable!(),
        };
        Ok((plan, prove))
    }

    pub(crate) fn gate_run(
        &self,
        plan: &GatePlan,
        id: &RequestId,
        submitted: Timestamp,
        max_requeues: u32,
    ) -> GateRun {
        GateRun::new(
            plan.clone(),
            RunContext {
                gate_id: id.to_string(),
                today: submitted
                    .to_zoned_datetime(self.deps.zone.clone())
                    .date()
                    .to_string(),
                max_requeues,
            },
        )
    }

    pub(crate) fn dispatch_shards(&mut self, id: &RequestId) -> Result<(), EngineError> {
        let request = self.requests.get_mut(id).unwrap();
        // A follow-up shard can reuse the report path before the reader opens it.
        if request.pending_reports > 0 {
            return Ok(());
        }
        let gate = request.gate.as_mut().expect("gate request");
        if gate.lint_failed {
            return self.finish_gate(id, Outcome::Failed, 1);
        }
        let shards = gate.run.ready_shards();
        if shards.is_empty() {
            if let Some(outcome) = gate.run.outcome() {
                return self.advance_gate(id, outcome);
            }
            return Ok(());
        }
        for shard in shards {
            self.enqueue_shard(id, shard)?;
        }
        self.fail_unlaunchable_jobs(id)
    }

    /// Ends the waiting jobs of a request that has lost the environment to launch them with.
    pub(crate) fn fail_unlaunchable_jobs(&mut self, id: &RequestId) -> Result<(), EngineError> {
        let Some(why) = self.requests[id].lost_inputs().map(str::to_owned) else {
            return Ok(());
        };
        let jobs: Vec<_> = self
            .jobs
            .values()
            .filter(|job| {
                job.spec.request == *id && job.running.is_none() && job.finished.is_none()
            })
            .map(|job| job.spec.id.clone())
            .collect();
        for job in jobs {
            if self.jobs[&job].finished.is_some() {
                continue;
            }
            let (outcome, code) = if self.jobs[&job].shard.is_some() {
                (Outcome::ResourceInterrupted, 71)
            } else {
                (Outcome::Error, 70)
            };
            self.finish_process(&job, None, Some((outcome, code, why.clone())))?;
        }
        Ok(())
    }

    pub(crate) fn enqueue_shard(
        &mut self,
        id: &RequestId,
        shard: ShardSpec,
    ) -> Result<(), EngineError> {
        let since = if self.recovering {
            self.ready_since(id, &shard)
        } else {
            self.time
        };
        self.enqueue_shard_at(id, shard, since)
    }

    /// When the last job ended that the shard had to wait for: one of a step it needs, its own
    /// earlier attempt, the failure it looks into, or any job when one of the two has to run alone.
    fn ready_since(&self, id: &RequestId, shard: &ShardSpec) -> Time {
        let gate = self.requests[id].gate.as_ref().unwrap();
        let step = gate.plan.steps.iter().find(|step| step.id == shard.step);
        let needs = step.map_or(&[][..], |step| step.needs.as_slice());
        let waited_for = |other: &ShardSpec| {
            shard.exclusive()
                || other.exclusive()
                || other.id == shard.id
                || shard.kind == ShardKind::Split
                    && other.step == shard.step
                    && other.shard == shard.shard
                || needs.contains(&other.step)
        };
        self.jobs
            .values()
            .filter(|job| job.spec.request == *id && job.shard.as_ref().is_some_and(waited_for))
            .filter_map(|job| Some((job, job.finished.as_ref()?.at)))
            .max_by_key(|(_, at)| *at)
            .map_or(self.time, |(job, at)| {
                // Counted on from the job's own queueing, as the wall clock may have been set since.
                let ran = elapsed(job.queued, at);
                Time {
                    ms: job.enqueued_ms.saturating_add(ran).min(self.time.ms),
                    wall: at,
                }
            })
    }

    /// `since` is when it began to wait, for a shard whose queueing an earlier daemon did not record.
    pub(crate) fn enqueue_shard_at(
        &mut self,
        id: &RequestId,
        shard: ShardSpec,
        since: Time,
    ) -> Result<(), EngineError> {
        self.close_plan_to_older(id)?;
        self.keep_proposals(id)?;
        let guard_work = shard.kind.is_guard_work();
        let (spec, uses) = self.shard_job(id, &shard);
        let retry_prior = self.raised_prior(id, shard.id);
        self.requests
            .get_mut(id)
            .unwrap()
            .gate
            .as_mut()
            .unwrap()
            .attempts
            .insert(shard.id, spec.id.clone());
        let job_id = spec.id.clone();
        let mut job = Job::new(spec, Some(shard), uses, since.wall, since.ms);
        job.retry_prior = retry_prior;
        self.enqueue(job)?;
        let state = if guard_work {
            ShardState::Guard
        } else {
            ShardState::Queued
        };
        self.shard_event(&job_id, state, None, None, None);
        Ok(())
    }

    /// An older version queues other jobs than these once the guard has acted, and does not start
    /// when a recorded job is not the one it expects. It does start without a finished gate's plan.
    fn close_plan_to_older(&mut self, id: &RequestId) -> Result<(), EngineError> {
        let gate = self.requests.get_mut(id).unwrap().gate.as_mut().unwrap();
        if gate.closed_to_older || !gate.run.guard_acted() {
            return Ok(());
        }
        gate.closed_to_older = true;
        let gate = self.requests[id].gate.as_ref().unwrap();
        let saved = self.save_gate_plan(id, gate);
        if saved.is_err() {
            let gate = self.requests.get_mut(id).unwrap().gate.as_mut().unwrap();
            gate.closed_to_older = false;
        }
        saved
    }

    /// A proposal can excuse a step, so it has to be stored before any job that needs the step is
    /// recorded: a later daemon that does not expect that job does not start.
    fn keep_proposals(&mut self, id: &RequestId) -> Result<(), EngineError> {
        let gate = self.requests.get_mut(id).unwrap().gate.as_mut().unwrap();
        let proposed = gate.run.proposed_beside();
        let new: Vec<ShardId> = proposed
            .filter(|shard| !gate.ran_beside.contains(shard))
            .collect();
        if new.is_empty() {
            return Ok(());
        }
        gate.ran_beside.extend(&new);
        let gate = self.requests[id].gate.as_ref().unwrap();
        let saved = self.save_gate_plan(id, gate);
        if saved.is_err() {
            let gate = self.requests.get_mut(id).unwrap().gate.as_mut().unwrap();
            gate.ran_beside.retain(|shard| !new.contains(shard));
        }
        saved
    }

    /// The raised memory prior that the last attempt of a shard hands to the next one.
    pub(crate) fn raised_prior(&self, id: &RequestId, shard: ShardId) -> Option<u64> {
        let last = self.requests[id].gate.as_ref()?.attempts.get(&shard)?;
        self.jobs.get(last)?.retry_prior
    }

    pub(crate) fn shard_resources(&self, id: &RequestId, shard: &ShardSpec) -> Vec<ResourceUse> {
        let gate = self.requests[id].gate.as_ref().unwrap();
        resource_uses(&gate.resources, shard)
    }

    /// The environment that the jobs of a request are queued with. A setup hook sees only this, not
    /// the recorded one of a repro's shard.
    pub(crate) fn job_env(&self, id: &RequestId) -> BTreeMap<String, String> {
        let state = &self.requests[id];
        match &state.request {
            Request::SubmitRun { env, .. } | Request::SubmitGate { env, .. } => env.clone(),
            Request::SubmitRepro { id, .. } => {
                state.repro_env.clone().unwrap_or_else(|| {
                    match self
                        .root_request(&RequestId(id.clone()))
                        .map(|root| &root.request)
                    {
                        Some(Request::SubmitGate { env, .. }) => env.clone(),
                        _ => BTreeMap::new(),
                    }
                })
            }
            _ => BTreeMap::new(),
        }
    }

    fn shard_job(&self, id: &RequestId, shard: &ShardSpec) -> (JobSpec, Vec<ResourceUse>) {
        let request = &self.requests[id];
        let gate = request.gate.as_ref().unwrap();
        let (label, client) = match &request.request {
            Request::SubmitGate { label, client, .. }
            | Request::SerialProve { label, client, .. } => (label.clone(), client.clone()),
            Request::SubmitRepro { label, .. } => (label.clone(), None),
            _ => unreachable!(),
        };
        let uses = self.shard_resources(id, shard);
        let argv = match &shard.program {
            Program::Shell(_) => Vec::new(),
            Program::Argv(argv) => argv.clone(),
        };
        (
            JobSpec {
                id: self.job_id(JobKind::Shard),
                request: id.clone(),
                kind: JobKind::Shard,
                argv,
                cwd: gate.repo.join(&shard.dir),
                env: self.job_env(id),
                threads: shard.threads,
                mem_bytes: shard.mem_prior,
                preemptible: shard.rerunnable,
                rerunnable: shard.rerunnable,
                label,
                client,
                repo: Some(gate.repo.clone()),
                repo_name: gate
                    .repo
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned()),
                gate: Some(gate.plan.gate.clone()),
                step: Some(shard.step.clone()),
                shard: Some(shard.shard),
                seed: shard.seed,
            },
            uses,
        )
    }

    pub(crate) fn enqueue(&mut self, mut job: Job) -> Result<(), EngineError> {
        if let Some(shard) = &job.shard {
            job.amounts = self.requests[&job.spec.request]
                .limits
                .steps
                .get(&shard.step)
                .copied()
                .unwrap_or_default();
        }
        self.append(LedgerRecord::JobQueued {
            ts: job.queued,
            job: Box::new(job.spec.clone()),
            boot: self.boot_time(job.enqueued_ms),
        })?;
        self.scheduler
            .enqueue(job.spec.clone(), job.uses.clone(), job.enqueued_ms);
        let id = job.spec.id.clone();
        self.jobs.insert(id.clone(), job);
        self.weigh_waiting(&id);
        Ok(())
    }
}

impl Engine {
    pub fn attach(
        &mut self,
        id: RequestId,
        stdio: Option<Stdio>,
    ) -> Result<Receiver<Message>, EngineError> {
        self.attach_with(id, &RequestOptions::default(), stdio)
            .map(|follower| follower.events)
    }

    /// Adds a client beside those already attached. Without `stdio` or `follow` it takes over the
    /// output of a submission that nobody attached to yet, or else gets events only.
    pub fn attach_with(
        &mut self,
        id: RequestId,
        options: &RequestOptions,
        stdio: Option<Stdio>,
    ) -> Result<Follower, EngineError> {
        self.refresh_time();
        let rejoin_ms = rejoin_ms(options)?;
        let request = self
            .requests
            .get(&id)
            .filter(|r| !r.expired)
            .ok_or_else(|| EngineError::UnknownId(id.clone()))?;
        if request.writes_serial()
            && request.finished.is_some_and(|finished| {
                elapsed(finished, self.time.wall) >= millis(self.deps.config.queue.result_retention)
            })
        {
            return Err(EngineError::UnknownId(id));
        }
        if matches!(request.request, Request::SubmitGate { base: Some(_), .. })
            && request.gate.as_ref().is_none_or(|gate| !gate.lint_complete)
            && matches!(request.outcome(), None | Some(Outcome::Passed))
        {
            return Err(EngineError::LintUnknown);
        }
        if request.gate.is_some() && stdio.is_some() {
            return Err(bad("gate attach takes no stdio"));
        }
        if options.follow && stdio.is_some() {
            return Err(bad(
                "a client that follows its output passes no descriptors",
            ));
        }
        let accepted = Response::Accepted {
            id: id.to_string(),
            state: request.accepted(self.is_ready(&id)),
            run: self.is_run(&id),
        };
        let parent = request
            .parent
            .as_ref()
            .filter(|job| self.unfinished_job(job).is_some())
            .map(ToString::to_string);
        let finished = request.result.is_some();
        let (to_files, files) = mpsc::channel();
        let output = match stdio {
            Some(stdio) => Output::Waiting(stdio),
            None if options.follow && self.is_run(&id) => Output::Followed(Follow::new(to_files)),
            None => Output::None,
        };
        let output_files = if matches!(output, Output::None) {
            None
        } else {
            self.output_files(&id)?
        };
        if !finished {
            let ends_hold = self.run_job(&id).is_some_and(|job| job.ready_at.is_some())
                && (!matches!(output, Output::None)
                    || self.requests[&id].clients.iter().any(Client::takes_output));
            self.append(LedgerRecord::Attached {
                ts: self.time.wall,
                id: id.clone(),
                output: ends_hold,
                rejoin_ms,
            })?;
        }
        let request = self.requests.get_mut(&id).unwrap();
        request.rejoin_ms = rejoin_ms.or(request.rejoin_ms);
        if !finished {
            request.detached = None;
            if request.caller == Caller::Unseen {
                request.caller = Caller::Known;
            }
        }
        let (send, events) = mpsc::channel();
        let _ = send.send(Message::Response(accepted));
        if let Some(parent) = parent {
            let _ = send.send(Message::Response(Response::Applied {
                op: PARENT_JOB_OP.into(),
                detail: parent,
            }));
        }
        let client = self.add_client(&id, Some(send), output, output_files)?;
        if finished {
            self.deliver_result(&id)?;
        }
        Ok(Follower {
            client,
            events,
            files,
        })
    }

    /// Whether the request is a run that could start and waits only for a client.
    pub(crate) fn is_ready(&self, id: &RequestId) -> bool {
        self.run_job(id).is_some_and(|job| job.ready_at.is_some())
    }

    pub(crate) fn run_job(&self, id: &RequestId) -> Option<&Job> {
        self.jobs
            .values()
            .find(|job| job.spec.request == *id && job.spec.kind == JobKind::Run)
    }

    /// `None` until the run has started.
    fn output_files(&self, id: &RequestId) -> Result<Option<OutputFiles>, EngineError> {
        let log = self.run_job(id).and_then(|job| job.log.as_deref());
        Ok(log.map(OutputFiles::open).transpose()?)
    }

    fn add_client(
        &mut self,
        id: &RequestId,
        events: Option<Sender<Message>>,
        output: Output,
        files: Option<OutputFiles>,
    ) -> Result<u64, EngineError> {
        let request = self.requests.get_mut(id).unwrap();
        if matches!(output, Output::None)
            && let Some(client) = request.clients.iter_mut().find(|c| c.events.is_none())
        {
            client.events = events;
            return Ok(client.id);
        }
        self.last_client += 1;
        let mut client = Client {
            id: self.last_client,
            events,
            counted: true,
            output,
        };
        if let Some(files) = files
            && let Some(job) = self.run_job(id)
        {
            let run = RunOf {
                id,
                job: job.spec.id.as_str(),
            };
            client.start(run, files)?;
            if job.finished.is_some() {
                client.finish();
            }
        }
        let takes_output = client.takes_output();
        self.requests.get_mut(id).unwrap().clients.push(client);
        if takes_output
            && let Some(job) = self.jobs.values_mut().find(|job| job.spec.request == *id)
            && job.running.is_none()
            && job.ready_at.take().is_some()
        {
            self.scheduler
                .enqueue(job.spec.clone(), job.uses.clone(), job.enqueued_ms);
            let job_id = job.spec.id.clone();
            self.weigh_waiting(&job_id);
        }
        Ok(self.last_client)
    }

    /// Gives the output of a run that has just started to the clients that waited for it.
    pub(crate) fn start_clients(&mut self, id: &RequestId) {
        let Some(job) = self.run_job(id) else {
            return;
        };
        let (job, Some(log)) = (job.spec.id.clone(), job.log.clone()) else {
            return;
        };
        let request = self.requests.get_mut(id).unwrap();
        for client in request.clients.iter_mut().filter(|c| c.needs_files()) {
            let run = RunOf {
                id,
                job: job.as_str(),
            };
            let started = OutputFiles::open(&log).and_then(|files| client.start(run, files));
            if let Err(error) = started {
                eprintln!("airspace: warning: a client of {id} gets no output: {error}");
                client.output = Output::None;
            }
        }
    }

    /// Detaches every client of a request.
    pub fn detach(&mut self, id: RequestId) -> Result<(), EngineError> {
        self.refresh_time();
        let request = self.attached_mut(&id)?;
        if request.clients.is_empty()
            && (request.result.is_some() || (request.fail_fast && !request.fail_fast_pending))
        {
            return Ok(());
        }
        request.clients.clear();
        self.record_detached(id)
    }

    /// Takes one client away. The request is detached once the last one that counts has left.
    pub fn leave(&mut self, id: &RequestId, client: u64) -> Result<(), EngineError> {
        self.refresh_time();
        let request = self.attached_mut(id)?;
        let Some(index) = request.clients.iter().position(|c| c.id == client) else {
            return Ok(());
        };
        let left = request.clients.remove(index);
        if !left.counted || request.clients.iter().any(|client| client.counted) {
            return Ok(());
        }
        self.record_detached(id.clone())
    }

    /// Keeps sending events to a client whose leaving nobody will report, so that it cannot keep
    /// the request attached.
    pub fn stop_counting(&mut self, id: &RequestId, client: u64) {
        let clients = self
            .requests
            .get_mut(id)
            .map(|request| &mut request.clients);
        for found in clients.into_iter().flatten().filter(|c| c.id == client) {
            found.counted = false;
        }
    }

    fn attached_mut(&mut self, id: &RequestId) -> Result<&mut RequestState, EngineError> {
        self.requests
            .get_mut(id)
            .filter(|request| !request.expired)
            .ok_or_else(|| EngineError::UnknownId(id.clone()))
    }

    fn record_detached(&mut self, id: RequestId) -> Result<(), EngineError> {
        if self.requests[&id].result.is_some() {
            return Ok(());
        }
        let ts = self.time.wall;
        self.requests.get_mut(&id).unwrap().detached = Some(ts);
        self.append(LedgerRecord::Detached {
            ts,
            id,
            told_queued: false,
            ready: None,
        })
    }

    pub fn cancel_and_wait(
        &mut self,
        request: Request,
        caller: CallerKind,
    ) -> Result<Receiver<Message>, EngineError> {
        let (id, reply) = match request {
            Request::Cancel { ref id } => {
                let id = RequestId(id.clone());
                let Message::Response(reply) = self.control(Message::Request(request), caller)?
                else {
                    unreachable!()
                };
                (id, Some(reply))
            }
            Request::CancelSubmission {
                submission_token,
                fingerprint,
            } if caller == CallerKind::Local => {
                let id = self.submission_id(&submission_token, Some(&fingerprint))?;
                match self.cancel_as(&id, caller) {
                    Ok(()) | Err(EngineError::TooLate(_)) => {}
                    Err(error) => return Err(error),
                }
                (id, None)
            }
            _ => return Err(bad("expected a cancellation")),
        };
        let (send, receive) = mpsc::channel();
        if let Some(result) = &self.request(&id)?.result {
            let _ = send
                .send(reply.map_or_else(|| self.terminal_reply(&id, result), Message::Response));
        } else {
            let state = self.requests.get_mut(&id).unwrap();
            state.cancel_waiters.push((send, reply));
        }
        Ok(receive)
    }

    pub fn cancelling(&self, id: &RequestId) -> bool {
        self.requests.get(id).is_some_and(|request| {
            request.cancellation.is_some() && (request.result.is_none() || !self.hooks.is_empty())
        })
    }

    pub fn cancel(&mut self, id: impl std::borrow::Borrow<RequestId>) -> Result<(), EngineError> {
        self.cancel_as(id.borrow(), CallerKind::Local)
    }

    pub(crate) fn cancel_as(
        &mut self,
        id: &RequestId,
        caller: CallerKind,
    ) -> Result<(), EngineError> {
        self.refresh_time();
        self.check_active(id)?;
        self.poll_completed_jobs(id)?;
        self.check_active(id)?;
        self.cancel_request(id, StopReason::Cancelled)?;
        self.audit("cancel", id, caller)
    }

    pub(crate) fn check_active(&self, id: &RequestId) -> Result<&RequestState, EngineError> {
        let request = self
            .requests
            .get(id)
            .filter(|request| !request.expired)
            .ok_or_else(|| EngineError::UnknownId(id.clone()))?;
        if let Some(outcome) = request.outcome() {
            return Err(EngineError::TooLate(outcome));
        }
        Ok(request)
    }

    pub(crate) fn cancel_request(
        &mut self,
        id: &RequestId,
        reason: StopReason,
    ) -> Result<(), EngineError> {
        let request = self.requests.get_mut(id).unwrap();
        if request.cancellation.is_some() || request.deferred_verdict.is_some() {
            return Ok(());
        }
        atomic_write(
            &self
                .deps
                .state_dir
                .join("runs")
                .join(id.as_str())
                .join("cancel.json"),
            &airspace_store::record_bytes(&reason)?,
        )?;
        request.cancellation = Some(reason);
        if let Some(gate) = &mut request.gate {
            let gate_reason = if reason == StopReason::Deadline {
                CancelReason::Deadline
            } else {
                CancelReason::Cancelled
            };
            let followups = gate.run.cancel(gate_reason);
            if let Some(outcome) = followups.finished {
                return self.finish_gate(id, proto_outcome(outcome), outcome.exit_code());
            }
        }
        let ids: Vec<_> = self
            .jobs
            .values()
            .filter(|job| job.spec.request == *id && job.finished.is_none())
            .map(|job| job.spec.id.clone())
            .collect();
        for id in ids {
            self.stop_job(&id, reason)?;
        }
        Ok(())
    }

    pub(crate) fn expire_requests(&mut self) -> Result<(), EngineError> {
        let now = self.time.wall;
        let config = &self.deps.config.queue;
        let ready_hold = millis(config.ready_hold);
        let retention = millis(config.result_retention);
        let client_grace = millis(config.client_grace);
        let mut cancel = Vec::new();
        let mut unclaimed = Vec::new();
        for (id, request) in &mut self.requests {
            if let Some(finished) = request.finished {
                if request.clients.is_empty() && elapsed(finished, now) >= retention {
                    if let Some(result) = request.unclaimed_proposals() {
                        unclaimed.push((id.clone(), finished, result.clone()));
                    } else {
                        request.expired = true;
                    }
                }
            } else if request.deadline.is_some_and(|deadline| match deadline {
                Deadline::At(at) => at <= now,
                Deadline::Running(most) => request.time.ran_ms >= most,
            }) {
                cancel.push((id.clone(), StopReason::Deadline));
            } else if (request.started.is_none() || request.caller == Caller::Unseen)
                && request.detached.is_some_and(|since| {
                    elapsed(since, now) >= request.rejoin_ms.unwrap_or(client_grace)
                })
            {
                cancel.push((id.clone(), StopReason::Cancelled));
            }
        }
        unclaimed.sort_by_key(|(_, finished, _)| *finished);
        for (id, _, result) in unclaimed {
            let path = self.proposals_handled_path(&id);
            if !path.try_exists()? {
                self.store_proposals(&id, &result)?;
                atomic_write(&path, b"")?;
            }
            let request = self.requests.get_mut(&id).unwrap();
            request.mark_proposals_handled();
            request.expired = true;
        }
        for job in self.jobs.values() {
            if job.finished.is_none()
                && job
                    .ready_at
                    .is_some_and(|since| elapsed(since, now) >= ready_hold)
            {
                cancel.push((job.spec.request.clone(), StopReason::NotAttached));
            }
        }
        for (id, reason) in cancel {
            if self.requests[&id].result.is_none() {
                self.cancel_request(&id, reason)?;
            }
        }
        let active = &self.requests;
        self.jobs
            .retain(|_, job| !active[&job.spec.request].expired);
        for request in self.requests.values_mut().filter(|r| r.expired) {
            request.gate = None;
        }
        Ok(())
    }

    pub(crate) fn emit(&self, id: &RequestId, event: Response) {
        let message = Message::Response(event);
        for client in &self.requests[id].clients {
            client.send(message.clone());
        }
    }

    pub(crate) fn send_fail_fast(&mut self) {
        let queued: Vec<_> = self
            .requests
            .iter()
            .filter(|(_, request)| request.fail_fast_pending && request.result.is_none())
            .map(|(id, _)| id.clone())
            .collect();
        for id in queued {
            // Nobody is there yet to be told.
            if self.requests[&id].caller == Caller::Unseen {
                continue;
            }
            if self.requests[&id].started.is_some()
                || self
                    .jobs
                    .values()
                    .any(|job| job.spec.request == id && job.reservation.is_some())
            {
                self.requests.get_mut(&id).unwrap().fail_fast_pending = false;
                continue;
            }
            if !self
                .jobs
                .values()
                .any(|job| job.spec.request == id && job.wait.is_some())
            {
                continue;
            }
            // Recorded first, so that no restart takes the caller for one that may come back.
            let told = self.append(LedgerRecord::Detached {
                ts: self.time.wall,
                id: id.clone(),
                told_queued: true,
                ready: None,
            });
            if let Err(error) = told {
                eprintln!("airspace: warning: {id} is not told yet that it is queued: {error}");
                continue;
            }
            let reply = self.queued_reply(&id);
            self.emit(&id, reply.clone());
            let request = self.requests.get_mut(&id).unwrap();
            request.caller = Caller::ToldQueued;
            request.queued_reply = Some(reply);
            request.fail_fast_pending = false;
            request.clients.clear();
        }
    }

    fn queued_reply(&self, id: &RequestId) -> Response {
        terminal(&if self.requests[id].gate.is_some() {
            RequestResult::Gate(self.gate_result(id, Outcome::Queued, 75))
        } else {
            RequestResult::Run(self.run_result(id, Outcome::Queued, 75, 0, 0))
        })
    }

    /// For a request that an earlier daemon left unfinished: who may still come back for it.
    pub(crate) fn await_client(&mut self, id: &RequestId) {
        let told = self.requests[id].caller == Caller::ToldQueued;
        let reply = told.then(|| self.queued_reply(id));
        let request = self.requests.get_mut(id).unwrap();
        if request.lost_inputs().is_some() || request.started.is_some() {
            request.fail_fast_pending = false;
        }
        if reply.is_some() {
            request.queued_reply = reply;
            return;
        }
        request.detached = Some(self.time.wall);
        // A run that had started is not resumed: it goes on by itself, as after any client's leaving.
        let runs_already = request.gate.is_none() && request.started.is_some();
        if matches!(request.inputs, Inputs::Restored) && !runs_already {
            request.caller = Caller::Unseen;
        }
    }

    pub(crate) fn on_shard_result(
        &mut self,
        id: &RequestId,
        shard: ShardId,
        outcome: ShardOutcome,
    ) -> Result<(), EngineError> {
        let gate = self.requests.get_mut(id).unwrap().gate.as_mut().unwrap();
        let followups = gate.run.on_shard_finished(shard, outcome);
        self.keep_proposals(id)?;
        if let Some(outcome) = followups.finished {
            self.advance_gate(id, outcome)?;
        } else if !self.replaying {
            self.dispatch_shards(id)?;
        }
        Ok(())
    }

    pub(crate) fn advance_gate(
        &mut self,
        id: &RequestId,
        outcome: airspace_gate::Outcome,
    ) -> Result<(), EngineError> {
        let request = self.requests.get_mut(id).unwrap();
        let gate = request.gate.as_mut().unwrap();
        if matches!(request.inputs, Inputs::Lost(_))
            && gate.prove.is_some()
            && gate
                .run
                .result()
                .resource_interruptions
                .iter()
                .any(|i| i.kind == "environment")
        {
            if self.replaying {
                return Ok(());
            }
            return self.finish_gate(id, Outcome::ResourceInterrupted, 71);
        }
        if let Some(prove) = &mut gate.prove
            && !matches!(
                outcome,
                airspace_gate::Outcome::Cancelled | airspace_gate::Outcome::Deadline
            )
        {
            if outcome != airspace_gate::Outcome::Passed
                && prove.failed.last() != Some(&gate.plan.seed)
            {
                prove.failed.push(gate.plan.seed);
            }
            if let Some(plan) = prove.plans.get(prove.index + 1).cloned() {
                prove.index += 1;
                let submitted = request.submitted;
                let max_requeues = gate.max_requeues;
                let run = self.gate_run(&plan, id, submitted, max_requeues);
                let gate = self.requests.get_mut(id).unwrap().gate.as_mut().unwrap();
                gate.plan = plan;
                gate.run = run;
                gate.attempts.clear();
                if !self.replaying {
                    return self.dispatch_shards(id);
                }
                return Ok(());
            }
            let passed = prove.failed.is_empty();
            if self.replaying {
                return Ok(());
            }
            self.apply_prove(id)?;
            return self.finish_gate(
                id,
                if passed {
                    Outcome::Passed
                } else {
                    Outcome::Failed
                },
                i32::from(!passed),
            );
        }
        if self.replaying {
            return Ok(());
        }
        self.finish_gate(id, proto_outcome(outcome), outcome.exit_code())
    }

    pub(crate) fn finish_gate(
        &mut self,
        id: &RequestId,
        outcome: Outcome,
        code: i32,
    ) -> Result<(), EngineError> {
        let request = self.requests.get_mut(id).unwrap();
        if request.pending_reports > 0 {
            // The verdict is final, but the next submission needs the times before the client returns.
            request.deferred_verdict = Some((outcome, code));
            return Ok(());
        }
        let mut result = self.gate_result(id, outcome, code);
        self.add_time_notes(id, &mut result);
        self.record_gate_use(id);
        if !self.requests[id].writes_serial() {
            self.store_proposals(id, &result)?;
        }
        self.finish_request(id, RequestResult::Gate(result))
    }

    fn add_time_notes(&self, id: &RequestId, result: &mut GateResult) {
        let request = &self.requests[id];
        for job in request.gate.iter().flat_map(|gate| gate.attempts.values()) {
            let Some(job) = self.jobs.get(job) else {
                continue;
            };
            let note = job
                .finished
                .as_ref()
                .and_then(|end| end.profile_note.clone());
            if let (Some(shard), Some(detail)) = (&job.shard, note) {
                result.resource_interruptions.push(ResourceInterruption {
                    step: shard.step.clone(),
                    shard: shard.shard,
                    kind: "profile".into(),
                    detail,
                });
            }
        }
        if let (Outcome::Deadline, Some(Deadline::Running(most))) =
            (result.outcome, request.deadline)
        {
            // A daemon that ended after the cancel leaves a record from before the deadline.
            let ran = request.time.ran_ms.max(most);
            result.resource_interruptions.push(ResourceInterruption {
                step: String::new(),
                shard: 0,
                kind: "deadline".into(),
                detail: format!(
                    "ran {} of the {} allowed; waited {}",
                    spell(ran),
                    spell(most),
                    spell(request.time.waited_ms)
                ),
            });
        }
    }

    pub(crate) fn finish_request(
        &mut self,
        id: &RequestId,
        result: RequestResult,
    ) -> Result<(), EngineError> {
        self.append(LedgerRecord::RequestFinished {
            ts: self.time.wall,
            result: result.clone(),
        })?;
        self.mark_finished(id, result);
        self.remove_gate_folder(id);
        self.deliver_result(id)
    }

    fn mark_finished(&mut self, id: &RequestId, result: RequestResult) {
        let waiters = std::mem::take(&mut self.requests.get_mut(id).unwrap().cancel_waiters);
        let terminal = waiters
            .iter()
            .any(|(_, reply)| reply.is_none())
            .then(|| self.terminal_reply(id, &result));
        for (sender, reply) in waiters {
            let _ = sender.send(reply.map_or_else(|| terminal.clone().unwrap(), Message::Response));
        }
        let request = self.requests.get_mut(id).unwrap();
        request.queued_reply = None;
        request.result = Some(result);
        request.finished = Some(self.time.wall);
        self.controls.gate_limits.remove(id);
    }

    /// Answers every client that has all the output of a finished request.
    pub(crate) fn deliver_result(&mut self, id: &RequestId) -> Result<(), EngineError> {
        let request = self.requests.get_mut(id).unwrap();
        let Some(result) = request.result.clone() else {
            return Ok(());
        };
        let (served, unserved): (Vec<_>, Vec<_>) = std::mem::take(&mut request.clients)
            .into_iter()
            .partition(Client::drained);
        request.clients = unserved;
        if served.is_empty() {
            return Ok(());
        }
        let claim = request.unclaimed_proposals().is_some();
        let event = self.terminal_reply(id, &result);
        let claim = claim && matches!(event, Message::Response(Response::GateFinished { .. }));
        let lost = served
            .iter()
            .any(Client::follows)
            .then(|| self.lost_output(id));
        let mut claimed = false;
        for client in served {
            if let Some(lost) = lost.clone().flatten().filter(|_| client.follows()) {
                client.send(Message::Response(lost));
            }
            claimed |= client.send(event.clone());
        }
        if claim && claimed {
            self.mark_proposals_handled(id)?;
        }
        Ok(())
    }

    /// The reply for a finished run whose exit record says that some output was not stored.
    fn lost_output(&self, id: &RequestId) -> Option<Response> {
        let job = self.run_job(id)?.spec.id.to_string();
        let exit = self.run_dir(id).join(format!("{job}.exit.json"));
        let exit = self.deps.spawner.read_exit(&exit).ok()??;
        exit.output_lost.then(|| Response::OutputLost {
            id: id.to_string(),
            job,
        })
    }

    fn proposals_handled_path(&self, id: &RequestId) -> PathBuf {
        self.deps
            .state_dir
            .join("runs")
            .join(id.as_str())
            .join("serial-proposals-handled")
    }

    fn mark_proposals_handled(&mut self, id: &RequestId) -> Result<(), EngineError> {
        atomic_write(&self.proposals_handled_path(id), b"")?;
        self.requests.get_mut(id).unwrap().mark_proposals_handled();
        Ok(())
    }

    pub(crate) fn run_result(
        &self,
        id: &RequestId,
        outcome: Outcome,
        exit_code: i32,
        wall_ms: u64,
        peak_bytes: u64,
    ) -> RunResult {
        RunResult {
            reason: None,
            proto: airspace_proto::PROTOCOL,
            id: id.to_string(),
            outcome,
            exit_code,
            waited_ms: self.requests[id].wait_ms,
            wall_ms,
            peak_bytes,
            used: read_use(&request_use_path(&self.run_dir(id))),
        }
    }
}

fn resource_uses(
    resources: &BTreeMap<String, ResourceDecl>,
    shard: &ShardSpec,
) -> Vec<ResourceUse> {
    shard
        .uses
        .iter()
        .filter_map(|name| {
            let kind = match resources.get(name)? {
                ResourceDecl::Capacity { limit } => ResourceKind::Capacity(*limit),
                ResourceDecl::Hooked { pool, .. } => ResourceKind::Pool(*pool),
                ResourceDecl::Ports { count } => ResourceKind::Ports(*count),
            };
            let exact_base = match &shard.ports {
                PortLease::Any => None,
                PortLease::Exact(map) => map.get(name).copied(),
            };
            Some(ResourceUse {
                name: name.clone(),
                kind,
                exact_base,
            })
        })
        .collect()
}

fn rejoin_ms(options: &RequestOptions) -> Result<Option<u64>, EngineError> {
    if options.rejoin_ms.is_some_and(|ms| ms > MAX_REJOIN_MS) {
        return Err(bad(format!("rejoin_ms is at most {MAX_REJOIN_MS}")));
    }
    Ok(options.rejoin_ms)
}

fn most_threads(config: &MachineConfig, host_threads: u32) -> u32 {
    config
        .profiles
        .values()
        .map(|profile| thread_ceiling(profile, host_threads, config.cpu.headroom_threads))
        .max()
        .unwrap_or_default()
}

fn port_block(base: u16, count: u16) -> Range<u32> {
    let start = u32::from(base);
    start..start + u32::from(count)
}

pub(crate) fn bad(detail: impl Into<String>) -> EngineError {
    EngineError::BadRequest(detail.into())
}

fn plan_error(error: airspace_gate::PlanError) -> EngineError {
    match error {
        airspace_gate::PlanError::Units(error) => error.into(),
        other => bad(other.to_string()),
    }
}

pub struct GateLint {
    repo: PathBuf,
    base: String,
    findings: Vec<LintFinding>,
}

impl GateLint {
    pub fn scan(repo: &Path, base: &str) -> Result<Self, EngineError> {
        if !repo.is_absolute() {
            return Err(bad("repository must be an absolute path"));
        }
        Ok(Self {
            repo: repo.to_owned(),
            base: base.to_owned(),
            findings: lint_changed(repo, base, true)?,
        })
    }
}

fn lint_changed(repo: &Path, base: &str, in_daemon: bool) -> Result<Vec<LintFinding>, EngineError> {
    let mut paths = Vec::new();
    for args in [
        &[
            "diff",
            "--name-only",
            "--diff-filter=ACMR",
            "-z",
            "--end-of-options",
            base,
            "--",
        ][..],
        &["ls-files", "--others", "--exclude-standard", "-z"],
    ] {
        let mut command = Command::new("git");
        command.args(args).current_dir(repo);
        if in_daemon {
            airspace_host::prepare_helper(&mut command);
        }
        let output = command.output()?;
        if !output.status.success() {
            return Err(bad(String::from_utf8_lossy(&output.stderr).trim()));
        }
        paths.extend(output.stdout);
    }
    let mut findings = Vec::new();
    for path in paths
        .split(|byte| *byte == 0)
        .map(|bytes| Path::new(OsStr::from_bytes(bytes)))
        .filter(|path| airspace_lint::is_test_file(path))
    {
        if !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(EngineError::LintUnknown);
        }
        let text = read_lint_input(&repo.join(path)).map_err(|_| EngineError::LintUnknown)?;
        findings.extend(airspace_lint::lint_file(path, &text, &[]));
    }
    Ok(findings)
}

fn read_lint_input(path: &Path) -> std::io::Result<String> {
    let mut file = open_regular(&fs::symlink_metadata(path)?, |flags| {
        rustix::fs::open(path, flags, Mode::empty())
    })?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

pub(crate) fn open_regular(
    before: &fs::Metadata,
    open: impl FnOnce(OFlags) -> rustix::io::Result<std::os::fd::OwnedFd>,
) -> std::io::Result<fs::File> {
    if !before.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    // The path can be replaced by a symlink or FIFO between lstat and open.
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = fs::File::from(open(flags)?);
    let opened = file.metadata()?;
    if !opened.is_file() || (before.dev(), before.ino()) != (opened.dev(), opened.ino()) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

#[cfg(test)]
#[path = "../tests/sim_support.rs"]
pub(crate) mod sim_support;

#[cfg(test)]
mod step_limits {
    use super::sim_support;
    use crate::{Engine, EngineDeps, EngineError};
    use airspace_host::fake::{FakeCgroups, FakeSpawner, fake_holder_id};
    use airspace_host::{
        CgroupLeaf, CgroupSupport, CgroupUsage, Cgroups, Controllers, ExitRecord, GroupLimits,
        HeldRequest, HeldShim, HolderId, HolderState, HostError, LeafId, LeafSettings,
        MemoryLimits, Signal, SpawnRequest, Spawned, Spawner,
    };
    use airspace_model::RequestId;
    use airspace_proto::{
        Amount, AskedLimits, GateResult, Guard, Message, Outcome, Request, RequestOptions,
        ResourceInterruption, Response, UseSummary,
    };
    use sim_support::{GIB, KeptInputs, Sim, control, outcome};
    use std::collections::{BTreeMap, BTreeSet};
    use std::os::fd::OwnedFd;
    use std::path::Path;
    use std::sync::{Arc, Mutex, mpsc::Receiver};

    const MIB: u64 = 1 << 20;
    const DELEGATED: CgroupSupport = CgroupSupport {
        controllers: Controllers {
            cpu: true,
            memory: true,
            pids: true,
        },
        can_create_child: true,
    };
    const FREE: &str = "[cpu]\nwindow = '1ms'\nstart_charge = '0s'\nheadroom_threads = 0\n\
                    [enforcement]\nconflicts = []\n";
    const TOGETHER: &str = "[cpu]\nwindow = '1ms'\nstart_charge = '0s'\nheadroom_threads = 0\n\
                        [memory]\nmode = 'shadow'\n[enforcement]\nconflicts = []\n";
    const CHARGED: &str = "[cpu]\nwindow = '1ms'\nstart_charge = '4s'\nheadroom_threads = 0\n\
                       [memory]\nmode = 'shadow'\n[enforcement]\nconflicts = []\n";

    const OWN_LIMIT_KILL: (u64, u64) = (1, 1);
    const OUTSIDE_KILL: (u64, u64) = (0, 1);

    fn sim(config: &str) -> Sim {
        Sim::new(config, Some(DELEGATED))
    }

    fn groups(sim: &Sim) -> &FakeCgroups {
        sim.groups.as_ref().unwrap()
    }

    fn declare(sim: &Sim, steps: &[(&str, &str)]) {
        use std::fmt::Write as _;
        let mut text = String::from("version = 1\n");
        let mut names = Vec::new();
        for (name, lines) in steps {
            write!(text, "[steps.{name}]\nrun = '{name}'\n{lines}\n").unwrap();
            names.push(format!("'{name}'"));
        }
        write!(text, "[gates]\ndefault = [{}]\n", names.join(", ")).unwrap();
        sim.declaration(&text);
    }

    fn limits(cpu: Option<f64>, memory: Option<u64>) -> RequestOptions {
        #[expect(clippy::cast_precision_loss, reason = "round sizes")]
        let memory = memory.map(|bytes| Amount::Exact(bytes as f64));
        RequestOptions {
            limits: Some(AskedLimits {
                cpu: cpu.map(Amount::Exact),
                memory,
            }),
            ..RequestOptions::default()
        }
    }

    fn submit(
        sim: &Sim,
        engine: &mut Engine,
        options: &RequestOptions,
    ) -> (RequestId, Receiver<Message>) {
        let id = engine
            .submit_gate_with(sim.gate(Guard::Off), options)
            .unwrap();
        let events = engine.attach(id.clone(), None).unwrap();
        (id, events)
    }

    fn submit_run(
        sim: &Sim,
        engine: &mut Engine,
        threads: (u32, u32),
        mem: Option<u64>,
        options: &RequestOptions,
    ) -> Result<RequestId, EngineError> {
        let mut request = sim.run(threads.0, threads.1, false, true);
        let Request::SubmitRun { mem_bytes, .. } = &mut request else {
            unreachable!()
        };
        *mem_bytes = mem;
        engine.submit_run_with(request, options, Some(sim.stdio()))
    }

    fn group_limits(cpus: Option<f64>, memory: Option<u64>, weight: Option<u32>) -> GroupLimits {
        GroupLimits {
            cpus,
            memory: memory.map(|max_bytes| MemoryLimits {
                max_bytes,
                swap_max_bytes: 0,
            }),
            weight,
        }
    }

    type Seen = (BTreeMap<String, GroupLimits>, BTreeMap<String, GroupLimits>);

    struct AtSpawn {
        spawner: Arc<FakeSpawner>,
        groups: Arc<FakeCgroups>,
        seen: Mutex<Vec<Seen>>,
    }

    impl AtSpawn {
        fn new(sim: &Sim) -> Arc<Self> {
            Arc::new(Self {
                spawner: sim.spawner.clone(),
                groups: sim.groups.clone().unwrap(),
                seen: Mutex::default(),
            })
        }

        fn look(&self) {
            let now = (self.groups.leaf_limits(), self.groups.request_limits());
            self.seen.lock().unwrap().push(now);
        }

        fn only(&self) -> (Vec<GroupLimits>, Vec<GroupLimits>) {
            let seen = self.seen.lock().unwrap();
            assert_eq!(seen.len(), 1, "one command was started");
            let (leaves, requests) = seen[0].clone();
            (
                leaves.into_values().collect(),
                requests.into_values().collect(),
            )
        }
    }

    impl Spawner for AtSpawn {
        fn spawn(&self, request: SpawnRequest) -> Result<Spawned, HostError> {
            self.look();
            self.spawner.spawn(request)
        }

        fn hold(&self, request: HeldRequest) -> Result<HeldShim, HostError> {
            self.look();
            self.spawner.hold(request)
        }

        fn hold_run(&self, request: HeldRequest, argv: &[String]) -> Result<HeldShim, HostError> {
            self.look();
            self.spawner.hold_run(request, argv)
        }

        fn signal_session(&self, sid: u32, signal: Signal) -> Result<usize, HostError> {
            self.spawner.signal_session(sid, signal)
        }

        fn read_exit(&self, exit_file: &Path) -> Result<Option<ExitRecord>, HostError> {
            self.spawner.read_exit(exit_file)
        }
    }

    #[test]
    fn what_a_step_states_is_on_its_group_before_its_command_starts() {
        for (lines, leaf) in [
            (
                "limit = { cpu = 4, memory = '2GiB' }",
                Some(group_limits(Some(4.0), Some(2 * GIB), None)),
            ),
            (
                "request = { cpu = 0.5 }\nlimit = { cpu = 1.5 }",
                Some(group_limits(Some(1.5), None, Some(50))),
            ),
            (
                "request = { cpu = 2, memory = '400MiB' }",
                Some(group_limits(None, None, Some(200))),
            ),
            (
                "request = { cpu = 0.001 }",
                Some(group_limits(None, None, Some(1))),
            ),
            (
                "mem = '1GiB'\nlimit = { memory = '1GiB' }",
                Some(group_limits(None, Some(GIB), None)),
            ),
            ("request = { memory = '400MiB' }", None),
            ("", None),
        ] {
            let sim = sim(FREE);
            declare(&sim, &[("unit", lines)]);
            let at_spawn = AtSpawn::new(&sim);
            let mut engine = sim.open_with_spawner(at_spawn.clone()).unwrap();
            submit(&sim, &mut engine, &RequestOptions::default());
            sim.tick(&mut engine, 1);
            let expected = (leaf.into_iter().collect::<Vec<_>>(), Vec::new());
            assert_eq!(at_spawn.only(), expected, "{lines}");
        }
    }

    fn granted(engine: &Engine) -> BTreeMap<String, u32> {
        let running = engine.status().running.into_iter();
        running
            .map(|entry| (entry.step.unwrap(), entry.threads))
            .collect()
    }

    fn by_step(expected: &[(&str, u32)]) -> BTreeMap<String, u32> {
        expected
            .iter()
            .map(|(step, threads)| ((*step).to_owned(), *threads))
            .collect()
    }

    #[test]
    fn a_cpu_limit_caps_the_threads_that_all_jobs_of_a_gate_are_granted_together() {
        let sim = sim(TOGETHER);
        declare(
            &sim,
            &[
                ("a", "threads = 3"),
                ("b", "threads = '1..8'"),
                ("c", "threads = 2"),
            ],
        );
        let mut engine = sim.open();
        let (id, _events) = submit(&sim, &mut engine, &limits(Some(4.9), None));
        for _ in 0..5 {
            sim.tick(&mut engine, 1);
        }
        assert_eq!(granted(&engine), by_step(&[("a", 3), ("b", 1)]));
        let status = engine.status();
        let waiting: Vec<_> = status
            .queued
            .iter()
            .map(|wait| (wait.step.as_deref(), wait.reason.as_str(), &*wait.detail))
            .collect();
        assert_eq!(
            waiting,
            [(
                Some("c"),
                "gate_limit",
                "the request allows 4.9 CPUs, 4 granted"
            )]
        );
        assert_eq!(status.gates[0].id, id.to_string());
        assert_eq!(status.gates[0].limit, None, "`aspc limit` set none");

        sim.finish(sim.spawner.spawns()[0].pid, 0);
        for _ in 0..3 {
            sim.tick(&mut engine, 1);
        }
        assert_eq!(granted(&engine), by_step(&[("b", 1), ("c", 2)]));
    }

    fn refusal(result: Result<RequestId, EngineError>) -> String {
        match result {
            Err(EngineError::BadRequest(message)) => message,
            other => panic!("expected bad_request, got {other:?}"),
        }
    }

    #[test]
    fn a_limit_that_can_never_be_set_is_refused_with_the_cause() {
        let without_memory = CgroupSupport {
            controllers: Controllers {
                memory: false,
                ..DELEGATED.controllers
            },
            ..DELEGATED
        };
        let advisory = "[enforcement]\nmode = 'advisory'\n";
        let on = Some(DELEGATED);
        for (config, support, holder, in_process, cause) in [
            (advisory, on, None, false, "configured advisory"),
            (
                FREE,
                Some(without_memory),
                None,
                false,
                "missing cgroup controllers: memory",
            ),
            (FREE, None, None, false, "no delegated cgroup subtree"),
            (FREE, on, None, true, "in-process engine"),
            (FREE, on, Some(HolderState::Absent), false, "Absent"),
        ] {
            for (name, step, asked) in [
                ("CPU", "limit = { cpu = 2 }", RequestOptions::default()),
                (
                    "memory",
                    "limit = { memory = '1GiB' }",
                    RequestOptions::default(),
                ),
                ("CPU", "", limits(Some(2.0), None)),
                ("memory", "", limits(None, Some(GIB))),
            ] {
                let sim = Sim::new(config, support);
                if let Some(holder) = holder.clone() {
                    groups(&sim).set_holder(holder);
                }
                declare(&sim, &[("unit", step)]);
                let mut engine = Engine::open(EngineDeps {
                    in_process,
                    ..sim.deps()
                })
                .unwrap();
                let check = |message: &str| {
                    let start = format!("this machine cannot enforce a {name} limit: ");
                    assert!(
                        message
                            .strip_prefix(&start)
                            .is_some_and(|rest| rest.contains(cause)),
                        "{cause}: {message}"
                    );
                };
                check(&refusal(
                    engine.submit_gate_with(sim.gate(Guard::Off), &asked),
                ));
                if asked.limits.is_some() {
                    let run = submit_run(&sim, &mut engine, (1, 1), None, &asked);
                    check(&refusal(run));
                }
                assert_eq!(engine.status().queued.len(), 0);
                declare(&sim, &[("unit", "request = { cpu = 1, memory = '1GiB' }")]);
                engine.submit_gate(sim.gate(Guard::Off)).unwrap();
            }
        }
    }

    struct Refusing {
        groups: Arc<FakeCgroups>,
        requests: Mutex<usize>,
        leaves: Mutex<usize>,
    }

    impl Refusing {
        fn take(left: &Mutex<usize>) -> Result<(), HostError> {
            let mut left = left.lock().unwrap();
            if *left == 0 {
                return Ok(());
            }
            *left -= 1;
            Err(HostError::InvalidRequest("read back \"max\"".into()))
        }
    }

    impl Cgroups for Refusing {
        fn support(&self) -> Result<CgroupSupport, HostError> {
            self.groups.support()
        }

        fn prepare(&self) -> Result<(), HostError> {
            self.groups.prepare()
        }

        fn create_leaf(
            &self,
            leaf: &LeafId,
            settings: &LeafSettings,
        ) -> Result<CgroupLeaf, HostError> {
            self.groups.create_leaf(leaf, settings)
        }

        fn usage(&self, name: &str) -> Result<CgroupUsage, HostError> {
            self.groups.usage(name)
        }

        fn kill(&self, name: &str) -> Result<(), HostError> {
            self.groups.kill(name)
        }

        fn remove(&self, name: &str) -> Result<(), HostError> {
            self.groups.remove(name)
        }

        fn holder(&self) -> HolderState {
            self.groups.holder()
        }

        fn refresh(&self) {
            self.groups.refresh();
        }

        fn start_holder(&self) {
            self.groups.start_holder();
        }

        fn populated(&self) -> Option<bool> {
            self.groups.populated()
        }

        fn leaf_populated(&self, name: &str) -> Option<bool> {
            self.groups.leaf_populated(name)
        }

        fn adopt(&self, name: &str, group: &HolderId) -> bool {
            self.groups.adopt(name, group)
        }

        fn sweep(&self, keep: &BTreeSet<String>) -> Result<Vec<String>, HostError> {
            self.groups.sweep(keep)
        }

        fn shim_procs(&self) -> Option<Arc<OwnedFd>> {
            self.groups.shim_procs()
        }

        fn leftovers(&self) -> Vec<(u32, String)> {
            self.groups.leftovers()
        }

        fn unit_limits(&self) -> Vec<(String, String)> {
            self.groups.unit_limits()
        }

        fn limit_jobs(&self, cpus: Option<f64>) -> Result<(), HostError> {
            self.groups.limit_jobs(cpus)
        }

        fn limit_request(&self, request: &str, limits: &GroupLimits) -> Result<(), HostError> {
            Self::take(&self.requests)?;
            self.groups.limit_request(request, limits)
        }

        fn limit_leaf(&self, name: &str, limits: &GroupLimits) -> Result<(), HostError> {
            Self::take(&self.leaves)?;
            self.groups.limit_leaf(name, limits)
        }

        fn prefer_for_oom(&self, name: &str, adj: i32) -> Result<(), HostError> {
            self.groups.prefer_for_oom(name, adj)
        }
    }

    fn open_refusing(sim: &Sim, requests: usize, leaves: usize) -> Engine {
        let refusing = Refusing {
            groups: sim.groups.clone().unwrap(),
            requests: Mutex::new(requests),
            leaves: Mutex::new(leaves),
        };
        Engine::open(EngineDeps {
            cgroups: Some(Arc::new(refusing)),
            ..sim.deps()
        })
        .unwrap()
    }

    #[test]
    fn a_command_whose_limit_was_not_taken_is_not_started_until_it_is() {
        const HOOKED: &str = "version = 1\n[resources.db]\nsetup = 'make {name}'\n[steps.unit]\n\
                          run = 'unit'\nuses = ['db']\n[gates]\ndefault = ['unit']\n";
        let its = "it could not enter its group and is tried again: its limits could not be set: ";
        let shared = "it could not enter its group and is tried again: the limits of its request \
                  could not be set: ";
        let step = "version = 1\n[steps.unit]\nrun = 'unit'\nlimit = { memory = '1GiB' }\n\
                [gates]\ndefault = ['unit']\n";
        let plain = "version = 1\n[steps.unit]\nrun = 'unit'\n[gates]\ndefault = ['unit']\n";
        let own = RequestOptions::default();
        for (text, asked, fails, why, first) in [
            (step, own, (0, 2), its, "unit"),
            (plain, limits(Some(2.0), None), (2, 0), shared, "unit"),
            (HOOKED, limits(Some(2.0), None), (2, 0), shared, "make"),
        ] {
            let sim = sim(FREE);
            sim.declaration(text);
            let mut engine = open_refusing(&sim, fails.0, fails.1);
            submit(&sim, &mut engine, &asked);
            sim.tick(&mut engine, 1);
            for wait in [100, 200] {
                assert_eq!(sim.spawner.spawns(), [], "{why}");
                assert!(groups(&sim).leaves().is_empty(), "nothing is left behind");
                let status = engine.status();
                assert_eq!(
                    status.queued[0].detail,
                    format!("{why}read back \"max\""),
                    "{first}"
                );
                sim.tick(&mut engine, wait);
            }
            let commands: Vec<_> = sim.spawner.spawns();
            assert_eq!(commands.len(), 1, "{why}");
            assert!(commands[0].command.starts_with(first));
            assert!(commands[0].cgroup_procs.is_some());
        }
    }

    fn rewrite(path: &Path, change: impl FnOnce(String) -> String) {
        let text = std::fs::read_to_string(path).unwrap();
        std::fs::write(path, change(text)).unwrap();
    }

    #[test]
    fn a_daemon_that_died_between_the_limit_and_the_start_starts_the_command_with_the_limit() {
        let sim = sim(FREE);
        declare(&sim, &[("unit", "limit = { cpu = 1, memory = '1GiB' }")]);
        let inputs = Arc::new(KeptInputs::default());
        let mut engine = sim.open_keeping(&inputs);
        let (id, _events) = submit(&sim, &mut engine, &limits(Some(2.0), None));
        sim.tick(&mut engine, 1);
        let (pid, leaf) = process(&sim, 0);
        drop(engine);
        // The start is the last thing recorded; without it the command never ran.
        rewrite(&sim.state.join("ledger.jsonl"), |text| {
            let kept = text
                .lines()
                .take_while(|line| !line.contains("job_started"));
            kept.flat_map(|line| [line, "\n"]).collect()
        });
        sim.host.set_start_token(pid, None);
        groups(&sim).set_leaf_populated(&leaf, Some(false));
        groups(&sim).remove(&leaf).unwrap();
        let mut engine = sim.open_keeping(&inputs);
        for _ in 0..3 {
            sim.tick(&mut engine, 100);
        }
        let spawns = sim.spawner.spawns();
        assert_eq!(spawns.len(), 2);
        assert_eq!(groups(&sim).leaves().len(), 1);
        assert_eq!(
            groups(&sim).leaf_limits()[&leaf],
            group_limits(Some(1.0), Some(GIB), None)
        );
        assert_eq!(
            groups(&sim).request_limits(),
            BTreeMap::from([(id.to_string(), group_limits(Some(2.0), None, None))])
        );
    }

    #[test]
    fn a_repeated_submission_with_other_limits_is_a_conflict() {
        let sim = sim(FREE);
        declare(&sim, &[("unit", "")]);
        let mut engine = sim.open();
        let mut request = sim.gate(Guard::Off);
        let Request::SubmitGate {
            submission_token, ..
        } = &mut request
        else {
            unreachable!()
        };
        *submission_token = Some("t-1".into());
        let mut again =
            |options: &RequestOptions| engine.submit_gate_with(request.clone(), options);
        let id = again(&RequestOptions::default()).unwrap();
        let with_env = RequestOptions {
            caller_env: BTreeMap::from([("HOME".into(), "/home/u".into())]),
            ..RequestOptions::default()
        };
        assert_eq!(again(&with_env).unwrap(), id, "limits did not change");
        for cpu in [2.0, 4.0] {
            assert!(matches!(
                again(&limits(Some(cpu), None)),
                Err(EngineError::SubmissionConflict)
            ));
        }
    }
    #[test]
    fn an_older_plan_without_limits_keeps_its_original_resources() {
        let sim = sim(FREE);
        declare(&sim, &[("unit", "mem = '400MiB'")]);
        let inputs = Arc::new(KeptInputs::default());
        let mut engine = sim.open_keeping(&inputs);
        let (id, _events) = submit(&sim, &mut engine, &RequestOptions::default());
        drop(engine);
        assert!(
            !sim.state
                .join("runs")
                .join(id.as_str())
                .join("limits.json")
                .exists()
        );
        declare(&sim, &[("unit", "limit = { cpu = 1 }")]);
        let mut engine = sim.open_keeping(&inputs);
        let events = engine.attach(id, None).unwrap();
        sim.tick(&mut engine, 1);
        assert_eq!(groups(&sim).leaf_limits(), BTreeMap::new());
        sim.finish(sim.spawner.spawns()[0].pid, 0);
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events), (Outcome::Passed, 0));
    }

    #[test]
    fn a_gate_cannot_raise_the_limits_of_its_parent_run() {
        let sim = sim(TOGETHER);
        declare(&sim, &[("unit", "threads = '1..6'")]);
        let mut engine = sim.open();
        let parent = submit_run(
            &sim,
            &mut engine,
            (1, 1),
            None,
            &limits(Some(2.0), Some(GIB)),
        )
        .unwrap();
        sim.tick(&mut engine, 1);
        let job = engine
            .status()
            .running
            .into_iter()
            .find(|entry| entry.id == parent.as_str())
            .unwrap()
            .job;
        let mut options = limits(Some(6.0), Some(2 * GIB));
        options.parent_job = Some(job);
        let (id, _events) = submit(&sim, &mut engine, &options);
        sim.tick(&mut engine, 1);
        assert_eq!(
            groups(&sim).request_limits()[id.as_str()],
            group_limits(Some(2.0), Some(GIB), None)
        );
        assert_eq!(
            engine
                .status()
                .running
                .iter()
                .find(|entry| entry.id == id.as_str())
                .unwrap()
                .threads,
            2
        );
    }

    fn process(sim: &Sim, index: usize) -> (u32, String) {
        let spawn = sim.spawner.spawns().swap_remove(index);
        let leaf = groups(sim).leaf_of(&spawn.cgroup_procs.unwrap()).unwrap();
        (spawn.pid, leaf)
    }

    fn kill(sim: &Sim, pid: u32, leaf: &str, events: (u64, u64), peak: u64) {
        groups(sim).script_usage(
            leaf,
            [CgroupUsage {
                memory_peak: Some(peak),
                events_oom: events.0,
                events_oom_kill: events.1,
                ..CgroupUsage::default()
            }],
        );
        let record = ExitRecord {
            exit_code: None,
            signal: Some(Signal::KILL.as_raw()),
            ended_at: sim_support::EPOCH.parse().unwrap(),
            max_rss_kib: 128,
            launch_error: None,
            not_launched: false,
            output_lost: false,
        };
        assert!(sim.spawner.finish(pid, record));
        sim.host.set_start_token(pid, None);
    }

    fn gate_result(events: &Receiver<Message>) -> GateResult {
        events
            .try_iter()
            .find_map(|message| match message {
                Message::Response(Response::GateFinished { result, .. }) => Some(*result),
                _ => None,
            })
            .expect("gate result")
    }

    const REACHED: &str = "memory_cap: the kernel killed this step for memory; it reached its limit \
                       of 2 GiB, which `limit` under [steps.unit] in airspace.toml sets";

    #[test]
    fn a_step_killed_at_a_stated_memory_limit_fails_with_the_limit_and_runs_once() {
        let shared = "memory_cap: the kernel killed this step for memory below any limit of its own; \
                  the jobs of its request may use 1 GiB together (set by the request), and either \
                  they reached that or the machine ran out";
        let cut = "memory_cap: the kernel killed this step for memory; it reached its limit of 1 GiB, \
               which its request sets; [steps.unit] allows 2 GiB";
        let step = "limit = { memory = '2GiB' }";
        let none = RequestOptions::default();
        let one = limits(None, Some(GIB));
        for (lines, asked, events, peak, expected) in [
            (step, none, OWN_LIMIT_KILL, 2 * GIB, REACHED),
            (step, one.clone(), OWN_LIMIT_KILL, GIB, cut),
            ("", one, OUTSIDE_KILL, 600 * MIB, shared),
        ] {
            for restart in [false, true] {
                let sim = sim(FREE);
                declare(&sim, &[("unit", lines), ("other", "")]);
                let inputs = Arc::new(KeptInputs::default());
                let mut engine = sim.open_keeping(&inputs);
                let (id, mut follower) = submit(&sim, &mut engine, &asked);
                for _ in 0..3 {
                    sim.tick(&mut engine, 1);
                }
                let started = |command: &str| {
                    let spawns = sim.spawner.spawns();
                    let index = spawns.iter().position(|spawn| spawn.command == command);
                    process(&sim, index.unwrap())
                };
                let (pid, leaf) = started("unit");
                if events == OUTSIDE_KILL {
                    groups(&sim).script_usage(&started("other").1, [holding(GIB - peak)]);
                    sim.tick(&mut engine, 1);
                }
                kill(&sim, pid, &leaf, events, peak);
                for _ in 0..3 {
                    sim.tick(&mut engine, 100);
                }
                if restart {
                    drop(engine);
                    engine = sim.open_keeping(&inputs);
                    follower = engine.attach(id.clone(), None).unwrap();
                }
                sim.finish(started("other").0, 0);
                for _ in 0..3 {
                    sim.tick(&mut engine, 100);
                }
                assert_eq!(sim.spawner.spawns().len(), 2, "not run again");
                let result = gate_result(&follower);
                assert_eq!(
                    (result.outcome, result.exit_code),
                    (Outcome::ResourceInterrupted, 71)
                );
                assert_eq!(
                    result.resource_interruptions,
                    [ResourceInterruption {
                        step: "unit".into(),
                        shard: 1,
                        kind: "memory_cap".into(),
                        detail: expected.into(),
                    }],
                    "restart: {restart}"
                );
            }
        }
    }

    fn holding(anon: u64) -> CgroupUsage {
        CgroupUsage {
            memory_current: anon,
            memory_peak: Some(anon),
            anon,
            ..CgroupUsage::default()
        }
    }

    #[test]
    fn a_job_above_its_request_becomes_the_kernels_first_choice_once() {
        let sim = sim(FREE);
        declare(&sim, &[("unit", "request = { memory = '400MiB' }")]);
        let mut engine = sim.open();
        submit(&sim, &mut engine, &RequestOptions::default());
        sim.tick(&mut engine, 1);
        let (_, leaf) = process(&sim, 0);
        groups(&sim).script_usage(&leaf, [holding(400 * MIB), holding(400 * MIB + 1)]);
        sim.tick(&mut engine, 1);
        assert_eq!(groups(&sim).oom_preferences(), [], "at its request");
        for _ in 0..3 {
            sim.tick(&mut engine, 1);
            assert_eq!(groups(&sim).oom_preferences(), [(leaf.clone(), 600)]);
        }
        assert_eq!(groups(&sim).kills(), [] as [String; 0]);
        assert_eq!(groups(&sim).leaf_limits(), BTreeMap::new());
    }

    fn learn(sim: &Sim, engine: &mut Engine, peak: u64) {
        let before = sim.spawner.spawns().len();
        let (_, events) = submit(sim, engine, &RequestOptions::default());
        sim.tick(engine, 1);
        let (pid, leaf) = process(sim, before);
        groups(sim).script_usage(&leaf, [holding(peak)]);
        sim.tick(engine, 1);
        sim.finish(pid, 0);
        sim.tick(engine, 1);
        assert_eq!(outcome(&events), (Outcome::Passed, 0));
    }

    #[test]
    fn a_job_that_states_nothing_is_measured_against_its_learned_peak() {
        let sim = sim(FREE);
        declare(&sim, &[("unit", "")]);
        let mut engine = sim.open();
        learn(&sim, &mut engine, 300 * MIB);
        assert_eq!(groups(&sim).oom_preferences(), [], "nothing was known yet");
        submit(&sim, &mut engine, &RequestOptions::default());
        sim.tick(&mut engine, 1);
        let (_, leaf) = process(&sim, 1);
        groups(&sim).script_usage(&leaf, [holding(300 * MIB), holding(300 * MIB + 1)]);
        sim.tick(&mut engine, 1);
        assert_eq!(groups(&sim).oom_preferences(), []);
        sim.tick(&mut engine, 1);
        assert_eq!(groups(&sim).oom_preferences(), [(leaf, 600)]);
    }

    #[test]
    fn gaming_holds_a_job_that_was_heavy_before_and_states_no_memory() {
        // A 64th of the 16 GiB machine.
        const HEAVY: u64 = 256 * MIB;
        for (peak, held) in [(HEAVY, true), (HEAVY - 1, false)] {
            let sim = sim(FREE);
            declare(&sim, &[("unit", "")]);
            let mut engine = sim.open();
            learn(&sim, &mut engine, peak);
            control(
                &mut engine,
                Request::ProfileUse {
                    name: "gaming".into(),
                    for_ms: None,
                    until: None,
                },
            );
            submit(&sim, &mut engine, &RequestOptions::default());
            for _ in 0..3 {
                sim.tick(&mut engine, 100);
            }
            let started = sim.spawner.spawns().len() - 1;
            assert_eq!(started, usize::from(!held), "a peak of {peak}");
            let reasons: Vec<_> = engine.queue().into_iter().map(|wait| wait.reason).collect();
            assert_eq!(reasons, if held { vec!["profile"] } else { vec![] });
        }
    }

    #[test]
    fn gaming_still_holds_a_heavy_run_when_its_client_returns() {
        let sim = sim(FREE);
        let mut engine = sim.open();
        let (_, first) = sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, 1);
        let (pid, leaf) = process(&sim, 0);
        groups(&sim).script_usage(&leaf, [holding(256 * MIB)]);
        sim.finish(pid, 0);
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&first), (Outcome::Passed, 0));

        sim.host.set_snapshot(Sim::snapshot(8, 16 * GIB));
        sim.tick(&mut engine, 1);
        let id = engine
            .submit_run(sim.run(1, 1, true, true), sim.stdio())
            .unwrap();
        let events = engine.attach(id.clone(), None).unwrap();
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events), (Outcome::Queued, 75));
        sim.host.set_snapshot(Sim::snapshot(0, 16 * GIB));
        sim.tick(&mut engine, 1);
        assert!(engine.is_ready(&id));
        control(
            &mut engine,
            Request::ProfileUse {
                name: "gaming".into(),
                for_ms: None,
                until: None,
            },
        );
        let _events = engine.attach(id, Some(sim.stdio())).unwrap();
        sim.tick(&mut engine, 1);
        assert_eq!(sim.spawner.spawns().len(), 1);
        assert_eq!(engine.queue()[0].reason, "profile");
    }

    #[test]
    fn a_new_shard_is_charged_what_its_step_requests_and_not_its_grant() {
        for (request, started) in [
            ("", 2),
            ("request = { cpu = 4 }", 2),
            ("request = { cpu = 2.5 }", 2),
            ("request = { cpu = 2 }", 3),
            ("request = { cpu = 1 }", 5),
            ("request = { cpu = 0.5 }", 9),
        ] {
            let sim = sim(CHARGED);
            let names: Vec<_> = (0..12).map(|index| format!("s{index:02}")).collect();
            let lines = format!("threads = 4\n{request}");
            let steps: Vec<_> = names
                .iter()
                .map(|name| (name.as_str(), lines.as_str()))
                .collect();
            declare(&sim, &steps);
            let mut engine = sim.open();
            submit(&sim, &mut engine, &RequestOptions::default());
            for _ in 0..20 {
                sim.tick(&mut engine, 1);
            }
            assert_eq!(engine.status().running.len(), started, "{request}");
            assert!(engine.status().running.iter().all(|job| job.threads == 4));
            sim.tick(&mut engine, 6_000);
            for _ in 0..20 {
                sim.tick(&mut engine, 1);
            }
            assert!(engine.status().running.len() > started, "{request}");
        }
    }

    #[test]
    fn a_restart_during_the_start_charge_keeps_the_requested_cpu() {
        let sim = sim(CHARGED);
        declare(&sim, &[("unit", "threads = 4\nrequest = { cpu = 0.5 }")]);
        let inputs = Arc::new(KeptInputs::default());
        let mut engine = sim.open_keeping(&inputs);
        submit(&sim, &mut engine, &RequestOptions::default());
        sim.tick(&mut engine, 1);
        let charged = |engine: &Engine| {
            engine
                .scheduler
                .available(&engine.snapshot, &engine.controls, &engine.sched_running())
                .jobs_unseen
        };
        assert!((charged(&engine) - 0.5).abs() < f64::EPSILON);
        drop(engine);
        let mut engine = sim.open_keeping(&inputs);
        sim.tick(&mut engine, 100);
        sim.tick(&mut engine, 100);
        assert_eq!(granted(&engine), by_step(&[("unit", 4)]));
        assert!((charged(&engine) - 0.5).abs() < f64::EPSILON);
        sim.tick(&mut engine, 6_000);
        assert!(charged(&engine).abs() < f64::EPSILON);
    }

    #[test]
    fn a_shard_whose_resource_is_being_set_up_is_charged_its_request_too() {
        let sim = sim(CHARGED);
        sim.declaration(
            "version = 1\n[resources.db]\nsetup = 'make {name}'\n\
         [steps.a]\nrun = 'a'\nthreads = 8\nuses = ['db']\nrequest = { cpu = 2 }\n\
         [steps.b]\nrun = 'b'\nthreads = 6\n[gates]\ndefault = ['a', 'b']\n",
        );
        let mut engine = sim.open();
        sim.tick(&mut engine, 60_000);
        submit(&sim, &mut engine, &RequestOptions::default());
        for _ in 0..5 {
            sim.tick(&mut engine, 1);
        }
        let commands: Vec<_> = sim
            .spawner
            .spawns()
            .into_iter()
            .map(|spawn| spawn.command)
            .collect();
        assert_eq!(commands.len(), 2, "{commands:?}");
        assert!(commands[0].starts_with("make "), "{commands:?}");
        assert_eq!(commands[1], "b");
    }

    fn reading(cpu_ms: u64, memory: u64) -> CgroupUsage {
        CgroupUsage {
            cpu_usage_usec: cpu_ms * 1_000,
            ..holding(memory)
        }
    }

    const BY_SECOND: &str = "[cpu]\nwindow = '1s'\nstart_charge = '0s'\nheadroom_threads = 0\n\
                         [memory]\nmode = 'shadow'\n[enforcement]\nconflicts = []\n";

    #[test]
    fn a_short_status_counts_measured_use_across_all_running_jobs() {
        let sim = sim(CHARGED);
        declare(&sim, &[("a", "threads = 3"), ("b", "threads = 3")]);
        let mut engine = sim.open();
        let (_, _events) = submit(&sim, &mut engine, &RequestOptions::default());
        sim.tick(&mut engine, 1);
        sim.tick(&mut engine, 1);
        assert_eq!(engine.status().running.len(), 2);
        for (index, cpu_ms, anon) in [(0, 250, 100 * MIB), (1, 500, 200 * MIB)] {
            let (_, leaf) = process(&sim, index);
            groups(&sim).script_usage(
                &leaf,
                [CgroupUsage {
                    shmem: 10 * MIB,
                    memory_current: GIB,
                    ..reading(cpu_ms, anon)
                }],
            );
        }
        sim.tick(&mut engine, 1_000);
        let Response::Status(doc) = engine.status_page(None, None, 1).unwrap() else {
            panic!("expected status")
        };
        assert_eq!(doc.running.len(), 1);
        assert_eq!(doc.facts.cpu_used, Some(0.75));
        assert_eq!(doc.facts.memory_used, Some(320 * MIB));
    }

    #[test]
    fn a_run_says_what_it_used() {
        let sim = sim(BY_SECOND);
        let mut engine = sim.open();
        sim.tick(&mut engine, 1);
        let id = submit_run(&sim, &mut engine, (1, 1), None, &limits(Some(4.0), None)).unwrap();
        let _events = engine.attach(id.clone(), None).unwrap();
        sim.tick(&mut engine, 1);
        let (pid, leaf) = process(&sim, 0);
        let readings = [
            reading(1_000, 100 * MIB),
            reading(4_000, 700 * MIB),
            reading(4_500, 50 * MIB),
        ];
        groups(&sim).script_usage(&leaf, readings);
        for _ in 0..3 {
            sim.tick(&mut engine, 1_000);
        }
        sim.finish(pid, 0);
        groups(&sim).script_usage(&leaf, [reading(4_750, 50 * MIB)]);
        sim.tick(&mut engine, 1_000);
        let waited = sim.rows("waits.jsonl");
        let waited_ms = waited
            .iter()
            .filter_map(|row| row["waited_ms"].as_u64())
            .sum();
        let used = UseSummary {
            cpu_seconds: 4.75,
            cpu_peak: 3.0,
            cpu_limit: Some(4.0),
            memory_peak: 700 * MIB,
            waited_ms,
        };
        let summary = |engine: &mut Engine| {
            let Response::WhyPage { finish, .. } = control(
                engine,
                Request::WhyPage {
                    id: id.to_string(),
                    after: None,
                    limit: 1,
                },
            ) else {
                panic!("expected why page")
            };
            finish.unwrap().used
        };
        assert_eq!(summary(&mut engine), Some(used));
        drop(engine);
        assert_eq!(summary(&mut sim.open()), Some(used));
    }

    #[test]
    fn a_restarted_daemon_keeps_the_limits_of_what_still_waits() {
        let sim = sim(FREE);
        declare(
            &sim,
            &[
                ("first", ""),
                (
                    "second",
                    "needs = ['first']\nthreads = '1..8'\nrequest = { cpu = 0.5 }\n\
                 limit = { cpu = 6, memory = '1GiB' }",
                ),
            ],
        );
        let inputs = Arc::new(KeptInputs::default());
        let mut engine = sim.open_keeping(&inputs);
        submit(&sim, &mut engine, &limits(Some(3.0), Some(2 * GIB)));
        sim.tick(&mut engine, 1);
        drop(engine);
        let mut engine = sim.open_keeping(&inputs);
        sim.finish(sim.spawner.spawns()[0].pid, 0);
        for _ in 0..3 {
            sim.tick(&mut engine, 100);
        }
        let second = sim
            .spawner
            .spawns()
            .into_iter()
            .find(|spawn| spawn.command == "second")
            .expect("the second step started");
        let leaf = groups(&sim).leaf_of(&second.cgroup_procs.unwrap()).unwrap();
        assert_eq!(
            groups(&sim).leaf_limits()[&leaf],
            group_limits(Some(3.0), Some(GIB), Some(50))
        );
        assert_eq!(granted(&engine), by_step(&[("second", 3)]));
    }

    #[test]
    fn a_gate_says_what_each_shard_and_all_together_used() {
        for restart in [false, true] {
            let sim = sim(BY_SECOND);
            declare(&sim, &[("a", "limit = { cpu = 2 }"), ("b", "")]);
            let inputs = Arc::new(KeptInputs::default());
            let mut engine = sim.open_keeping(&inputs);
            sim.tick(&mut engine, 1);
            let (id, mut events) = submit(&sim, &mut engine, &limits(Some(6.0), None));
            sim.tick(&mut engine, 1);
            sim.tick(&mut engine, 1);
            let [a, b] = [process(&sim, 0), process(&sim, 1)];
            let of_a = [reading(2_000, 100 * MIB), reading(3_000, 200 * MIB)];
            let of_b = [reading(500, 300 * MIB), reading(2_500, 400 * MIB)];
            groups(&sim).script_usage(&a.1, of_a);
            groups(&sim).script_usage(&b.1, of_b);
            for _ in 0..2 {
                sim.tick(&mut engine, 1_000);
            }
            for process in [&a, &b] {
                sim.finish(process.0, 1);
                sim.tick(&mut engine, 1_000);
                if restart && process.0 == a.0 {
                    drop(engine);
                    engine = sim.open_keeping(&inputs);
                    events = engine.attach(id.clone(), None).unwrap();
                }
            }
            sim.tick(&mut engine, 1_000);
            let result = gate_result(&events);
            let detail = engine.gate_detail(&id).unwrap();
            assert_eq!(detail.shards.len(), 2);
            let used: Vec<_> = detail
                .shards
                .iter()
                .map(|shard| (shard.used.unwrap(), shard.waits.clone()))
                .collect();
            let peak_of_b = if restart { 2.5 / 3.0 } else { 2.0 };
            for ((used, waits), (cpu_seconds, cpu_peak, cpu_limit, memory_peak)) in used
                .iter()
                .zip([(3.0, 2.0, 2.0, 200 * MIB), (2.5, peak_of_b, 6.0, 400 * MIB)])
            {
                assert!((used.cpu_peak - cpu_peak).abs() < 0.01, "{used:?}");
                assert_eq!(
                    *used,
                    UseSummary {
                        cpu_seconds,
                        cpu_peak: used.cpu_peak,
                        cpu_limit: Some(cpu_limit),
                        memory_peak,
                        waited_ms: waits.iter().map(|wait| wait.ms).sum(),
                    },
                    "restart: {restart}"
                );
            }
            let Response::WhyPage {
                finish: Some(finish),
                ..
            } = control(
                &mut engine,
                Request::WhyPage {
                    id: id.to_string(),
                    after: None,
                    limit: 1,
                },
            )
            else {
                panic!("missing gate finish")
            };
            let all = finish.used.expect("gate usage");
            if restart {
                assert!((all.cpu_seconds - 5.5).abs() < 0.01);
                continue;
            }
            assert!((all.cpu_peak - 3.0).abs() < 0.01, "{all:?}");
            assert_eq!(
                all,
                UseSummary {
                    cpu_seconds: 5.5,
                    cpu_peak: all.cpu_peak,
                    cpu_limit: Some(6.0),
                    memory_peak: 600 * MIB,
                    waited_ms: result.waited_ms,
                }
            );
        }
    }

    #[test]
    fn a_limited_job_waits_for_the_jobs_service() {
        let sim = sim(FREE);
        groups(&sim).set_holder(HolderState::NotActive);
        declare(&sim, &[("unit", "limit = { cpu = 4 }")]);
        let mut engine = sim.open();
        submit(&sim, &mut engine, &RequestOptions::default());
        sim.tick(&mut engine, 1);
        assert_eq!(sim.spawner.spawns(), []);
        assert!(engine.queue()[0].detail.contains("NotActive"));
        groups(&sim).set_holder(HolderState::Ready(fake_holder_id()));
        sim.tick(&mut engine, 5_000);
        assert_eq!(sim.spawner.spawns().len(), 1);
    }

    #[test]
    fn eight_cpus_are_shared_across_the_gate() {
        let sim = sim(TOGETHER);
        declare(
            &sim,
            &[
                ("a", "threads = 5"),
                ("b", "threads = '1..8'"),
                ("c", "threads = 1"),
            ],
        );
        let mut engine = sim.open();
        let (id, _events) = submit(&sim, &mut engine, &limits(Some(8.0), None));
        for _ in 0..5 {
            sim.tick(&mut engine, 1);
        }
        assert_eq!(groups(&sim).request_limits()[id.as_str()].cpus, Some(8.0));
        assert_eq!(granted(&engine), by_step(&[("a", 5), ("b", 3)]));
        assert_eq!(engine.queue()[0].reason, "gate_limit");
    }
}

#[cfg(test)]
mod tests {
    use super::sim_support::{Sim, control};
    use super::*;

    const CPU: &str = "[cpu]\nwindow = '1ms'\nstart_charge = '0s'\nheadroom_threads = 0\n";

    fn inside(job: &str) -> RequestOptions {
        RequestOptions {
            parent_job: Some(job.into()),
            ..RequestOptions::default()
        }
    }

    fn running(engine: &Engine, request: &RequestId) -> airspace_proto::RunningEntry {
        engine
            .status()
            .running
            .into_iter()
            .find(|entry| entry.id == request.as_str())
            .expect("request has a running job")
    }

    #[test]
    fn an_exact_port_repro_names_the_ancestor_with_the_recorded_block() {
        let sim = Sim::new(&format!("{CPU}[ports]\nrange = '21000-21003'\n"), None);
        sim.declaration(
            "version = 1\n[resources.web]\nports = 2\n[steps.web]\nrun = 'true'\n\
             uses = ['web']\n[gates]\ndefault = ['web']\n",
        );
        let mut engine = sim.open();
        let outer = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        sim.tick(&mut engine, 2);
        let outer_job = running(&engine, &outer).job;
        sim.tick(&mut engine, 2_000);
        sim.tick(&mut engine, 1);
        let inner = engine
            .submit_gate_with(sim.gate(Guard::Off), &inside(&outer_job))
            .unwrap();
        sim.tick(&mut engine, 2);
        let inner_job = running(&engine, &inner).job;

        for (original, holder) in [(outer, outer_job.as_str()), (inner, inner_job.as_str())] {
            let repro = Request::SubmitRepro {
                submission_token: None,
                id: original.to_string(),
                step: Some("web".into()),
                shard: 1,
                label: None,
            };
            let error = engine
                .submit_repro_with(repro, &inside(&inner_job))
                .unwrap_err();
            assert_eq!(error.code(), "bad_request");
            assert_eq!(
                error.to_string(),
                format!(
                    "gate default can never start inside job {inner_job}: step web needs web, \
                     which job {holder} holds until it ends. Run it outside that job."
                )
            );
        }
    }

    #[test]
    fn a_nested_shard_can_fit_at_its_minimum_under_another_profile() {
        let sim = Sim::new(
            &format!("{CPU}[profiles.desk]\nmax_threads = 6\n[profiles.night]\nmax_threads = 8\n"),
            None,
        );
        sim.declaration(
            "version = 1\n[steps.flexible]\nrun = 'true'\nthreads = '3..4'\n\
             [gates]\ndefault = ['flexible']\n",
        );
        let mut engine = sim.open();
        let (parent, _) = sim.submit_run(&mut engine, 5, 5);
        sim.tick(&mut engine, 2);
        let parent = running(&engine, &parent);
        assert_eq!(parent.threads, 5);
        engine
            .submit_gate_with(sim.gate(Guard::Off), &inside(&parent.job))
            .unwrap();
    }

    #[test]
    fn a_flexible_parent_can_hold_every_thread() {
        let sim = Sim::new(CPU, None);
        let mut engine = sim.open();
        let (parent, _) = sim.submit_run(&mut engine, 1, 8);
        sim.tick(&mut engine, 2);
        let parent = running(&engine, &parent);
        assert_eq!(parent.threads, 8);
        sim.declaration("version = 1\n[steps.one]\nrun = 'true'\n[gates]\ndefault = ['one']\n");
        let error = engine
            .submit_gate_with(sim.gate(Guard::Off), &inside(&parent.job))
            .unwrap_err();
        assert_eq!(error.code(), "bad_request");
        assert_eq!(
            error.to_string(),
            format!(
                "gate default can never start inside job {}: step one needs 1 threads and the jobs \
                 around it hold 8 of 8. Run it outside that job, or start that job with fewer threads.",
                parent.job
            )
        );
    }

    #[test]
    fn a_later_step_that_needs_an_occupied_pool_is_refused_before_writing_the_manifest() {
        let sim = Sim::new(CPU, None);
        sim.declaration(
            "version = 1\n[resources.db]\nsetup = 'true'\npool = 1\n\
             [steps.first]\nrun = 'true'\n[steps.db]\nrun = 'true'\nuses = ['db']\n\
             needs = ['first']\n[gates]\ndefault = ['db']\nhold = ['db']\n",
        );
        let mut engine = sim.open();
        let mut hold = sim.gate(Guard::Off);
        let Request::SubmitGate { gate, .. } = &mut hold else {
            unreachable!()
        };
        *gate = "hold".into();
        let holder = engine.submit_gate(hold).unwrap();
        sim.tick(&mut engine, 2);
        sim.finish(sim.spawner.running()[0], 0);
        sim.tick(&mut engine, 2);
        sim.finish(sim.spawner.running()[0], 0);
        sim.tick(&mut engine, 2);
        let holder = running(&engine, &holder).job;

        let mut nested = sim.gate(Guard::Off);
        let Request::SubmitGate { id, .. } = &mut nested else {
            unreachable!()
        };
        let nested_id = RequestId("g-refused".into());
        *id = Some(nested_id.to_string());
        let error = engine
            .submit_gate_with(nested, &inside(&holder))
            .unwrap_err();
        assert_eq!(error.code(), "bad_request");
        assert_eq!(
            error.to_string(),
            format!(
                "gate default can never start inside job {holder}: step db needs db, which job \
                 {holder} holds until it ends. Run it outside that job."
            )
        );
        assert!(RunManifest::read(&sim.state, &nested_id).unwrap().is_none());
    }

    #[test]
    fn a_run_waits_for_the_profile_that_can_grant_its_minimum() {
        let sim = Sim::new(
            &format!(
                "{CPU}[profiles.desk]\nmax_threads = 4\n\
                 [profiles.night]\nmax_threads = 8\nkeep_cpus = '6-7'\n\
                 [profiles.gaming]\nmax_threads = 2\n\
                 [profiles.server]\nmax_threads = 4\n"
            ),
            None,
        );
        let mut engine = sim.open();
        let error = engine
            .submit_run(sim.run(7, 7, false, true), sim.stdio())
            .unwrap_err();
        assert_eq!(error.code(), "bad_request");
        assert_eq!(
            error.to_string(),
            "7 threads can never be free here: this machine gives a job at most 6"
        );
        let (id, _) = sim.submit_run(&mut engine, 6, 8);
        sim.tick(&mut engine, 2);
        assert_eq!(sim.spawner.spawns().len(), 0);
        assert_eq!(engine.status().queued[0].id, id.as_str());

        control(
            &mut engine,
            Request::ProfileUse {
                name: "night".into(),
                for_ms: None,
                until: None,
            },
        );
        sim.tick(&mut engine, 2);
        assert_eq!(running(&engine, &id).threads, 6);
    }

    #[test]
    fn attaching_a_gate_does_not_confirm_an_inactive_parent() {
        let sim = Sim::new(CPU, None);
        let mut engine = sim.open();
        let (parent, _) = sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, 2);
        let parent = running(&engine, &parent).job;
        sim.finish(sim.spawner.running()[0], 0);
        sim.tick(&mut engine, 2);
        sim.declaration("version = 1\n[steps.one]\nrun = 'true'\n[gates]\ndefault = ['one']\n");

        for job in ["j-unknown", &parent] {
            let options = inside(job);
            let id = engine
                .submit_gate_with(sim.gate(Guard::Off), &options)
                .unwrap();
            let messages: Vec<_> = engine
                .attach_with(id, &options, None)
                .unwrap()
                .events
                .try_iter()
                .collect();
            assert!(matches!(
                messages.first(),
                Some(Message::Response(Response::Accepted { .. }))
            ));
            assert!(!messages.iter().any(|message| matches!(
                message,
                Message::Response(Response::Applied { op, .. }) if op == PARENT_JOB_OP
            )));
        }
    }
}
