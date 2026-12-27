use std::collections::VecDeque;
use std::io::ErrorKind;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use airspace_proto::{
    AcceptedState, ExitCode, Finish, JobKind, MAX_STATUS_PAGE, Message, Request, RequestOptions,
    Response, ServerFacts, StatusSection,
};
use serde_json::{Value, json};

use super::{Call, Session, ToolFailure, submit};
use crate::client::{self, Conn, Connect};

const WAIT_STEP: Duration = Duration::from_millis(200);
/// Longer than the handshake allows, because the engine may be busy when it takes a request.
const REPLY_TIMEOUT: Duration = Duration::from_secs(3);
const WAIT_RECORDS: usize = 20;
const MAX_LOG_REQUESTS: usize = 64;
const STILL_PENDING: &str = "this submission is still pending: airspace has not accepted it yet; \
    ask result with this handle again and do not submit it again";

pub(super) type ReadResult<T = Value> = Result<T, ToolFailure>;

pub(super) fn out_of_reach(session: &Session) -> ToolFailure {
    ToolFailure::Failed(format!(
        "airspace is not running; {}",
        crate::how_to_start(&session.state_dir)
    ))
}

fn retry() -> ToolFailure {
    ToolFailure::Failed("Check that airspace is running and try again.".into())
}

/// For a reply that arrived and is not one that the request can have.
fn unexpected() -> ToolFailure {
    ToolFailure::Failed(
        "airspace gave an answer that this server does not know. Restart or upgrade airspace."
            .into(),
    )
}

pub(super) fn unknown(id: &str) -> ToolFailure {
    ToolFailure::Failed(format!(
        "airspace has no request {id}; results are kept for 24 hours"
    ))
}

fn too_old(what: &str) -> ToolFailure {
    ToolFailure::Failed(format!(
        "The running airspace is too old to {what}. Restart or upgrade airspace."
    ))
}

fn connect(session: &Session) -> ReadResult<Conn> {
    match client::connect(&session.socket) {
        Ok(Connect::Ready(conn)) => Ok(conn),
        Ok(Connect::Absent) => Err(out_of_reach(session)),
        Err(failure) if failure.code == ExitCode::DaemonUnreachable => Err(out_of_reach(session)),
        Err(failure) if failure.code == ExitCode::VersionSkew => Err(ToolFailure::Failed(
            "The running airspace does not work with this version of aspc. Restart or upgrade airspace."
                .into(),
        )),
        Err(_) => Err(retry()),
    }
}

/// As [`observe`], with an error reply as a failure. `asked` is the id that the request names.
fn ask(
    call: &Call,
    asked: Option<&str>,
    request: &Request,
    until: Option<Instant>,
) -> ReadResult<Option<Response>> {
    // Looked for before the daemon is asked, so that a client which ends with its job accepted in
    // between cannot make the job look unknown.
    let pending = asked.is_some_and(submit::has_client);
    match (observe(call, request, until)?, asked) {
        (Some(Response::Error { code, .. }), Some(id)) if code == "unknown_id" => Err(if pending {
            ToolFailure::Pending(STILL_PENDING.into())
        } else {
            unknown(id)
        }),
        (Some(Response::Error { message, .. }), _) => Err(ToolFailure::Failed(message)),
        (reply, _) => Ok(reply),
    }
}

fn request(call: &Call, request: &Request) -> ReadResult<Response> {
    ask(call, call.arguments["id"].as_str(), request, None)?
        .ok_or_else(|| out_of_reach(&call.session))
}

pub fn status(call: &Call) -> ReadResult {
    let reply = request(
        call,
        &Request::StatusPage {
            section: None,
            after: None,
            limit: 20,
        },
    )?;
    match reply {
        Response::Status(_) => serde_json::to_value(reply).map_err(|_| unexpected()),
        _ => Err(unexpected()),
    }
}

pub fn queue(call: &Call) -> ReadResult {
    let reply = request(
        call,
        &Request::StatusPage {
            section: Some(StatusSection::Queued),
            after: call.arguments["after"].as_str().map(str::to_owned),
            limit: number(&call.arguments["limit"], 50),
        },
    )?;
    match reply {
        Response::StatusPage {
            section: StatusSection::Queued,
            ..
        } => serde_json::to_value(reply).map_err(|_| unexpected()),
        _ => Err(unexpected()),
    }
}

pub fn why(call: &Call) -> ReadResult {
    let mut last = VecDeque::with_capacity(WAIT_RECORDS);
    let mut total = 0;
    let mut ended = None;
    let mut after = None;
    loop {
        let Response::WhyPage {
            waits,
            finish,
            next,
            ..
        } = request(
            call,
            &Request::WhyPage {
                id: id(call).into(),
                after: after.clone(),
                limit: MAX_STATUS_PAGE,
            },
        )?
        else {
            return Err(unexpected());
        };
        ended = ended.or(finish);
        total += waits.len();
        for wait in waits {
            if last.len() == WAIT_RECORDS {
                last.pop_front();
            }
            last.push_back(wait);
        }
        if next.is_none() {
            return Ok(json!({"finish":ended,"waits":last,"waits_total":total}));
        }
        if next == after {
            return Err(unexpected());
        }
        after = next;
    }
}

