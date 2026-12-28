use std::collections::{BTreeMap, VecDeque};
use std::io::ErrorKind;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use airspace_proto::{
    AcceptedState, ExitCode, Finish, GateSummary, JobKind, MAX_STATUS_PAGE, Message, NeedKind,
    QueueEntry, QueuedJobStatus, Request, RequestOptions, Response, RunningEntry, SerialSummary,
    ServerFacts, StatusDoc, StatusSection, StatusTotals, UseSummary, WaitEvent, WaitRecord,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{Call, LOG_BUDGET, REPLY_BUDGET, Session, ToolFailure, submit};
use crate::client::{self, Conn, Connect};
use crate::millis;

const WAIT_STEP: Duration = Duration::from_millis(200);
/// Longer than the handshake allows, because the engine may be busy when it takes a request.
const REPLY_TIMEOUT: Duration = Duration::from_secs(3);
const WAIT_RECORDS: usize = 20;
const MAX_LOG_REQUESTS: usize = 64;
const SUMMARY_ROWS: usize = 5;
const TOP_REASONS: usize = 3;
const NAME_CHARS: usize = 60;
/// More slim rows than fit a reply.
const SECTION_ROWS: u32 = 50;
/// Each page costs the daemon a whole status, so the reasons of a longer queue are a sample.
const REASON_PAGES: usize = 25;
const LEFT_OUT: &str = "(left out: too long)";
const STILL_PENDING: &str = "this submission is still pending: airspace has not accepted it yet; \
    ask result with this handle again and do not submit it again";

pub(super) type ReadResult<T = Value> = Result<T, ToolFailure>;

pub(super) fn out_of_reach(session: &Session) -> ToolFailure {
    ToolFailure::Failed(format!(
        "airspace is not running; {}",
        crate::how_to_start(&session.paths.state_dir)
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

fn unknown(session: &Session, id: &str) -> ToolFailure {
    ToolFailure::Unknown(format!(
        "airspace has no request {id}; {}",
        kept_for(session.result_retention())
    ))
}

pub(super) fn kept_for(retention: Duration) -> String {
    let seconds = retention.as_secs();
    let (count, unit) = match seconds {
        _ if retention.subsec_nanos() != 0 => (millis(retention), "millisecond"),
        1.. if seconds.is_multiple_of(3_600) => (seconds / 3_600, "hour"),
        1.. if seconds.is_multiple_of(60) => (seconds / 60, "minute"),
        _ => (seconds, "second"),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("results are kept for {count} {unit}{plural}")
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
            unknown(&call.session, id)
        }),
        (Some(Response::Error { message, .. }), _) => Err(refused(&message)),
        (reply, _) => Ok(reply),
    }
}

fn request(call: &Call, request: &Request) -> ReadResult<Response> {
    ask(call, call.arguments["id"].as_str(), request, None)?
        .ok_or_else(|| out_of_reach(&call.session))
}

fn refused(message: &str) -> ToolFailure {
    ToolFailure::Failed(message.chars().take(REPLY_BUDGET).collect())
}

/// Characters of the text that is sent for `value`.
pub(super) fn length(value: &Value) -> usize {
    value.to_string().chars().count()
}

/// Cuts `answer` to the reply budget. `drop_row` takes one whole row out and says whether there
/// was one to take.
fn fit(answer: &mut Value, rest: &str, mut drop_row: impl FnMut(&mut Value) -> bool) {
    if length(answer) <= REPLY_BUDGET {
        return;
    }
    mark_cut(answer, rest);
    while length(answer) > REPLY_BUDGET && drop_row(answer) {}
    while length(answer) > REPLY_BUDGET {
        match longest_text(answer) {
            Some(text) if text.len() > LEFT_OUT.len() => *text = LEFT_OUT.into(),
            _ => break,
        }
    }
}

fn mark_cut(answer: &mut Value, rest: &str) {
    answer["cut"] = json!(true);
    answer["rest"] = json!(rest);
}

/// The longest string that may be left out. Ids, cursors and the hint are needed to ask again.
fn longest_text(value: &mut Value) -> Option<&mut String> {
    match value {
        Value::String(text) => Some(text),
        Value::Array(items) => items
            .iter_mut()
            .filter_map(longest_text)
            .max_by_key(|text| text.len()),
        Value::Object(fields) => fields
            .iter_mut()
            .filter(|(name, _)| !["id", "job", "next", "rest"].contains(&name.as_str()))
            .filter_map(|(_, field)| longest_text(field))
            .max_by_key(|text| text.len()),
        _ => None,
    }
}

fn list<'a>(answer: &'a mut Value, pointer: &str) -> Option<&'a mut Vec<Value>> {
    answer.pointer_mut(pointer).and_then(Value::as_array_mut)
}

