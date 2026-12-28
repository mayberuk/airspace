//! A submitted job as a task of the MCP extension of that name. The daemon is asked each time, so
//! a task is as durable as its job and any server finds it by its handle.

use std::time::Duration;

use airspace_proto::{AcceptedState, Outcome, WaitEvent, WaitRecord};
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use serde_json::{Value, json};

use super::protocol::{INTERNAL_ERROR, tool_result};
use super::read::{self, Progress, ReadResult};
use super::{Call, REPLY_BUDGET, ToolFailure, submit};
use crate::millis;

pub const EXTENSION: &str = "io.modelcontextprotocol/tasks";
const FIRST_MINUTE: Duration = Duration::from_secs(60);
const EARLY_POLL_MS: u64 = 2_000;
const LATER_POLL_MS: u64 = 5_000;
/// Short enough that a status message and an error with the same text fit one reply.
const LINE_CHARS: usize = 300;

pub type Method = fn(&Call) -> ReadResult;

pub fn method(name: &str) -> Option<Method> {
    match name {
        "tasks/get" => Some(get),
        "tasks/update" => Some(update),
        "tasks/cancel" => Some(cancel),
        _ => None,
    }
}

/// The task for an answer of `run` or `gate`. `None` when airspace has not confirmed the job, or
/// when a poll could not find it: a client must be able to get each task that it is given.
pub fn created(call: &Call, answer: &Value) -> Option<Value> {
    answer["id"].as_str()?;
    let handle = answer["handle"].as_str()?;
    let found = read::submission(call, handle).ok()?;
    found.state?;
    let mut task = working(call, handle, &found, &Clock::read(call)).ok()?;
    task["resultType"] = json!("task");
    Some(task)
}

fn get(call: &Call) -> ReadResult {
    let handle = handle(call)?;
    let clock = Clock::read(call);
    match find(call, handle, &clock) {
        // No record says since when it has been pending.
        Err(ToolFailure::Pending(message)) => {
            Ok(clock.task(handle, "working", clock.now, clock.now, clock.now, &message))
        }
        Ok(found) if found.has_ended() => ended(handle, &found, &clock),
        found => working(call, handle, &found?, &clock),
    }
}

/// No job asks for input, so there is never a response that one waits for.
fn update(call: &Call) -> ReadResult {
    if !call.arguments["inputResponses"].is_object() {
        return Err(ToolFailure::BadRequest(
            "inputResponses must be an object".into(),
        ));
    }
    known(call)?;
    Ok(json!({}))
}

fn cancel(call: &Call) -> ReadResult {
    let handle = known(call)?;
    submit::cancel(&Call {
        arguments: json!({"handle":handle,"reason":"cancelled by the MCP client"}),
        session: call.session.clone(),
        cancelled: call.cancelled.clone(),
    })?;
    Ok(json!({}))
}

fn handle(call: &Call) -> ReadResult<&str> {
    let handle = call.arguments["taskId"]
        .as_str()
        .ok_or_else(|| ToolFailure::BadRequest("taskId must be a string".into()))?;
    if submit::is_handle(handle) {
        Ok(handle)
    } else {
        Err(ToolFailure::Unknown(
            "taskId is not the id of a task that run or gate returned".into(),
        ))
    }
}

/// The handle of a task that is there, or whose submission is still pending.
fn known(call: &Call) -> ReadResult<&str> {
    let handle = handle(call)?;
    match find(call, handle, &Clock::read(call)) {
        Ok(_) | Err(ToolFailure::Pending(_)) => Ok(handle),
        Err(failure) => Err(failure),
    }
}

fn find(call: &Call, handle: &str, clock: &Clock) -> ReadResult<Progress> {
    let found = read::submission(call, handle)?;
    // The daemon still tells how a request ended after its result has expired.
    if ended_at(&found).is_some_and(|ended| clock.expired(ended)) {
        return Err(ToolFailure::Unknown(format!(
            "the result of {handle} has expired; {}",
            read::kept_for(clock.retention)
        )));
    }
    Ok(found)
}

struct Clock {
    now: Timestamp,
    retention: Duration,
}

impl Clock {
    fn read(call: &Call) -> Self {
        Self {
            now: Timestamp::now(),
            retention: call.session.result_retention(),
        }
    }

    fn expired(&self, ended: Timestamp) -> bool {
        between(ended, self.now) >= self.retention
    }

    /// `alive` is the end of the job, or now while it has none. A client counts `ttlMs` from the
    /// creation and airspace keeps a result from the end of its job, so a fixed `ttlMs` would let
    /// a client give up on a job that waits or runs for longer than that.
    fn task(
        &self,
        handle: &str,
        status: &str,
        created: Timestamp,
        updated: Timestamp,
        alive: Timestamp,
        message: &str,
    ) -> Value {
        let poll = if between(created, self.now) < FIRST_MINUTE {
            EARLY_POLL_MS
        } else {
            LATER_POLL_MS
        };
        let mut task = json!({
            "resultType":"complete","taskId":handle,"status":status,
            "createdAt":created.to_string(),"lastUpdatedAt":updated.max(created).to_string(),
            "ttlMs":millis(between(created, alive).saturating_add(self.retention)),
            "pollIntervalMs":poll,
        });
        if !message.is_empty() {
            task["statusMessage"] = json!(message);
        }
        task
    }
}

