use std::fs::{self, File};
use std::io::{BufRead as _, BufReader, ErrorKind, Read as _, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::AsFd as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
use serde_json::{Value, json};
use tempfile::TempDir;

const VERSIONS: [&str; 4] = ["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"];
const WAIT_WORDS: &str = "Waiting is normal. airspace starts a job when the machine has room, and records why it waits. Do not start the work again and do not cancel it because it is waiting. Ask why with its id, tell the person the reason, and go on with other work.";
const UNKNOWN: &str = "airspace has no request ID; results are kept for 24 hours";
const GONE: &str = "airspace is not running; start it with: airspaced";
const RETRY: &str = "Check that airspace is running and try again.";
const TIMEOUT: Duration = Duration::from_secs(5);

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        let fixture = Self(tempfile::tempdir().unwrap());
        for name in [
            "stubs", "home", "state", "lib", "prefix", "units", "runtime", "config",
        ] {
            fs::create_dir(fixture.0.path().join(name)).unwrap();
        }
        fixture
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aspc"));
        command.env_clear().args(args).current_dir(self.0.path());
        for (name, path) in [
            ("HOME", "home"),
            ("AIRSPACE_STATE_DIR", "state"),
            ("AIRSPACE_SOCKET", "sock"),
            ("AIRSPACE_CONFIG", "config/machine.toml"),
            ("AIRSPACE_LIB_DIR", "lib"),
            ("PREFIX", "prefix"),
            ("SYSTEMD_USER_DIR", "units"),
            ("XDG_RUNTIME_DIR", "runtime"),
            ("XDG_CONFIG_HOME", "config"),
            ("PATH", "stubs"),
        ] {
            command.env(name, self.0.path().join(path));
        }
        command
    }

    fn server(&self) -> Server {
        let mut child = self
            .command(&["mcp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if sender.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Server {
            child,
            input: Some(input),
            lines,
        }
    }

    fn daemon(&self) -> UnixListener {
        UnixListener::bind(self.0.path().join("sock")).unwrap()
    }
}

struct Server {
    child: Child,
    input: Option<ChildStdin>,
    lines: Receiver<String>,
}

impl Server {
    fn send(&mut self, request: &Value) {
        self.line(&request.to_string());
    }

    fn line(&mut self, line: &str) {
        writeln!(self.input.as_mut().unwrap(), "{line}").unwrap();
    }

