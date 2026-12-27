use std::collections::VecDeque;
use std::io::ErrorKind;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use airspace_proto::{
    AcceptedState, ExitCode, Finish, JobKind, LogChunk, MAX_STATUS_PAGE, Message, Request,
    Response, StatusSection, WaitEvent, WaitRecord,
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
    let id = resolve(call, None)?;
    let history = history(call, &id, None)?.ok_or_else(retry)?;
    Ok(json!({"finish":history.finish,"waits":history.waits,"waits_total":history.total}))
}

struct History {
    finish: Option<Box<Finish>>,
    waits: VecDeque<WaitRecord>,
    total: usize,
    gate: bool,
    state: Option<AcceptedState>,
    job: Option<String>,
}

fn history(call: &Call, id: &str, deadline: Option<Instant>) -> ReadResult<Option<History>> {
    let mut history = History {
        finish: None,
        waits: VecDeque::with_capacity(WAIT_RECORDS),
        total: 0,
        gate: id.starts_with("g-"),
        state: None,
        job: None,
    };
    let mut after = None;
    loop {
        let Some(reply) = observe(
            call,
            Request::WhyPage {
                id: id.into(),
                after: after.clone(),
                limit: MAX_STATUS_PAGE,
            },
            deadline,
        )?
        else {
            return Ok(after.is_some().then_some(history));
        };
        let Response::WhyPage {
            waits,
            finish,
            next,
            ..
        } = reply
        else {
            return Err(retry());
        };
        history.finish = history.finish.or(finish);
        history.total += waits.len();
        for wait in waits {
            history.gate |= wait.kind == JobKind::Shard;
            match wait.event {
                WaitEvent::Admit => history.state = Some(AcceptedState::Running),
                WaitEvent::Wait if !history.gate => history.state = Some(AcceptedState::Queued),
                _ => {}
            }
            history.job = Some(wait.job.clone());
            if history.waits.len() == WAIT_RECORDS {
                history.waits.pop_front();
            }
            history.waits.push_back(wait);
        }
        if next.is_none() {
            return Ok(Some(history));
        }
        if next == after {
            return Err(retry());
        }
        after = next;
    }
}

fn resolve(call: &Call, deadline: Option<Instant>) -> ReadResult<String> {
    let id = id(call);
    if !id.starts_with("mcp-") {
        return Ok(id.into());
    }
    match observe(
        call,
        Request::AttachSubmission {
            submission_token: id.into(),
            fingerprint: None,
        },
        deadline,
    )? {
        Some(Response::Accepted { id, .. }) => Ok(id),
        _ => Err(retry()),
    }
}

