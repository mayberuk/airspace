use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use airspace_engine::{
    CallerInfo, CallerKind, Engine, EngineError, FollowFiles, Follower, GateLint, HistorySource,
    Stdio,
};
use airspace_model::RequestId;
use airspace_proto::{
    AskedLimits, Message, Request, RequestOptions, Response, is_write, remote_allowed,
};
use airspace_store::{read_or_mint_token, token_matches};

use crate::ServeError;

/// Who sent a request. The socket server dispatches as `Local`; an HTTP front end forwards
/// as `Remote` with the token it received, and the token rule applies.
#[derive(Clone, PartialEq, Eq)]
pub enum Caller {
    Local,
    Remote { token: Option<String> },
}

/// A cloneable route to the engine thread; every request reaches the engine through it.
#[derive(Clone)]
pub struct EngineHandle {
    commands: Sender<Command>,
    stop: Arc<AtomicBool>,
    engine: Thread,
    token_file: Arc<Path>,
    history: Arc<HistorySource>,
    history_workers: Arc<Mutex<HistoryWorkers>>,
}

// Names one client of a request, so that its disconnect leaves the others attached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Attachment {
    id: RequestId,
    client: u64,
}

pub(crate) struct Dispatched {
    pub(crate) events: Receiver<Message>,
    /// Holds one for each `output` event.
    pub(crate) files: Option<Receiver<FollowFiles>>,
    pub(crate) attachment: Option<Attachment>,
}

impl Dispatched {
    fn unattached(events: Receiver<Message>) -> Self {
        Self {
            events,
            files: None,
            attachment: None,
        }
    }
}

enum Command {
    /// Whether a submission would be accepted as a new one.
    TakesNew {
        token: Option<String>,
        reply: Sender<bool>,
    },
    Serve {
        caller: CallerKind,
        info: Box<CallerInfo>,
        request: Box<Request>,
        options: Box<RequestOptions>,
        lint: Option<Result<GateLint, EngineError>>,
        stdio: Option<Stdio>,
        reply: Sender<Dispatched>,
    },
    Detach(Attachment),
    Done(Attachment),
}

pub(crate) fn spawn_engine(
    mut engine: Engine,
    token_file: PathBuf,
    exits: Sender<ServeError>,
) -> Result<EngineHandle, ServeError> {
    let history = Arc::new(engine.history_source());
    let (commands, inbox) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let thread = thread::Builder::new()
        .name("airspace-engine".into())
        .spawn(move || {
            let stopped = engine_loop(&mut engine, &inbox, &thread_stop);
            // Dropped before the error is sent, on which the process may exit mid-deletion.
            drop(inbox);
            drop(engine);
            let _ = exits.send(stopped);
        })
        .map_err(|source| ServeError::io("start the engine thread", source))?;
    Ok(EngineHandle {
        commands,
        stop,
        engine: thread.thread().clone(),
        token_file: token_file.into(),
        history,
        history_workers: Arc::default(),
    })
}