    fn response(&self) -> Value {
        let line = self.lines.recv_timeout(TIMEOUT).expect("MCP response");
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("non-JSON stdout: {line:?}"))
    }

    fn call(&mut self, id: u32, name: &str, arguments: Value) {
        let mut params = json!({"name":name});
        params["arguments"] = arguments;
        self.send(&modern(id, "tools/call", params));
    }

    fn finish(mut self) {
        let start = Instant::now();
        drop(self.input.take());
        assert_eq!(
            self.lines.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        let status = self.child.wait().unwrap();
        assert_eq!(status.code(), Some(0));
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}

fn modern(id: u32, method: &str, mut params: Value) -> Value {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": VERSIONS[0],
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

fn standard(id: u32, method: &str, params: Value) -> Value {
    let mut request = json!({"jsonrpc":"2.0","id":id,"method":method});
    request["params"] = params;
    request
}

fn info() -> Value {
    json!({"name":"airspace","version":env!("CARGO_PKG_VERSION")})
}

fn complete(mut result: Value) -> Value {
    result["resultType"] = json!("complete");
    result["_meta"] = json!({"io.modelcontextprotocol/serverInfo":info()});
    result
}

fn ok(id: u32, result: Value) -> Value {
    let mut response = json!({"jsonrpc":"2.0","id":id});
    response["result"] = result;
    response
}

fn content(value: Value) -> Value {
    let mut result = json!({"content":[{"type":"text","text":value.to_string()}],"isError":false});
    result["structuredContent"] = value;
    result
}

fn failure(text: &str) -> Value {
    json!({"isError":true,"content":[{"type":"text","text":text}]})
}

fn expect_error(response: &Value, id: &Value, code: i64) {
    assert_eq!(response["jsonrpc"], "2.0");
    assert_eq!(&response["id"], id);
    assert_eq!(response["error"]["code"], code, "{response}");
    assert!(response["error"]["message"].as_str().is_some());
    assert!(response.get("result").is_none());
}

fn expected_tools() -> Vec<(&'static str, Value, Value)> {
    let id = json!({"type":"string","minLength":1});
    vec![
        ("status", json!({}), json!([])),
        (
            "queue",
            json!({"after":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":200,"default":50}}),
            json!([]),
        ),
        ("why", json!({"id":id}), json!(["id"])),
        (
            "result",
            json!({"id":id,"wait_seconds":{"type":"integer","minimum":0,"maximum":50,"default":0}}),
            json!(["id"]),
        ),
        (
            "log",
            json!({"id":id,"step":{"type":"string","minLength":1},"shard":{"type":"integer","minimum":0,"maximum":4_294_967_295_u64,"default":0},
            "offset":{"type":"integer","minimum":0},"max_bytes":{"type":"integer","minimum":1,"maximum":65536,"default":16384}}),
            json!(["id"]),
        ),
    ]
}

fn assert_tools(value: &Value) {
    let tools = value.as_array().unwrap();
    let expected = expected_tools();
    assert_eq!(tools.len(), expected.len());
    for (tool, (name, properties, required)) in tools.iter().zip(expected) {
        assert_eq!(tool["name"], name);
        assert_eq!(
            tool["annotations"],
            json!({"readOnlyHint":true,"openWorldHint":false})
        );
        assert_eq!(
            tool["inputSchema"],
            json!({
                "type":"object","properties":properties,"required":required,"additionalProperties":false,
            })
        );
    }
}

struct Peer(BufReader<UnixStream>);

impl Peer {
    fn expect(listener: &UnixListener, request: &Value) -> Self {
        let mut poll_fds = [PollFd::new(listener, PollFlags::IN)];
        assert_eq!(
            poll(
                &mut poll_fds,
                Some(&Timespec {
                    tv_sec: 5,
                    tv_nsec: 0
                })
            )
            .unwrap(),
            1
        );
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(TIMEOUT)).unwrap();
        let mut peer = Self(BufReader::new(stream));
        peer.request(&json!({"type":"hello","proto":1,"client":"aspc","client_version":env!("CARGO_PKG_VERSION")}));
        peer.reply(
            &json!({"type":"hello","proto":1,"min_proto":1,"submission_tokens":true,
            "submission_fingerprints":true,"server_version":env!("CARGO_PKG_VERSION"),"pid":1,
            "server":{"options":["follow"],"status_pages":true,"why_pages":true}}),
        );
        peer.request(request);
        peer
    }

    fn request(&mut self, expected: &Value) {
        let mut line = String::new();
        self.0.read_line(&mut line).unwrap();
        assert_eq!(&serde_json::from_str::<Value>(&line).unwrap(), expected);
    }

    fn reply(&mut self, response: &Value) {
        writeln!(self.0.get_mut(), "{response}").unwrap();
    }

    fn accept(&mut self, id: &str, state: &str, run: bool) {
        self.reply(&json!({"type":"accepted","id":id,"state":state,"run":run}));
    }

    fn disconnected(&mut self) {
        let mut extra = Vec::new();
        if let Err(error) = self.0.read_to_end(&mut extra) {
            assert_eq!(error.kind(), ErrorKind::ConnectionReset);
        }
        assert_eq!(extra, b"");
    }
}

fn status_request() -> Value {
    json!({"type":"status_page","limit":20})
}

fn status_reply() -> Value {
    json!({"type":"status","server_version":"fake","proto":1,"mode":"advisory",
        "enforcement":{"state":"advisory","reason":"no delegation"},"memory_model":"shadow","pressure":"open",
        "host":{"name":"test","threads":8,"busy_threads":1.0,"mem_total":100,"mem_available":80,
            "mem_used":20,"psi_mem_some_avg10":null,"psi_mem_full_avg10":null},
        "running":[],"queued":[],"conflicts":[],"sampled_at":"2000-01-01T00:00:00Z",
        "free_threads":6,"kept_threads":1,"margin_bytes":10,"profile":{"name":"desk","source":"default","until":null},
        "holds":{"starts":null,"threads":[]},"gates":[],"serial":[],"facts":{"totals":{"running":0,"queued":0,"gates":0,"serial":0}}})
}

#[test]
fn modern_discover_lists_schema_and_calls_status() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon =
        thread::spawn(move || Peer::expect(&listener, &status_request()).reply(&status_reply()));
    let mut server = fixture.server();

    server.send(&modern(1, "server/discover", json!({})));
    let discovered = server.response();
    let instructions = discovered["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains(WAIT_WORDS));
    assert!(instructions.contains("only read"));
    assert!(instructions.contains("scheduler"));
    assert!(instructions.chars().count() <= 900);
    assert_eq!(
        discovered,
        ok(
            1,
            complete(json!({
                "supportedVersions":VERSIONS,"capabilities":{"tools":{}},"instructions":instructions,
                "ttlMs":3_600_000,"cacheScope":"public",
            }))
        )
    );

    let list = modern(2, "tools/list", json!({}));
    server.send(&list);
    let first = server.lines.recv_timeout(TIMEOUT).unwrap();
    server.send(&list);
    assert_eq!(server.lines.recv_timeout(TIMEOUT).unwrap(), first);
    let listed: Value = serde_json::from_str(&first).unwrap();
    let tools = &listed["result"]["tools"];
    assert_tools(tools);
    assert_eq!(
        listed,
        ok(
            2,
            complete(json!({"tools":tools,"ttlMs":3_600_000,"cacheScope":"public"}))
        )
    );

    server.send(&modern(3, "tools/call", json!({"name":"status"})));
    assert_eq!(server.response(), ok(3, complete(content(status_reply()))));
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn legacy_initializes_and_uses_old_result_shapes() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        for _ in 0..5 {
            Peer::expect(&listener, &status_request()).reply(&status_reply());
        }
    });
    for (asked, expected) in [
        ("2025-11-25", "2025-11-25"),
        ("2025-06-18", "2025-06-18"),
        ("2025-03-26", "2025-03-26"),
        ("2026-07-28", "2025-11-25"),
        ("1900-01-01", "2025-11-25"),
    ] {
        let mut server = fixture.server();
        server.send(&standard(1,"initialize",json!({"protocolVersion":asked,"capabilities":{},"clientInfo":{"name":"test","version":"1"}})));
        let response = server.response();
        let instructions = response["result"]["instructions"].as_str().unwrap();
        assert!(instructions.contains(WAIT_WORDS));
        assert_eq!(
            response,
            ok(
                1,
                json!({"protocolVersion":expected,"capabilities":{"tools":{}},
            "serverInfo":info(),"instructions":instructions})
            )
        );

        server.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        server.send(&standard(2, "ping", json!({})));
        assert_eq!(server.response(), ok(2, json!({})));
        server.send(&standard(3, "tools/list", json!({})));
        let response = server.response();
        assert_tools(&response["result"]["tools"]);
        assert_eq!(
            response,
            ok(3, json!({"tools":response["result"]["tools"]}))
        );
        server.send(&standard(
            4,
            "tools/call",
            json!({"name":"status","arguments":{}}),
        ));
        assert_eq!(server.response(), ok(4, content(status_reply())));
        server.finish();
    }
    daemon.join().unwrap();
}

#[test]
fn protocol_errors_leave_the_stream_usable() {
    let fixture = Fixture::new();
    let mut server = fixture.server();
    for (line, id, code) in [
        ("{", Value::Null, -32700),
        ("[]", Value::Null, -32600),
        (
            r#"{"jsonrpc":"2.0","method":"tools/list"}"#,
            Value::Null,
            -32600,
        ),
        (
            r#"{"jsonrpc":"2.0","id":null,"method":"tools/list"}"#,
            Value::Null,
            -32600,
        ),
        (
            r#"{"jsonrpc":"2.0","id":true,"method":"tools/list"}"#,
            Value::Null,
            -32600,
        ),
        (r#"{"id":1,"method":"tools/list"}"#, Value::Null, -32600),
    ] {
        server.line(line);
        expect_error(&server.response(), &id, code);
    }
    let mut near_limit = modern(1, "tools/list", json!({})).to_string();
    near_limit.extend(std::iter::repeat_n(' ', (1 << 20) - near_limit.len()));
    server.line(&near_limit);
    assert_tools(&server.response()["result"]["tools"]);
    near_limit.push(' ');
    server.line(&near_limit);
    expect_error(&server.response(), &Value::Null, -32700);
    near_limit.push_str("oversized remainder");
    server.line(&near_limit);
    expect_error(&server.response(), &Value::Null, -32700);

    server.send(&standard(2, "tools/list", json!({})));
    expect_error(&server.response(), &json!(2), -32602);
    server.send(&standard(
        3,
        "server/discover",
        json!({"_meta":{"io.modelcontextprotocol/protocolVersion":VERSIONS[0]}}),
    ));
    expect_error(&server.response(), &json!(3), -32602);
    for requested in ["1900-01-01", VERSIONS[1]] {
        let mut request = modern(4, "server/discover", json!({}));
        request["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!(requested);
        server.send(&request);
        assert_eq!(
            server.response(),
            json!({"jsonrpc":"2.0","id":4,"error":{
                "code":-32022,"message":"Unsupported protocol version","data":{"supported":VERSIONS,"requested":requested},
            }})
        );
    }
    server.send(&modern(5, "tools/unknown", json!({})));
    expect_error(&server.response(), &json!(5), -32601);
    for (tool, arguments) in [
        ("submit", json!({})),
        ("status", json!({"extra":1})),
        ("status", json!([])),
        ("status", Value::Null),
        ("queue", json!({"limit":0})),
        ("queue", json!({"limit":201})),
        ("queue", json!({"limit":"50"})),
        ("queue", json!({"after":null})),
        ("why", json!({})),
        ("why", json!({"id":3})),
        ("why", json!({"id":""})),
        ("result", json!({"id":"r-1","wait_seconds":-1})),
        ("result", json!({"id":"r-1","wait_seconds":51})),
        ("log", json!({"id":"r-1","max_bytes":0})),
        ("log", json!({"id":"r-1","max_bytes":65537})),
        ("log", json!({"id":"r-1","shard":4_294_967_296_u64})),
        ("log", json!({"id":"r-1","offset":-1})),
    ] {
        server.call(6, tool, arguments);
        expect_error(&server.response(), &json!(6), -32602);
    }
    let mut listing = modern(7, "tools/list", json!({}));
    listing["id"] = json!("list");
    server.send(&listing);
    let response = server.response();
    assert_eq!(response["id"], "list");
    assert_tools(&response["result"]["tools"]);
    server.finish();
}

#[test]
fn mcp_refuses_json_and_submit_options_as_usage() {
    let fixture = Fixture::new();
    for args in [
        &["--json", "mcp"][..],
        &["mcp", "--json"],
        &["mcp", "--allow-submit"],
        &["mcp", "--root", "."],
    ] {
        let output = fixture.command(args).stdin(Stdio::null()).output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(64),
            "{args:?} {:?}",
            output.stderr
        );
        assert_eq!(output.stdout, b"");
    }
}

#[test]
fn reads_fail_without_a_daemon_and_do_not_open_the_local_engine() {
    let fixture = Fixture::new();
    let mut server = fixture.server();
    for (name, args) in [
        ("status", json!({})),
        ("queue", json!({})),
        ("why", json!({"id":"r-1"})),
        ("result", json!({"id":"r-1"})),
        ("log", json!({"id":"r-1"})),
    ] {
        server.call(1, name, args);
        assert_eq!(server.response(), ok(1, complete(failure(GONE))));
    }
    assert_eq!(
        fs::read_dir(fixture.0.path().join("state"))
            .unwrap()
            .count(),
        0
    );
    server.finish();
}

#[test]
fn queue_passes_through_cursor_limits_rows_and_next() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let rows = json!({"type":"status_page","section":"queued","rows":[{"job":"j-42","id":"r-1"}],"next":"j-42"});
    let daemon_reply = rows.clone();
    let daemon = thread::spawn(move || {
        for request in [
            json!({"type":"status_page","section":"queued","limit":50}),
            json!({"type":"status_page","section":"queued","after":"j-41","limit":1}),
            json!({"type":"status_page","section":"queued","limit":200}),
        ] {
            Peer::expect(&listener, &request).reply(&daemon_reply);
        }
    });
    let mut server = fixture.server();
    for args in [
        json!({}),
        json!({"after":"j-41","limit":1}),
        json!({"limit":200}),
    ] {
        server.call(1, "queue", args);
        assert_eq!(server.response(), ok(1, complete(content(rows.clone()))));
    }
    server.finish();
    daemon.join().unwrap();
}

fn waits(from: u32, to: u32) -> Vec<Value> {
    (from..to).map(|n| json!({"ts":"2000-01-01T00:00:00Z","event":"wait","id":"r-1","job":"j-1",
        "kind":"run","repo":null,"gate":null,"step":null,"shard":null,"reason":"threads","detail":format!("wait {n}"),
        "position":1,"queue_depth":1,"busy_threads":2.0,"threads":4,"mem_available":80,"mode":"desk","waited_ms":null})).collect()
}

#[test]
fn why_resolves_a_handle_and_keeps_finish_and_last_twenty_across_pages() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let finish = json!({"outcome":"passed","cause":"Exited successfully","exit_code":0,"signal":null,"log":null,
        "run_dir":"/run/r-1","started_at":"2000-01-01T00:00:00Z","ended_at":"2000-01-01T00:00:01Z"});
    let daemon_finish = finish.clone();
    let daemon = thread::spawn(move || {
        let mut resolve = Peer::expect(
            &listener,
            &json!({"type":"attach_submission","submission_token":"mcp-example"}),
        );
        resolve.accept("r-1", "finished", true);
        resolve.disconnected();
        Peer::expect(&listener,&json!({"type":"why_page","id":"r-1","limit":200}))
            .reply(&json!({"type":"why_page","id":"r-1","waits":waits(0,24),"finish":daemon_finish,"next":"24"}));
        Peer::expect(
            &listener,
            &json!({"type":"why_page","id":"r-1","after":"24","limit":200}),
        )
        .reply(&json!({"type":"why_page","id":"r-1","waits":waits(24,29),"next":null}));
    });
    let mut server = fixture.server();
    server.call(1, "why", json!({"id":"mcp-example"}));
    assert_eq!(
        server.response(),
        ok(
            1,
            complete(content(
                json!({"finish":finish,"waits":waits(9,29),"waits_total":29})
            ))
        )
    );
    server.finish();
    daemon.join().unwrap();
}