/// Drops rows from the end of a page. `next` then follows the last row kept, by the field that
/// the daemon takes as `after`.
fn fit_page(answer: &mut Value, cursor: &str, rest: &str) {
    fit(answer, rest, |answer| {
        let Some(rows) = list(answer, "/rows").filter(|rows| rows.len() > 1) else {
            return false;
        };
        rows.pop();
        let next = rows[rows.len() - 1][cursor].clone();
        answer["next"] = next;
        true
    });
}

const SECTIONS: [(&str, StatusSection); 4] = [
    ("running", StatusSection::Running),
    ("waiting", StatusSection::Queued),
    ("gates", StatusSection::Gates),
    ("serial", StatusSection::Serial),
];

pub fn status(call: &Call) -> ReadResult {
    let after = call.arguments["after"].as_str();
    let Some(name) = call.arguments["section"].as_str() else {
        return match after {
            None => summary(call),
            Some(_) => Err(ToolFailure::BadRequest(
                "after needs a section: running, waiting, gates or serial".into(),
            )),
        };
    };
    let Some(&(name, section)) = SECTIONS.iter().find(|(known, _)| *known == name) else {
        return Err(ToolFailure::BadRequest(
            "there is no such section; the sections are running, waiting, gates and serial".into(),
        ));
    };
    let (rows, next) = page(call, section, after.map(str::to_owned), SECTION_ROWS)?;
    let rows = rows
        .into_iter()
        .map(|row| slim(section, row))
        .collect::<ReadResult<Vec<_>>>()?;
    let mut answer = json!({"section":name,"rows":rows});
    if let Some(next) = next {
        answer["next"] = json!(next);
    }
    let cursor = match section {
        StatusSection::Running | StatusSection::Queued => "job",
        StatusSection::Gates => "id",
        StatusSection::Serial => "repo",
    };
    fit_page(
        &mut answer,
        cursor,
        "call status again with this section and after set to next",
    );
    Ok(answer)
}

fn page(
    call: &Call,
    section: StatusSection,
    after: Option<String>,
    limit: u32,
) -> ReadResult<(Vec<Value>, Option<String>)> {
    let asked = Request::StatusPage {
        section: Some(section),
        after,
        limit,
    };
    match request(call, &asked)? {
        Response::StatusPage {
            section: listed,
            rows,
            next,
        } if listed == section => Ok((rows, next)),
        _ => Err(unexpected()),
    }
}

fn entry<T: DeserializeOwned>(row: Value) -> ReadResult<T> {
    serde_json::from_value(row).map_err(|_| unexpected())
}

/// One row of a section, without the lists and command lines that make a status long.
fn slim(section: StatusSection, row: Value) -> ReadResult {
    Ok(match section {
        StatusSection::Running => running_row(&entry(row)?),
        StatusSection::Queued => waiting_row(&entry(row)?, None),
        StatusSection::Gates => gate_row(&entry(row)?),
        StatusSection::Serial => {
            let serial: SerialSummary = entry(row)?;
            json!({"repo":serial.repo,"entries":serial.entries,"proposals":serial.proposals.len()})
        }
    })
}

fn short(text: &str) -> String {
    shorten(text, NAME_CHARS)
}

pub(super) fn shorten(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.into();
    }
    let mut short: String = text.chars().take(limit - 1).collect();
    short.push('…');
    short
}