pub(super) struct Progress {
    pub id: String,
    /// `None` from a daemon that does not report it.
    pub state: Option<AcceptedState>,
    pub finish: Option<Box<Finish>>,
    gate: bool,
}

impl Progress {
    /// What `result` answers with.
    pub fn answer(&self) -> ReadResult {
        if let Some(finish) = &self.finish {
            return Ok(finished_result(&self.id, self.gate, finish));
        }
        let state = self
            .state
            .ok_or_else(|| too_old("report the state of a request"))?;
        Ok(json!({"id":self.id,"state":state}))
    }
}

/// `None` once `until` has passed.
pub(super) fn progress(
    call: &Call,
    asked: &str,
    until: Option<Instant>,
) -> ReadResult<Option<Progress>> {
    let first_page = Request::WhyPage {
        id: asked.into(),
        after: None,
        limit: 1,
    };
    let Some(reply) = ask(call, Some(asked), &first_page, until)? else {
        return Ok(None);
    };
    match reply {
        Response::WhyPage {
            id,
            state,
            waits,
            finish,
            ..
        } => Ok(Some(Progress {
            gate: id.starts_with("g-") || waits.iter().any(|wait| wait.kind == JobKind::Shard),
            id,
            state,
            finish,
        })),
        _ => Err(unexpected()),
    }
}

/// Sends one request on a connection of its own. Answers `None` once `until` has passed, and fails
/// when the daemon takes longer than a reply may take.
pub(super) fn observe(
    call: &Call,
    request: &Request,
    until: Option<Instant>,
) -> ReadResult<Option<Response>> {
    let limit = Instant::now() + REPLY_TIMEOUT;
    let deadline = until.map_or(limit, |until| until.min(limit));
    exchange(call, request, RequestOptions::default(), deadline, until)
}

/// Cancels a request. The daemon answers when it has ended, or `None` once `until` has passed.
pub(super) fn cancel(
    call: &Call,
    id: String,
    reason: String,
    until: Instant,
) -> ReadResult<Option<Response>> {
    let options = RequestOptions {
        reason: Some(reason),
        ..RequestOptions::default()
    };
    exchange(call, &Request::Cancel { id }, options, until, Some(until))
}

fn exchange(
    call: &Call,
    request: &Request,
    mut options: RequestOptions,
    deadline: Instant,
    until: Option<Instant>,
) -> ReadResult<Option<Response>> {
    let late = || {
        if until == Some(deadline) {
            Ok(None)
        } else {
            Err(out_of_reach(&call.session))
        }
    };
    let Some(mut conn) = observation_connection(call, deadline)? else {
        return late();
    };
    if let Some(what) = lacking(&conn.server, request) {
        return Err(too_old(what));
    }
    if !conn.supports("reason") {
        options.reason = None;
    }
    conn.send_request(request, &options).map_err(|_| retry())?;
    while !cancelled(call) {
        if let Some(reply) = try_response(&mut conn)? {
            return Ok(Some(reply));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return late();
        }
        let mut socket = [rustix::event::PollFd::from_borrowed_fd(
            conn.as_fd(),
            rustix::event::PollFlags::IN,
        )];
        let timeout =
            rustix::event::Timespec::try_from(remaining.min(WAIT_STEP)).map_err(|_| retry())?;
        rustix::event::poll(&mut socket, Some(&timeout)).map_err(|_| retry())?;
    }
    Err(retry())
}

/// What a daemon with these facts cannot do for `request`, which it might not even parse.
fn lacking(server: &ServerFacts, request: &Request) -> Option<&'static str> {
    match request {
        Request::StatusPage { section: None, .. } if !server.status_pages => {
            Some("report its status")
        }
        Request::StatusPage { .. } if !server.status_pages => Some("list its queue"),
        Request::WhyPage { .. } if !server.why_pages => Some("report on one request"),
        Request::WhyPage { id, .. } if id.starts_with("mcp-") && !server.why_tokens => {
            Some("find a request by its handle")
        }
        _ => None,
    }
}

fn observation_connection(call: &Call, deadline: Instant) -> ReadResult<Option<Conn>> {
    if Instant::now() >= deadline {
        return Ok(None);
    }
    let session = Arc::clone(&call.session);
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .spawn(move || {
            let _ = sender.send(connect(&session));
        })
        .map_err(|_| retry())?;
    while !cancelled(call) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        match receiver.recv_timeout(remaining.min(WAIT_STEP)) {
            Ok(conn) => return conn.map(Some),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(retry()),
        }
    }
    Err(retry())
}

