mod support;

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use airspace_proto::{AcceptedState, GateResult, Message, Outcome, Request, Response, ShardState};
use airspace_server::{Caller, ServeError};
use airspace_web::{Backend, serve};
use serde_json::{Value, json};
use support::{HttpResponse, config, exchange, post};

const TOKEN: &str = "tok-5b0e9d27c4a1f8e3";
const REPO: &str = "/src/repo";

enum Answer {
    Reply(Response),
    Stream(Receiver<Message>),
    Silent,
    Blocks,
    Fail,
    Closed,
}

type Token = Option<String>;

#[derive(Default)]
struct Script {
    expected: VecDeque<(Token, Request, Answer)>,
    calls: Vec<(Option<Token>, Message)>,
    silent: Vec<Sender<Message>>,
}

#[derive(Clone, Default)]
struct WriteBackend(Arc<Mutex<Script>>);

impl WriteBackend {
    fn script(expected: impl IntoIterator<Item = (Token, Request, Answer)>) -> Self {
        Self(Arc::new(Mutex::new(Script {
            expected: expected.into_iter().collect(),
            ..Script::default()
        })))
    }

    fn serve(&self) -> SocketAddr {
        let running = serve(config(), self.clone()).unwrap();
        running.bound[0]
    }

    fn assert_calls(&self, expected: &[(Token, Request)]) {
        let script = self.0.lock().unwrap();
        let expected: Vec<_> = expected
            .iter()
            .map(|(token, request)| (Some(token.clone()), Message::Request(request.clone())))
            .collect();
        assert_eq!(script.calls, expected);
        assert!(script.expected.is_empty(), "unused scripted answers");
    }
}

fn single(message: Message) -> Receiver<Message> {
    let (send, receive) = mpsc::channel();
    send.send(message).unwrap();
    receive
}

impl Backend for WriteBackend {
    fn dispatch(&self, caller: Caller, request: Message) -> Result<Receiver<Message>, ServeError> {
        let mut script = self.0.lock().unwrap();
        let token = match &caller {
            Caller::Remote { token } => Some(token.clone()),
            Caller::Local => None,
        };
        script.calls.push((token.clone(), request.clone()));
        let Some((expected_token, expected, answer)) = script.expected.pop_front() else {
            return Ok(single(error("unexpected_dispatch", "no answer scripted")));
        };
        if token != Some(expected_token) || request != Message::Request(expected) {
            return Ok(single(error(
                "unexpected_dispatch",
                "wrong caller or request",
            )));
        }
        match answer {
            Answer::Reply(response) => Ok(single(Message::Response(response))),
            Answer::Stream(events) => Ok(events),
            Answer::Silent => {
                let (send, receive) = mpsc::channel();
                script.silent.push(send);
                Ok(receive)
            }
            Answer::Blocks => {
                drop(script);
                loop {
                    thread::park();
                }
            }
            Answer::Fail => Err(ServeError::EngineStopped),
            Answer::Closed => Ok(mpsc::channel().1),
        }
    }
}

fn error(code: &str, message: &str) -> Message {
    Message::Response(Response::Error {
        code: code.into(),
        message: message.into(),
    })
}

fn applied(op: &str) -> Answer {
    Answer::Reply(Response::Applied {
        op: op.into(),
        detail: format!("{op} applied"),
    })
}

fn refusal(code: &str, message: &str) -> Answer {
    Answer::Reply(Response::Error {
        code: code.into(),
        message: message.into(),
    })
}

fn bearer() -> String {
    format!("Bearer {TOKEN}")
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "the scripted caller token is optional"
)]
fn token() -> Token {
    Some(TOKEN.into())
}

fn write(addr: SocketAddr, op: &str, body: &str) -> HttpResponse {
    let authorization = bearer();
    send(
        addr,
        op,
        &[
            ("Content-Type", "application/json"),
            ("Authorization", &authorization),
        ],
        body,
    )
}