/// What a person calls the job: its label, else its command, else the step of its gate.
fn job_row(
    id: &str,
    job: &str,
    label: Option<&str>,
    argv: &[String],
    step: (Option<&str>, Option<&str>, Option<u32>),
) -> Value {
    let (gate, step, shard) = step;
    let name = match label {
        Some(label) => label.into(),
        None if !argv.is_empty() => argv.join(" "),
        None => {
            let shard = shard.map(|shard| shard.to_string());
            let parts = [gate, step, shard.as_deref()];
            parts.into_iter().flatten().collect::<Vec<_>>().join(" ")
        }
    };
    let mut row = json!({"id":id,"job":job});
    if !name.is_empty() {
        row["label"] = json!(short(&name));
    }
    row
}

fn running_row(entry: &RunningEntry) -> Value {
    let step = (entry.gate.as_deref(), entry.step.as_deref(), entry.shard);
    let label = entry.label.as_deref();
    let mut row = job_row(&entry.id, &entry.job, label, &entry.argv, step);
    row["threads"] = json!(entry.threads);
    row
}

fn waiting_row(entry: &QueueEntry, job: Option<&QueuedJobStatus>) -> Value {
    let step = (entry.gate.as_deref(), entry.step.as_deref(), entry.shard);
    let label = job.and_then(|job| job.label.as_deref());
    let argv = job.map_or(&[][..], |job| job.argv.as_slice());
    let mut row = job_row(&entry.id, &entry.job, label, argv, step);
    if let Some(job) = job {
        row["threads"] = json!(job.threads);
    } else if let (NeedKind::Threads, Some(threads)) = (entry.need.kind, entry.need.need) {
        row["threads"] = json!(threads);
    }
    row["reason"] = json!(entry.reason);
    row
}

fn gate_row(gate: &GateSummary) -> Value {
    let mut row = json!({"id":gate.id,"repo":gate.repo,"gate":gate.gate,"state":gate.state,
        "threads":gate.threads,"submitted_at":gate.submitted_at});
    if let Some(label) = &gate.label {
        row["label"] = json!(short(label));
    }
    row
}

fn summary(call: &Call) -> ReadResult {
    let asked = Request::StatusPage {
        section: None,
        after: None,
        limit: 20,
    };
    let Response::Status(doc) = request(call, &asked)? else {
        return Err(unexpected());
    };
    let totals = doc.facts.totals.unwrap_or_else(|| {
        let count = |length: usize| u32::try_from(length).unwrap_or(u32::MAX);
        StatusTotals {
            running: count(doc.running.len()),
            queued: count(doc.queued.len()),
            gates: count(doc.gates.len()),
            serial: count(doc.serial.len()),
        }
    });
    let running: Vec<_> = doc
        .running
        .iter()
        .take(SUMMARY_ROWS)
        .map(|entry| {
            let mut row = running_row(entry);
            if let Some(used) = doc.facts.running_cpu.get(&entry.job) {
                row["cpu_used"] = json!(used);
            }
            row
        })
        .collect();
    let waiting: Vec<_> = doc
        .queued
        .iter()
        .take(SUMMARY_ROWS)
        .map(|row| waiting_row(row, doc.facts.queued_jobs.get(&row.job)))
        .collect();
    let cut = running.len() < totals.running as usize || waiting.len() < totals.queued as usize;
    let (reasons, counted) = wait_reasons(call, &doc, totals.queued as usize);
    let mut answer = json!({
        "profile":profile(call, &doc),
        "cpu":{"total":doc.host.threads,"free":doc.free_threads,
            "in_use":(doc.host.busy_threads * 10.0).round() / 10.0},
        "memory_bytes":{"total":doc.host.mem_total,"free":doc.host.mem_available,
            "in_use":doc.host.mem_used},
        "counts":{"running":totals.running,"waiting":totals.queued,"gates":totals.gates},
        "wait_reasons":reasons,"running":running,"waiting":waiting,
    });
    if let Some(cpu) = doc.facts.cpu {
        add_capacity(&mut answer["cpu"], &cpu, &doc.profile.name);
    }
    if let Some(memory) = doc.facts.memory {
        add_capacity(&mut answer["memory_bytes"], &memory, &doc.profile.name);
    }
    if let Some(rule) = &doc.facts.memory_rule {
        answer["memory_rule"] = json!(rule);
    }
    if counted < totals.queued as usize {
        answer["wait_reasons_counted"] = json!(counted);
    }
    let rest = "call status with section running, waiting, gates or serial";
    if cut {
        mark_cut(&mut answer, rest);
    }
    fit(&mut answer, rest, |answer| {
        let rows = |name: &str| answer[name].as_array().map_or(0, Vec::len);
        let longer = if rows("waiting") >= rows("running") {
            "/waiting"
        } else {
            "/running"
        };
        list(answer, longer).and_then(Vec::pop).is_some()
    });
    Ok(answer)
}

