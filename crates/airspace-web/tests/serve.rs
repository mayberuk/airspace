mod support;

use std::io::{ErrorKind, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use airspace_proto::{GateDetail, GateState, LogChunk, Message, Request, Response};
use airspace_web::{WebError, serve};
use support::{
    HttpResponse, Reply, ScriptedBackend, connect, exchange, get, history_reading, log_backend,
    log_read, log_reply, post, profiles_fixture, read_response, run, status_fixture,
};

const READS: [Request; 2] = [Request::Status {}, Request::ProfileList {}];

#[test]
fn now_renders_from_exactly_one_remote_read_of_each_document() {
    let backend = ScriptedBackend::reading();
    let response = get(run(&backend), "/");
    assert_page(&response, "Now");
    assert!(response.text().contains("workstation"));
    assert!(response.text().contains("desk"));
    backend.assert_calls(&READS);
}

fn assert_page(response: &HttpResponse, title: &str) {
    assert_eq!(response.status, 200);
    assert_eq!(response.header("content-type"), "text/html; charset=utf-8");
    assert_eq!(response.header("cache-control"), "no-store");
    assert!(response.headers.contains_key("content-length"));
    let html = response.text();
    assert!(html.starts_with("<!doctype html>"));
    assert!(html.contains(&format!("<title>{title}</title>")));
    assert!(html.contains("href=\"/assets/app.css\""));
    assert!(html.contains("src=\"/assets/app.js\""));
    assert!(html.ends_with("</html>"));
}

#[test]
fn each_page_route_renders_a_document() {
    for (path, title) in [
        ("/gates", "Gates"),
        ("/profiles", "Profiles"),
        ("/profiles/gaming", "Profiles"),
    ] {
        let backend = ScriptedBackend::reading();
        assert_page(&get(run(&backend), path), title);
        backend.assert_calls(&READS);
    }

    let backend = ScriptedBackend::script(history_reading());
    assert_page(&get(run(&backend), "/history"), "History");
    backend.assert_calls(&[
        READS[0].clone(),
        READS[1].clone(),
        Request::History { days: 7 },
    ]);

    let detail: GateDetail =
        serde_json::from_str(include_str!("fixtures/gate_detail.json")).unwrap();
    let log = |offset: u64, max_bytes: u32| Request::Log {
        id: "g-91c0".into(),
        step: "go".into(),
        shard: 6,
        offset,
        max_bytes,
    };
    let probe = Response::Log(LogChunk {
        id: "g-91c0".into(),
        step: "go".into(),
        shard: 6,
        path: "/tmp/unused".into(),
        offset: 0,
        data: String::new(),
        eof: false,
        size_bytes: 0,
    });
    let gate_reads = [
        Request::GateDetail {
            id: "g-91c0".into(),
        },
        log(0, 1),
    ];
    let backend = log_backend([
        (
            gate_reads[0].clone(),
            Response::GateDetail(Box::new(detail)).into(),
        ),
        (gate_reads[1].clone(), probe.into()),
    ]);
    assert_page(&get(run(&backend), "/gates/g-91c0?step=go&shard=6"), "Gate");
    backend.assert_calls(&[
        READS[0].clone(),
        READS[1].clone(),
        gate_reads[0].clone(),
        gate_reads[1].clone(),
    ]);
}

#[test]
fn missing_routes_and_methods_return_404_without_a_daemon_read() {
    let backend = ScriptedBackend::default();
    let addr = run(&backend);
    for path in [
        "/missing",
        "/gates/",
        "/gates/id/extra",
        "/profiles/name/extra",
        "/assets/app.css/extra",
        "/events",
    ] {
        let response = get(addr, path);
        assert_eq!(response.status, 404, "{path}");
        assert_eq!(response.header("content-type"), "text/html; charset=utf-8");
        assert_eq!(response.header("cache-control"), "no-store");
        assert!(response.text().contains("Not found"));
    }
    assert_eq!(post(addr, "/", &[], b"").status, 404);
    assert_eq!(post(addr, "/api/missing", &[], b"{}").status, 404);
    backend.assert_calls(&[]);
}

#[test]
fn unrecognized_profiles_return_the_not_found_document() {
    let backend = ScriptedBackend::reading();
    let response = get(run(&backend), "/profiles/missing");
    assert_eq!(response.status, 404);
    assert!(response.text().contains("Not found"));
    backend.assert_calls(&READS);
}

#[test]
fn untrusted_host_and_not_found_path_render_as_text() {
    let mut status = status_fixture();
    status.host.name = "<b>\"&'</b>".into();
    let backend = snapshot(status);
    let addr = run(&backend);
    let response = get(addr, "/");
    assert_page(&response, "Now");
    assert!(
        response
            .text()
            .contains("&lt;b&gt;&quot;&amp;&#39;&lt;/b&gt;")
    );
    assert!(!response.text().contains("<b>\"&'</b>"));
    let response = get(addr, "/%3Cimg%3E");
    assert_eq!(response.status, 404);
    assert!(response.text().contains("/&lt;img&gt;"));
    assert!(!response.text().contains("/<img>"));
    backend.assert_calls(&READS);
}

fn assert_lost_contact(response: &HttpResponse) {
    assert_eq!(response.status, 503);
    assert_eq!(response.header("content-type"), "text/html; charset=utf-8");
    assert_eq!(response.header("cache-control"), "no-store");
    assert!(response.headers.contains_key("content-length"));
    assert!(response.text().starts_with("<!doctype html>"));
    assert!(response.text().contains("Offline"));
    assert!(response.text().ends_with("</html>"));
}

#[test]
fn backend_dispatch_failure_disconnection_and_refusal_render_lost_contact() {
    for reply in [
        Reply::Fail,
        Reply::Closed,
        Response::Error {
            code: "internal".into(),
            message: "private backend detail".into(),
        }
        .into(),
    ] {
        let backend = ScriptedBackend::script([(Request::Status {}, reply)]);
        let response = get(run(&backend), "/");
        assert_lost_contact(&response);
        assert!(!response.text().contains("private backend detail"));
        backend.assert_calls(&READS[..1]);
    }

    let backend = script_after_status(Reply::Fail);
    assert_lost_contact(&get(run(&backend), "/"));
    backend.assert_calls(&READS);
}

#[test]
fn a_missing_reply_times_out_at_five_seconds() {
    let backend = script_after_status(Reply::Never);
    let addr = run(&backend);
    let start = Instant::now();
    assert_lost_contact(&get(addr, "/"));
    assert!(start.elapsed() >= Duration::from_secs(5));
    assert!(start.elapsed() < Duration::from_secs(7));
    backend.assert_calls(&READS);
}

#[test]
fn a_dispatch_that_has_not_returned_times_out_at_five_seconds() {
    let (reply_tx, reply_rx) = mpsc::channel();
    let backend = script_after_status(Reply::WaitBeforeDispatchReturns(reply_rx));
    let addr = run(&backend);
    let mut conn = connect(addr);
    conn.set_read_timeout(Some(Duration::from_secs(7))).unwrap();
    let start = Instant::now();
    write!(
        conn,
        "GET / HTTP/1.1\r\nHost: {addr}\r\n{}\r\n\r\n",
        support::TEST_AUTH
    )
    .unwrap();
    backend.wait_for_calls(2);
    assert_eq!(
        conn.peek(&mut [0])
            .expect("no response while dispatch was blocked"),
        1,
    );
    assert_lost_contact(&read_response(conn));
    assert!((Duration::from_secs(5)..Duration::from_secs(7)).contains(&start.elapsed()));
    drop(reply_tx);
    backend.assert_calls(&READS);
}

#[test]
fn unexpected_replies_in_either_read_render_lost_contact() {
    let backend = ScriptedBackend::script([(
        Request::Status {},
        Response::Profiles(profiles_fixture()).into(),
    )]);
    assert_lost_contact(&get(run(&backend), "/"));
    backend.assert_calls(&READS[..1]);

    let backend = script_after_status(Response::Status(Box::new(status_fixture())).into());
    assert_lost_contact(&get(run(&backend), "/"));
    backend.assert_calls(&READS);
}

#[test]
fn sends_no_partial_page_while_either_read_is_pending() {
    let (status_tx, status_rx) = mpsc::channel();
    let (profiles_tx, profiles_rx) = mpsc::channel();
    let backend = ScriptedBackend::script([
        (Request::Status {}, Reply::Wait(status_rx)),
        (Request::ProfileList {}, Reply::Wait(profiles_rx)),
    ]);
    let addr = run(&backend);
    let mut conn = connect(addr);
    write!(
        conn,
        "GET / HTTP/1.1\r\nHost: {addr}\r\n{}\r\n\r\n",
        support::TEST_AUTH
    )
    .unwrap();
    conn.set_read_timeout(Some(Duration::from_millis(120)))
        .unwrap();
    let assert_no_bytes = |conn: &std::net::TcpStream| {
        assert!(
            matches!(conn.peek(&mut [0]), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    };
    backend.wait_for_calls(1);
    assert_no_bytes(&conn);
    status_tx
        .send(Message::Response(Response::Status(Box::new(
            status_fixture(),
        ))))
        .unwrap();
    backend.wait_for_calls(2);
    assert_no_bytes(&conn);
    profiles_tx
        .send(Message::Response(Response::Profiles(profiles_fixture())))
        .unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let response = read_response(conn);
    assert_page(&response, "Now");
    assert!(response.text().contains("workstation"));
    assert!(response.text().contains("desk"));
    backend.assert_calls(&READS);
}

#[test]
fn successfully_renders_idle_now_with_the_empty_regions() {
    let mut status = status_fixture();
    status.gates.clear();
    status.queued.clear();
    status.running.clear();
    let backend = snapshot(status);
    let response = get(run(&backend), "/");
    assert_page(&response, "Now");
    let html = response.text();
    let regions: Vec<_> = html
        .split("data-region=\"")
        .skip(1)
        .map(|part| part.split_once('"').unwrap().0)
        .collect();
    assert_eq!(regions, ["header", "running", "waiting", "scope", "lane"]);
    assert!(html.contains("Nothing running"));
    assert!(!html.contains("g-91c0"));
    assert!(!html.contains("g-a210"));
    backend.assert_calls(&READS);
}

fn snapshot(status: airspace_proto::StatusDoc) -> ScriptedBackend {
    ScriptedBackend::script([
        (
            Request::Status {},
            Response::Status(Box::new(status)).into(),
        ),
        (
            Request::ProfileList {},
            Response::Profiles(profiles_fixture()).into(),
        ),
    ])
}

fn script_after_status(reply: Reply) -> ScriptedBackend {
    ScriptedBackend::script([
        (
            Request::Status {},
            Response::Status(Box::new(status_fixture())).into(),
        ),
        (Request::ProfileList {}, reply),
    ])
}

#[test]
fn latest_redirects_to_newest_live_gate_or_the_list() {
    let mut status = status_fixture();
    status.gates[0].submitted_at = "2026-12-11T14:51:00-06:00".into();
    status.gates[1].submitted_at = "2026-12-11T21:00:00Z".into();
    status.gates[2].submitted_at = "2026-12-11T23:00:00Z".into();
    status.gates[2].state = GateState::Finished;
    let backend = snapshot(status);
    let response = get(run(&backend), "/gates/latest");
    assert_eq!(response.status, 302);
    assert_eq!(response.header("location"), "/gates/g-7f3a");
    assert_eq!(response.header("cache-control"), "no-store");
    backend.assert_calls(&READS);

    let mut status = status_fixture();
    status.gates.clear();
    let backend = snapshot(status);
    let response = get(run(&backend), "/gates/latest");
    assert_eq!(response.status, 302);
    assert_eq!(response.header("location"), "/gates");
    backend.assert_calls(&READS);
}

#[test]
fn streams_all_log_chunks_through_eof_without_a_content_length() {
    let first = "a".repeat(524_288);
    let end = "<last line>\n";
    let backend = log_backend([
        (
            log_read(0, 6),
            log_reply(0, 6, first.clone(), false, 524_300),
        ),
        (
            log_read(524_288, 6),
            log_reply(524_288, 6, end.into(), true, 524_300),
        ),
    ]);
    let response = get(run(&backend), "/gates/g-91c0/log/unit%20+%20test/6");
    assert_eq!(response.status, 200);
    assert_eq!(response.header("content-type"), "text/plain; charset=utf-8");
    assert_eq!(response.header("cache-control"), "no-store");
    assert!(!response.headers.contains_key("content-length"));
    assert!(!response.headers.contains_key("transfer-encoding"));
    assert_eq!(response.text(), first + end);
    backend.assert_calls(&[
        Request::Status {},
        Request::ProfileList {},
        log_read(0, 6),
        log_read(524_288, 6),
    ]);
}

#[test]
fn an_empty_log_is_a_successful_stream() {
    let backend = log_backend([(
        log_read(0, u32::MAX),
        log_reply(0, u32::MAX, String::new(), true, 0),
    )]);
    let response = get(
        run(&backend),
        "/gates/g-91c0/log/unit%20+%20test/4294967295",
    );
    assert_eq!(response.status, 200);
    assert_eq!(response.header("content-type"), "text/plain; charset=utf-8");
    assert!(!response.headers.contains_key("content-length"));
    assert_eq!(response.text(), "");
    backend.assert_calls(&[
        Request::Status {},
        Request::ProfileList {},
        log_read(0, u32::MAX),
    ]);
}

#[test]
fn malformed_log_paths_return_404_without_daemon_reads() {
    let backend = ScriptedBackend::default();
    let addr = run(&backend);
    for shard in ["", "0", "-1", "banana", "4294967296"] {
        assert_eq!(
            get(addr, &format!("/gates/g-91c0/log/go/{shard}")).status,
            404,
            "{shard}"
        );
    }
    backend.assert_calls(&[]);
}

#[test]
fn first_log_read_maps_missing_and_backend_errors_before_the_stream_starts() {
    for (reply, expected) in [
        (
            Response::Error {
                code: "unknown_id".into(),
                message: "missing log".into(),
            }
            .into(),
            404,
        ),
        (
            Response::Error {
                code: "unknown_shard".into(),
                message: "no such step".into(),
            }
            .into(),
            404,
        ),
        (Reply::Closed, 503),
        (Response::Profiles(profiles_fixture()).into(), 503),
        (log_reply(0, 6, String::new(), false, 524_289), 503),
    ] {
        let backend = log_backend([(log_read(0, 6), reply)]);
        let response = get(run(&backend), "/gates/g-91c0/log/unit%20+%20test/6");
        assert_eq!(response.status, expected);
        if expected == 503 {
            assert_lost_contact(&response);
        } else {
            assert!(response.text().contains("Not found"));
        }
        backend.assert_calls(&[Request::Status {}, Request::ProfileList {}, log_read(0, 6)]);
    }
}

#[test]
fn the_connection_limit_is_shared_by_both_listeners_and_recovers() {
    let mut senders = Vec::new();
    let reads = (0..64).map(|_| {
        let (send, receive) = mpsc::channel();
        senders.push(send);
        (Request::Status {}, Reply::Wait(receive))
    });
    let backend = ScriptedBackend::script(reads);
    let mut config = support::config();
    config.lan = Some(config.listen);
    let running = serve(config, backend.clone()).unwrap();
    assert_eq!(running.bound.len(), 2);
    assert!(
        running
            .bound
            .iter()
            .all(|addr| addr.ip().is_loopback() && addr.port() != 0)
    );
    assert_ne!(running.bound[0], running.bound[1]);

    let clients: Vec<_> = (0..64)
        .map(|index| {
            let addr = running.bound[index % 2];
            let mut conn = connect(addr);
            write!(
                conn,
                "GET / HTTP/1.1\r\nHost: {addr}\r\n{}\r\n\r\n",
                support::TEST_AUTH
            )
            .unwrap();
            conn
        })
        .collect();
    backend.wait_for_calls(64);

    let rejected = |addr| {
        let conn = connect(addr);
        conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let response = read_response(conn);
        assert_eq!(response.status, 503);
        assert!(response.headers.contains_key("content-length"));
    };
    rejected(running.bound[1]);
    rejected(running.bound[0]);

    drop(senders);
    for client in clients {
        assert_lost_contact(&read_response(client));
    }
    for addr in running.bound {
        assert_eq!(get(addr, "/favicon.svg").status, 200);
    }
    backend.assert_calls(&vec![Request::Status {}; 64]);
}

#[test]
fn a_local_address_that_cannot_be_bound_is_still_an_error() {
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    let occupied = busy.local_addr().unwrap();
    for lan in [None, Some("127.0.0.1:0"), Some(MISSING_LAN)] {
        let mut config = support::config();
        config.listen = occupied;
        config.lan = lan.map(|lan| lan.parse().unwrap());
        let (report, reports) = mpsc::channel();
        let result = config.serve_reporting(ScriptedBackend::default(), RETRY, move |lan| {
            let _ = report.send(lan);
        });
        match result {
            Err(WebError::Bind { addr, source }) => {
                assert_eq!(addr, occupied);
                assert_eq!(source.kind(), ErrorKind::AddrInUse);
            }
            other => panic!("expected a bind error, got {other:?}"),
        }
        assert!(reports.recv().is_err(), "{lan:?}");
    }
}

/// From the block reserved for documentation, so no interface has it.
const MISSING_LAN: &str = "192.0.2.1:7433";
const RETRY: Duration = Duration::from_millis(5);
/// Long enough for many retries, so a repeated report would show up in it.
const QUIET: Duration = Duration::from_millis(150);

type Reports = mpsc::Receiver<Result<SocketAddr, WebError>>;

fn serve_with_lan(lan: SocketAddr, backend: &ScriptedBackend) -> (SocketAddr, Reports) {
    let mut config = support::config();
    config.lan = Some(lan);
    let (report, reports) = mpsc::channel();
    let running = config
        .serve_reporting(backend.clone(), RETRY, move |lan| {
            let _ = report.send(lan);
        })
        .unwrap();
    assert_eq!(running.bound.len(), 1, "{:?}", running.bound);
    assert!(running.bound[0].ip().is_loopback());
    (running.bound[0], reports)
}

fn next_failure(reports: &Reports) -> (SocketAddr, ErrorKind, String) {
    let report = reports.recv_timeout(Duration::from_secs(3)).unwrap();
    let error = report.expect_err("the address cannot be bound yet");
    let text = error.to_string();
    match error {
        WebError::Bind { addr, source } => (addr, source.kind(), text),
        other => panic!("expected a bind error, got {other:?}"),
    }
}

fn assert_quiet(reports: &Reports) {
    let next = reports.recv_timeout(QUIET);
    assert!(
        matches!(next, Err(mpsc::RecvTimeoutError::Timeout)),
        "{next:?}"
    );
}

/// The status of a request with no session, naming `host`.
fn anonymous(addr: SocketAddr, host: &str) -> u16 {
    exchange(
        addr,
        format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes(),
    )
    .status
}

fn reach_chips(addr: SocketAddr) -> String {
    let page = get(addr, "/profiles");
    assert_eq!(page.status, 200);
    let html = page.text();
    let reach = &html[html.find(r#"class="v reach""#).unwrap()..];
    reach[..reach.find("</span></li>").unwrap()].to_owned()
}

#[test]
fn a_missing_lan_address_is_reported_once_and_the_local_one_is_served() {
    let lan: SocketAddr = MISSING_LAN.parse().unwrap();
    let backend = ScriptedBackend::reading();
    let (local, reports) = serve_with_lan(lan, &backend);

    let (addr, kind, text) = next_failure(&reports);
    assert_eq!((addr, kind), (lan, ErrorKind::AddrNotAvailable));
    assert!(
        text.starts_with("bind dashboard on 192.0.2.1:7433: "),
        "{text}"
    );
    assert_quiet(&reports);

    assert_eq!(anonymous(local, &local.to_string()), 401);
    assert_eq!(anonymous(local, MISSING_LAN), 421);
    let chips = reach_chips(local);
    assert!(chips.contains(&local.to_string()), "{chips}");
    assert!(!chips.contains("192.0.2.1"), "{chips}");
    assert!(chips.contains(r#"aria-label="LAN off""#), "{chips}");
    backend.assert_calls(&READS);
}

#[test]
fn serve_alone_keeps_the_local_address_when_the_lan_one_is_missing() {
    let mut config = support::config();
    config.lan = Some(MISSING_LAN.parse().unwrap());
    let running = serve(config, ScriptedBackend::default()).unwrap();
    assert_eq!(running.bound.len(), 1);
    assert_eq!(get(running.bound[0], "/favicon.svg").status, 200);
}

#[test]
fn a_lan_address_bound_late_is_served_under_the_same_access_rules() {
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    let lan = busy.local_addr().unwrap();
    let host = lan.to_string();
    let backend = ScriptedBackend::script(
        std::iter::repeat_with(|| {
            [
                (
                    Request::Status {},
                    Response::Status(Box::new(status_fixture())).into(),
                ),
                (
                    Request::ProfileList {},
                    Response::Profiles(profiles_fixture()).into(),
                ),
            ]
        })
        .take(4)
        .flatten(),
    );
    let (local, reports) = serve_with_lan(lan, &backend);
    let (addr, kind, _) = next_failure(&reports);
    assert_eq!((addr, kind), (lan, ErrorKind::AddrInUse));
    assert_eq!(anonymous(local, &host), 421);
    let chips = reach_chips(local);
    assert!(!chips.contains(&host), "{chips}");
    assert!(chips.contains(r#"aria-label="LAN off""#), "{chips}");

    drop(busy);
    let bound = reports.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(bound.unwrap(), lan);
    assert_quiet(&reports);

    assert_eq!(anonymous(lan, &host), 401);
    assert_eq!(anonymous(local, &host), 401);
    assert_eq!(anonymous(lan, "unknown.example"), 421);
    assert_eq!(get(lan, "/").status, 200);
    let chips = reach_chips(lan);
    for addr in [local, lan] {
        assert!(chips.contains(&addr.to_string()), "{chips}");
    }
    assert!(chips.contains(r#"aria-label="LAN active""#), "{chips}");

    let sign_in = |origin: &str| {
        post(
            lan,
            "/login",
            &[
                ("Origin", origin),
                ("Content-Type", "application/x-www-form-urlencoded"),
            ],
            format!("token={}", support::LOGIN_TOKEN).as_bytes(),
        )
    };
    assert_eq!(sign_in("http://unknown.example").status, 403);
    let signed_in = sign_in(&format!("http://{lan}"));
    assert_eq!(signed_in.status, 303);
    let cookie = signed_in.header("set-cookie").split(';').next().unwrap();
    assert_eq!(support::session_get(lan, "/", cookie).status, 200);
}

#[test]
fn a_repeated_lan_failure_is_reported_again_only_when_its_cause_changes() {
    use rustix::process::{Resource, getrlimit, setrlimit};
    use std::process::Command;

    const CHILD: &str = "AIRSPACE_TEST_LAN_CAUSE";
    if std::env::var_os(CHILD).is_none() {
        // The descriptor limit is process-wide, so it is lowered in a process of its own.
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_repeated_lan_failure_is_reported_again_only_when_its_cause_changes",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    let lan = busy.local_addr().unwrap();
    let (_, reports) = serve_with_lan(lan, &ScriptedBackend::default());
    let (_, in_use, first) = next_failure(&reports);
    assert_eq!(in_use, ErrorKind::AddrInUse);
    assert_quiet(&reports);

    let usual = getrlimit(Resource::Nofile);
    let mut none = usual;
    none.current = Some(0);
    setrlimit(Resource::Nofile, none).unwrap();
    let (addr, _, second) = next_failure(&reports);
    assert_eq!(addr, lan);
    let too_many = std::io::Error::from(rustix::io::Errno::MFILE).to_string();
    assert!(second.ends_with(&too_many), "{second}");
    assert_quiet(&reports);

    setrlimit(Resource::Nofile, usual).unwrap();
    assert_eq!(next_failure(&reports).2, first);
    assert_quiet(&reports);

    drop(busy);
    let bound = reports.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(bound.unwrap(), lan);
}

#[test]
fn listener_thread_allocation_failure_returns_an_error() {
    use rustix::process::{Resource, getrlimit, setrlimit};
    use std::process::Command;

    const CHILD: &str = "AIRSPACE_TEST_LISTENER_NPROC";
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "listener_thread_allocation_failure_returns_an_error",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let mut limit = getrlimit(Resource::Nproc);
    limit.current = Some(0);
    setrlimit(Resource::Nproc, limit).unwrap();
    if std::thread::Builder::new().spawn(|| {}).is_ok() {
        eprintln!("RLIMIT_NPROC is not enforced for this process");
        return;
    }

    let mut config = support::config();
    let listener = TcpListener::bind(config.listen).unwrap();
    config.listen = listener.local_addr().unwrap();
    let address = config.listen;
    drop(listener);
    assert!(matches!(
        serve(config, ScriptedBackend::default()),
        Err(WebError::Start(_))
    ));
    assert!(TcpListener::bind(address).is_ok());
}