fn send(addr: SocketAddr, op: &str, headers: &[(&str, &str)], body: &str) -> HttpResponse {
    let response = post(addr, &format!("/api/{op}"), headers, body.as_bytes());
    assert!(!response.text().contains(TOKEN), "{}", response.text());
    assert!(
        response
            .headers
            .values()
            .all(|value| !value.contains(TOKEN)),
        "{:?}",
        response.headers
    );
    response
}

fn body(response: &HttpResponse) -> Value {
    assert_eq!(response.header("content-type"), "application/json");
    serde_json::from_slice(&response.body).unwrap()
}

fn assert_refused(response: &HttpResponse, status: u16, code: &str) {
    assert_eq!(response.status, status, "{}", response.text());
    let body = body(response);
    let object = body.as_object().unwrap();
    assert_eq!(
        object.keys().map(String::as_str).collect::<Vec<_>>(),
        ["code", "message"]
    );
    assert_eq!(body["code"], code);
    assert_ne!(body["message"].as_str().unwrap(), "");
}

fn hold_starts() -> Request {
    Request::HoldStarts {
        for_ms: None,
        until: None,
    }
}

fn twelve_writes() -> Vec<(&'static str, &'static str, Request)> {
    vec![
        (
            "cancel",
            r#"{"id":"r-1"}"#,
            Request::Cancel { id: "r-1".into() },
        ),
        (
            "limit",
            r#"{"id":"g-1","threads":2}"#,
            Request::Limit {
                id: "g-1".into(),
                threads: Some(2),
            },
        ),
        (
            "hold_starts",
            r#"{"for_ms":60000,"until":null}"#,
            Request::HoldStarts {
                for_ms: Some(60_000),
                until: None,
            },
        ),
        ("release_starts", "{}", Request::ReleaseStarts {}),
        (
            "hold_threads",
            r#"{"purpose":"build","threads":2,"for_ms":null,"until":"2026-12-11T01:00:00Z"}"#,
            Request::HoldThreads {
                purpose: "build".into(),
                threads: 2,
                for_ms: None,
                until: Some("2026-12-11T01:00:00Z".into()),
            },
        ),
        (
            "release_threads",
            r#"{"purpose":"build"}"#,
            Request::ReleaseThreads {
                purpose: "build".into(),
            },
        ),
        (
            "profile_use",
            r#"{"name":"gaming","for_ms":3600000,"until":null}"#,
            Request::ProfileUse {
                name: "gaming".into(),
                for_ms: Some(3_600_000),
                until: None,
            },
        ),
    ]
    .into_iter()
    .chain(serial_writes())
    .collect()
}

fn serial_writes() -> Vec<(&'static str, &'static str, Request)> {
    let repo = || REPO.to_owned();
    vec![
        (
            "serial_add",
            r#"{"repo":"/src/repo","step":"unit","unit":"a","reason":"race","evidence":"g-1","note":"flaky"}"#,
            Request::SerialAdd {
                repo: repo(),
                step: "unit".into(),
                unit: "a".into(),
                reason: "race".into(),
                evidence: Some("g-1".into()),
                note: Some("flaky".into()),
            },
        ),
        (
            "serial_remove",
            r#"{"repo":"/src/repo","step":"unit","unit":"a"}"#,
            Request::SerialRemove {
                repo: repo(),
                step: "unit".into(),
                unit: "a".into(),
            },
        ),
        (
            "serial_dismiss",
            r#"{"repo":"/src/repo","step":"unit","unit":"b"}"#,
            Request::SerialDismiss {
                repo: repo(),
                step: "unit".into(),
                unit: "b".into(),
            },
        ),
        (
            "serial_prove",
            r#"{"repo":"/src/repo","step":"unit","unit":"a","runs":3,"seed":7,"label":"prove a","client":"web"}"#,
            Request::SerialProve {
                submission_token: None,
                repo: repo(),
                step: "unit".into(),
                unit: "a".into(),
                runs: 3,
                seed: Some(7),
                label: Some("prove a".into()),
                client: Some("web".into()),
            },
        ),
        (
            "config_set",
            r#"{"key":"profiles.gaming.max_threads","value":"12"}"#,
            Request::ConfigSet {
                key: "profiles.gaming.max_threads".into(),
                value: "12".into(),
            },
        ),
    ]
}