fn engine_loop(engine: &mut Engine, inbox: &Receiver<Command>, stop: &AtomicBool) -> ServeError {
    loop {
        if let Err(error) = engine.run_loop(stop) {
            return ServeError::Engine(error);
        }
        // Cleared before draining: a command queued after the drain raises the flag again.
        stop.store(false, Ordering::SeqCst);
        loop {
            match inbox.try_recv() {
                Ok(Command::TakesNew { token, reply }) => {
                    let known =
                        token.is_some_and(|token| engine.submission_id(&token, None).is_ok());
                    let _ = reply.send(!known && engine.refuse_during_maintenance().is_ok());
                }
                Ok(Command::Serve {
                    caller,
                    info,
                    request,
                    options,
                    lint,
                    stdio,
                    reply,
                }) => {
                    let token = match request.as_ref() {
                        Request::CancelSubmission {
                            submission_token, ..
                        } => Some(submission_token.clone()),
                        request => request.submission_token().map(str::to_owned),
                    };
                    let dispatched =
                        match serve(engine, caller, *info, *request, &options, stdio, lint) {
                            Ok(dispatched) => dispatched,
                            Err(error) => {
                                let code = if matches!(error, EngineError::Internal(_))
                                    && token.is_some_and(|token| {
                                        engine.submission_id(&token, None).is_ok()
                                    }) {
                                    "outcome_unknown"
                                } else {
                                    error.code()
                                };
                                Dispatched::unattached(single(error_message(
                                    code,
                                    error.to_string(),
                                )))
                            }
                        };
                    let _ = reply.send(dispatched);
                }
                Ok(Command::Detach(attachment)) => {
                    let _ = engine.leave(&attachment.id, attachment.client);
                }
                Ok(Command::Done(attachment)) => {
                    engine.stop_counting(&attachment.id, attachment.client);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return ServeError::EngineStopped,
            }
        }
    }
}

fn serve(
    engine: &mut Engine,
    caller: CallerKind,
    info: CallerInfo,
    request: Request,
    options: &RequestOptions,
    stdio: Option<Stdio>,
    lint: Option<Result<GateLint, EngineError>>,
) -> Result<Dispatched, EngineError> {
    if matches!(request, Request::SubmitRun { .. }) && stdio.is_some() == options.follow {
        return Err(EngineError::BadRequest(
            "submit_run requires three descriptors, or none with `follow`".into(),
        ));
    }
    let (id, stdio) = if let Some(id) = engine.existing_submission_with(&request, options)? {
        if let Some(events) = engine.queued_retry(&id) {
            return Ok(Dispatched::unattached(events));
        }
        (id, stdio)
    } else {
        if matches!(
            request,
            Request::SubmitRun { .. }
                | Request::SubmitGate { .. }
                | Request::SubmitRepro { .. }
                | Request::SerialProve { .. }
        ) {
            engine.refuse_during_maintenance()?;
            engine.refuse_pruned_repro(&request)?;
        }
        match request {
            Request::Cancel { .. } | Request::CancelSubmission { .. } => {
                let events = engine.cancel_and_wait_as(request, caller, info)?;
                return Ok(Dispatched::unattached(events));
            }
            Request::AttachSubmission {
                submission_token,
                fingerprint,
            } => {
                let id = engine.submission_id(&submission_token, fingerprint.as_deref())?;
                if fingerprint.is_some()
                    && let Some(events) = engine.queued_retry(&id)
                {
                    return Ok(Dispatched::unattached(events));
                }
                (id, stdio)
            }
            Request::SubmitRun { .. } => (engine.submit_run_with(request, options, stdio)?, None),
            Request::SubmitGate { .. } => {
                let id = match lint {
                    Some(lint) => engine.submit_linted_gate_with(request, options, lint?)?,
                    None => engine.submit_gate_with(request, options)?,
                };
                (id, None)
            }
            Request::SerialProve { .. } => {
                (engine.submit_prove_as_with(request, options, caller)?, None)
            }
            Request::SubmitRepro { .. } => (engine.submit_repro_with(request, options)?, None),
            Request::Attach { id } => (RequestId(id), stdio),
            request => {
                let reply =
                    engine.control_with(Message::Request(request), caller, info, options)?;
                return Ok(Dispatched::unattached(single(reply)));
            }
        }
    };
    let stdio = kept_stdio(engine, &id, stdio);
    let Follower {
        client,
        events,
        files,
    } = engine.attach_with(id.clone(), options, stdio)?;
    Ok(Dispatched {
        events,
        files: Some(files),
        attachment: Some(Attachment { id, client }),
    })
}

fn kept_stdio(engine: &Engine, id: &RequestId, stdio: Option<Stdio>) -> Option<Stdio> {
    match stdio {
        Some(stdio) if engine.is_run(id) => Some(stdio),
        _ => None,
    }
}

const HISTORY_WORKERS: usize = 2;
const HISTORY_ABANDONED_LIMIT: usize = 4;
const HISTORY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct HistoryWorkers {
    active: usize,
    abandoned: Vec<JoinHandle<()>>,
}

impl HistoryWorkers {
    fn acquire(&mut self) -> bool {
        self.abandoned.retain(|thread| !thread.is_finished());
        // Each admitted reader reserves room to be abandoned if its filesystem call stalls.
        if self.active >= HISTORY_WORKERS
            || self.active + self.abandoned.len() >= HISTORY_ABANDONED_LIMIT
        {
            return false;
        }
        self.active += 1;
        true
    }
}

impl EngineHandle {
    /// Applies the token rule to remote callers, then routes `request` to the engine; the
    /// receiver yields what a socket client would read, ending after the terminal or single reply.
    pub fn dispatch(
        &self,
        caller: Caller,
        request: Message,
    ) -> Result<Receiver<Message>, ServeError> {
        self.dispatch_before(caller, request, Instant::now() + Duration::from_secs(5))
    }

    pub fn dispatch_profile_limits(
        &self,
        caller: Caller,
        request: Message,
        limits: AskedLimits,
    ) -> Result<Receiver<Message>, ServeError> {
        self.dispatch_options(
            caller,
            request,
            RequestOptions {
                limits: Some(limits),
                ..RequestOptions::default()
            },
        )
    }

    pub fn dispatch_before(
        &self,
        caller: Caller,
        request: Message,
        deadline: Instant,
    ) -> Result<Receiver<Message>, ServeError> {
        self.dispatch_options_before(caller, request, RequestOptions::default(), deadline)
    }

    pub fn dispatch_options(
        &self,
        caller: Caller,
        request: Message,
        options: RequestOptions,
    ) -> Result<Receiver<Message>, ServeError> {
        self.dispatch_options_before(
            caller,
            request,
            options,
            Instant::now() + Duration::from_secs(5),
        )
    }

    fn dispatch_options_before(
        &self,
        caller: Caller,
        request: Message,
        options: RequestOptions,
        deadline: Instant,
    ) -> Result<Receiver<Message>, ServeError> {
        // Only the dashboard reaches the engine as a remote caller.
        let info = CallerInfo {
            client: matches!(caller, Caller::Remote { .. }).then(|| "dashboard".into()),
            ..CallerInfo::default()
        };
        let dispatched =
            self.dispatch_request(caller, info, request, options, None, Some(deadline))?;
        if let Some(attachment) = dispatched.attachment {
            self.done(attachment);
        }
        Ok(dispatched.events)
    }

    pub(crate) fn dispatch_with(
        &self,
        caller: Caller,
        info: CallerInfo,
        request: Message,
        options: RequestOptions,
        stdio: Option<Stdio>,
    ) -> Result<Dispatched, ServeError> {
        self.dispatch_request(caller, info, request, options, stdio, None)
    }

    fn dispatch_request(
        &self,
        caller: Caller,
        info: CallerInfo,
        request: Message,
        options: RequestOptions,
        stdio: Option<Stdio>,
        deadline: Option<Instant>,
    ) -> Result<Dispatched, ServeError> {
        let refused = |code: &str, message: &str| {
            Ok(Dispatched::unattached(single(error_message(code, message))))
        };
        let caller = match caller {
            Caller::Local => CallerKind::Local,
            Caller::Remote { token } => {
                if let Some((code, message)) = self.refuse_remote(&request, token.as_deref()) {
                    return refused(code, message);
                }
                CallerKind::Remote
            }
        };
        let Message::Request(request) = request else {
            return refused("bad_request", "expected a request");
        };
        if options.limits.is_some()
            && !matches!(
                request,
                Request::ProfileUse { .. } | Request::SubmitRun { .. } | Request::SubmitGate { .. }
            )
        {
            return refused("bad_request", "limits are not supported here");
        }
        if let Err(message) = request.validate() {
            return refused("bad_request", message);
        }
        match &request {
            Request::Hello { .. } => {
                return refused(
                    "bad_request",
                    "hello is only valid as a connection's first line",
                );
            }
            Request::SubmitRun { .. }
            | Request::Attach { .. }
            | Request::AttachSubmission { .. } => {}
            _ if stdio.is_some() => {
                return refused(
                    "bad_request",
                    "only submit_run and attach carry descriptors",
                );
            }
            Request::History { days } => {
                let deadline = deadline.unwrap_or_else(|| Instant::now() + HISTORY_TIMEOUT);
                let reply = self.history_reply(*days, deadline);
                return Ok(Dispatched::unattached(single(reply)));
            }
            Request::DashboardToken { rotate } => {
                let reply = match read_or_mint_token(&self.token_file, *rotate) {
                    Ok(token) => Message::Response(Response::Token { token }),
                    Err(error) => error_message(
                        "internal",
                        format!("dashboard token {}: {error}", self.token_file.display()),
                    ),
                };
                return Ok(Dispatched::unattached(single(reply)));
            }
            _ => {}
        }
        // Scan on the connection thread. The engine checks the token again before using the scan.
        let lint = match &request {
            Request::SubmitGate {
                repo,
                base: Some(base),
                submission_token,
                ..
            } if self.takes_new_gate(submission_token.as_deref())? => {
                Some(GateLint::scan(Path::new(repo), base))
            }
            _ => None,
        };
        let (reply, dispatched) = mpsc::channel();
        self.send(Command::Serve {
            caller,
            info: Box::new(info),
            request: Box::new(request),
            options: Box::new(options),
            lint,
            stdio,
            reply,
        })?;
        dispatched.recv().map_err(|_| ServeError::EngineStopped)
    }

    fn history_reply(&self, days: u32, deadline: Instant) -> Message {
        let timed_out = || error_message("history_timeout", "history scan timed out");
        if Instant::now() >= deadline {
            return timed_out();
        }
        if !self
            .history_workers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .acquire()
        {
            return error_message("engine_busy", "history busy: reader capacity exhausted");
        }

        let source = Arc::clone(&self.history);
        let (send, receive) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("airspace-history".into())
            .spawn(move || {
                let reply = match source.read(days, Some(deadline)) {
                    Ok(history) => Message::Response(Response::History(Box::new(history))),
                    Err(error) => error_message(error.code(), error.to_string()),
                };
                let _ = send.send(reply);
            });
        let (reply, abandoned) = match spawned {
            Ok(thread) => {
                match receive.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(reply) if Instant::now() < deadline => (reply, None),
                    Ok(_) => (timed_out(), None),
                    Err(RecvTimeoutError::Timeout) => (timed_out(), Some(thread)),
                    Err(RecvTimeoutError::Disconnected) => {
                        (error_message("internal", "history reader stopped"), None)
                    }
                }
            }
            Err(error) => (
                error_message("internal", format!("cannot start history reader: {error}")),
                None,
            ),
        };

        let mut workers = self
            .history_workers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        workers.active -= 1;
        workers.abandoned.extend(abandoned);
        reply
    }

    fn takes_new_gate(&self, token: Option<&str>) -> Result<bool, ServeError> {
        let (reply, answer) = mpsc::channel();
        self.send(Command::TakesNew {
            token: token.map(str::to_owned),
            reply,
        })?;
        answer.recv().map_err(|_| ServeError::EngineStopped)
    }

    pub fn dashboard_token_matches(&self, token: &str) -> bool {
        token_matches(&self.token_file, token)
    }

    fn refuse_remote(
        &self,
        request: &Message,
        token: Option<&str>,
    ) -> Option<(&'static str, &'static str)> {
        if !remote_allowed(request) {
            return Some(("forbidden", "request is not allowed for remote callers"));
        }
        if !is_write(request) {
            return None;
        }
        match token {
            None => Some((
                "token_required",
                "remote writes require the dashboard token",
            )),
            Some(token) if self.dashboard_token_matches(token) => None,
            Some(_) => Some(("forbidden", "dashboard token does not match")),
        }
    }

    pub(crate) fn detach(&self, attachment: Attachment) {
        let _ = self.send(Command::Detach(attachment));
    }

    pub(crate) fn done(&self, attachment: Attachment) {
        let _ = self.send(Command::Done(attachment));
    }

    fn send(&self, command: Command) -> Result<(), ServeError> {
        self.commands
            .send(command)
            .map_err(|_| ServeError::EngineStopped)?;
        self.stop.store(true, Ordering::SeqCst);
        self.engine.unpark();
        Ok(())
    }
}

fn single(message: Message) -> Receiver<Message> {
    let (send, receive) = mpsc::channel();
    let _ = send.send(message);
    receive
}

pub(crate) fn error_message(code: &str, message: impl Into<String>) -> Message {
    Message::Response(Response::Error {
        code: code.into(),
        message: message.into(),
    })
}
