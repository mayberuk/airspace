use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use airspace_decl::{LintGate, ResourceDecl, SerialFile, load_repo};
use airspace_gate::{
    CancelReason, GateOptions, GatePlan, GateRun, GateSource, PortLease, Program, Prove,
    RunContext, ShardId, ShardOutcome, ShardSpec, SplitMix64, plan_prove, plan_repro,
};
use airspace_model::{JobId, JobKind, JobSpec, RequestId, RequestKind, ThreadRange, fingerprint};
use airspace_proto::{
    AcceptedState, GateResult, Guard, LintFinding, Message, Outcome, Request, RequestOptions,
    ResourceInterruption, Response, RunResult, ShardState, write_line,
};
use airspace_sched::{ResourceKind, ResourceUse};
use airspace_store::{Ledger, LedgerRecord, RequestResult, RunManifest};
use jiff::Timestamp;
use rustix::fs::{Mode, OFlags};

use crate::engine::{add_ms, elapsed, millis};
use crate::exec::{Job, Relay, StopReason, atomic_write};
use crate::{CallerKind, Engine, EngineError, Stdio};

const MAX_PROVE_RUNS: u32 = 100;

pub(crate) const MISSING_ENV: &str = "launch environment lost on restart, resubmit the request";

#[derive(Clone, Copy, Eq, PartialEq)]
enum Origin {
    Submission,
    Ledger,
}

pub(crate) struct RequestState {
    origin: Origin,
    fingerprint: Option<String>,
    queued_reply: Option<Response>,
    pub(crate) request: Request,
    /// The submitting client's HOME and PATH. Held in memory only, never stored.
    pub(crate) caller_env: BTreeMap<String, String>,
    pub(crate) submitted: Timestamp,
    pub(crate) started: Option<Timestamp>,
    pub(crate) finished: Option<Timestamp>,
    pub(crate) detached: Option<Timestamp>,
    pub(crate) deadline: Option<Timestamp>,
    pub(crate) wait_ms: u64,
    pub(crate) fail_fast: bool,
    pub(crate) fail_fast_pending: bool,
    pub(crate) client: Option<Sender<Message>>,
    pub(crate) stdio: Option<Stdio>,
    pub(crate) result: Option<RequestResult>,
    pub(crate) gate: Option<Box<Gate>>,
    pub(crate) cancellation: Option<StopReason>,
    cancel_waiters: Vec<(Sender<Message>, Option<Response>)>,
    pub(crate) expired: bool,
    proposals: ProposalState,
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
    fn writes_serial(&self) -> bool {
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
        match self.result.as_ref()? {
            RequestResult::Run(run) => Some(run.outcome),
            RequestResult::Gate(gate) => Some(gate.outcome),
        }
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
        if fingerprint.is_some() && self.requests[id].fingerprint.as_deref() != fingerprint {
            return Err(EngineError::SubmissionConflict);
        }
        Ok(id.clone())
    }

    pub fn existing_submission(&self, request: &Request) -> Result<Option<RequestId>, EngineError> {
        self.existing_submission_with(request, &RequestOptions::default())
    }

    pub fn existing_submission_with(
        &self,
        request: &Request,
        options: &RequestOptions,
    ) -> Result<Option<RequestId>, EngineError> {
        let Some(token) = request
            .submission_token()
            .filter(|token| self.submissions.contains_key(*token))
        else {
            return Ok(None);
        };
        self.submission_id(token, request.fingerprint_with(options).as_deref())
            .map(Some)
    }

    pub fn queued_retry(&self, id: &RequestId) -> Option<Receiver<Message>> {
        let state = &self.requests[id];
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
        self.submit_run_with(request, &RequestOptions::default(), stdio)
    }