fn add_capacity<T: serde::Serialize>(
    summary: &mut Value,
    use_now: &airspace_proto::ResourceUse<T>,
    profile: &str,
) {
    summary["usable"] = json!(use_now.usable);
    summary["limit"] = json!(use_now.limit);
    summary["limit_profile"] = json!(profile);
    summary["reserved"] = json!(use_now.reserved);
    summary["used"] = json!(use_now.used);
    summary["used_elsewhere"] = json!(use_now.used_elsewhere);
    summary["free_to_start"] = json!(use_now.free_to_start);
}

/// The profile in use, with its limits when the daemon lists it.
fn profile(call: &Call, doc: &StatusDoc) -> Value {
    let mut profile = json!(doc.profile);
    let used = doc
        .facts
        .profile
        .clone()
        .filter(|one| one.name == doc.profile.name)
        .or_else(|| {
            let Ok(Some(Response::Profiles(all))) = observe(call, &Request::ProfileList {}, None)
            else {
                return None;
            };
            all.profiles
                .into_iter()
                .find(|one| one.name == doc.profile.name)
        });
    let Some(used) = used else {
        return profile;
    };
    let mut limits = json!(used);
    if let Some(limits) = limits.as_object_mut() {
        limits.retain(|name, _| !["name", "builtin", "priority"].contains(&name.as_str()));
    }
    profile["limits"] = limits;
    profile
}

/// The most common reasons over the whole queue, and how many waiting jobs were counted.
fn wait_reasons(call: &Call, doc: &StatusDoc, waiting: usize) -> (Vec<Value>, usize) {
    let mut reasons: Vec<String> = Vec::new();
    if doc.queued.len() < waiting {
        let mut after = None;
        for _ in 0..REASON_PAGES {
            // A cursor job can leave the queue between two pages; what was read still counts.
            let Ok((rows, next)) = page(call, StatusSection::Queued, after, MAX_STATUS_PAGE) else {
                break;
            };
            let read = rows
                .into_iter()
                .filter_map(|row| entry::<QueueEntry>(row).ok());
            reasons.extend(read.map(|row| row.reason));
            after = next;
            if after.is_none() {
                break;
            }
        }
    }
    if reasons.is_empty() {
        reasons = doc.queued.iter().map(|row| row.reason.clone()).collect();
    }
    let mut counts = BTreeMap::new();
    for reason in &reasons {
        *counts.entry(reason).or_insert(0_u32) += 1;
    }
    let mut counts: Vec<_> = counts.into_iter().collect();
    counts.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
    let top = counts
        .into_iter()
        .take(TOP_REASONS)
        .map(|(reason, count)| json!({"reason":reason,"count":count}))
        .collect();
    (top, reasons.len())
}

pub fn queue(call: &Call) -> ReadResult {
    let (rows, next) = page(
        call,
        StatusSection::Queued,
        call.arguments["after"].as_str().map(str::to_owned),
        number(&call.arguments["limit"], 50),
    )?;
    let mut answer = json!(Response::StatusPage {
        section: StatusSection::Queued,
        rows,
        next,
    });
    fit_page(
        &mut answer,
        "job",
        "call queue again with after set to next",
    );
    Ok(answer)
}

pub fn why(call: &Call) -> ReadResult {
    let mut last = VecDeque::with_capacity(WAIT_RECORDS);
    let mut total = 0;
    let (found, ended) = each_wait(call, id(call), |wait| {
        total += 1;
        if last.len() == WAIT_RECORDS {
            last.pop_front();
        }
        last.push_back(wait);
    })?;
    let mut answer = json!({"finish":ended,"waits":last,"waits_total":total});
    fit(&mut answer, &rest_of(&found), |answer| {
        // The oldest waits go first, then the failed shards, and the last wait stays.
        if let Some(waits) = list(answer, "/waits").filter(|waits| waits.len() > 1) {
            waits.remove(0);
            return true;
        }
        drop_shard(answer, "/finish/shards", "/finish", "more_shards")
    });
    Ok(answer)
}