fn try_response(conn: &mut Conn) -> ReadResult<Option<Response>> {
    match conn.try_recv() {
        Ok(Some(Message::Response(reply))) => Ok(Some(reply)),
        Err(error) if error.kind() == ErrorKind::WouldBlock => Ok(None),
        Ok(Some(_)) => Err(unexpected()),
        Err(error) if error.kind() == ErrorKind::InvalidData => Err(unexpected()),
        _ => Err(retry()),
    }
}

fn cancelled(call: &Call) -> bool {
    call.cancelled.load(Ordering::Acquire)
}

fn id(call: &Call) -> &str {
    call.arguments["id"].as_str().expect("validated id")
}

fn number(field: &Value, default: u32) -> u32 {
    field
        .as_u64()
        .map_or(default, |n| u32::try_from(n).expect("validated bound"))
}

pub fn result(call: &Call) -> ReadResult {
    let wait = call.arguments["wait_seconds"].as_u64().unwrap_or(0);
    let deadline = (wait > 0).then(|| Instant::now() + Duration::from_secs(wait));
    let mut last = None;
    loop {
        match progress(call, id(call), deadline) {
            Err(ToolFailure::Pending(message)) => {
                let answer = json!({"handle":id(call),"state":"unknown","message":message});
                last = Some((answer, None));
            }
            found => {
                if let Some(progress) = found? {
                    let answer = progress.answer()?;
                    if progress.finish.is_some() {
                        return Ok(answer);
                    }
                    last = Some((answer, progress.state));
                }
            }
        }
        match deadline {
            Some(deadline)
                if Instant::now() < deadline
                    && !matches!(last, Some((_, Some(AcceptedState::Finished)))) =>
            {
                client::sleep(None, Some(deadline.min(Instant::now() + WAIT_STEP)));
            }
            _ => {
                return last
                    .map(|(answer, _)| answer)
                    .ok_or_else(|| out_of_reach(&call.session));
            }
        }
    }
}

fn finished_result(id: &str, gate: bool, finish: &Finish) -> Value {
    let mut result = json!({
        "id":id,"state":"finished","outcome":finish.outcome,"exit_code":finish.exit_code,
        "reason":finish.cause,"started_at":finish.started_at,"ended_at":finish.ended_at,
    });
    if gate || !finish.shards.is_empty() {
        let failed: Vec<_> = finish
            .shards
            .iter()
            .map(|shard| json!({"step":shard.step,"shard":shard.shard,"exit_code":shard.exit_code}))
            .collect();
        result["failed_shards"] = json!(failed);
        if finish.more_shards != 0 {
            result["more_failed_shards"] = json!(finish.more_shards);
        }
    }
    result
}

pub fn log(call: &Call) -> ReadResult {
    // Read before the log, so that the output of a request that had ended is all there.
    let Progress { id, state, .. } = progress(call, id(call), None)?.ok_or_else(retry)?;
    let step = call.arguments["step"].as_str();
    let shard = number(&call.arguments["shard"], u32::from(step.is_some()));
    let limit = number(&call.arguments["max_bytes"], 16_384);
    let read = |offset| {
        let request = Request::Log {
            id: id.clone(),
            step: step.unwrap_or_default().into(),
            shard,
            offset,
            max_bytes: limit,
        };
        match observe(call, &request, None)?.ok_or_else(retry)? {
            Response::Log(chunk) => Ok(chunk),
            Response::Error { code, message } => Err(match code.as_str() {
                "unknown_id" if state.is_none() => too_old("read this log"),
                "unknown_id" => ToolFailure::Failed(format!(
                    "airspace does not keep the log of {id} any more; results are kept for 24 hours"
                )),
                "bad_request" if step.is_none() => {
                    ToolFailure::BadRequest("Give the gate step to read its log.".into())
                }
                _ => ToolFailure::Failed(message),
            }),
            _ => Err(unexpected()),
        }
    };
    let offset = call.arguments["offset"].as_u64();
    let mut chunk = read(offset.unwrap_or(0))?;
    if offset.is_none() {
        for _ in 1..MAX_LOG_REQUESTS {
            let tail = chunk.size_bytes.saturating_sub(u64::from(limit));
            let inside = chunk.offset <= chunk.size_bytes;
            if inside && (chunk.eof || tail <= chunk.offset) {
                break;
            }
            chunk = read(tail)?;
        }
    }
    let bytes = chunk
        .size_bytes
        .saturating_sub(chunk.offset)
        .min(u64::from(limit));
    let ended = state.is_none_or(|state| state == AcceptedState::Finished);
    let mut answer = json!({
        "text":chunk.data,"offset":chunk.offset,"next_offset":chunk.offset.saturating_add(bytes),
        "total_bytes":chunk.size_bytes,"complete":ended && chunk.eof,
    });
    if let Some(state) = state {
        answer["state"] = json!(state);
    }
    Ok(answer)
}
