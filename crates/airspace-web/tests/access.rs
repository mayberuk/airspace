mod support;

use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use airspace_proto::{Message, Request, Response};
use airspace_server::{Caller, ServeError};
use airspace_web::{Backend, WebConfig, serve};
use support::{
    ScriptedBackend, connect, exchange, get, log_backend, log_read, log_reply, profiles_fixture,
    run, status_fixture,
};

const ARG_SECRET: &str = "synthetic-command-argument-secret";
const LOG_SECRET: &str = "synthetic-job-output-secret";

fn with_live_command() -> ScriptedBackend {
    ScriptedBackend::script([
        (
            Request::Status {},
            Response::Status(Box::new(live_status())).into(),
        ),
        (
            Request::ProfileList {},
            Response::Profiles(profiles_fixture()).into(),
        ),
    ])
}

fn live_status() -> airspace_proto::StatusDoc {
    let mut status = status_fixture();
    status
        .running
        .last_mut()
        .unwrap()
        .argv
        .push(ARG_SECRET.into());
    status
}

#[test]
fn unauthenticated_now_does_not_expose_command_arguments() {
    let addr = run(&with_live_command());
    let response = exchange(
        addr,
        format!("GET / HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes(),
    );
    assert!(get(addr, "/").text().contains(ARG_SECRET));
    assert!(!response.text().contains(ARG_SECRET));
    assert_eq!(response.status, 401);
}

#[test]
fn unauthenticated_now_events_do_not_expose_command_arguments() {
    let addr = run(&with_live_command());
    let mut stream = connect(addr);
    write!(
        stream,
        "GET /events?view=%2F HTTP/1.1\r\nHost: {addr}\r\n\r\n"
    )
    .unwrap();
    let mut wire = BufReader::new(stream);
    let mut status = String::new();
    wire.read_line(&mut status).unwrap();
    if status.contains(" 200 ") {
        let mut line = String::new();
        while !line.starts_with("data: ") {
            line.clear();
            assert_ne!(wire.read_line(&mut line).unwrap(), 0);
        }
        assert!(!line.contains(ARG_SECRET));
    }
    assert!(status.contains(" 401 "), "{status}");
}

#[test]
fn unauthenticated_full_log_does_not_expose_job_output() {
    let backend = log_backend([(
        log_read(0, 6),
        log_reply(0, 6, LOG_SECRET.into(), true, LOG_SECRET.len() as u64),
    )]);
    let addr = run(&backend);
    let path = "/gates/g-91c0/log/unit%20+%20test/6";
    let response = exchange(
        addr,
        format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes(),
    );
    assert!(get(addr, path).text().contains(LOG_SECRET));
    assert!(!response.text().contains(LOG_SECRET));
    assert_eq!(response.status, 401);
}

#[test]
fn unknown_hosts_are_rejected_before_pages_logs_events_and_writes() {
    let mut statuses = Vec::new();
    for (method, path, extra) in [
        ("GET", "/", ""),
        ("GET", "/gates/g-91c0/log/unit%20+%20test/6", ""),
        ("GET", "/events?view=%2F", ""),
        (
            "POST",
            "/api/hold_starts",
            "Content-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
        ),
    ] {
        let backend = ScriptedBackend::reading();
        let addr = run(&backend);
        let host = format!("unknown.example:{}", addr.port());
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nOrigin: http://{host}\r\n{extra}{}",
            if extra.is_empty() { "\r\n" } else { "" }
        );
        let response = exchange(addr, request.as_bytes());
        statuses.push(response.status);
    }
    assert_eq!(statuses, [421, 421, 421, 421]);
}

fn run_listing(hosts: &[&str], backend: &ScriptedBackend) -> SocketAddr {
    let config = WebConfig {
        hosts: hosts.iter().map(|&host| host.to_owned()).collect(),
        ..support::config()
    };
    serve(config, backend.clone()).unwrap().bound[0]
}

fn get_as(addr: SocketAddr, host: &str, headers: &str) -> support::HttpResponse {
    exchange(
        addr,
        format!("GET / HTTP/1.1\r\nHost: {host}\r\n{headers}\r\n").as_bytes(),
    )
}