    pub fn submit_run_with(
        &mut self,
        request: Request,
        options: &RequestOptions,
        stdio: Stdio,
    ) -> Result<RequestId, EngineError> {
        self.refresh_time();
        request.validate().map_err(bad)?;
        let Request::SubmitRun { id, argv, cwd, .. } = &request else {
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
            if let Some(existing) = self.requests.get_mut(id) {
                if existing.origin == Origin::Ledger
                    || existing.request != request
                    || existing.expired
                {
                    return Err(bad("request id already used"));
                }
                if existing.result.is_none() {
                    existing.stdio = Some(stdio);
                }
                return Ok(id.clone());
            }
            if self.used_ids.contains(id) {
                return Err(bad("request id already used"));
            }
        }
        let id = explicit.unwrap_or_else(|| self.request_id(RequestKind::Run));
        self.insert_request(
            id.clone(),
            request.fingerprint_with(options),
            request,
            None,
            Some(stdio),
            self.time.wall,
        )?;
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
        let request = self.requests.get_mut(id).unwrap();
        request.client = None;
        request.stdio = None;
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
        if let Some(id) = self.existing_submission_with(&request, options)? {
            return Ok(id);
        }
        let id = if let Request::SubmitGate { id: Some(id), .. } = &request {
            if !id.starts_with("g-") || !safe_component(id) {
                return Err(bad("invalid gate request id"));
            }
            let id = RequestId(id.clone());
            if self.used_ids.contains(&id) {
                return Err(bad("request id already used"));
            }
            id
        } else {
            self.request_id(RequestKind::Gate)
        };
        let seed = SplitMix64::new(fingerprint(id.as_str(), &[])).next_u64();
        let gate = self.build_gate(&id, &request, seed, self.time.wall, lint)?;
        gate.manifest.write(&self.deps.state_dir)?;
        self.save_gate_plan(&id, &gate)?;
        let original = match &request {
            Request::SubmitRepro { id, .. } => self
                .root_request(&RequestId(id.clone()))
                .map(|root| &root.caller_env)
                .filter(|env| !env.is_empty()),
            _ => None,
        };
        let caller_env = original.unwrap_or(&options.caller_env).clone();
        self.insert_request(
            id.clone(),
            request.fingerprint_with(options),
            request,
            Some(gate),
            None,
            self.time.wall,
        )?;
        if let Some(state) = self.requests.get_mut(&id) {
            state.caller_env = caller_env;
        }
        let dispatched = self.dispatch_shards(&id);
        self.or_abandon(id, dispatched)
    }

    pub(crate) fn refresh_time(&mut self) {
        self.time = crate::engine::Time::read(&self.deps);
    }

    fn request_id(&self, kind: RequestKind) -> RequestId {
        loop {
            let id = self.deps.ids.request_id(kind);
            if safe_component(id.as_str()) && !self.used_ids.contains(&id) {
                return id;
            }
        }
    }

    fn job_id(&self, kind: JobKind) -> JobId {
        loop {
            let id = self.deps.ids.job_id(kind);
            if safe_component(id.as_str()) && !self.used_jobs.contains(&id) {
                return id;
            }
        }
    }