/// Visits every wait of a request, oldest first, and gives its id and how it ended.
pub(super) fn each_wait(
    call: &Call,
    asked: &str,
    mut visit: impl FnMut(WaitRecord),
) -> ReadResult<(String, Option<Box<Finish>>)> {
    let mut ended = None;
    let mut after = None;
    loop {
        let page = Request::WhyPage {
            id: asked.into(),
            after: after.clone(),
            limit: MAX_STATUS_PAGE,
        };
        let Response::WhyPage {
            id,
            waits,
            finish,
            next,
            ..
        } = ask(call, Some(asked), &page, None)?.ok_or_else(|| out_of_reach(&call.session))?
        else {
            return Err(unexpected());
        };
        ended = ended.or(finish);
        waits.into_iter().for_each(&mut visit);
        if next.is_none() {
            return Ok((id, ended));
        }
        if next == after {
            return Err(unexpected());
        }
        after = next;
    }
}

fn rest_of(id: &str) -> String {
    format!("run `aspc why {id} --json` in a terminal for the rest")
}

/// Drops the last shard of the list at `shards` and adds it to the count of those left out.
pub(super) fn drop_shard(answer: &mut Value, shards: &str, holder: &str, count: &str) -> bool {
    if list(answer, shards).and_then(Vec::pop).is_none() {
        return false;
    }
    let Some(holder) = answer.pointer_mut(holder) else {
        return false;
    };
    holder[count] = json!(holder[count].as_u64().unwrap_or(0) + 1);
    true
}

pub(super) struct Progress {
    pub id: String,
    /// `None` from a daemon that does not report it.
    pub state: Option<AcceptedState>,
    pub finish: Option<Box<Finish>>,
    used: Option<UseSummary>,
    pub gate: bool,
}

impl Progress {
    pub fn has_ended(&self) -> bool {
        self.finish.is_some() || self.state == Some(AcceptedState::Finished)
    }

    /// What `result` answers with.
    pub fn answer(&self) -> ReadResult {
        if let Some(finish) = &self.finish {
            let mut answer = finished_result(&self.id, self.gate, finish);
            if let Some(used) = self.used {
                answer["used"] = json!(used);
            }
            fit(&mut answer, &rest_of(&self.id), |answer| {
                drop_shard(answer, "/failed_shards", "", "more_failed_shards")
            });
            return Ok(answer);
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
            used: finish.as_ref().and_then(|finish| finish.used),
            finish,
        })),
        _ => Err(unexpected()),
    }
}

pub(super) fn profile_wait(call: &Call, handle: &str, until: Instant) -> Option<String> {
    let request = Request::WhyPage {
        id: handle.into(),
        after: None,
        limit: 1,
    };
    let Response::WhyPage {
        state: Some(AcceptedState::Queued),
        waits,
        ..
    } = observe(call, &request, Some(until)).ok()??
    else {
        return None;
    };
    let wait = waits.first()?;
    (wait.event == WaitEvent::Wait && wait.reason == "profile").then(|| shorten(&wait.detail, 300))
}

