mod support;

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use airspace_proto::Request;
use airspace_web::http::{Limits, Response, read_request};
use support::{
    Reply, ScriptedBackend, connect, exchange, get, log_backend, log_read, log_reply, post,
    read_response, run,
};

#[test]
fn serves_the_mock_fonts_byte_for_byte() {
    let backend = ScriptedBackend::default();
    let addr = run(&backend);
    for (path, expected) in [
        (
            "/assets/fonts/inter-latin.woff2",
            include_bytes!("../assets/fonts/inter-latin.woff2").as_slice(),
        ),
        (
            "/assets/fonts/jetbrains-mono-latin.woff2",
            include_bytes!("../assets/fonts/jetbrains-mono-latin.woff2").as_slice(),
        ),
    ] {
        let response = get(addr, path);
        assert_eq!(response.status, 200, "{path}");
        assert_eq!(response.header("content-type"), "font/woff2", "{path}");
        assert_eq!(response.header("cache-control"), "no-cache", "{path}");
        assert_eq!(response.body, expected, "{path}");
    }
    backend.assert_calls(&[]);
}

#[test]
fn serves_styles_scripts_licenses_and_icons_with_their_types() {
    let backend = ScriptedBackend::default();
    let addr = run(&backend);
    let assets = [
        (
            "/assets/app.css",
            "text/css; charset=utf-8",
            concat!(
                include_str!("../assets/css/base.css"),
                include_str!("../assets/css/now.css"),
                include_str!("../assets/css/gate.css"),
                include_str!("../assets/css/profiles.css"),
                include_str!("../assets/css/history.css"),
            )
            .as_bytes(),
        ),
        (
            "/assets/app.js",
            "text/javascript; charset=utf-8",
            concat!(
                include_str!("../assets/js/base.js"),
                include_str!("../assets/js/profiles.js"),
            )
            .as_bytes(),
        ),
        (
            "/assets/fonts/OFL-Inter.txt",
            "text/plain; charset=utf-8",
            include_bytes!("../assets/fonts/OFL-Inter.txt").as_slice(),
        ),
        (
            "/assets/fonts/OFL-JetBrainsMono.txt",
            "text/plain; charset=utf-8",
            include_bytes!("../assets/fonts/OFL-JetBrainsMono.txt").as_slice(),
        ),
        (
            "/favicon.svg",
            "image/svg+xml",
            include_bytes!("../../../packaging/icons/airspace-32.svg").as_slice(),
        ),
        (
            "/apple-touch-icon.png",
            "image/png",
            include_bytes!("../../../packaging/icons/airspace-128.png").as_slice(),
        ),
    ];
    for (path, content_type, body) in assets {
        let response = get(addr, path);
        assert_eq!(response.status, 200, "{path}");
        assert_eq!(response.header("content-type"), content_type, "{path}");
        assert_eq!(response.header("cache-control"), "no-cache", "{path}");
        assert_eq!(response.body, body, "{path}");
    }
    backend.assert_calls(&[]);
}

fn header_block(addr: std::net::SocketAddr, size: usize) -> Vec<u8> {
    let start = format!(
        "GET / HTTP/1.1\r\nHost: {addr}\r\n{}\r\nX-Pad: ",
        support::TEST_AUTH
    );
    let end = b"\r\n\r\n";
    let mut bytes = start.into_bytes();
    bytes.resize(size - end.len(), b'a');
    bytes.extend_from_slice(end);
    bytes
}

#[test]
fn limits_the_request_line_and_headers_to_16_kib_inclusive() {
    for (size, status) in [(16_383, 200), (16_384, 200), (16_385, 431)] {
        let backend = if status == 200 {
            ScriptedBackend::reading()
        } else {
            ScriptedBackend::default()
        };
        let addr = run(&backend);
        assert_eq!(
            exchange(addr, &header_block(addr, size)).status,
            status,
            "{size}"
        );
        let reads = [Request::Status {}, Request::ProfileList {}];
        backend.assert_calls(if status == 200 { &reads } else { &[] });
    }
}