fn post_as(
    addr: SocketAddr,
    path: &str,
    host: &str,
    headers: &str,
    body: &str,
) -> support::HttpResponse {
    let length = body.len();
    exchange(
        addr,
        format!(
            "POST {path} HTTP/1.1\r\nHost: {host}\r\n{headers}Content-Length: {length}\r\n\r\n{body}"
        )
        .as_bytes(),
    )
}

fn sign_in(addr: SocketAddr, host: &str, origin: &str) -> support::HttpResponse {
    post_as(
        addr,
        "/login",
        host,
        &format!("Origin: {origin}\r\nContent-Type: application/x-www-form-urlencoded\r\n"),
        &format!("token={}", support::LOGIN_TOKEN),
    )
}

#[test]
fn a_listed_host_is_served_under_the_same_token_rules_as_loopback() {
    let listed = ["Dash.Example", "proxy.example:8443", "[fd00::2]"];
    for (host, served) in [
        ("dash.example", true),
        ("DASH.Example", true),
        ("dash.example:80", true),
        ("dash.example:443", true),
        ("Proxy.Example:8443", true),
        ("[fd00::2]", true),
        ("[fd00::2]:443", true),
        ("dash.example:8443", false),
        ("proxy.example", false),
        ("proxy.example:80", false),
        ("proxy.example:443", false),
        ("proxy.example:8444", false),
        ("sub.dash.example", false),
        ("dash.example.evil", false),
        ("//dash.example", false),
        ("[fd00::2]:8443", false),
    ] {
        let backend = ScriptedBackend::reading();
        let addr = run_listing(&listed, &backend);
        let anonymous = get_as(addr, host, "").status;
        let bearer = get_as(addr, host, &format!("{}\r\n", support::TEST_AUTH)).status;
        let expected = if served { (401, 200) } else { (421, 421) };
        assert_eq!((anonymous, bearer), expected, "{host}");
    }
}

#[test]
fn a_listed_host_accepts_both_schemes_and_secures_only_the_https_cookie() {
    const PLAIN: &str = " Path=/; HttpOnly; SameSite=Strict";
    let listed = ["dash.example", "second.example", "proxy.example:8443"];
    let addr = run_listing(&listed, &ScriptedBackend::reading());
    for (host, origin, secure) in [
        ("dash.example", "https://dash.example", true),
        ("dash.example", "https://DASH.example:443", true),
        ("dash.example:443", "https://dash.example", true),
        ("proxy.example:8443", "https://proxy.example:8443", true),
        ("dash.example", "http://dash.example", false),
        ("dash.example:80", "http://dash.example", false),
    ] {
        let response = sign_in(addr, host, origin);
        assert_eq!(response.status, 303, "{host} {origin}");
        let (cookie, attributes) = response.header("set-cookie").split_once(';').unwrap();
        let suffix = if secure { "; Secure" } else { "" };
        assert_eq!(attributes, format!("{PLAIN}{suffix}"), "{host} {origin}");

        let signed_in = format!("Origin: {origin}\r\nCookie: {cookie}\r\n");
        let write = post_as(
            addr,
            "/api/hold_starts",
            host,
            &format!("{signed_in}Content-Type: text/plain\r\n"),
            "{}",
        );
        assert_eq!(
            write.status, 415,
            "the write passes the origin check: {origin}"
        );
        let out = post_as(addr, "/logout", host, &signed_in, "");
        assert_eq!(out.status, 303, "{host} {origin}");
        assert_eq!(
            out.header("set-cookie"),
            format!("airspace_session=;{PLAIN}; Max-Age=0{suffix}"),
        );
    }
}

#[test]
fn a_session_signed_in_over_https_reads_pages_on_that_host() {
    let addr = run_listing(&["dash.example"], &ScriptedBackend::reading());
    let response = sign_in(addr, "dash.example", "https://dash.example");
    let cookie = response.header("set-cookie").split(';').next().unwrap();
    let page = get_as(addr, "dash.example", &format!("Cookie: {cookie}\r\n"));
    assert_eq!(page.status, 200);
}

fn cookie_of(response: &support::HttpResponse) -> String {
    let header = response.header("set-cookie");
    header.split(';').next().unwrap().to_owned()
}

