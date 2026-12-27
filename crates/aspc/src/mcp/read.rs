use std::collections::VecDeque;
use std::io::ErrorKind;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use airspace_proto::{
    AcceptedState, ExitCode, Finish, JobKind, MAX_STATUS_PAGE, Message, Request, Response,
    StatusSection,
};
use serde_json::{Value, json};

use super::{Call, Session, ToolFailure};
use crate::client::{self, Conn, Connect};

const WAIT_STEP: Duration = Duration::from_millis(200);
/// Longer than the handshake allows, because the engine may be busy when it takes a request.
const REPLY_TIMEOUT: Duration = Duration::from_secs(3);
const WAIT_RECORDS: usize = 20;
const MAX_LOG_REQUESTS: usize = 64;
pub(super) const GATE_STEP_REQUIRED: &str = "Give the gate step to read its log.";

type ReadResult<T = Value> = Result<T, ToolFailure>;

fn out_of_reach(session: &Session) -> ToolFailure {
    ToolFailure(format!(
        "airspace is not running; {}",
        crate::how_to_start(&session.state_dir)
    ))
}

fn retry() -> ToolFailure {
    ToolFailure("Check that airspace is running and try again.".into())
}

fn too_old(what: &str) -> ToolFailure {
    ToolFailure(format!(
        "The running airspace is too old to {what}. Restart or upgrade airspace."
    ))
}

fn connect(session: &Session) -> ReadResult<Conn> {
    match client::connect(&session.socket) {
        Ok(Connect::Ready(conn)) => Ok(conn),
        Ok(Connect::Absent) => Err(out_of_reach(session)),
        Err(failure) if failure.code == ExitCode::DaemonUnreachable => Err(out_of_reach(session)),
        Err(failure) if failure.code == ExitCode::VersionSkew => Err(ToolFailure(
            "Update airspace so the client and daemon versions match.".into(),
        )),
        Err(_) => Err(retry()),
    }
}

fn check(call: &Call, reply: Response) -> ReadResult<Response> {
    match reply {
        Response::Error { code, .. } if code == "unknown_id" => Err(ToolFailure(format!(
            "airspace has no request {}; results are kept for 24 hours",
            id(call)
        ))),
        Response::Error { .. } => Err(retry()),
        reply => Ok(reply),
    }
}

fn request(call: &Call, request: Request) -> ReadResult<Response> {
    check(
        call,
        observe(call, request, None)?.ok_or_else(|| out_of_reach(&call.session))?,
    )
}

pub fn status(call: &Call) -> ReadResult {
    let reply = request(
        call,
        Request::StatusPage {
            section: None,
            after: None,
            limit: 20,
        },
    )?;
    match reply {
        Response::Status(_) => serde_json::to_value(reply).map_err(|_| retry()),
        _ => Err(retry()),
    }
}

pub fn queue(call: &Call) -> ReadResult {
    let reply = request(
        call,
        Request::StatusPage {
            section: Some(StatusSection::Queued),
            after: call.arguments["after"].as_str().map(str::to_owned),
            limit: number(&call.arguments["limit"], 50),
        },
    )?;
    match reply {
        Response::StatusPage {
            section: StatusSection::Queued,
            ..
        } => serde_json::to_value(reply).map_err(|_| retry()),
        _ => Err(retry()),
    }
}

pub fn why(call: &Call) -> ReadResult {
    let id = resolve(call, None)?;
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
            Request::WhyPage {
                id: id.clone(),
                after: after.clone(),
                limit: MAX_STATUS_PAGE,
            },
        )?
        else {
            return Err(retry());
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
            return Err(retry());
        }
        after = next;
    }
}

struct Progress {
    /// `None` from a daemon that does not report it.
    state: Option<AcceptedState>,
    finish: Option<Box<Finish>>,
    gate: bool,
}

/// `None` once `until` has passed.
fn progress(call: &Call, id: &str, until: Option<Instant>) -> ReadResult<Option<Progress>> {
    let first_page = Request::WhyPage {
        id: id.into(),
        after: None,
        limit: 1,
    };
    let Some(reply) = observe(call, first_page, until)? else {
        return Ok(None);
    };
    match check(call, reply)? {
        Response::WhyPage {
            state,
            waits,
            finish,
            ..
        } => Ok(Some(Progress {
            state,
            finish,
            gate: id.starts_with("g-") || waits.iter().any(|wait| wait.kind == JobKind::Shard),
        })),
        _ => Err(retry()),
    }
}

fn resolve(call: &Call, until: Option<Instant>) -> ReadResult<String> {
    let id = id(call);
    if !id.starts_with("mcp-") {
        return Ok(id.into());
    }
    let attach = Request::AttachSubmission {
        submission_token: id.into(),
        fingerprint: None,
    };
    let reply = observe(call, attach, until)?.ok_or_else(|| out_of_reach(&call.session))?;
    match check(call, reply)? {
        Response::Accepted { id, .. } => Ok(id),
        _ => Err(retry()),
    }
}

/// Sends one request on a connection of its own. Answers `None` once `until` has passed, and fails
/// when the daemon takes longer than a reply may take.
fn observe(call: &Call, request: Request, until: Option<Instant>) -> ReadResult<Option<Response>> {
    let limit = Instant::now() + REPLY_TIMEOUT;
    let deadline = until.map_or(limit, |until| until.min(limit));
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
    conn.send(&Message::Request(request)).map_err(|_| retry())?;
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
    let id = resolve(call, deadline)?;
    let mut last = None;
    loop {
        if let Some(progress) = progress(call, &id, deadline)? {
            if let Some(finish) = progress.finish {
                return Ok(finished_result(&id, progress.gate, &finish));
            }
            let state = progress
                .state
                .ok_or_else(|| too_old("report the state of a request"))?;
            last = Some(state);
        }
        match deadline {
            Some(deadline)
                if Instant::now() < deadline && last != Some(AcceptedState::Finished) =>
            {
                client::sleep(None, Some(deadline.min(Instant::now() + WAIT_STEP)));
            }
            _ => {
                let state = last.ok_or_else(|| out_of_reach(&call.session))?;
                return Ok(json!({"id":id,"state":state}));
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
    let id = resolve(call, None)?;
    // Read before the log, so that the output of a request that had ended is all there.
    let state = progress(call, &id, None)?.ok_or_else(retry)?.state;
    let step = call.arguments["step"].as_str();
    let shard = number(&call.arguments["shard"], 0);
    let limit = number(&call.arguments["max_bytes"], 16_384);
    let read = |offset| {
        let request = Request::Log {
            id: id.clone(),
            step: step.unwrap_or_default().into(),
            shard,
            offset,
            max_bytes: limit,
        };
        match observe(call, request, None)?.ok_or_else(retry)? {
            Response::Log(chunk) => Ok(chunk),
            Response::Error { code, message } => Err(match code.as_str() {
                "unknown_id" if state.is_none() => too_old("read this log"),
                "unknown_id" => ToolFailure(format!(
                    "airspace does not keep the log of {id} any more; results are kept for 24 hours"
                )),
                "unknown_shard" | "log_gone" => ToolFailure(message),
                "bad_request" if step.is_none() => ToolFailure(GATE_STEP_REQUIRED.into()),
                _ => retry(),
            }),
            _ => Err(retry()),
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