#[test]
fn counts_host_toward_the_inclusive_64_field_limit() {
    for (fields, status) in [(63, 200), (64, 200), (65, 431)] {
        let backend = if status == 200 {
            ScriptedBackend::reading()
        } else {
            ScriptedBackend::default()
        };
        let addr = run(&backend);
        let wire = format!(
            "GET / HTTP/1.1\r\nHost: {addr}\r\n{}\r\n{}\r\n",
            support::TEST_AUTH,
            "X-Test: 1\r\n".repeat(fields - 2)
        );
        assert_eq!(exchange(addr, wire.as_bytes()).status, status, "{fields}");
        let reads = [Request::Status {}, Request::ProfileList {}];
        backend.assert_calls(if status == 200 { &reads } else { &[] });
    }
}

#[test]
fn early_rejections_deliver_the_response_while_the_client_is_still_uploading() {
    let backend = ScriptedBackend::default();
    let addr = run(&backend);
    for (fields, status) in [
        ("Content-Length: 65537\r\n", 413),
        ("Content-Length: invalid\r\n", 400),
        ("Transfer-Encoding: chunked\r\n", 411),
    ] {
        let mut wire = format!("POST / HTTP/1.1\r\nHost: {addr}\r\n{fields}\r\n").into_bytes();
        wire.resize(24 * 1024, b'a');
        assert_early_rejection(addr, &wire, status);
    }
    assert_early_rejection(addr, &header_block(addr, 24 * 1024), 431);
    backend.assert_calls(&[]);
}

fn assert_early_rejection(addr: std::net::SocketAddr, wire: &[u8], status: u16) {
    let mut stream = connect(addr);
    stream.write_all(wire).unwrap();
    assert_eq!(read_response(stream.try_clone().unwrap()).status, status);
    stream
        .shutdown(Shutdown::Write)
        .unwrap_or_else(|error| panic!("HTTP {status} client shutdown failed: {error}"));
}

#[test]
fn rejects_missing_empty_and_duplicate_host() {
    let backend = ScriptedBackend::default();
    let addr = run(&backend);
    for fields in [
        "",
        "Host: \r\n",
        "Host: one\r\nhOsT: two\r\n",
        "Host: one\r\nHost: one\r\n",
        "Transfer-Encoding: chunked\r\n",
    ] {
        let wire = format!("GET / HTTP/1.1\r\n{fields}\r\n");
        assert_eq!(exchange(addr, wire.as_bytes()).status, 400, "{fields:?}");
    }
    backend.assert_calls(&[]);
}

#[test]
fn rejects_bad_paths_and_decodes_valid_paths_only_once() {
    let backend = ScriptedBackend::reading();
    let addr = run(&backend);
    for target in [
        "/../",
        "/gates/%2e%2E",
        "/gates%2F..",
        "/gates/foo..bar",
        "/%00",
        "/%GG",
        "/%",
        "/%ff",
        "http://localhost/",
    ] {
        assert_eq!(get(addr, target).status, 400, "{target}");
    }
    assert_eq!(get(addr, "/%252e%252e").status, 404);
    assert_eq!(
        exchange(
            addr,
            format!(
                "GET /%3Funmatched HTTP/1.1\r\nHost: localhost:{}\r\n\r\n",
                addr.port()
            )
            .as_bytes()
        )
        .status,
        404
    );
    assert_eq!(
        exchange(
            addr,
            format!(
                "GET /?dot=%2e%2e HTTP/1.1\r\nhOsT: localhost:{}\r\n{}\r\n\r\n",
                addr.port(),
                support::TEST_AUTH
            )
            .as_bytes()
        )
        .status,
        200
    );
    backend.assert_calls(&[Request::Status {}, Request::ProfileList {}]);

    let backend = ScriptedBackend::reading();
    assert_eq!(get(run(&backend), "/%67ates").status, 200);
    backend.assert_calls(&[Request::Status {}, Request::ProfileList {}]);
}