fn accepted(id: &str) -> Message {
    Message::Response(Response::Accepted {
        id: id.into(),
        state: AcceptedState::Queued,
        run: false,
    })
}

fn shard_event(id: &str) -> Message {
    Message::Response(Response::Shard {
        id: id.into(),
        step: "unit".into(),
        shard: 1,
        of: 3,
        state: ShardState::Running,
        units: vec!["a".into()],
        log: "/tmp/unused".into(),
        duration_ms: None,
        exit_code: None,
        reason: None,
    })
}

fn gate_finished(id: &str) -> Message {
    Message::Response(Response::GateFinished {
        id: id.into(),
        result: Box::new(GateResult {
            proto: 1,
            id: id.into(),
            repo: REPO.into(),
            gate: "prove".into(),
            outcome: Outcome::Passed,
            exit_code: 0,
            submitted_at: "2026-12-11T00:00:00Z".into(),
            finished_at: "2026-12-11T00:00:03Z".into(),
            wall_ms: 3000,
            waited_ms: 0,
            steps: vec![],
            serial_proposals: vec![],
            serial_written: false,
            lint: vec![],
            resource_interruptions: vec![],
        }),
    })
}

#[test]
fn each_remote_write_dispatches_once_as_a_remote_caller_with_the_bearer_token() {
    let writes = twelve_writes();
    assert_eq!(writes.len(), 12);
    let (events, stream) = mpsc::channel();
    events.send(accepted("p-1")).unwrap();
    events.send(gate_finished("p-1")).unwrap();
    drop(events);
    let mut stream = Some(stream);
    let backend = WriteBackend::script(writes.iter().map(|(op, _, request)| {
        let answer = if *op == "serial_prove" {
            Answer::Stream(stream.take().unwrap())
        } else {
            applied(op)
        };
        (token(), request.clone(), answer)
    }));
    let addr = backend.serve();

    for (op, fields, _) in &writes {
        let response = write(addr, op, fields);
        if *op == "serial_prove" {
            assert_eq!(response.status, 202, "{op}");
            assert_eq!(body(&response), json!({"id": "p-1", "state": "queued"}));
        } else {
            assert_eq!(response.status, 200, "{op}: {}", response.text());
            assert_eq!(
                body(&response),
                json!({"op": op, "detail": format!("{op} applied")})
            );
        }
    }
    backend.assert_calls(
        &writes
            .into_iter()
            .map(|(_, _, request)| (token(), request))
            .collect::<Vec<_>>(),
    );
}