fn attach(id: &str) -> Value {
    json!({"type":"attach","id":id})
}

fn run_finished(id: &str) -> Value {
    json!({"type":"run_finished","id":id,"outcome":"failed","exit_code":7,"reason":"command failed",
        "waited_ms":12,"wall_ms":34,"peak_bytes":56})
}

fn run_result(id: &str) -> Value {
    json!({"id":id,"state":"finished","outcome":"failed","exit_code":7,"reason":"command failed",
        "waited_ms":12,"wall_ms":34,"peak_bytes":56})
}

#[test]
fn result_wait_and_status_are_concurrent_and_finished_results_include_details() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let (started, waiting) = mpsc::channel();
    let daemon = thread::spawn(move || {
        let mut run = Peer::expect(&listener, &attach("r-1"));
        run.accept("r-1", "queued", true);
        started.send(()).unwrap();
        Peer::expect(&listener, &status_request()).reply(&status_reply());
        let mut ready = Peer::expect(&listener, &attach("r-2"));
        ready.accept("r-2", "finished", true);
        ready.reply(&run_finished("r-2"));
        run.reply(&run_finished("r-1"));
    });
    let mut server = fixture.server();
    server.call(1, "result", json!({"id":"r-1","wait_seconds":50}));
    waiting.recv_timeout(TIMEOUT).unwrap();
    server.call(2, "status", json!({}));
    assert_eq!(server.response(), ok(2, complete(content(status_reply()))));
    server.call(3, "result", json!({"id":"r-2"}));
    let mut results = [server.response(), server.response()];
    results.sort_by_key(|value| value["id"].as_u64());
    assert_eq!(
        results,
        [
            ok(1, complete(content(run_result("r-1")))),
            ok(3, complete(content(run_result("r-2"))))
        ]
    );
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn result_timeout_is_success_and_returns_the_latest_state() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        let mut peer = Peer::expect(&listener, &attach("r-1"));
        peer.accept("r-1", "queued", true);
        peer.reply(&json!({"type":"started","id":"r-1","job":"j-1","pid":55}));
        peer.disconnected();
    });
    let mut server = fixture.server();
    let start = Instant::now();
    server.call(1, "result", json!({"id":"r-1","wait_seconds":1}));
    assert_eq!(
        server.response(),
        ok(1, complete(content(json!({"id":"r-1","state":"running"}))))
    );
    assert!(start.elapsed() >= Duration::from_secs(1));
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn result_cancellation_drops_the_wait_and_suppresses_its_reply() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let (started, waiting) = mpsc::channel();
    let daemon = thread::spawn(move || {
        let mut peer = Peer::expect(&listener, &attach("r-1"));
        peer.accept("r-1", "queued", true);
        started.send(()).unwrap();
        peer.disconnected();
        Peer::expect(&listener, &status_request()).reply(&status_reply());
    });
    let mut server = fixture.server();
    server.call(1, "result", json!({"id":"r-1","wait_seconds":50}));
    waiting.recv_timeout(TIMEOUT).unwrap();
    server.send(
        &json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}),
    );
    server.call(2, "status", json!({}));
    assert_eq!(server.response(), ok(2, complete(content(status_reply()))));
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn eof_ends_a_pending_wait_without_sending_cancellation() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let (started, waiting) = mpsc::channel();
    let daemon = thread::spawn(move || {
        let mut peer = Peer::expect(&listener, &attach("r-1"));
        peer.accept("r-1", "queued", true);
        started.send(()).unwrap();
        peer.disconnected();
    });
    let mut server = fixture.server();
    server.call(1, "result", json!({"id":"r-1","wait_seconds":50}));
    waiting.recv_timeout(TIMEOUT).unwrap();
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn daemon_loss_during_a_call_stays_inside_a_json_tool_error() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        let mut peer = Peer::expect(&listener, &attach("r-1"));
        peer.accept("r-1", "running", true);
    });
    let mut server = fixture.server();
    server.call(1, "result", json!({"id":"r-1","wait_seconds":50}));
    assert_eq!(server.response(), ok(1, complete(failure(RETRY))));
    server.send(&modern(2, "tools/list", json!({})));
    assert_tools(&server.response()["result"]["tools"]);
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn each_id_tool_reports_unknown_ids_with_the_retention_window() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        for request in [
            json!({"type":"why_page","id":"r-lost","limit":200}),
            json!({"type":"attach_submission","submission_token":"mcp-lost"}),
            json!({"type":"with_options","options":{"follow":true},"request":{"type":"attach","id":"r-lost"}}),
        ] {
            Peer::expect(&listener, &request)
                .reply(&json!({"type":"error","code":"unknown_id","message":"daemon detail"}));
        }
    });
    let mut server = fixture.server();
    for (name, id) in [("why", "r-lost"), ("result", "mcp-lost"), ("log", "r-lost")] {
        server.call(1, name, json!({"id":id}));
        assert_eq!(server.response(), ok(1, complete(failure(UNKNOWN))));
    }
    server.finish();
    daemon.join().unwrap();
}