#[test]
fn refuses_invalid_request_lines_headers_and_query_encoding() {
    let backend = ScriptedBackend::default();
    let addr = run(&backend);
    for wire in [
        "G@T / HTTP/1.1\r\nHost: localhost\r\n\r\n",
        "GET / HTTP/2.0\r\nHost: localhost\r\n\r\n",
        "GET / HTTP/1.1\r\nHost : localhost\r\n\r\n",
        "GET /?step=%ZZ HTTP/1.1\r\nHost: localhost\r\n\r\n",
        "GET / HTTP/1.1\r\nHost: localhost\r\n",
    ] {
        assert_eq!(exchange(addr, wire.as_bytes()).status, 400, "{wire:?}");
    }
    backend.assert_calls(&[]);
}

#[test]
fn limits_body_to_64_kib_inclusive() {
    let backend = ScriptedBackend::default();
    let addr = run(&backend);
    for size in [0, 1, 65_535, 65_536] {
        let response = post(
            addr,
            "/api/cancel",
            &[("Content-Type", "application/json")],
            &vec![b'x'; size],
        );
        assert_eq!(response.status, 400, "{size}");
        let body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(body["code"], "bad_request", "{size}");
    }
    for length in ["65537", "99999999999999999999999999999999999"] {
        let wire = format!(
            "POST /api/cancel HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
             Content-Length: {length}\r\n\r\n"
        );
        assert_eq!(exchange(addr, wire.as_bytes()).status, 413, "{length}");
    }
    backend.assert_calls(&[]);
}

#[test]
fn rejects_malformed_duplicate_or_truncated_content_length() {
    let backend = ScriptedBackend::default();
    let addr = run(&backend);
    for headers in [
        "Content-Length: \r\n",
        "Content-Length: -1\r\n",
        "Content-Length: +0\r\n",
        "Content-Length: 1, 1\r\n",
        "Content-Length: 0\r\ncontent-length: 0\r\n",
        "Content-Length: 3\r\n",
    ] {
        let wire = format!("POST /api/cancel HTTP/1.1\r\nHost: localhost\r\n{headers}\r\n");
        assert_eq!(exchange(addr, wire.as_bytes()).status, 400, "{headers:?}");
    }
    backend.assert_calls(&[]);
}

#[test]
fn refuses_transfer_encodings_even_alongside_content_length() {
    let backend = ScriptedBackend::default();
    let addr = run(&backend);
    for headers in [
        "Transfer-Encoding: chunked\r\n",
        "transfer-encoding: Chunked\r\nContent-Length: 0\r\n",
        "Transfer-Encoding: gzip\r\n",
    ] {
        let wire = format!("POST /api/cancel HTTP/1.1\r\nHost: localhost\r\n{headers}\r\n");
        assert_eq!(exchange(addr, wire.as_bytes()).status, 411, "{headers:?}");
    }
    backend.assert_calls(&[]);
}

#[test]
fn receives_fragmented_headers_and_only_one_request_per_connection() {
    let backend = ScriptedBackend::reading();
    let addr = run(&backend);
    let mut stream = connect(addr);
    stream.write_all(b"GET / HTTP/1.1\r\nHos").unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    assert!(matches!(
        stream.peek(&mut [0]),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
    ));
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
        .write_all(
            format!(
                "t: {addr}\r\n{}\r\n\r\nGET / HTTP/1.1\r\nHost: {addr}\r\n\r\n",
                support::TEST_AUTH
            )
            .as_bytes(),
        )
        .unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    let response = read_response(stream);
    assert_eq!(response.status, 200);
    assert_eq!(response.text().matches("<!doctype html>").count(), 1);
    backend.assert_calls(&[Request::Status {}, Request::ProfileList {}]);
}