#[test]
fn a_type_field_in_the_body_is_replaced_by_the_op_in_the_path() {
    let backend = WriteBackend::script([(token(), hold_starts(), applied("hold_starts"))]);
    let addr = backend.serve();
    let response = write(addr, "hold_starts", r#"{"type":"release_starts"}"#);
    assert_eq!(response.status, 200);
    backend.assert_calls(&[(token(), hold_starts())]);
}

#[test]
fn a_write_without_a_bearer_token_dispatches_no_token_and_answers_401() {
    let required = "remote writes require the dashboard token";
    let backend = WriteBackend::script([
        (None, hold_starts(), refusal("token_required", required)),
        (None, hold_starts(), refusal("token_required", required)),
        (None, hold_starts(), refusal("token_required", required)),
    ]);
    let addr = backend.serve();
    let json_type = ("Content-Type", "application/json");
    for headers in [
        vec![json_type],
        vec![json_type, ("Authorization", "Basic dXNlcjpwYXNz")],
        vec![json_type, ("Authorization", TOKEN)],
    ] {
        let response = send(addr, "hold_starts", &headers, "{}");
        assert_eq!(response.status, 401, "{headers:?}");
        assert_eq!(
            body(&response),
            json!({"code": "token_required", "message": required})
        );
    }
    backend.assert_calls(&[
        (None, hold_starts()),
        (None, hold_starts()),
        (None, hold_starts()),
    ]);
}

const OTHER_LIMITS: &str =
    r#"{"name":"desk","for_ms":3600000,"limits":{"cpu":2.5,"memory":"16GiB"}}"#;

#[test]
fn custom_profile_limits_use_the_same_remote_token_rule() {
    let required = "remote writes require the dashboard token";
    let backend = LimitBackend::default();
    let addr = serve(config(), backend.clone()).unwrap().bound[0];
    let headers = ("Content-Type", "application/json");
    for authorization in [None, Some("Bearer expired")] {
        let mut request_headers = vec![headers];
        if let Some(authorization) = authorization {
            request_headers.push(("Authorization", authorization));
        }
        let response = send(addr, "profile_use", &request_headers, OTHER_LIMITS);
        assert_eq!(response.status, 401);
        assert_eq!(
            body(&response),
            json!({"code": "token_required", "message": required})
        );
    }
    let response = write(addr, "profile_use", OTHER_LIMITS);
    assert_eq!(response.status, 200);
    assert_eq!(
        body(&response),
        json!({"op":"profile_use","detail":"using custom"})
    );
    assert_eq!(
        *backend.0.lock().unwrap(),
        [None, Some("expired".into()), token()]
    );
}

#[test]
fn an_empty_machine_config_and_a_config_without_profiles_expose_the_built_ins() {
    for machine in ["", "[enforcement]\nconflicts = []\n"] {
        let daemon = support::ProfileDaemon::start(machine);
        let Response::Profiles(profiles) = daemon.query(Request::ProfileList {}) else {
            panic!("expected profiles after starting with {machine:?}");
        };
        assert_eq!(profiles.active.name, "desk");
        assert_eq!(profiles.default, "desk");
        let actual: Vec<_> = profiles
            .profiles
            .into_iter()
            .map(|profile| {
                (
                    profile.name,
                    profile.cpu,
                    profile.memory_bytes,
                    profile.built_in,
                )
            })
            .collect();
        assert_eq!(
            actual,
            [
                ("desk".into(), 30.0, 93 << 30, true),
                ("gaming".into(), 8.0, 25 << 30, true),
                ("server".into(), 32.0, 193 << 29, true),
            ]
        );
        let response = daemon.page();
        assert_eq!(response.status, 200);
        assert!(response.text().contains("desk<em>in use · default</em>"));
        for totals in ["30 CPUs · 93 GiB", "8 CPUs · 25 GiB", "32 CPUs · 96.5 GiB"] {
            assert!(response.text().contains(totals), "{totals}");
        }
    }
}

#[test]
fn real_engine_refuses_invalid_tokens_and_reads_the_timed_custom_profile() {
    let daemon = support::ProfileDaemon::start("");
    let required = daemon.write_limits(None, OTHER_LIMITS);
    assert_refused(&required, 401, "token_required");
    let wrong = if daemon.token.starts_with('0') {
        "1"
    } else {
        "0"
    }
    .repeat(64);
    let refused = daemon.write_limits(Some(&wrong), OTHER_LIMITS);
    assert_refused(&refused, 403, "forbidden");
    assert!(
        daemon
            .page()
            .text()
            .contains("desk<em>in use · default</em>")
    );

    let applied = daemon.write_limits(Some(&daemon.token), OTHER_LIMITS);
    assert_eq!(applied.status, 200, "{}", applied.text());
    assert_eq!(
        body(&applied),
        json!({"op":"profile_use","detail":"using custom"})
    );
    let page = daemon.page();
    assert_eq!(page.status, 200);
    assert!(page.text().contains("custom<em>in use · until 01:00</em>"));
    assert!(page.text().contains("2.5 CPUs · 16 GiB"));

    let Response::Profiles(profiles) = daemon.query(Request::ProfileList {}) else {
        panic!("expected profiles after applying limits");
    };
    assert_eq!(profiles.active.name, "custom");
    assert_eq!(
        profiles.active.until.as_deref(),
        Some("2026-12-11T01:00:00Z")
    );
}

#[test]
fn custom_profile_limits_reject_bad_amounts_and_other_operations() {
    let backend = LimitBackend::default();
    let addr = serve(config(), backend.clone()).unwrap().bound[0];
    for (op, payload) in [
        (
            "profile_use",
            r#"{"name":"desk","limits":{"cpu":0,"memory":"16GiB"}}"#,
        ),
        (
            "profile_use",
            r#"{"name":"desk","limits":{"cpu":2.5,"memory":"16 elephants"}}"#,
        ),
        (
            "profile_use",
            r#"{"name":"desk","limits":{"cpu":2.5,"priority":"high"}}"#,
        ),
        ("profile_use", r#"{"name":"desk","limits":[]}"#),
        ("profile_use", r#"{"name":"desk","limits":{}}"#),
        ("profile_use", r#"{"name":"desk","limits":null}"#),
        (
            "profile_use",
            r#"{"name":"desk","for_ms":3600000,"until":"15:00","limits":{"cpu":2.5}}"#,
        ),
        ("hold_starts", r#"{"limits":{"cpu":2.5}}"#),
    ] {
        let response = write(addr, op, payload);
        assert_refused(&response, 400, "bad_request");
    }
    assert!(backend.0.lock().unwrap().is_empty());
}

#[test]
fn review_invalid_limits_explain_the_accepted_amounts() {
    let backend = LimitBackend::default();
    let addr = serve(config(), backend.clone()).unwrap().bound[0];
    for (cpu, memory, expected) in [
        (
            json!(2.5),
            json!("16GB"),
            "memory must be a positive size, a percentage above 0% through 100% or auto",
        ),
        (
            json!(2.5),
            json!(0),
            "memory must be a positive size, a percentage above 0% through 100% or auto",
        ),
        (
            json!(0),
            json!("16GiB"),
            "cpu must be a positive number, a percentage above 0% through 100% or auto",
        ),
    ] {
        let payload = json!({"name":"desk","limits":{"cpu":cpu,"memory":memory}});
        let response = write(addr, "profile_use", &payload.to_string());
        assert_refused(&response, 400, "bad_request");
        assert_eq!(body(&response)["message"], expected);
    }
    assert!(backend.0.lock().unwrap().is_empty());
}

#[derive(Clone, Default)]
struct LimitBackend(Arc<Mutex<Vec<Token>>>);

impl Backend for LimitBackend {
    fn dispatch(&self, _: Caller, _: Message) -> Result<Receiver<Message>, ServeError> {
        panic!("limits must reach the dedicated dispatch method")
    }

    fn dispatch_profile_limits(
        &self,
        caller: Caller,
        request: Message,
        limits: airspace_proto::AskedLimits,
    ) -> Result<Receiver<Message>, ServeError> {
        use airspace_proto::Amount;

        let Caller::Remote { token } = caller else {
            panic!("dashboard caller must be remote");
        };
        assert_eq!(
            request,
            Message::Request(Request::ProfileUse {
                name: "desk".into(),
                for_ms: Some(3_600_000),
                until: None,
            })
        );
        assert_eq!(
            limits,
            airspace_proto::AskedLimits {
                cpu: Some(Amount::Exact(2.5)),
                memory: Some(Amount::Exact(17_179_869_184.0)),
            }
        );
        self.0.lock().unwrap().push(token.clone());
        Ok(single(if token.as_deref() == Some(TOKEN) {
            Message::Response(Response::Applied {
                op: "profile_use".into(),
                detail: "using custom".into(),
            })
        } else {
            error(
                "token_required",
                "remote writes require the dashboard token",
            )
        }))
    }
}

#[test]
fn daemon_refusals_map_to_their_http_statuses_with_the_code_and_message() {
    let cases = [
        ("forbidden", 403),
        ("too_late", 409),
        ("unknown_id", 404),
        ("unknown_profile", 404),
        ("bad_request", 400),
        ("decl_invalid", 400),
        ("internal", 500),
        ("a_code_this_build_does_not_know", 500),
    ];
    let wrong = || Some("wrong-token".to_owned());
    let backend = WriteBackend::script(cases.iter().map(|(code, _)| {
        (
            wrong(),
            hold_starts(),
            refusal(code, &format!("{code} message")),
        )
    }));
    let addr = backend.serve();
    for (code, status) in cases {
        let response = send(
            addr,
            "hold_starts",
            &[
                ("Content-Type", "application/json"),
                ("Authorization", "Bearer wrong-token"),
            ],
            "{}",
        );
        assert_eq!(response.status, status, "{code}");
        assert_eq!(
            body(&response),
            json!({"code": code, "message": format!("{code} message")})
        );
    }
    backend.assert_calls(&vec![(wrong(), hold_starts()); cases.len()]);
}

#[test]
fn requests_outside_the_twelve_writes_answer_unknown_op_and_dispatch_nothing() {
    let backend = WriteBackend::default();
    let addr = backend.serve();
    for (op, fields) in [
        (
            "submit_run",
            r#"{"argv":["true"],"cwd":"/","env":{},"threads":{"min":1,"max":1},"mem_bytes":null,"label":null,"fail_fast":false,"preemptible":true,"id":null}"#,
        ),
        (
            "submit_gate",
            r#"{"repo":"/src/repo","gate":"default","steps":[],"base":null,"env":{},"fallback_argv":null,"fail_fast":false,"deadline_ms":null,"guard":"off","label":null,"client":null}"#,
        ),
        (
            "submit_repro",
            r#"{"id":"g-1","step":null,"shard":1,"label":null}"#,
        ),
        ("attach", r#"{"id":"r-1"}"#),
        ("attach_submission", r#"{"submission_token":"socket-only"}"#),
        (
            "cancel_submission",
            r#"{"submission_token":"socket-only","fingerprint":"abc"}"#,
        ),
        ("dashboard_token", r#"{"rotate":true}"#),
        ("status", "{}"),
        (
            "hello",
            r#"{"proto":1,"client":"web","client_version":"1"}"#,
        ),
        ("Hold_Starts", "{}"),
        ("hold_starts/extra", "{}"),
        ("hold_starts ", "{}"),
        ("", "{}"),
    ] {
        let response = write(addr, &op.replace(' ', "%20"), fields);
        assert_refused(&response, 404, "unknown_op");
    }
    let wire = format!(
        "GET /api/hold_starts HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TOKEN}\r\n\r\n"
    );
    assert_eq!(exchange(addr, wire.as_bytes()).status, 404);
    backend.assert_calls(&[]);
}

#[test]
fn a_write_from_another_origin_answers_cross_origin_and_dispatches_nothing() {
    let backend = WriteBackend::default();
    let addr = backend.serve();
    let authorization = bearer();
    for origin in [
        "http://evil.example".to_owned(),
        format!("http://evil.example:{}", addr.port()),
        format!("http://localhost:{}", addr.port()),
        format!("http://127.0.0.1:{}", addr.port() + 1),
        "http://127.0.0.1".to_owned(),
        format!("ftp://{addr}"),
        format!("http://{addr}.evil.example"),
        "null".to_owned(),
        String::new(),
    ] {
        let response = send(
            addr,
            "hold_starts",
            &[
                ("Origin", &origin),
                ("Content-Type", "application/json"),
                ("Authorization", &authorization),
            ],
            "{}",
        );
        assert_refused(&response, 403, "cross_origin");
    }
    backend.assert_calls(&[]);
}

#[test]
fn a_write_from_its_own_origin_is_dispatched() {
    let backend =
        WriteBackend::script((0..4).map(|_| (token(), hold_starts(), applied("hold_starts"))));
    let addr = backend.serve();
    let authorization = bearer();
    let same = format!("http://{addr}");
    let response = send(
        addr,
        "hold_starts",
        &[
            ("Origin", &same),
            ("Content-Type", "application/json"),
            ("Authorization", &authorization),
        ],
        "{}",
    );
    assert_eq!(response.status, 200);

    for (host, scheme_host) in [
        ("LocalHost", "localhost"),
        ("localhost", "LocalHost"),
        ("[::1]", "[::1]"),
    ] {
        let host = format!("{host}:{}", addr.port());
        let origin = format!("http://{scheme_host}:{}", addr.port());
        let wire = format!(
            "POST /api/hold_starts HTTP/1.1\r\nHost: {host}\r\nOrigin: {origin}\r\n\
             Content-Type: application/json\r\nAuthorization: Bearer {TOKEN}\r\n\
             Content-Length: 2\r\n\r\n{{}}"
        );
        let response = exchange(addr, wire.as_bytes());
        assert_eq!(response.status, 200, "{host} {origin}");
    }
    backend.assert_calls(&vec![(token(), hold_starts()); 4]);
}

#[test]
fn a_body_that_is_not_application_json_answers_415_and_dispatches_nothing() {
    let backend = WriteBackend::default();
    let addr = backend.serve();
    let authorization = bearer();
    for content_type in [
        None,
        Some("text/plain"),
        Some("text/plain; charset=utf-8"),
        Some("application/x-www-form-urlencoded"),
        Some("multipart/form-data; boundary=x"),
        Some("application/jsonp"),
        Some(""),
    ] {
        let mut headers = vec![("Authorization", authorization.as_str())];
        headers.extend(content_type.map(|value| ("Content-Type", value)));
        let response = send(addr, "hold_starts", &headers, "{}");
        assert_refused(&response, 415, "json_required");
    }
    backend.assert_calls(&[]);
}

#[test]
fn json_media_type_parameters_and_case_are_accepted() {
    let backend =
        WriteBackend::script((0..2).map(|_| (token(), hold_starts(), applied("hold_starts"))));
    let addr = backend.serve();
    let authorization = bearer();
    for content_type in ["application/json; charset=utf-8", "Application/JSON"] {
        let response = send(
            addr,
            "hold_starts",
            &[
                ("Content-Type", content_type),
                ("Authorization", &authorization),
            ],
            "{}",
        );
        assert_eq!(response.status, 200, "{content_type}");
    }
    backend.assert_calls(&vec![(token(), hold_starts()); 2]);
}

#[test]
fn a_body_that_does_not_describe_the_write_answers_bad_request_without_echoing_it() {
    let backend = WriteBackend::default();
    let addr = backend.serve();
    for (op, fields) in [
        ("hold_starts", ""),
        ("hold_starts", "not json"),
        ("hold_starts", "[]"),
        ("hold_starts", "null"),
        ("hold_starts", r#""{}""#),
        ("cancel", "{}"),
        ("cancel", r#"{"id":5}"#),
        ("cancel", r#"{"id":"r-1","extra":"SECRET-BODY-VALUE"}"#),
        ("limit", r#"{"id":"SECRET-BODY-VALUE","threads":"many"}"#),
        ("hold_starts", r#"{"type":"dashboard_token","rotate":true}"#),
        (
            "hold_starts",
            r#"{"for_ms":1000,"until":"2026-12-11T01:00:00Z"}"#,
        ),
        ("hold_threads", r#"{"purpose":"build","threads":2}"#),
    ] {
        let response = write(addr, op, fields);
        assert_refused(&response, 400, "bad_request");
        assert!(!response.text().contains("SECRET-BODY-VALUE"));
    }
    backend.assert_calls(&[]);
}

#[test]
fn a_body_over_64_kib_answers_413_and_dispatches_nothing() {
    let backend = WriteBackend::default();
    let addr = backend.serve();
    let padding = "x".repeat(64 * 1024);
    let response = write(addr, "cancel", &format!(r#"{{"id":"{padding}"}}"#));
    assert_eq!(response.status, 413);
    backend.assert_calls(&[]);
}

#[test]
fn a_write_with_no_reply_within_10_s_answers_no_answer() {
    let silent = WriteBackend::script([(token(), hold_starts(), Answer::Silent)]);
    let blocked = WriteBackend::script([(token(), hold_starts(), Answer::Blocks)]);
    let waits: Vec<_> = [silent.serve(), blocked.serve()]
        .into_iter()
        .map(|addr| {
            thread::spawn(move || {
                let started = Instant::now();
                let response = write(addr, "hold_starts", "{}");
                (started.elapsed(), response)
            })
        })
        .collect();
    for wait in waits {
        let (elapsed, response) = wait.join().unwrap();
        assert_refused(&response, 504, "no_answer");
        assert!(
            elapsed >= Duration::from_millis(9_500) && elapsed < Duration::from_secs(12),
            "{elapsed:?}"
        );
    }
    silent.assert_calls(&[(token(), hold_starts())]);
    blocked.assert_calls(&[(token(), hold_starts())]);
}

#[test]
fn a_daemon_that_is_gone_answers_daemon_unavailable() {
    let backend = WriteBackend::script([
        (token(), hold_starts(), Answer::Fail),
        (token(), hold_starts(), Answer::Closed),
    ]);
    let addr = backend.serve();
    for _ in 0..2 {
        let response = write(addr, "hold_starts", "{}");
        assert_refused(&response, 503, "daemon_unavailable");
    }
    backend.assert_calls(&vec![(token(), hold_starts()); 2]);
}

#[test]
fn an_unexpected_reply_answers_internal_and_never_carries_a_token() {
    let backend = WriteBackend::script([
        (
            token(),
            hold_starts(),
            Answer::Reply(Response::Token {
                token: TOKEN.into(),
            }),
        ),
        (
            token(),
            hold_starts(),
            Answer::Stream(single(Message::Request(Request::DashboardToken {
                rotate: true,
            }))),
        ),
    ]);
    let addr = backend.serve();
    for _ in 0..2 {
        let response = write(addr, "hold_starts", "{}");
        assert_refused(&response, 500, "internal");
    }
    backend.assert_calls(&vec![(token(), hold_starts()); 2]);
}

fn prove() -> Request {
    Request::SerialProve {
        submission_token: None,
        repo: REPO.into(),
        step: "unit".into(),
        unit: "a".into(),
        runs: 3,
        seed: None,
        label: None,
        client: None,
    }
}

const PROVE: &str = r#"{"repo":"/src/repo","step":"unit","unit":"a","runs":3}"#;

fn assert_receiver_dropped(events: &Sender<Message>, id: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while events.send(shard_event(id)).is_ok() {
        assert!(
            Instant::now() < deadline,
            "the stream was still read after its terminal event"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn an_accepted_serial_prove_answers_202_and_reads_its_stream_to_the_terminal_event() {
    let (events, stream) = mpsc::channel();
    let backend = WriteBackend::script([(token(), prove(), Answer::Stream(stream))]);
    let addr = backend.serve();
    events.send(accepted("p-7")).unwrap();

    let response = write(addr, "serial_prove", PROVE);
    assert_eq!(response.status, 202);
    assert_eq!(body(&response), json!({"id": "p-7", "state": "queued"}));

    for _ in 0..3 {
        thread::sleep(Duration::from_millis(150));
        events
            .send(shard_event("p-7"))
            .expect("the stream is still read after the response");
    }
    events.send(gate_finished("p-7")).unwrap();
    assert_receiver_dropped(&events, "p-7");
    backend.assert_calls(&[(token(), prove())]);
}

#[test]
fn an_error_event_ends_an_accepted_stream() {
    let (events, stream) = mpsc::channel();
    let backend = WriteBackend::script([(token(), prove(), Answer::Stream(stream))]);
    let addr = backend.serve();
    events.send(accepted("p-8")).unwrap();
    assert_eq!(write(addr, "serial_prove", PROVE).status, 202);
    thread::sleep(Duration::from_millis(150));
    events.send(shard_event("p-8")).unwrap();
    events
        .send(error("cancelled", "the prove was cancelled"))
        .unwrap();
    assert_receiver_dropped(&events, "p-8");
}
