use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use airspace_proto::{AskedLimits, Message, Response as DaemonResponse};
use airspace_server::Caller;
use serde_json::{Value, json};

use crate::auth::{Sessions, bearer, cookie, same_origin};
use crate::backend::Backend;
use crate::http::{Request, Response};

const REMOTE_WRITES: [&str; 12] = [
    "cancel",
    "limit",
    "hold_starts",
    "release_starts",
    "hold_threads",
    "release_threads",
    "profile_use",
    "serial_add",
    "serial_remove",
    "serial_dismiss",
    "serial_prove",
    "config_set",
];
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
const BAD_WRITE_BODY: &str = "the body does not describe this write";

pub(crate) fn handle(
    request: &Request,
    backend: &Arc<dyn Backend>,
    sessions: &Sessions,
    trusted_host: &str,
) -> Response<'static> {
    let op = request.path.strip_prefix("/api/").unwrap_or_default();
    let Some(&op) = REMOTE_WRITES.iter().find(|&&known| known == op) else {
        return refuse(404, "unknown_op", "no such write");
    };
    let bearer = bearer(request);
    let session = cookie(request);
    if (request.header("origin").is_some() || (bearer.is_none() && session.is_some()))
        && !same_origin(request, trusted_host)
    {
        return refuse(403, "cross_origin", "the request came from another site");
    }
    if !is_json(request.header("content-type")) {
        return refuse(415, "json_required", "the body must be application/json");
    }
    let (message, limits) = match parse(&request.body, op) {
        Ok(write) => write,
        Err(message) => return refuse(400, "bad_request", &message),
    };
    let credential = match (bearer, session) {
        (None, Some(id)) => WriteCredential::Session(sessions.clone(), id.to_owned()),
        (bearer, _) => WriteCredential::Bearer(bearer.map(str::to_owned)),
    };
    let outcome = dispatch(backend, credential, message, limits);
    if let (None, Some(id), Outcome::Reply(reply)) = (bearer, session, &outcome)
        && matches!(
            reply.as_ref(),
            Message::Response(DaemonResponse::Applied { .. } | DaemonResponse::Accepted { .. })
        )
    {
        sessions.touch(id);
    }
    answer(outcome)
}

fn refuse(status: u16, code: &str, message: &str) -> Response<'static> {
    Response::json(status, &json!({ "code": code, "message": message }))
}

fn parse(body: &[u8], op: &str) -> Result<(Message, Option<AskedLimits>), String> {
    let Ok(Value::Object(mut fields)) = serde_json::from_slice(body) else {
        return Err(BAD_WRITE_BODY.into());
    };
    let limits = match fields.remove("limits") {
        None => None,
        Some(value @ Value::Object(_)) if op == "profile_use" => {
            let limits: AskedLimits =
                serde_json::from_value(value).map_err(|error| error.to_string())?;
            if limits == AskedLimits::default() {
                return Err(BAD_WRITE_BODY.into());
            }
            Some(limits)
        }
        Some(_) => return Err(BAD_WRITE_BODY.into()),
    };
    fields.insert("type".into(), op.into());
    match serde_json::from_value(Value::Object(fields)) {
        Ok(message @ Message::Request(_)) => Ok((message, limits)),
        _ => Err(BAD_WRITE_BODY.into()),
    }
}

fn is_json(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|value| {
        let media = value.split(';').next().unwrap_or_default().trim();
        media.eq_ignore_ascii_case("application/json")
    })
}

enum WriteCredential {
    Bearer(Option<String>),
    Session(Sessions, String),
}

enum Outcome {
    Reply(Box<Message>),
    Closed,
    Unavailable,
    NoAnswer,
    Unauthorized,
}

fn dispatch(
    backend: &Arc<dyn Backend>,
    credential: WriteCredential,
    message: Message,
    limits: Option<AskedLimits>,
) -> Outcome {
    let deadline = Instant::now() + REPLY_TIMEOUT;
    let backend = Arc::clone(backend);
    let (send, first) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("airspace-http-write".into())
        .spawn(move || {
            let token = match credential {
                WriteCredential::Bearer(token) => token,
                WriteCredential::Session(sessions, id) => {
                    let Some(token) = sessions.token(backend.as_ref(), &id, false) else {
                        let _ = send.send(Outcome::Unauthorized);
                        return;
                    };
                    Some(token.to_string())
                }
            };
            let caller = Caller::Remote { token };
            let dispatched = match limits {
                Some(limits) => backend.dispatch_profile_limits(caller, message, limits),
                None => backend.dispatch(caller, message),
            };
            let Ok(events) = dispatched else {
                let _ = send.send(Outcome::Unavailable);
                return;
            };
            let Ok(reply) = events.recv() else {
                let _ = send.send(Outcome::Closed);
                return;
            };
            let streams = matches!(reply, Message::Response(DaemonResponse::Accepted { .. }));
            let _ = send.send(Outcome::Reply(Box::new(reply)));
            // Dropping the receiver early would detach the request and cancel it after the grace.
            if streams {
                drain(&events);
            }
        });
    if spawned.is_err() {
        return Outcome::Unavailable;
    }
    match first.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(outcome) => outcome,
        Err(RecvTimeoutError::Disconnected) => Outcome::Unavailable,
        Err(RecvTimeoutError::Timeout) => Outcome::NoAnswer,
    }
}

fn drain(events: &Receiver<Message>) {
    for event in events {
        if matches!(
            event,
            Message::Response(
                DaemonResponse::RunFinished { .. }
                    | DaemonResponse::GateFinished { .. }
                    | DaemonResponse::Error { .. }
            )
        ) {
            return;
        }
    }
}

fn answer(outcome: Outcome) -> Response<'static> {
    let reply = match outcome {
        Outcome::Reply(reply) => match *reply {
            Message::Response(reply) => reply,
            Message::Request(_) => {
                return refuse(500, "internal", "the daemon answered with a request");
            }
        },
        Outcome::Closed | Outcome::Unavailable => {
            return refuse(503, "daemon_unavailable", "the daemon is not answering");
        }
        Outcome::Unauthorized => {
            return refuse(
                401,
                "token_required",
                "remote writes require the dashboard token",
            );
        }
        Outcome::NoAnswer => {
            return refuse(
                504,
                "no_answer",
                "no answer within 10 s; the outcome is unknown",
            );
        }
    };
    match reply {
        DaemonResponse::Applied { op, detail } => {
            Response::json(200, &json!({ "op": op, "detail": detail }))
        }
        DaemonResponse::Accepted { id, state, .. } => {
            Response::json(202, &json!({ "id": id, "state": state }))
        }
        DaemonResponse::Error { code, message } => {
            let status = match code.as_str() {
                "token_required" => 401,
                "forbidden" => 403,
                "unknown_id" | "unknown_profile" => 404,
                "too_late" => 409,
                "bad_request" | "decl_invalid" => 400,
                _ => 500,
            };
            Response::json(status, &json!({ "code": code, "message": message }))
        }
        _ => refuse(500, "internal", "the daemon sent an unexpected reply"),
    }
}