#[test]
fn closes_a_request_whose_body_does_not_arrive_within_ten_seconds() {
    let backend = ScriptedBackend::default();
    let mut stream = connect(run(&backend));
    let start = Instant::now();
    stream
        .write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\na")
        .unwrap();
    assert_eq!(read_response(stream).status, 408);
    assert!(start.elapsed() >= Duration::from_secs(10));
    assert!(start.elapsed() < Duration::from_secs(12));
    backend.assert_calls(&[]);
}

#[test]
fn parser_preserves_body_bytes_and_decodes_ordered_query_pairs() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = connect(listener.local_addr().unwrap());
    client.write_all(
        b"POST /profiles/caf%C3%A9+tea?step=unit+test&step=%2526&empty=&flag&x=a%3Db HTTP/1.1\r\nHost: EXAMPLE\r\nContent-Length: 3\r\n\r\n\x00\xffa",
    ).unwrap();
    let (mut server, _) = listener.accept().unwrap();
    let request = read_request(&mut server, &Limits::default()).unwrap();
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/profiles/café+tea");
    assert_eq!(
        request.query,
        [
            ("step".into(), "unit test".into()),
            ("step".into(), "%26".into()),
            ("empty".into(), String::new()),
            ("flag".into(), String::new()),
            ("x".into(), "a=b".into()),
        ]
    );
    assert_eq!(request.header("hOsT"), Some("EXAMPLE"));
    assert_eq!(request.header("Content-Length"), Some("3"));
    assert_eq!(request.body, b"\x00\xffa");
}

#[test]
fn json_and_writer_responses_share_the_wire_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    for (response, status, mime, body, has_length) in [
        (
            Response::json(202, &serde_json::json!({"id":"g-7f3a","state":"queued"})),
            202,
            "application/json",
            br#"{"id":"g-7f3a","state":"queued"}"#.as_slice(),
            true,
        ),
        (
            Response::stream("text/plain", |writer| writer.write_all(b"example")),
            200,
            "text/plain",
            b"example".as_slice(),
            false,
        ),
    ] {
        let client = connect(addr);
        let (mut server, _) = listener.accept().unwrap();
        response.write_to(&mut server).unwrap();
        drop(server);
        let wire = read_response(client);
        assert_eq!(wire.status, status);
        assert_eq!(wire.header("content-type"), mime);
        assert_eq!(wire.body, body);
        assert_eq!(wire.headers.contains_key("content-length"), has_length);
    }
}

#[test]
fn a_log_failure_after_the_first_chunk_resets_the_connection() {
    let first = "a".repeat(524_288);
    let (reply_tx, reply_rx) = mpsc::channel();
    let backend = log_backend([
        (
            log_read(0, 6),
            log_reply(0, 6, first.clone(), false, 524_300),
        ),
        (log_read(524_288, 6), Reply::Wait(reply_rx)),
    ]);
    let addr = run(&backend);
    let mut client = connect(addr);
    client
        .write_all(
            format!(
                "GET /gates/g-91c0/log/unit%20+%20test/6 HTTP/1.1\r\nHost: {addr}\r\n{}\r\n\r\n",
                support::TEST_AUTH
            )
            .as_bytes(),
        )
        .unwrap();
    let mut reader = BufReader::new(client);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "HTTP/1.1 200 OK\r\n");
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
    }
    let mut body = vec![0; first.len()];
    reader.read_exact(&mut body).unwrap();
    assert_eq!(body, first.as_bytes());
    drop(reply_tx);
    let end = reader.read(&mut [0]);
    backend.assert_calls(&[
        Request::Status {},
        Request::ProfileList {},
        log_read(0, 6),
        log_read(524_288, 6),
    ]);
    assert!(
        matches!(end, Err(ref error) if error.kind() == ErrorKind::ConnectionReset),
        "expected a connection reset after the first log chunk, got {end:?}",
    );
}