fn observe(
    call: &Call,
    request: Request,
    deadline: Option<Instant>,
) -> ReadResult<Option<Response>> {
    if cancelled(call) {
        return Err(retry());
    }
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Ok(None);
    }
    let Some(mut conn) = observation_connection(call, deadline)? else {
        return Ok(None);
    };
    let deadline = deadline.unwrap_or_else(|| Instant::now() + HELLO_TIMEOUT);
    if cancelled(call) {
        return Err(retry());
    }
    if Instant::now() >= deadline {
        return Ok(None);
    }
    conn.send(&Message::Request(request)).map_err(|_| retry())?;
    while !cancelled(call) {
        if let Some(reply) = try_response(&mut conn)? {
            return Ok(Some(reply));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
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

fn observation_connection(call: &Call, deadline: Option<Instant>) -> ReadResult<Option<Conn>> {
    let Some(deadline) = deadline else {
        return connect(&call.session).map(Some);
    };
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

fn active_state(
    call: &Call,
    id: &str,
    history: &History,
    deadline: Option<Instant>,
) -> ReadResult<Option<(AcceptedState, Option<String>)>> {
    if let Some(state) = history.state {
        return Ok(Some((state, history.job.clone())));
    }
    // Immediate starts leave no admission record in the wait history.
    let section = if history.gate {
        StatusSection::Gates
    } else {
        StatusSection::Running
    };
    let mut after = None;
    loop {
        match observe(
            call,
            Request::StatusPage {
                section: Some(section),
                after: after.clone(),
                limit: MAX_STATUS_PAGE,
            },
            deadline,
        )? {
            Some(Response::StatusPage { rows, next, .. }) => {
                if let Some(row) = rows.iter().find(|row| row["id"] == id) {
                    let state = if history.gate && row["started_at"].is_null() {
                        AcceptedState::Queued
                    } else {
                        AcceptedState::Running
                    };
                    return Ok(Some((state, row["job"].as_str().map(str::to_owned))));
                }
                if next.is_none() {
                    return Ok(Some((AcceptedState::Queued, history.job.clone())));
                }
                if next == after {
                    return Err(retry());
                }
                after = next;
            }
            None => return Ok(None),
            _ => return Err(retry()),
        }
    }
}

pub fn result(call: &Call) -> ReadResult {
    let start = Instant::now();
    let wait = call.arguments["wait_seconds"].as_u64().unwrap_or(0);
    let deadline = (wait > 0).then(|| start + Duration::from_secs(wait));
    let id = resolve(call, deadline)?;
    let mut state = None;
    loop {
        if let Some(history) = history(call, &id, deadline)? {
            if let Some(finish) = history.finish {
                return Ok(finished_result(&id, history.gate, &finish));
            }
            state = active_state(call, &id, &history, deadline)?
                .map(|(state, _)| state)
                .or(state)
                .or(Some(AcceptedState::Queued));
        }
        match deadline {
            Some(deadline) if Instant::now() < deadline => {
                client::sleep(None, Some(deadline.min(Instant::now() + WAIT_STEP)));
            }
            _ => return Ok(json!({"id":id,"state":state.ok_or_else(retry)?})),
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
    let offset = call.arguments["offset"].as_u64();
    let limit = number(&call.arguments["max_bytes"], 16_384);
    if call.arguments["step"].is_string() && id.starts_with("g-") {
        return gate_log(call, &id, offset, limit);
    }

    let history = history(call, &id, None)?.ok_or_else(retry)?;
    if history.gate {
        return gate_log(call, &id, offset, limit);
    }

    let position = offset.unwrap_or(0);
    let Some(finish) = history.finish else {
        let (state, job) = active_state(call, &id, &history, None)?.ok_or_else(retry)?;
        let file = match job {
            Some(job) => open_run_log(&call.session.state_dir, &id, &job)?,
            None => None,
        };
        let Some(file) = file else {
            return Ok(json!({"text":"","offset":position,"next_offset":position,
                "complete":false,"state":state,"message":"A run's log can be read here when it ends."}));
        };
        let mut answer = read_file(&file, offset, limit)?;
        answer["complete"] = json!(false);
        answer["state"] = json!(state);
        return Ok(answer);
    };
    let Some(path) = finish.log else {
        return Ok(json!({"text":"","offset":position,"next_offset":position,
            "complete":true,"state":AcceptedState::Finished}));
    };
    let log = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    )
    .map_err(|_| retry())?;
    read_file(&log, offset, limit)
}

fn open_run_log(state_dir: &Path, id: &str, job: &str) -> ReadResult<Option<OwnedFd>> {
    use rustix::fs::{CWD, Mode, OFlags, openat};

    let plain = |name: &str| !matches!(name, "" | "." | "..") && !name.contains(['/', '\0']);
    if !plain(id) || !plain(job) {
        return Err(retry());
    }
    let folder = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let inside = folder | OFlags::NOFOLLOW;
    let open = || {
        let state = openat(CWD, state_dir, folder, Mode::empty())?;
        let runs = openat(&state, "runs", inside, Mode::empty())?;
        let run = openat(&runs, id, inside, Mode::empty())?;
        openat(
            &run,
            format!("{job}.log"),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
    };
    match open() {
        Ok(log) => Ok(Some(log)),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(_) => Err(retry()),
    }
}

fn read_file(log: &OwnedFd, offset: Option<u64>, limit: u32) -> ReadResult {
    let stat = rustix::fs::fstat(log).map_err(|_| retry())?;
    if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::RegularFile {
        return Err(retry());
    }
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