#[test]
fn a_listed_host_refuses_a_wrong_token_and_a_signed_out_or_expired_session() {
    let addr = run_listing(&["dash.example"], &ScriptedBackend::reading());
    let wrong = post_as(
        addr,
        "/login",
        "dash.example",
        "Origin: https://dash.example\r\nContent-Type: application/x-www-form-urlencoded\r\n",
        &format!("token={}", "0".repeat(64)),
    );
    assert_eq!(wrong.status, 401);
    assert!(
        !wrong
            .text()
            .to_ascii_lowercase()
            .contains("airspace_session=")
    );

    let cookie = cookie_of(&sign_in(addr, "dash.example", "https://dash.example"));
    let signed_in = format!("Cookie: {cookie}\r\n");
    assert_eq!(get_as(addr, "dash.example", &signed_in).status, 200);
    let headers = format!("Origin: https://dash.example\r\n{signed_in}");
    let out = post_as(addr, "/logout", "dash.example", &headers, "");
    assert_eq!(out.status, 303);
    assert_eq!(get_as(addr, "dash.example", &signed_in).status, 401);

    let config = WebConfig {
        hosts: vec!["dash.example".into()],
        session_absolute_timeout: Duration::ZERO,
        ..support::config()
    };
    let addr = serve(config, ScriptedBackend::reading()).unwrap().bound[0];
    let response = sign_in(addr, "dash.example", "https://dash.example");
    assert_eq!(response.status, 303);
    let expired = format!("Cookie: {}\r\n", cookie_of(&response));
    assert_eq!(get_as(addr, "dash.example", &expired).status, 401);
}

#[test]
fn a_session_signed_in_over_https_opens_the_event_stream_on_that_host() {
    let addr = run_listing(&["dash.example"], &ScriptedBackend::reading());
    let cookie = cookie_of(&sign_in(addr, "dash.example", "https://dash.example"));
    for (headers, status) in [
        (String::new(), " 401 "),
        (format!("Cookie: {cookie}\r\n"), " 200 "),
    ] {
        let mut stream = connect(addr);
        write!(
            stream,
            "GET /events?view=%2F HTTP/1.1\r\nHost: dash.example\r\n{headers}\r\n"
        )
        .unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        assert!(line.contains(status), "{line}");
    }
}

/// The token each dashboard write was dispatched with, and the write.
type Written = Vec<(Option<String>, Message)>;

/// Accepts the sign-in token and records each write the dashboard passes on.
#[derive(Clone, Default)]
struct Writes(Arc<std::sync::Mutex<Written>>);

impl Backend for Writes {
    fn dashboard_token_matches(&self, token: &str) -> bool {
        token == support::LOGIN_TOKEN
    }

    fn dispatch(
        &self,
        caller: Caller,
        request: Message,
    ) -> Result<mpsc::Receiver<Message>, ServeError> {
        let Caller::Remote { token } = caller else {
            panic!("a dashboard write is a remote one");
        };
        self.0.lock().unwrap().push((token, request));
        let (send, receive) = mpsc::channel();
        send.send(Message::Response(Response::Applied {
            op: "hold_starts".into(),
            detail: String::new(),
        }))
        .unwrap();
        Ok(receive)
    }
}

#[test]
fn a_live_session_writes_only_from_its_own_listed_authority() {
    let listed = [
        "dash.example",
        "second.example",
        "proxy.example:8443",
        "proxy.example:8444",
    ];
    for (host, foreign) in [
        ("dash.example", "https://second.example"),
        ("proxy.example:8443", "https://proxy.example:8444"),
        ("proxy.example:8443", "http://proxy.example:8444"),
    ] {
        let writes = Writes::default();
        let config = WebConfig {
            hosts: listed.map(String::from).into(),
            ..support::config()
        };
        let addr = serve(config, writes.clone()).unwrap().bound[0];
        let own = format!("https://{host}");
        let cookie = cookie_of(&sign_in(addr, host, &own));
        let headers = |origin: &str| {
            format!("Origin: {origin}\r\nCookie: {cookie}\r\nContent-Type: application/json\r\n")
        };

        for path in ["/api/hold_starts", "/logout"] {
            let refused = post_as(addr, path, host, &headers(foreign), "{}");
            assert_eq!(refused.status, 403, "{path} {host} {foreign}");
        }
        assert_eq!(*writes.0.lock().unwrap(), [], "{host} {foreign}");

        let applied = post_as(addr, "/api/hold_starts", host, &headers(&own), "{}");
        assert_eq!(
            applied.status, 200,
            "{host}: the session outlived the refusals"
        );
        let token = Some(support::LOGIN_TOKEN.to_owned());
        let hold = Request::HoldStarts {
            for_ms: None,
            until: None,
        };
        assert_eq!(
            *writes.0.lock().unwrap(),
            [(token, Message::Request(hold))],
            "{host}"
        );
    }
}