fn between(from: Timestamp, to: Timestamp) -> Duration {
    Duration::try_from(to.duration_since(from)).unwrap_or_default()
}

/// The daemon reports the time of a submission only inside the request id that it makes: the kind,
/// the second in UTC and a count.
fn submitted_at(id: &str) -> Option<Timestamp> {
    let second = DateTime::strptime("%Y%m%dT%H%M%S", id.split('-').nth(1)?).ok()?;
    TimeZone::UTC.to_timestamp(second).ok()
}

fn ended_at(found: &Progress) -> Option<Timestamp> {
    found.finish.as_ref()?.ended_at.as_ref()?.parse().ok()
}

fn working(call: &Call, handle: &str, found: &Progress, clock: &Clock) -> ReadResult {
    let created = submitted_at(&found.id).unwrap_or(clock.now);
    let mut updated = created;
    let mut open: Vec<WaitRecord> = Vec::new();
    read::each_wait(call, handle, |wait| {
        updated = wait.ts.parse().unwrap_or(updated);
        open.retain(|other| other.job != wait.job);
        if wait.event == WaitEvent::Wait {
            open.push(wait);
        }
    })?;
    let running = found.state == Some(AcceptedState::Running);
    let message = match open.last() {
        Some(wait) if running && found.gate => {
            format!("running; a part of it is {}", waiting(wait))
        }
        Some(wait) => waiting(wait),
        None if running => "running".into(),
        None if found.has_ended() => "it has ended; ask again for its result".into(),
        None => "waiting for airspace to start it".into(),
    };
    let message = one_line(&message);
    Ok(clock.task(handle, "working", created, updated, clock.now, &message))
}

fn waiting(wait: &WaitRecord) -> String {
    // Without figures to give, the daemon begins the detail with the reason itself.
    if wait.detail.starts_with(&wait.reason) {
        format!("waiting: {}", wait.detail)
    } else {
        format!("waiting ({}): {}", wait.reason, wait.detail)
    }
}

fn ended(handle: &str, found: &Progress, clock: &Clock) -> ReadResult {
    let mut answer = found.answer()?;
    let ended = ended_at(found).unwrap_or(clock.now);
    let created = submitted_at(&found.id).unwrap_or(ended);
    let task = |status, message: &str| clock.task(handle, status, created, ended, ended, message);
    let finish = found.finish.as_ref();
    let cause = one_line(finish.map_or("", |finish| &finish.cause));
    Ok(match finish.map(|finish| finish.outcome) {
        Some(Outcome::Cancelled) => task("cancelled", &cause),
        Some(Outcome::Error) => {
            // The message has it.
            answer.as_object_mut().map(|answer| answer.remove("reason"));
            let mut task = task("failed", &cause);
            task["error"] = json!({"code":INTERNAL_ERROR,"message":cause,"data":answer});
            while read::length(&task) > REPLY_BUDGET
                && read::drop_shard(
                    &mut task,
                    "/error/data/failed_shards",
                    "/error/data",
                    "more_failed_shards",
                )
            {}
            task
        }
        _ => {
            let mut task = task("completed", "");
            task["result"] = tool_result(&answer);
            task
        }
    })
}

fn one_line(text: &str) -> String {
    let words = text.split(|c: char| c.is_whitespace() || c.is_control());
    let words: Vec<_> = words.filter(|word| !word.is_empty()).collect();
    read::shorten(&words.join(" "), LINE_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(now: &str) -> Clock {
        Clock {
            now: now.parse().unwrap(),
            retention: Duration::from_secs(10),
        }
    }

    #[test]
    fn the_poll_slows_down_at_exactly_one_minute() {
        let created: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
        for (now, interval) in [
            // A clock that was set back.
            ("2025-12-31T23:59:59Z", 2_000),
            ("2026-01-01T00:00:59.999Z", 2_000),
            ("2026-01-01T00:01:00Z", 5_000),
        ] {
            let task = at(now).task("mcp-1", "working", created, created, created, "");
            assert_eq!(task["pollIntervalMs"], interval, "{now}");
        }
    }

    #[test]
    fn a_result_expires_exactly_when_its_retention_is_over() {
        let ended: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
        for (now, expired) in [
            ("2025-12-31T23:59:59Z", false),
            ("2026-01-01T00:00:09.999Z", false),
            ("2026-01-01T00:00:10Z", true),
        ] {
            assert_eq!(at(now).expired(ended), expired, "{now}");
        }
    }
}