fn send_output(peer: &Peer, path: &Path) -> UnixStream {
    let log = File::open(path).unwrap();
    let index = File::open(path).unwrap();
    let (input, other) = UnixStream::pair().unwrap();
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(3))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let files = [log.as_fd(), index.as_fd(), input.as_fd()];
    assert!(control.push(SendAncillaryMessage::ScmRights(&files)));
    let line = b"{\"type\":\"output\",\"id\":\"r-1\",\"job\":\"j-1\",\"input\":true}\n";
    assert_eq!(
        sendmsg(
            peer.0.get_ref(),
            &[std::io::IoSlice::new(line)],
            &mut control,
            SendFlags::empty()
        )
        .unwrap(),
        line.len()
    );
    other.set_read_timeout(Some(TIMEOUT)).unwrap();
    other
}

fn follow(request: Value) -> Value {
    let mut follow = json!({"type":"with_options","options":{"follow":true}});
    follow["request"] = request;
    follow
}

#[test]
fn run_log_reads_byte_offsets_and_drops_input_without_using_it() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let path = fixture.0.path().join("log");
    fs::write(&path, b"a\xffbcde").unwrap();
    let daemon = thread::spawn(move || {
        for request in [
            follow(json!({"type":"attach_submission","submission_token":"mcp-example"})),
            follow(attach("r-1")),
        ] {
            let mut peer = Peer::expect(&listener, &request);
            peer.accept("r-1", "finished", true);
            let mut input = send_output(&peer, &path);
            let mut bytes = Vec::new();
            input.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, b"");
        }
    });
    let mut server = fixture.server();
    for (args, expected) in [
        (
            json!({"id":"mcp-example","max_bytes":3}),
            json!({"text":"cde","offset":3,"next_offset":6,"total_bytes":6,"complete":true}),
        ),
        (
            json!({"id":"r-1","offset":1,"max_bytes":2}),
            json!({"text":"�b","offset":1,"next_offset":3,"total_bytes":6,"complete":false}),
        ),
    ] {
        server.call(1, "log", args);
        assert_eq!(server.response(), ok(1, complete(content(expected))));
    }
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn run_without_output_returns_empty_text_and_state() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        let mut peer = Peer::expect(&listener, &follow(attach("r-1")));
        peer.accept("r-1", "queued", true);
        peer.disconnected();
    });
    let mut server = fixture.server();
    server.call(1, "log", json!({"id":"r-1"}));
    assert_eq!(
        server.response(),
        ok(
            1,
            complete(content(json!({"text":"","offset":0,"next_offset":0,
        "complete":false,"state":"queued"})))
        )
    );
    server.finish();
    daemon.join().unwrap();
}