#[test]
fn an_origin_naming_another_authority_is_foreign() {
    let listed = ["dash.example", "second.example"];
    let addr = run_listing(&listed, &ScriptedBackend::reading());
    let loopback = addr.to_string();
    for (host, origin) in [
        ("dash.example", "https://second.example".to_owned()),
        ("dash.example", "http://second.example".to_owned()),
        ("dash.example", "https://other.example".to_owned()),
        ("dash.example", "https://dash.example:80".to_owned()),
        ("dash.example:443", "http://dash.example".to_owned()),
        ("dash.example", "ftp://dash.example".to_owned()),
        ("dash.example", "dash.example".to_owned()),
        (loopback.as_str(), format!("https://{loopback}")),
        (loopback.as_str(), "https://dash.example".to_owned()),
    ] {
        assert_eq!(sign_in(addr, host, &origin).status, 403, "{host} {origin}");
        for path in ["/logout", "/api/hold_starts"] {
            let headers = format!("Origin: {origin}\r\nContent-Type: application/json\r\n");
            let response = post_as(addr, path, host, &headers, "{}");
            assert_eq!(response.status, 403, "{path} {host} {origin}");
        }
    }
}

#[test]
fn forwarded_headers_grant_neither_a_host_nor_a_scheme() {
    let addr = run_listing(&["dash.example"], &ScriptedBackend::reading());
    let forwarded = "X-Forwarded-Host: dash.example\r\nX-Forwarded-Proto: https\r\n";
    let unlisted = get_as(
        addr,
        "other.example",
        &format!("{forwarded}{}\r\n", support::TEST_AUTH),
    );
    assert_eq!(unlisted.status, 421);
    for path in ["/login", "/logout", "/api/hold_starts"] {
        let headers = format!("{forwarded}Origin: https://dash.example\r\n");
        let post = post_as(addr, path, "other.example", &headers, "");
        assert_eq!(post.status, 421, "{path}");
    }
    let plain = post_as(
        addr,
        "/login",
        "dash.example",
        "Origin: http://dash.example\r\nX-Forwarded-Proto: https\r\n\
         Content-Type: application/x-www-form-urlencoded\r\n",
        &format!("token={}", support::LOGIN_TOKEN),
    );
    assert_eq!(plain.status, 303);
    assert!(!plain.header("set-cookie").contains("Secure"));
    let loopback = addr.to_string();
    let response = post_as(
        addr,
        "/logout",
        &loopback,
        &format!("{forwarded}Origin: https://{loopback}\r\n"),
        "",
    );
    assert_eq!(response.status, 403);
}

#[test]
fn an_entry_that_is_not_a_host_stops_the_dashboard_from_starting() {
    for entry in [
        "https://dash.example",
        "dash.example/",
        "dash.example/path",
        "*",
        "*.example",
        "dash example",
        " dash.example",
        "dash.example ",
        "dash.example:",
        "dash.example:0",
        "dash.example:65536",
        "dash.example:+80",
        "dash.example:web",
        ":80",
        "user@dash.example",
        "dash.example,other.example",
        "::1",
        "[dash.example]",
    ] {
        let config = WebConfig {
            hosts: vec!["ok.example".into(), entry.into()],
            ..support::config()
        };
        let error = serve(config, ScriptedBackend::reading()).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("dashboard.hosts: \"{entry}\" must be a host name or host:port"),
        );
    }
}