    pub(crate) fn insert_request(
        &mut self,
        id: RequestId,
        fingerprint: Option<String>,
        request: Request,
        gate: Option<Gate>,
        stdio: Option<Stdio>,
        submitted: Timestamp,
    ) -> Result<(), EngineError> {
        let (fail_fast, deadline) = match &request {
            Request::SubmitRun { fail_fast, .. } => (*fail_fast, None),
            Request::SubmitGate {
                fail_fast,
                deadline_ms,
                ..
            } => {
                let deadline = deadline_ms
                    .map(|ms| add_ms(submitted, ms).ok_or_else(|| bad("deadline is out of range")))
                    .transpose()?;
                (*fail_fast, deadline)
            }
            _ => (false, None),
        };
        self.append(LedgerRecord::RequestSubmitted {
            ts: submitted,
            id: id.clone(),
            request: Box::new(request.clone()),
            fingerprint: fingerprint.clone(),
        })?;
        if let Some(gate) = &gate {
            self.recent_repos
                .insert(gate.repo.to_string_lossy().into_owned(), submitted);
        }
        if let Some(token) = request.submission_token() {
            self.submissions.insert(token.to_owned(), id.clone());
        }
        self.used_ids.insert(id.clone());
        self.requests.insert(
            id,
            RequestState {
                fingerprint,
                caller_env: BTreeMap::new(),
                queued_reply: None,
                origin: if self.replaying {
                    Origin::Ledger
                } else {
                    Origin::Submission
                },
                request,
                submitted,
                started: None,
                finished: None,
                detached: None,
                deadline,
                wait_ms: 0,
                fail_fast,
                fail_fast_pending: fail_fast,
                client: None,
                stdio,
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
            mem_bytes: *mem_bytes,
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
    ) -> Result<Gate, EngineError> {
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
            go: self.deps.go.as_ref(),
        };
        let (plan, prove) =
            self.plan_gate(request, seed, &source, &serial, original_manifest.as_ref())?;
        let lint = match request {
            Request::SubmitGate {
                base: Some(base), ..
            } if !self.replaying => {
                let mut findings = match lint {
                    Some(lint) => lint.findings,
                    None => lint_changed(&repo, base)?,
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
        Ok(Gate {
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
        })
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

    fn root_request(&self, id: &RequestId) -> Option<&RequestState> {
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

    fn plan_gate(
        &self,
        request: &Request,
        seed: u64,
        source: &GateSource<'_>,
        serial: &SerialFile,
        original_manifest: Option<&RunManifest>,
    ) -> Result<(GatePlan, Option<ProveRun>), EngineError> {
        let durations = |step: &str, unit: &str| {
            self.estimates
                .unit_duration(&source.repo_root.to_string_lossy(), step, unit)
                .map(Duration::from_millis)
        };
        let config = &self.deps.config.gate;
        let threads = self.facts.threads;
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
                    threads,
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
                            threads,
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
                // A request reloaded from the ledger has lost its environment.
                let inputs_held = !shard.env.is_empty()
                    && self
                        .root_request(&RequestId(id.clone()))
                        .is_some_and(|root| root.origin == Origin::Submission);
                if !inputs_held && !shard.generated_env_only {
                    return Err(bad(
                        "original shard environment unavailable, resubmit the gate",
                    ));
                }
                plan_repro(source, &manifest.gate, shard, config).map_err(plan_error)?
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
        let gate = self
            .requests
            .get_mut(id)
            .and_then(|r| r.gate.as_mut())
            .expect("gate request");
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
        if self.requests[id].origin == Origin::Ledger {
            self.fail_pending_jobs(id)?;
        }
        Ok(())
    }

    pub(crate) fn fail_pending_jobs(&mut self, id: &RequestId) -> Result<(), EngineError> {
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
            self.finish_process(&job, None, Some((outcome, code, MISSING_ENV.into())))?;
        }
        Ok(())
    }

    pub(crate) fn enqueue_shard(
        &mut self,
        id: &RequestId,
        shard: ShardSpec,
    ) -> Result<(), EngineError> {
        let (spec, uses) = self.shard_job(id, &shard);
        self.requests
            .get_mut(id)
            .unwrap()
            .gate
            .as_mut()
            .unwrap()
            .attempts
            .insert(shard.id, spec.id.clone());
        let job_id = spec.id.clone();
        self.enqueue(Job::new(
            spec,
            Some(shard),
            uses,
            self.time.wall,
            self.time.ms,
        ))?;
        self.shard_event(&job_id, ShardState::Queued, None, None, None);
        Ok(())
    }

    pub(crate) fn shard_resources(&self, id: &RequestId, shard: &ShardSpec) -> Vec<ResourceUse> {
        let gate = self.requests[id].gate.as_ref().unwrap();
        shard
            .uses
            .iter()
            .filter_map(|name| {
                let resource = gate.resources.get(name)?;
                let kind = match resource {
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

    fn shard_job(&self, id: &RequestId, shard: &ShardSpec) -> (JobSpec, Vec<ResourceUse>) {
        let request = &self.requests[id];
        let gate = request.gate.as_ref().unwrap();
        let (label, client, env) = match &request.request {
            Request::SubmitGate {
                label, client, env, ..
            } => (label.clone(), client.clone(), env.clone()),
            Request::SerialProve { label, client, .. } => {
                (label.clone(), client.clone(), BTreeMap::new())
            }
            // A setup hook sees only the job's environment, not the shard's recorded one.
            Request::SubmitRepro { id, label, .. } => {
                let root = self.root_request(&RequestId(id.clone()));
                let env = match root.map(|root| &root.request) {
                    Some(Request::SubmitGate { env, .. }) => env.clone(),
                    _ => BTreeMap::new(),
                };
                (label.clone(), None, env)
            }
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
                env,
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

    pub(crate) fn enqueue(&mut self, job: Job) -> Result<(), EngineError> {
        self.append(LedgerRecord::JobQueued {
            ts: job.queued,
            job: Box::new(job.spec.clone()),
        })?;
        self.scheduler
            .enqueue(job.spec.clone(), job.uses.clone(), job.enqueued_ms);
        self.used_jobs.insert(job.spec.id.clone());
        self.jobs.insert(job.spec.id.clone(), job);
        Ok(())
    }
}

impl Engine {
    pub fn attach(
        &mut self,
        id: RequestId,
        stdio: Option<Stdio>,
    ) -> Result<Receiver<Message>, EngineError> {
        self.refresh_time();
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
        let job_id = self
            .jobs
            .values()
            .find(|job| job.spec.request == id && job.spec.kind == JobKind::Run)
            .map(|job| job.spec.id.clone());
        let ready = job_id
            .as_ref()
            .is_some_and(|id| self.jobs[id].ready_at.is_some());
        let (send, receive) = mpsc::channel();
        let _ = send.send(Message::Response(Response::Accepted {
            id: id.to_string(),
            state: request.accepted(ready),
            run: self.is_run(&id),
        }));
        if let Some(result) = &request.result {
            if let (Some(stdio), Some(job_id)) = (stdio, job_id.as_ref())
                && let Some(job) = self.jobs.get_mut(job_id)
                && let Some(path) = &job.log
            {
                match &mut job.relay {
                    Some(relay) => relay.attach(stdio),
                    None => job.relay = Some(Relay::replay(path, stdio)?),
                }
                self.requests.get_mut(&id).unwrap().client = Some(send);
            } else {
                let event = self.terminal_reply(&id, result);
                if request.unclaimed_proposals().is_some()
                    && matches!(event, Message::Response(Response::GateFinished { .. }))
                {
                    self.mark_proposals_handled(&id)?;
                }
                let _ = send.send(event);
            }
            return Ok(receive);
        }
        let request_id = id.clone();
        self.append(LedgerRecord::Attached {
            ts: self.time.wall,
            id,
        })?;
        let request = self.requests.get_mut(&request_id).unwrap();
        request.detached = None;
        request.client = Some(send);
        if let Some(stdio) = stdio {
            if let Some(job_id) = job_id {
                let job = self.jobs.get_mut(&job_id).unwrap();
                if let Some(relay) = &mut job.relay {
                    relay.attach(stdio);
                } else if job.running.is_some() {
                    if let Some(path) = &job.log {
                        job.relay = Some(Relay::replay(path, stdio)?);
                    }
                } else {
                    request.stdio = Some(stdio);
                    if job.ready_at.take().is_some() {
                        self.scheduler
                            .enqueue(job.spec.clone(), job.uses.clone(), job.enqueued_ms);
                    }
                }
            } else {
                request.stdio = Some(stdio);
            }
        }
        Ok(receive)
    }

    pub fn detach(&mut self, id: RequestId) -> Result<(), EngineError> {
        self.refresh_time();
        let request = self
            .requests
            .get(&id)
            .filter(|r| !r.expired)
            .ok_or_else(|| EngineError::UnknownId(id.clone()))?;
        if request.client.is_none()
            && (request.result.is_some() || (request.fail_fast && !request.fail_fast_pending))
        {
            return Ok(());
        }
        let finished = request.result.is_some();
        let request_id = id.clone();
        if !finished {
            self.append(LedgerRecord::Detached {
                ts: self.time.wall,
                id,
            })?;
        }
        let request = self.requests.get_mut(&request_id).unwrap();
        if !finished {
            request.detached = Some(self.time.wall);
        }
        request.client = None;
        request.stdio = None;
        for job in self
            .jobs
            .values_mut()
            .filter(|job| job.spec.request == request_id)
        {
            if let Some(relay) = &mut job.relay {
                relay.detach();
            }
        }
        Ok(())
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
        let state = &self.requests[&id];
        if let Some(result) = &state.result {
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
        if request.cancellation.is_some() {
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
                if request.client.is_none() && elapsed(finished, now) >= retention {
                    if let Some(result) = request.unclaimed_proposals() {
                        unclaimed.push((id.clone(), finished, result.clone()));
                    } else {
                        request.expired = true;
                    }
                }
            } else if request.deadline.is_some_and(|deadline| deadline <= now) {
                cancel.push((id.clone(), StopReason::Deadline));
            } else if request.started.is_none()
                && request
                    .detached
                    .is_some_and(|since| elapsed(since, now) >= client_grace)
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
        if let Some(sender) = self.requests[id].client.as_ref() {
            let _ = sender.send(Message::Response(event));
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
            let result = if self.requests[&id].gate.is_some() {
                RequestResult::Gate(self.gate_result(&id, Outcome::Queued, 75))
            } else {
                RequestResult::Run(self.run_result(&id, Outcome::Queued, 75, 0, 0))
            };
            let reply = terminal(&result);
            self.emit(&id, reply.clone());
            let request = self.requests.get_mut(&id).unwrap();
            request.queued_reply = Some(reply);
            request.fail_fast_pending = false;
            request.client = None;
            request.stdio = None;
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
        if request.origin == Origin::Ledger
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
        let result = self.gate_result(id, outcome, code);
        if !self.requests[id].writes_serial() {
            self.store_proposals(id, &result)?;
        }
        self.finish_request(id, RequestResult::Gate(result))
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
        if !self
            .jobs
            .values()
            .any(|job| job.spec.request == *id && job.relay.is_some())
        {
            self.deliver_result(id)?;
        }
        Ok(())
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
        request.stdio = None;
        self.controls.gate_limits.remove(id);
    }

    pub(crate) fn deliver_result(&mut self, id: &RequestId) -> Result<(), EngineError> {
        let request = self.requests.get_mut(id).unwrap();
        let sender = request.result.as_ref().and_then(|_| request.client.take());
        let request = &self.requests[id];
        if let Some(result) = &request.result
            && let Some(sender) = sender
        {
            let event = self.terminal_reply(id, result);
            let claim = request.unclaimed_proposals().is_some()
                && matches!(event, Message::Response(Response::GateFinished { .. }));
            if sender.send(event).is_ok() && claim {
                self.mark_proposals_handled(id)?;
            }
        }
        Ok(())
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
        }
    }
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
            findings: lint_changed(repo, base)?,
        })
    }
}

fn lint_changed(repo: &Path, base: &str) -> Result<Vec<LintFinding>, EngineError> {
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
        let output = Command::new("git").args(args).current_dir(repo).output()?;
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
    let before = fs::symlink_metadata(path)?;
    if !before.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    // The path can be replaced by a symlink or FIFO between lstat and open.
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let mut file = fs::File::from(rustix::fs::open(path, flags, Mode::empty())?);
    let opened = file.metadata()?;
    if !opened.is_file() || (before.dev(), before.ino()) != (opened.dev(), opened.ino()) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}