fn gate_chunk_request(offset: u64, max_bytes: u32, shard: u32) -> Value {
    json!({"type":"log","id":"g-1","step":"test","shard":shard,"offset":offset,"max_bytes":max_bytes})
}

fn gate_chunk(offset: u64, data: &str, size: u64, eof: bool, shard: u32) -> Value {
    json!({"type":"log","id":"g-1","step":"test","shard":shard,"path":"/log",
        "offset":offset,"data":data,"eof":eof,"size_bytes":size})
}

#[test]
fn gate_log_requires_step_and_reads_requested_shard_and_tail() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        for (index, request) in [
            follow(attach("g-1")),
            follow(attach("g-1")),
            follow(json!({"type":"attach_submission","submission_token":"mcp-gate"})),
        ]
        .into_iter()
        .enumerate()
        {
            let mut peer = Peer::expect(&listener, &request);
            peer.accept("g-1", "finished", false);
            peer.disconnected();
            match index {
                0 => {}
                1 => Peer::expect(&listener, &gate_chunk_request(2, 2, 3))
                    .reply(&gate_chunk(2, "�c", 6, false, 3)),
                _ => {
                    Peer::expect(&listener, &gate_chunk_request(0, 2, 0))
                        .reply(&gate_chunk(0, "ab", 6, false, 0));
                    Peer::expect(&listener, &gate_chunk_request(4, 2, 0))
                        .reply(&gate_chunk(4, "ef", 6, true, 0));
                }
            }
        }
    });
    let mut server = fixture.server();
    server.call(1, "log", json!({"id":"g-1"}));
    assert_eq!(
        server.response(),
        json!({"jsonrpc":"2.0","id":1,"error":{
            "code":-32602,"message":"Give the gate step to read its log.",
        }})
    );
    server.call(
        2,
        "log",
        json!({"id":"g-1","step":"test","shard":3,"offset":2,"max_bytes":2}),
    );
    assert_eq!(
        server.response(),
        ok(
            2,
            complete(content(json!({
                "text":"�c","offset":2,"next_offset":4,"total_bytes":6,"complete":false,
            })))
        )
    );
    server.call(
        3,
        "log",
        json!({"id":"mcp-gate","step":"test","max_bytes":2}),
    );
    assert_eq!(
        server.response(),
        ok(
            3,
            complete(content(json!({
                "text":"ef","offset":4,"next_offset":6,"total_bytes":6,"complete":true,
            })))
        )
    );
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn gate_log_tail_is_bounded_even_when_its_end_keeps_moving() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        let mut peer = Peer::expect(&listener, &follow(attach("g-1")));
        peer.accept("g-1", "running", false);
        peer.disconnected();
        for offset in 0..64 {
            Peer::expect(&listener, &gate_chunk_request(offset, 1, 0)).reply(&gate_chunk(
                offset,
                "x",
                offset + 2,
                false,
                0,
            ));
        }
    });
    let mut server = fixture.server();
    server.call(1, "log", json!({"id":"g-1","step":"test","max_bytes":1}));
    assert_eq!(
        server.response(),
        ok(
            1,
            complete(content(json!({
                "text":"x","offset":63,"next_offset":64,"total_bytes":65,"complete":false,
            })))
        )
    );
    server.finish();
    daemon.join().unwrap();
}