#[test]
fn logout_during_a_pending_download_discards_the_chunk() {
    let (release, pending) = mpsc::channel();
    let backend = log_backend([(log_read(0, 6), support::Reply::Wait(pending))]);
    let addr = run(&backend);
    let origin = format!("http://{addr}");
    let login = support::post(
        addr,
        "/login",
        &[
            ("Origin", &origin),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        format!("token={}", support::LOGIN_TOKEN).as_bytes(),
    );
    assert_eq!(login.status, 303);
    let cookie = login
        .header("set-cookie")
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let request = format!(
        "GET /gates/g-91c0/log/unit%20+%20test/6 HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\n\r\n"
    );
    let download = std::thread::spawn(move || exchange(addr, request.as_bytes()));
    backend.wait_for_calls(3);
    let logout = support::post(
        addr,
        "/logout",
        &[("Origin", &origin), ("Cookie", &cookie)],
        b"",
    );
    let support::Reply::Document(chunk) =
        log_reply(0, 6, LOG_SECRET.into(), true, LOG_SECRET.len() as u64)
    else {
        unreachable!();
    };
    release.send(Message::Response(chunk)).unwrap();
    let response = download.join().unwrap();
    assert_eq!(response.status, 401);
    assert!(!response.text().contains(LOG_SECRET));
    assert_eq!(logout.status, 303);
}

#[test]
fn logout_during_page_render_returns_unauthorized() {
    let (release, pending) = mpsc::channel();
    let backend = ScriptedBackend::script([
        (Request::Status {}, support::Reply::Wait(pending)),
        (
            Request::ProfileList {},
            Response::Profiles(profiles_fixture()).into(),
        ),
    ]);
    let addr = run(&backend);
    let cookie = support::session(addr, support::LOGIN_TOKEN);
    let page_cookie = cookie.clone();
    let page = std::thread::spawn(move || support::session_get(addr, "/", &page_cookie));
    backend.wait_for_calls(1);
    assert_eq!(support::logout(addr, &cookie), 303);
    release
        .send(Message::Response(Response::Status(Box::new(live_status()))))
        .unwrap();
    let response = page.join().unwrap();
    assert_eq!(response.status, 401);
    assert!(!response.text().contains(ARG_SECRET));
}

struct PausingTokenReader {
    armed: Arc<AtomicBool>,
    pause: support::Pause,
}

impl Backend for PausingTokenReader {
    fn dashboard_token_matches(&self, token: &str) -> bool {
        if self.armed.swap(false, Ordering::Relaxed) {
            self.pause.once();
        }
        token == support::LOGIN_TOKEN
    }

    fn dispatch(&self, _: Caller, request: Message) -> Result<mpsc::Receiver<Message>, ServeError> {
        let response = match request {
            Message::Request(Request::Status {}) => Response::Status(Box::new(status_fixture())),
            Message::Request(Request::ProfileList {}) => Response::Profiles(profiles_fixture()),
            _ => panic!("unexpected dashboard query"),
        };
        let (send, receive) = mpsc::channel();
        send.send(Message::Response(response)).unwrap();
        Ok(receive)
    }
}

#[test]
fn stalled_token_read_leaves_logout_and_other_sessions_responsive() {
    let (pause, waiting, release) = support::Pause::new();
    let armed = Arc::new(AtomicBool::new(false));
    let addr = serve(
        support::config(),
        PausingTokenReader {
            armed: armed.clone(),
            pause,
        },
    )
    .unwrap()
    .bound[0];
    let cookie = support::session(addr, support::LOGIN_TOKEN);
    let other = support::session(addr, support::LOGIN_TOKEN);
    let stalled_cookie = cookie.clone();
    armed.store(true, Ordering::Relaxed);
    let stalled =
        std::thread::spawn(move || support::session_get(addr, "/", &stalled_cookie).status);
    waiting.recv_timeout(Duration::from_secs(3)).unwrap();

    let (signed_out, signout_status) = mpsc::channel();
    let logout = std::thread::spawn(move || {
        signed_out.send(support::logout(addr, &cookie)).unwrap();
    });
    let (served, other_status) = mpsc::channel();
    let page = std::thread::spawn(move || {
        served
            .send(support::session_get(addr, "/", &other).status)
            .unwrap();
    });
    let timeout = Duration::from_secs(1);
    let signout = signout_status.recv_timeout(timeout);
    let response = other_status.recv_timeout(timeout);
    release.send(()).unwrap();
    logout.join().unwrap();
    page.join().unwrap();

    assert_eq!(
        signout,
        Ok(303),
        "logout waited for another session's token read"
    );
    assert_eq!(
        response,
        Ok(200),
        "another session waited for the token read"
    );
    assert_eq!(stalled.join().unwrap(), 401);
}
