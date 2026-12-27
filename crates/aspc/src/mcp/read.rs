use std::collections::VecDeque;
use std::io::ErrorKind;
use std::os::fd::OwnedFd;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use airspace_proto::{
    AcceptedState, ExitCode, GateResult, LogChunk, MAX_STATUS_PAGE, Message, Outcome, Request,
    RequestOptions, Response, Severity, StatusSection,
};
use serde_json::{Value, json};

use super::{Call, Session, ToolFailure};
use crate::client::{self, Conn, Connect, HELLO_TIMEOUT};

const WAIT_STEP: Duration = Duration::from_millis(200);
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

fn daemon_error(code: &str) -> ToolFailure {
    if code == "unknown_id" {
        ToolFailure("airspace has no request ID; results are kept for 24 hours".into())
    } else {
        retry()
    }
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

fn check(reply: Response) -> ReadResult<Response> {
    match reply {
        Response::Error { code, .. } => Err(daemon_error(&code)),
        reply => Ok(reply),
    }
}

fn request(session: &Session, request: Request) -> ReadResult<Response> {
    check(client::round_trip(&mut connect(session)?, request).map_err(|_| retry())?)
}

pub fn status(call: &Call) -> ReadResult {
    let reply = request(
        &call.session,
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
        &call.session,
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
    let wanted = id(call);
    let id = if wanted.starts_with("mcp-") {
        resolve(&call.session, wanted)?.1
    } else {
        wanted.to_owned()
    };
    let mut after = None;
    let mut latest = VecDeque::with_capacity(WAIT_RECORDS);
    let mut total = 0;
    let mut finish = None;
    loop {
        if cancelled(call) {
            return Err(retry());
        }
        let Response::WhyPage {
            waits,
            finish: page_finish,
            next,
            ..
        } = request(
            &call.session,
            Request::WhyPage {
                id: id.clone(),
                after: after.clone(),
                limit: MAX_STATUS_PAGE,
            },
        )?
        else {
            return Err(retry());
        };
        finish = finish.or(page_finish);
        total += waits.len();
        for wait in waits {
            if latest.len() == WAIT_RECORDS {
                latest.pop_front();
            }
            latest.push_back(wait);
        }
        if next.is_none() {
            return Ok(json!({"finish":finish,"waits":latest,"waits_total":total}));
        }
        if next == after {
            return Err(retry());
        }
        after = next;
    }
}

struct Attached {
    conn: Conn,
    id: String,
    state: AcceptedState,
    run: bool,
}

pub fn resolve(session: &Session, id: &str) -> Result<(Conn, String, AcceptedState), ToolFailure> {
    let accepted = attach(session, id, false)?;
    Ok((accepted.conn, accepted.id, accepted.state))
}

fn attach(session: &Session, id: &str, follow: bool) -> ReadResult<Attached> {
    let mut conn = connect(session)?;
    let request = if id.starts_with("mcp-") {
        Request::AttachSubmission {
            submission_token: id.into(),
            fingerprint: None,
        }
    } else {
        Request::Attach { id: id.into() }
    };
    let options = RequestOptions {
        follow,
        ..RequestOptions::default()
    };
    conn.send_request(&request, &options).map_err(|error| {
        if error.kind() == ErrorKind::Unsupported {
            ToolFailure("Update airspace to read run logs.".into())
        } else {
            retry()
        }
    })?;
    let deadline = Instant::now() + HELLO_TIMEOUT;
    loop {
        if let Some(reply) = try_response(&mut conn)? {
            return match reply {
                Response::Accepted { id, state, run } => Ok(Attached {
                    conn,
                    id,
                    state,
                    run,
                }),
                _ => Err(retry()),
            };
        }
        let mut socket = [rustix::event::PollFd::from_borrowed_fd(
            conn.as_fd(),
            rustix::event::PollFlags::IN,
        )];
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout = rustix::event::Timespec::try_from(remaining).map_err(|_| retry())?;
        if rustix::event::poll(&mut socket, Some(&timeout)).map_err(|_| retry())? == 0 {
            return Err(retry());
        }
    }
}

fn try_response(conn: &mut Conn) -> ReadResult<Option<Response>> {
    match conn.try_recv() {
        Ok(Some(Message::Response(reply))) => check(reply).map(Some),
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
    let start = Instant::now();
    let wait = call.arguments["wait_seconds"].as_u64().unwrap_or(0);
    let (mut conn, id, mut state) = resolve(&call.session, id(call))?;
    let deadline = if state == AcceptedState::Finished && wait == 0 {
        Instant::now() + HELLO_TIMEOUT
    } else {
        start + Duration::from_secs(wait)
    };
    loop {
        if cancelled(call) {
            return Err(retry());
        }
        match try_response(&mut conn)? {
            Some(Response::RunFinished {
                outcome,
                exit_code,
                reason,
                waited_ms,
                wall_ms,
                peak_bytes,
                ..
            }) => {
                return Ok(
                    json!({"id":id,"state":"finished","outcome":outcome,"exit_code":exit_code,
                    "reason":reason,"waited_ms":waited_ms,"wall_ms":wall_ms,"peak_bytes":peak_bytes}),
                );
            }
            Some(Response::GateFinished { result, .. }) => return Ok(gate_result(&id, &result)),
            Some(Response::GateFinishedSummary(summary)) => {
                return summarized_gate(
                    call,
                    &id,
                    &summary.result.summary,
                    start + Duration::from_secs(wait.max(3)),
                );
            }
            Some(event) => observed_state(&mut state, &event),
            None if Instant::now() < deadline => {
                client::sleep(None, Some(deadline.min(Instant::now() + WAIT_STEP)));
                continue;
            }
            None => {}
        }
        if Instant::now() >= deadline {
            return Ok(json!({"id":id,"state":state}));
        }
    }
}

fn observed_state(state: &mut AcceptedState, event: &Response) {
    match event {
        Response::Started { .. }
        | Response::Shard {
            state: airspace_proto::ShardState::Running,
            ..
        } => {
            *state = AcceptedState::Running;
        }
        Response::Preempted { .. } => *state = AcceptedState::Queued,
        _ => {}
    }
}

fn gate_result(id: &str, result: &GateResult) -> Value {
    let failed: Vec<_> = result
        .steps
        .iter()
        .flat_map(|step| {
            step.shards.iter().filter(|shard| shard.outcome == Outcome::Failed).map(|shard| {
            json!({"step":step.step,"shard":shard.shard,"exit_code":shard.exit_code})
        })
        })
        .collect();
    let reason = result
        .lint
        .iter()
        .find(|finding| finding.severity == Severity::Error)
        .map(|finding| finding.message.as_str());
    json!({"id":id,"state":"finished","outcome":result.outcome,"exit_code":result.exit_code,
        "reason":reason,"submitted_at":result.submitted_at,"finished_at":result.finished_at,
        "wall_ms":result.wall_ms,"waited_ms":result.waited_ms,"failed_shards":failed})
}

fn summarized_gate(call: &Call, id: &str, result: &GateResult, deadline: Instant) -> ReadResult {
    let truncated =
        || ToolFailure("Use why with this ID to see the gate's retained finish details.".into());
    if Instant::now() + HELLO_TIMEOUT >= deadline || cancelled(call) {
        return Err(truncated());
    }
    let mut conn = connect(&call.session)?;
    let request = Request::WhyPage {
        id: id.into(),
        after: None,
        limit: 1,
    };
    conn.send(&Message::Request(request)).map_err(|_| retry())?;
    loop {
        if cancelled(call) || Instant::now() >= deadline {
            return Err(truncated());
        }
        if let Some(response) = try_response(&mut conn)? {
            let Response::WhyPage {
                finish: Some(finish),
                ..
            } = response
            else {
                return Err(truncated());
            };
            let mut result = gate_result(id, result);
            result["reason"] = json!(finish.cause);
            result["failed_shards"] =
                json!(finish.shards.iter().map(|shard| {
                json!({"step":shard.step,"shard":shard.shard,"exit_code":shard.exit_code})
            }).collect::<Vec<_>>());
            if finish.more_shards != 0 {
                result["more_failed_shards"] = json!(finish.more_shards);
            }
            return Ok(result);
        }
        client::sleep(None, Some(deadline.min(Instant::now() + WAIT_STEP)));
    }
}

pub fn log(call: &Call) -> ReadResult {
    let attached = attach(&call.session, id(call), true)?;
    let offset = call.arguments["offset"].as_u64();
    let limit = number(&call.arguments["max_bytes"], 16_384);
    if attached.run {
        run_log(call, attached, offset, limit)
    } else {
        let id = attached.id;
        drop(attached.conn);
        gate_log(call, &id, offset, limit)
    }
}

fn run_log(call: &Call, mut attached: Attached, offset: Option<u64>, limit: u32) -> ReadResult {
    let mut state = attached.state;
    let mut deadline = Instant::now();
    if matches!(state, AcceptedState::Running | AcceptedState::Finished) {
        deadline += WAIT_STEP;
    }
    loop {
        if cancelled(call) {
            return Err(retry());
        }
        match try_response(&mut attached.conn)? {
            Some(Response::Output { input, .. }) => {
                let fds = attached
                    .conn
                    .take_fds(2 + usize::from(input))
                    .ok_or_else(retry)?;
                let mut fds = fds.into_iter();
                let log = fds.next().ok_or_else(retry)?;
                drop(fds);
                return read_file(&log, offset, limit);
            }
            Some(Response::RunFinished { .. }) => {
                state = AcceptedState::Finished;
                break;
            }
            Some(event) => observed_state(&mut state, &event),
            None if Instant::now() >= deadline => break,
            None => client::sleep(None, Some(deadline)),
        }
    }
    let offset = offset.unwrap_or(0);
    Ok(json!({"text":"","offset":offset,"next_offset":offset,
        "complete":state == AcceptedState::Finished,"state":state}))
}

fn read_file(log: &OwnedFd, offset: Option<u64>, limit: u32) -> ReadResult {
    let stat = rustix::fs::fstat(log).map_err(|_| retry())?;
    let size = u64::try_from(stat.st_size).map_err(|_| retry())?;
    let offset = offset.unwrap_or_else(|| size.saturating_sub(u64::from(limit)));
    let length = size.saturating_sub(offset).min(u64::from(limit));
    let mut bytes = vec![0; usize::try_from(length).expect("bounded log read")];
    let mut read = 0;
    while read < bytes.len() {
        let count = rustix::io::pread(log, &mut bytes[read..], offset + read as u64)
            .map_err(|_| retry())?;
        if count == 0 {
            break;
        }
        read += count;
    }
    let next = offset.saturating_add(read as u64);
    Ok(
        json!({"text":String::from_utf8_lossy(&bytes[..read]),"offset":offset,
        "next_offset":next,"total_bytes":size,"complete":next >= size}),
    )
}

fn gate_log(call: &Call, id: &str, offset: Option<u64>, limit: u32) -> ReadResult {
    let step = call.arguments["step"]
        .as_str()
        .ok_or_else(|| ToolFailure(GATE_STEP_REQUIRED.into()))?;
    let shard = number(&call.arguments["shard"], 0);
    let read = |offset| {
        if cancelled(call) {
            return Err(retry());
        }
        match request(
            &call.session,
            Request::Log {
                id: id.into(),
                step: step.into(),
                shard,
                offset,
                max_bytes: limit,
            },
        )? {
            Response::Log(chunk) => Ok(chunk),
            _ => Err(retry()),
        }
    };
    let mut chunk = read(offset.unwrap_or(0))?;
    if offset.is_none() {
        for _ in 1..MAX_LOG_REQUESTS {
            let tail = chunk.size_bytes.saturating_sub(u64::from(limit));
            if chunk.eof || tail <= chunk.offset {
                break;
            }
            chunk = read(tail)?;
        }
    }
    Ok(log_chunk(&chunk, limit))
}

fn log_chunk(chunk: &LogChunk, limit: u32) -> Value {
    // The daemon decodes these source bytes as UTF-8, so text.len() can count replacement bytes.
    let bytes = chunk
        .size_bytes
        .saturating_sub(chunk.offset)
        .min(u64::from(limit));
    json!({"text":chunk.data,"offset":chunk.offset,"next_offset":chunk.offset.saturating_add(bytes),
        "total_bytes":chunk.size_bytes,"complete":chunk.eof})
}