/// The request that was submitted with this handle.
pub(super) fn submission(call: &Call, handle: &str) -> ReadResult<Progress> {
    let found = progress(call, handle, None)?.ok_or_else(|| out_of_reach(&call.session))?;
    // A person can give a run an id that reads as a handle, and it is not one.
    if found.id == handle {
        return Err(unknown(&call.session, handle));
    }
    Ok(found)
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
        Request::StatusPage {
            section: Some(StatusSection::Queued),
            ..
        } if !server.status_pages => Some("list its queue"),
        Request::StatusPage { .. } if !server.status_pages => Some("report its status"),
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
    let read = |offset, max_bytes| {
        let request = Request::Log {
            id: id.clone(),
            step: step.unwrap_or_default().into(),
            shard,
            offset,
            max_bytes,
        };
        match observe(call, &request, None)?.ok_or_else(retry)? {
            Response::Log(chunk) => Ok(chunk),
            Response::Error { code, message } => Err(match code.as_str() {
                "unknown_id" if state.is_none() => too_old("read this log"),
                "unknown_id" => ToolFailure::Failed(format!(
                    "airspace does not keep the log of {id} any more; {}",
                    kept_for(call.session.result_retention())
                )),
                "bad_request" if step.is_none() => {
                    ToolFailure::BadRequest("Give the gate step to read its log.".into())
                }
                _ => refused(&message),
            }),
            _ => Err(unexpected()),
        }
    };
    let offset = call.arguments["offset"].as_u64();
    let mut chunk = read(offset.unwrap_or(0), limit)?;
    if offset.is_none() {
        for _ in 1..MAX_LOG_REQUESTS {
            let tail = chunk.size_bytes.saturating_sub(u64::from(limit));
            let inside = chunk.offset <= chunk.size_bytes;
            if inside && (chunk.eof || tail <= chunk.offset) {
                break;
            }
            chunk = read(tail, limit)?;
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
    if length(&answer) <= LOG_BUDGET {
        return Ok(answer);
    }

    let text = chunk.data.as_str();
    // The daemon writes a longer mark for bytes that are not UTF-8. A length in the text is then
    // not one in the file, so the daemon is asked how many bytes give that much text.
    let bytes_of = |part: &str| -> ReadResult<u64> {
        if text.len() as u64 == bytes || part.is_empty() {
            return Ok(part.len() as u64);
        }
        let (mut low, mut high) = (1, u32::try_from(bytes).map_or(limit, |n| n.min(limit)));
        while low < high {
            let middle = low + (high - low) / 2;
            if read(chunk.offset, middle)?.data.starts_with(part) {
                high = middle;
            } else {
                low = middle + 1;
            }
        }
        Ok(u64::from(low))
    };
    mark_cut(
        &mut answer,
        if offset.is_some() {
            "call log again with offset set to next_offset"
        } else {
            "for earlier lines call log with offset 0, then follow next_offset"
        },
    );
    // Room is measured with each number at its widest.
    let mut widest = answer.clone();
    widest["text"] = json!("");
    for name in ["offset", "next_offset", "earlier_lines_left_out"] {
        widest[name] = json!(chunk.size_bytes.max(chunk.offset));
    }
    let room = LOG_BUDGET.saturating_sub(length(&widest));
    if offset.is_some() {
        let kept = &text[..fitting_start(text, room)];
        answer["text"] = json!(kept);
        answer["next_offset"] = json!(chunk.offset.saturating_add(bytes_of(kept)?));
        answer["complete"] = json!(false);
    } else {
        let (left_out, kept) = text.split_at(fitting_end(text, room));
        answer["text"] = json!(kept);
        answer["offset"] = json!(chunk.offset.saturating_add(bytes_of(left_out)?));
        answer["earlier_lines_left_out"] = json!(left_out.matches('\n').count());
    }
    Ok(answer)
}

/// Characters that `c` takes inside a JSON string.
fn escaped(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if c < ' ' => 6,
        _ => 1,
    }
}

/// Where the part of `text` from its start that fits `room` ends: after a line, or between two
/// characters when the first line alone is too long.
fn fitting_start(text: &str, room: usize) -> usize {
    let mut used = 0;
    let end = text
        .char_indices()
        .find(|&(_, c)| {
            used += escaped(c);
            used > room
        })
        .map_or(text.len(), |(at, _)| at);
    text[..end].rfind('\n').map_or(end, |at| at + 1)
}

/// Where the part of `text` up to its end that fits `room` begins: at a line, or between two
/// characters when the last line alone is too long.
fn fitting_end(text: &str, room: usize) -> usize {
    let mut used = 0;
    let start = text
        .char_indices()
        .rev()
        .find(|&(_, c)| {
            used += escaped(c);
            used > room
        })
        .map_or(0, |(at, c)| at + c.len_utf8());
    if start == 0 || text[..start].ends_with('\n') {
        return start;
    }
    let line = text[start..].find('\n').map(|at| start + at + 1);
    line.filter(|&at| at < text.len()).unwrap_or(start)
}