fn gate_shard(shard: u32, outcome: &str, exit_code: i32) -> Value {
    json!({"shard":shard,"of":3,"serial":false,"units":[],"threads":1,"attempts":1,"outcome":outcome,
        "exit_code":exit_code,"duration_ms":13,"log":"/log","peak_bytes":0,"waits":[]})
}

#[test]
fn gate_result_includes_only_failed_shards_and_preserves_step_names() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        let result = json!({
            "type":"gate_result","proto":1,"id":"g-1","repo":"/repo","gate":"checks","outcome":"failed",
            "exit_code":12,"submitted_at":"2000-01-01T00:00:00Z","finished_at":"2000-01-01T00:00:02Z",
            "wall_ms":900,"waited_ms":600,"steps":[
                {"step":"test","outcome":"failed","needs":[],"wall_ms":50,"guard":[],
                    "shards":[gate_shard(0,"passed",0),gate_shard(1,"failed",12),gate_shard(2,"failed",9)]},
                {"step":"lint","outcome":"passed","needs":[],"wall_ms":50,"guard":[],"shards":[gate_shard(0,"passed",0)]}],
            "serial_proposals":[],"serial_written":false,"lint":[],"resource_interruptions":[],
        });
        let mut peer = Peer::expect(&listener, &attach("g-1"));
        peer.accept("g-1", "finished", false);
        peer.reply(&json!({"type":"gate_finished","id":"g-1","result":result}));
        drop(peer);

        let mut summary = result;
        summary["steps"] = json!([]);
        summary["ledger_record"] = json!({"path":"/not-a-local-ledger","id":"g-1"});
        let mut peer = Peer::expect(&listener, &attach("g-1"));
        peer.accept("g-1", "finished", false);
        peer.reply(&json!({"type":"gate_finished","id":"g-1","result":summary}));
        drop(peer);

        let finish = json!({"outcome":"failed","cause":"Two shards failed","exit_code":12,"signal":null,
            "log":null,"run_dir":"/run/g-1","started_at":null,"ended_at":"2000-01-01T00:00:02Z",
            "shards":[
                {"step":"test","shard":1,"outcome":"failed","cause":"exit 12","exit_code":12,
                    "signal":null,"log":null,"run_dir":"/run/g-1","started_at":null,"ended_at":null},
                {"step":"test","shard":2,"outcome":"failed","cause":"exit 9","exit_code":9,
                    "signal":null,"log":null,"run_dir":"/run/g-1","started_at":null,"ended_at":null},
            ],"more_shards":2});
        Peer::expect(&listener, &json!({"type":"why_page","id":"g-1","limit":1}))
            .reply(&json!({"type":"why_page","id":"g-1","waits":[],"finish":finish,"next":null}));
    });
    let mut server = fixture.server();
    let mut expected = json!({
        "id":"g-1","state":"finished","outcome":"failed","exit_code":12,"reason":null,
        "submitted_at":"2000-01-01T00:00:00Z","finished_at":"2000-01-01T00:00:02Z","wall_ms":900,"waited_ms":600,
        "failed_shards":[{"step":"test","shard":1,"exit_code":12},{"step":"test","shard":2,"exit_code":9}],
    });
    server.call(1, "result", json!({"id":"g-1"}));
    assert_eq!(
        server.response(),
        ok(1, complete(content(expected.clone())))
    );

    server.call(2, "result", json!({"id":"g-1"}));
    expected["reason"] = json!("Two shards failed");
    expected["more_failed_shards"] = json!(2);
    assert_eq!(server.response(), ok(2, complete(content(expected))));
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn seventeenth_concurrent_call_is_refused_while_earlier_calls_wait() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let (started, waiting) = mpsc::channel();
    let daemon = thread::spawn(move || {
        let mut peers = Vec::new();
        for id in 1..=16 {
            let mut peer = Peer::expect(&listener, &attach(&format!("r-{id}")));
            peer.accept(&format!("r-{id}"), "running", true);
            peers.push(peer);
            started.send(()).unwrap();
        }
        for mut peer in peers {
            peer.disconnected();
        }
    });
    let mut server = fixture.server();
    for id in 1..=16 {
        server.call(
            id,
            "result",
            json!({"id":format!("r-{id}"),"wait_seconds":50}),
        );
        waiting.recv_timeout(TIMEOUT).unwrap();
    }
    server.call(16, "status", json!({}));
    expect_error(&server.response(), &json!(16), -32600);
    server.call(17, "status", json!({}));
    expect_error(&server.response(), &json!(17), -32000);
    server.finish();
    daemon.join().unwrap();
}
