use std::fs;
use std::io::{BufRead as _, BufReader, ErrorKind, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Barrier;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use serde_json::{Value, json};
use tempfile::TempDir;

const VERSIONS: [&str; 4] = ["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"];
const WAIT_WORDS: &str = "Waiting is normal. airspace starts a job when the machine has room, and records why it waits. Do not start the work again and do not cancel it because it is waiting. Ask why with its id, tell the person the reason, and go on with other work.";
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
            ("TMPDIR", "runtime"),
            ("XDG_CONFIG_HOME", "config"),
            ("PATH", "stubs"),
        ] {
            command.env(name, self.0.path().join(path));
        }
        command
    }

    fn server(&self) -> Server {
        self.server_with(&["mcp"])
    }

    fn server_with(&self, args: &[&str]) -> Server {
        let mut child = self
            .command(args)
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
    let id = json!({"type":"string","minLength":1,"maxLength":1024});
    vec![
        (
            "status",
            json!({"section":{"type":"string","enum":["running","waiting","gates","serial"]},"after":{"type":"string"}}),
            json!([]),
        ),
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
            json!({"id":id,"step":{"type":"string","minLength":1},"shard":{"type":"integer","minimum":0,"maximum":4_294_967_295_u64,"default":1},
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
        peer.request(&hello_request());
        peer.reply(&hello_reply());
        peer.request(request);
        peer
    }

    fn request(&mut self, expected: &Value) {
        assert!(self.receive(expected), "closed before {expected}");
    }

    /// False when the client closed the connection instead of sending a request.
    fn receive(&mut self, expected: &Value) -> bool {
        let mut line = String::new();
        match self.0.read_line(&mut line) {
            Ok(0) => false,
            Ok(_) => {
                assert_eq!(&serde_json::from_str::<Value>(&line).unwrap(), expected);
                true
            }
            Err(error) => {
                assert_eq!(error.kind(), ErrorKind::ConnectionReset);
                false
            }
        }
    }

    fn reply(&mut self, response: &Value) {
        writeln!(self.0.get_mut(), "{response}").unwrap();
    }

    fn disconnected(&mut self) {
        let mut extra = Vec::new();
        if let Err(error) = self.0.read_to_end(&mut extra) {
            assert_eq!(error.kind(), ErrorKind::ConnectionReset);
        }
        assert_eq!(extra, b"");
    }
}

fn hello_request() -> Value {
    json!({"type":"hello","proto":1,"client":"aspc","client_version":env!("CARGO_PKG_VERSION")})
}

fn hello_reply() -> Value {
    json!({"type":"hello","proto":1,"min_proto":1,"submission_tokens":true,
        "submission_fingerprints":true,"server_version":env!("CARGO_PKG_VERSION"),"pid":1,
        "server":{"options":["follow"],"status_pages":true,"why_pages":true,"why_tokens":true}})
}

/// The client connects before it answers a call, so a connection made for the last answer is here.
fn assert_no_connection(listener: &UnixListener) {
    listener.set_nonblocking(true).unwrap();
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

/// Answers every `why` observation until told to stop, and returns how many it answered.
fn answer_why_until(listener: &UnixListener, reply: &Value, stop: &Receiver<()>) -> usize {
    let mut answered = 0;
    let start = Instant::now();
    while stop.try_recv() == Err(mpsc::TryRecvError::Empty) {
        assert!(start.elapsed() < Duration::from_secs(60));
        let mut poll_fds = [PollFd::new(listener, PollFlags::IN)];
        let pause = Timespec {
            tv_sec: 0,
            tv_nsec: 20_000_000,
        };
        if poll(&mut poll_fds, Some(&pause)).unwrap() == 0 {
            continue;
        }
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(TIMEOUT)).unwrap();
        let mut peer = Peer(BufReader::new(stream));
        // The client may abandon its last observation when the wait ends.
        if peer.receive(&hello_request())
            && writeln!(peer.0.get_mut(), "{}", hello_reply()).is_ok()
            && peer.receive(&first_page("r-1"))
            && writeln!(peer.0.get_mut(), "{reply}").is_ok()
        {
            answered += 1;
        }
    }
    answered
}

fn assert_wait_expires(wait_seconds: u64, state: &str) {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let reply = state_reply("r-1", state);
    let (stop, stopped) = mpsc::channel();
    let daemon = thread::spawn(move || answer_why_until(&listener, &reply, &stopped));
    let mut server = fixture.server();
    let wait = Duration::from_secs(wait_seconds);
    let start = Instant::now();
    server.call(1, "result", json!({"id":"r-1","wait_seconds":wait_seconds}));
    let line = server
        .lines
        .recv_timeout(wait + TIMEOUT)
        .expect("MCP response");
    let elapsed = start.elapsed();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap(),
        ok(1, complete(content(json!({"id":"r-1","state":state}))))
    );
    assert!(elapsed >= wait, "{elapsed:?}");
    assert!(elapsed < wait + Duration::from_secs(1), "{elapsed:?}");
    stop.send(()).unwrap();
    assert!(daemon.join().unwrap() > 1);
    server.finish();
}

#[test]
fn result_still_running_answers_at_the_longest_accepted_wait() {
    assert_wait_expires(50, "running");
}

#[test]
fn result_still_queued_answers_at_a_positive_deadline() {
    assert_wait_expires(1, "queued");
}

#[test]
fn result_still_queued_answers_immediately_with_zero_wait() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        Peer::expect(&listener, &first_page("r-1")).reply(&state_reply("r-1", "queued"));
    });
    let mut server = fixture.server();
    let start = Instant::now();
    server.call(1, "result", json!({"id":"r-1","wait_seconds":0}));
    assert_eq!(
        server.response(),
        ok(1, complete(content(json!({"id":"r-1","state":"queued"}))))
    );
    assert!(start.elapsed() < Duration::from_secs(1));
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn result_with_a_positive_wait_returns_at_once_when_already_finished() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        Peer::expect(&listener, &first_page("r-1")).reply(&why_reply("r-1", vec![], run_finish()));
    });
    let mut server = fixture.server();
    let start = Instant::now();
    server.call(1, "result", json!({"id":"r-1","wait_seconds":50}));
    assert_eq!(
        server.response(),
        ok(1, complete(content(run_result("r-1"))))
    );
    assert!(start.elapsed() < Duration::from_secs(1));
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn result_reports_the_state_the_daemon_gives() {
    let states = ["queued", "running", "ready", "finished"];
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        for state in states {
            // The waits of a ready run say `wait`, as those of a queued one do.
            let mut reply = why_reply("r-1", waits(0, 1), Value::Null);
            reply["state"] = json!(state);
            Peer::expect(&listener, &first_page("r-1")).reply(&reply);
        }
        listener
    });
    let mut server = fixture.server();
    for state in states {
        server.call(1, "result", json!({"id":"r-1"}));
        assert_eq!(
            server.response(),
            ok(1, complete(content(json!({"id":"r-1","state":state}))))
        );
    }
    server.finish();
    assert_no_connection(&daemon.join().unwrap());
}

#[test]
fn an_older_daemon_gives_a_plain_error_for_what_it_cannot_do() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        let known = why_reply("r-1", waits(0, 1), Value::Null);
        Peer::expect(&listener, &first_page("r-1")).reply(&known);
        Peer::expect(&listener, &first_page("r-1")).reply(&known);
        Peer::expect(&listener, &log_request("r-1", "", 0, 0, 16_384))
            .reply(&json!({"type":"error","code":"unknown_id","message":"daemon detail"}));
        Peer::expect(&listener, &first_page("g-1")).reply(&why_reply("g-1", vec![], Value::Null));
        Peer::expect(&listener, &gate_chunk_request(0, 16_384, 1))
            .reply(&gate_chunk(0, "ab", 2, true, 1));
        for _ in 0..3 {
            let (stream, _) = listener.accept().unwrap();
            let mut peer = Peer(BufReader::new(stream));
            peer.request(&hello_request());
            let mut hello = hello_reply();
            hello["server"]
                .as_object_mut()
                .unwrap()
                .remove("why_tokens");
            peer.reply(&hello);
            peer.disconnected();
        }
    });
    let mut server = fixture.server();
    for (tool, what) in [
        ("result", "report the state of a request"),
        ("log", "read this log"),
    ] {
        server.call(1, tool, json!({"id":"r-1"}));
        assert_eq!(
            server.response(),
            ok(
                1,
                complete(failure(&format!(
                    "The running airspace is too old to {what}. Restart or upgrade airspace."
                )))
            )
        );
    }
    server.call(2, "log", json!({"id":"g-1","step":"test","shard":1}));
    assert_eq!(
        server.response(),
        ok(
            2,
            complete(content(json!({
                "text":"ab","offset":0,"next_offset":2,"total_bytes":2,"complete":true,
            })))
        )
    );
    for (tool, arguments) in [
        ("why", json!({"id":"mcp-example"})),
        ("result", json!({"id":"mcp-example","wait_seconds":5})),
        ("log", json!({"id":"mcp-example"})),
    ] {
        server.call(3, tool, arguments);
        assert_eq!(
            server.response(),
            ok(
                3,
                complete(failure(
                    "The running airspace is too old to find a request by its handle. \
                     Restart or upgrade airspace."
                ))
            )
        );
    }
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn every_read_of_a_daemon_that_goes_silent_ends_with_how_to_start_it() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let reads = [
        ("status", json!({})),
        ("queue", json!({})),
        ("why", json!({"id":"r-1"})),
        ("result", json!({"id":"r-1"})),
        ("result", json!({"id":"r-1","wait_seconds":1})),
        ("result", json!({"id":"r-1","wait_seconds":50})),
        ("result", json!({"id":"mcp-example"})),
        ("log", json!({"id":"r-1"})),
        ("log", json!({"id":"r-2"})),
    ];
    let count = reads.len();
    let daemon = thread::spawn(move || {
        let mut silent = Vec::new();
        while silent.len() < count {
            let (stream, _) = listener.accept().unwrap();
            let mut peer = Peer(BufReader::new(stream));
            peer.request(&hello_request());
            peer.reply(&hello_reply());
            let mut line = String::new();
            peer.0.read_line(&mut line).unwrap();
            if serde_json::from_str::<Value>(&line).unwrap() == first_page("r-2") {
                peer.reply(&state_reply("r-2", "running"));
            } else {
                silent.push(peer);
            }
        }
        for mut peer in silent {
            peer.disconnected();
        }
    });
    let mut server = fixture.server();
    for (id, (tool, arguments)) in (0..).zip(reads) {
        server.call(id, tool, arguments);
    }
    for _ in 0..count {
        let mut response = server.response();
        response["id"] = json!(0);
        assert_eq!(response, ok(0, complete(failure(GONE))));
    }
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn timed_result_reports_a_daemon_that_withholds_its_hello() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut peer = Peer(BufReader::new(stream));
        peer.request(&hello_request());
        peer.disconnected();
    });
    let mut server = fixture.server();
    server.call(1, "result", json!({"id":"r-1","wait_seconds":5}));
    assert_eq!(server.response(), ok(1, complete(failure(GONE))));
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn large_concurrent_replies_stay_on_separate_lines() {
    const BYTES: usize = 65_536;
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let (started, waiting) = mpsc::channel();
    let data = |id: u32| char::from(b'a' + u8::try_from(id).unwrap()).to_string();
    let daemon = thread::spawn(move || {
        let peers: Vec<_> = (1..=4)
            .map(|id| {
                let gate = format!("g-{id}");
                Peer::expect(&listener, &first_page(&gate)).reply(&state_reply(&gate, "finished"));
                let peer = Peer::expect(
                    &listener,
                    &json!({"type":"log","id":format!("g-{id}"),"step":"test","shard":1,
                        "offset":0,"max_bytes":BYTES}),
                );
                started.send(()).unwrap();
                (id, peer)
            })
            .collect();
        let release = Barrier::new(peers.len());
        thread::scope(|scope| {
            for (id, mut peer) in peers {
                let release = &release;
                scope.spawn(move || {
                    let mut chunk = gate_chunk(0, &data(id).repeat(BYTES), BYTES as u64, true, 1);
                    chunk["id"] = json!(format!("g-{id}"));
                    release.wait();
                    peer.reply(&chunk);
                });
            }
        });
    });
    let mut server = fixture.server();
    for id in 1..=4 {
        server.call(
            id,
            "log",
            json!({"id":format!("g-{id}"),"step":"test","offset":0,"max_bytes":BYTES}),
        );
        waiting.recv_timeout(TIMEOUT).unwrap();
    }
    let mut responses: Vec<_> = (1..=4).map(|_| server.response()).collect();
    responses.sort_by_key(|value| value["id"].as_u64());
    for (id, response) in (1..=4).zip(responses) {
        assert_eq!(response["id"], id);
        let answer = budgeted(&response, 4_000);
        let text = answer["text"].as_str().unwrap();
        assert!((3_700..4_000).contains(&text.len()), "{}", text.len());
        assert_eq!(text, data(id).repeat(text.len()), "request {id}");
        assert_eq!(
            (&answer["next_offset"], &answer["total_bytes"]),
            (&json!(text.len()), &json!(BYTES))
        );
    }
    server.finish();
    daemon.join().unwrap();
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
    let daemon = thread::spawn(move || answer_status(&listener));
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
    assert_eq!(
        server.response(),
        ok(3, complete(content(status_summary())))
    );
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn legacy_initializes_and_uses_old_result_shapes() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        for _ in 0..5 {
            answer_status(&listener);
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
        assert_eq!(server.response(), ok(4, content(status_summary())));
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
    for (method, params, requested) in [
        ("server/discover", json!({}), "1900-01-01"),
        ("server/discover", json!({}), VERSIONS[1]),
        ("tools/list", json!({}), "1900-01-01"),
        ("tools/call", json!({"name":"status"}), "1900-01-01"),
    ] {
        let mut request = modern(4, method, params);
        request["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!(requested);
        server.send(&request);
        assert_eq!(
            server.response(),
            json!({"jsonrpc":"2.0","id":4,"error":{
                "code":-32022,"message":"Unsupported protocol version","data":{"supported":VERSIONS,"requested":requested},
            }}),
            "{method}"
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
fn mcp_refuses_json_as_usage() {
    let fixture = Fixture::new();
    for args in [
        &["--json", "mcp"][..],
        &["mcp", "--json"],
        &["mcp", "--allow-submit", "--json"],
        &["mcp", "--root", ".", "--json"],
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
        ("status", json!({"section":"serial"})),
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

#[test]
fn a_read_the_daemon_refuses_gives_the_daemons_own_message() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let refused = [
        (
            "status",
            json!({}),
            vec![status_request()],
            "internal",
            "the ledger cannot be read",
        ),
        (
            "queue",
            json!({"after":"nowhere"}),
            vec![json!({"type":"status_page","section":"queued","after":"nowhere","limit":50})],
            "bad_request",
            "after: no queued job nowhere",
        ),
        (
            "why",
            json!({"id":"r-1"}),
            vec![why_request("r-1")],
            "internal",
            "the waits cannot be read",
        ),
        (
            "result",
            json!({"id":"r-1"}),
            vec![first_page("r-1")],
            "internal",
            "the waits cannot be read",
        ),
        (
            "log",
            json!({"id":"r-1"}),
            vec![first_page("r-1"), log_request("r-1", "", 0, 0, 16_384)],
            "internal",
            "the log cannot be read",
        ),
        (
            "log",
            json!({"id":"g-1","step":"test"}),
            vec![first_page("g-1"), gate_chunk_request(0, 16_384, 1)],
            "bad_request",
            "the offset is past the log",
        ),
    ];
    let script = refused.clone();
    let daemon = thread::spawn(move || {
        for (_, arguments, requests, code, message) in script {
            let (last, before) = requests.split_last().unwrap();
            for request in before {
                let id = arguments["id"].as_str().unwrap();
                Peer::expect(&listener, request).reply(&state_reply(id, "running"));
            }
            Peer::expect(&listener, last)
                .reply(&json!({"type":"error","code":code,"message":message}));
        }
    });
    let mut server = fixture.server();
    for (tool, arguments, .., message) in refused {
        server.call(1, tool, arguments);
        assert_eq!(
            server.response(),
            ok(1, complete(failure(message))),
            "{tool}"
        );
    }
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn a_daemon_without_a_reads_request_is_not_sent_it_and_is_called_too_old() {
    let reads = [
        ("status", json!({}), "status_pages", "report its status"),
        ("queue", json!({}), "status_pages", "list its queue"),
        (
            "why",
            json!({"id":"r-1"}),
            "why_pages",
            "report on one request",
        ),
        (
            "result",
            json!({"id":"r-1","wait_seconds":5}),
            "why_pages",
            "report on one request",
        ),
        (
            "log",
            json!({"id":"r-1"}),
            "why_pages",
            "report on one request",
        ),
    ];
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let lacking = reads.clone().map(|(_, _, fact, _)| fact);
    let daemon = thread::spawn(move || {
        for fact in lacking {
            let (stream, _) = listener.accept().unwrap();
            let mut peer = Peer(BufReader::new(stream));
            peer.request(&hello_request());
            let mut hello = hello_reply();
            hello["server"].as_object_mut().unwrap().remove(fact);
            peer.reply(&hello);
            peer.disconnected();
        }
    });
    let mut server = fixture.server();
    for (tool, arguments, _, what) in reads {
        server.call(1, tool, arguments);
        assert_eq!(
            server.response(),
            ok(
                1,
                complete(failure(&format!(
                    "The running airspace is too old to {what}. Restart or upgrade airspace."
                )))
            ),
            "{tool}"
        );
    }
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn a_read_of_a_daemon_with_an_incompatible_handshake_says_to_restart_or_upgrade() {
    let mut newer = hello_reply();
    (newer["proto"], newer["min_proto"]) = (json!(2), json!(2));
    let mut tokenless = hello_reply();
    tokenless["submission_tokens"] = json!(false);
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        for hello in [newer, tokenless] {
            let (stream, _) = listener.accept().unwrap();
            let mut peer = Peer(BufReader::new(stream));
            peer.request(&hello_request());
            peer.reply(&hello);
            peer.disconnected();
        }
    });
    let mut server = fixture.server();
    for _ in 0..2 {
        server.call(1, "status", json!({}));
        assert_eq!(
            server.response(),
            ok(
                1,
                complete(failure(
                    "The running airspace does not work with this version of aspc. \
                     Restart or upgrade airspace."
                ))
            )
        );
    }
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn a_reply_that_does_not_fit_the_read_is_an_answer_the_server_does_not_know() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        Peer::expect(&listener, &status_request()).reply(&why_reply("r-1", vec![], Value::Null));
    });
    let mut server = fixture.server();
    server.call(1, "status", json!({}));
    assert_eq!(
        server.response(),
        ok(
            1,
            complete(failure(
                "airspace gave an answer that this server does not know. \
                 Restart or upgrade airspace."
            ))
        )
    );
    server.finish();
    daemon.join().unwrap();
}

fn waits(from: u32, to: u32) -> Vec<Value> {
    (from..to).map(|n| json!({"ts":"2000-01-01T00:00:00Z","event":"wait","id":"r-1","job":"j-1",
        "kind":"run","repo":null,"gate":null,"step":null,"shard":null,"reason":"threads","detail":format!("wait {n}"),
        "position":1,"queue_depth":1,"busy_threads":2.0,"threads":4,"mem_available":80,"mode":"desk","waited_ms":null})).collect()
}

#[test]
fn why_takes_a_handle_and_keeps_finish_and_last_twenty_across_pages() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let finish = json!({"outcome":"passed","cause":"Exited successfully","exit_code":0,"signal":null,"log":null,
        "run_dir":"/run/r-1","started_at":"2000-01-01T00:00:00Z","ended_at":"2000-01-01T00:00:01Z"});
    let daemon_finish = finish.clone();
    let daemon = thread::spawn(move || {
        Peer::expect(&listener,&json!({"type":"why_page","id":"mcp-example","limit":200}))
            .reply(&json!({"type":"why_page","id":"r-1","waits":waits(0,24),"finish":daemon_finish,"next":"24"}));
        Peer::expect(
            &listener,
            &json!({"type":"why_page","id":"mcp-example","after":"24","limit":200}),
        )
        .reply(&json!({"type":"why_page","id":"r-1","waits":waits(24,29),"next":null}));
    });
    let mut server = fixture.server();
    server.call(1, "why", json!({"id":"mcp-example"}));
    let answer = budgeted(&server.response(), 2_000);
    let kept = u32::try_from(answer["waits"].as_array().unwrap().len()).unwrap();
    assert!(kept > 0);
    let with = |from| {
        json!({"finish":finish,"waits":waits(from,29),"waits_total":29,"cut":true,
            "rest":"run `aspc why r-1 --json` in a terminal for the rest"})
    };
    assert_eq!(answer, with(29 - kept));
    assert!(with(28 - kept).to_string().chars().count() > 2_000);
    server.finish();
    daemon.join().unwrap();
}

fn why_request(id: &str) -> Value {
    json!({"type":"why_page","id":id,"limit":200})
}

fn first_page(id: &str) -> Value {
    json!({"type":"why_page","id":id,"limit":1})
}

fn state_reply(id: &str, state: &str) -> Value {
    let mut reply = why_reply(id, vec![], Value::Null);
    reply["state"] = json!(state);
    reply
}

fn finished_reply(id: &str) -> Value {
    let mut reply = why_reply(id, vec![], run_finish());
    reply["state"] = json!("finished");
    reply
}

fn why_reply(id: &str, waits: Vec<Value>, finish: Value) -> Value {
    let mut reply = json!({"type":"why_page","id":id,"next":null});
    reply["waits"] = Value::Array(waits);
    reply["finish"] = finish;
    reply
}

fn run_finish() -> Value {
    json!({"outcome":"failed","cause":"command failed","exit_code":7,"signal":null,"log":null,
        "run_dir":"/run/r-1","started_at":"2000-01-01T00:00:00Z","ended_at":"2000-01-01T00:00:01Z"})
}

fn run_result(id: &str) -> Value {
    json!({"id":id,"state":"finished","outcome":"failed","exit_code":7,"reason":"command failed",
        "started_at":"2000-01-01T00:00:00Z","ended_at":"2000-01-01T00:00:01Z"})
}

#[test]
fn result_wait_and_status_are_concurrent_and_finished_results_include_details() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let (started, waiting) = mpsc::channel();
    let daemon = thread::spawn(move || {
        let mut pending = Peer::expect(&listener, &first_page("r-1"));
        started.send(()).unwrap();
        answer_status(&listener);
        let mut finished = why_reply("r-2", vec![], run_finish());
        finished["finish"]["used"] = json!({"cpu_seconds":3.25,"cpu_peak":1.5,"cpu_limit":2.5,
            "memory_peak":2_097_152,"waited_ms":125});
        Peer::expect(&listener, &first_page("r-2")).reply(&finished);
        pending.reply(&state_reply("r-1", "queued"));
        Peer::expect(&listener, &first_page("r-1")).reply(&why_reply("r-1", vec![], run_finish()));
    });
    let mut server = fixture.server();
    server.call(1, "result", json!({"id":"r-1","wait_seconds":50}));
    waiting.recv_timeout(TIMEOUT).unwrap();
    server.call(2, "status", json!({}));
    assert_eq!(
        server.response(),
        ok(2, complete(content(status_summary())))
    );
    server.call(3, "result", json!({"id":"r-2"}));
    let mut results = [server.response(), server.response()];
    results.sort_by_key(|value| value["id"].as_u64());
    let mut measured = run_result("r-2");
    measured["used"] = json!({"cpu_seconds":3.25,"cpu_peak":1.5,"cpu_limit":2.5,
        "memory_peak":2_097_152,"waited_ms":125});
    assert_eq!(
        results,
        [
            ok(1, complete(content(run_result("r-1")))),
            ok(3, complete(content(measured)))
        ]
    );
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn result_by_a_handle_names_the_request_id() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        Peer::expect(&listener, &first_page("mcp-example")).reply(&why_reply(
            "r-1",
            vec![],
            run_finish(),
        ));
    });
    let mut server = fixture.server();
    server.call(1, "result", json!({"id":"mcp-example"}));
    assert_eq!(
        server.response(),
        ok(1, complete(content(run_result("r-1"))))
    );
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn result_timeout_is_success_and_returns_the_latest_state() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        Peer::expect(&listener, &first_page("r-1")).reply(&state_reply("r-1", "queued"));
        Peer::expect(&listener, &first_page("r-1")).reply(&state_reply("r-1", "running"));
        Peer::expect(&listener, &first_page("r-1")).disconnected();
    });
    let mut server = fixture.server();
    let start = Instant::now();
    server.call(1, "result", json!({"id":"r-1","wait_seconds":1}));
    assert_eq!(
        server.response(),
        ok(1, complete(content(json!({"id":"r-1","state":"running"}))))
    );
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert!(start.elapsed() < Duration::from_secs(2));
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn result_cancellation_drops_the_wait_and_suppresses_its_reply() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let (started, waiting) = mpsc::channel();
    let daemon = thread::spawn(move || {
        let mut peer = Peer::expect(&listener, &first_page("r-1"));
        started.send(()).unwrap();
        peer.disconnected();
        answer_status(&listener);
    });
    let mut server = fixture.server();
    server.call(1, "result", json!({"id":"r-1","wait_seconds":50}));
    waiting.recv_timeout(TIMEOUT).unwrap();
    server.send(
        &json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}),
    );
    server.call(2, "status", json!({}));
    assert_eq!(
        server.response(),
        ok(2, complete(content(status_summary())))
    );
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn eof_ends_a_pending_wait_without_sending_cancellation() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let (started, waiting) = mpsc::channel();
    let daemon = thread::spawn(move || {
        let mut peer = Peer::expect(&listener, &first_page("r-1"));
        started.send(()).unwrap();
        peer.disconnected();
        listener
    });
    let mut server = fixture.server();
    server.call(1, "result", json!({"id":"r-1","wait_seconds":50}));
    waiting.recv_timeout(TIMEOUT).unwrap();
    server.finish();
    // A connection made before the child exited stays in the backlog, so none means none was made.
    let listener = daemon.join().unwrap();
    listener.set_nonblocking(true).unwrap();
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn task_poll_recovers_after_losing_the_daemon_while_fetching_waits() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let handle = "mcp-00000000-0000-4000-8000-000000000001";
    let daemon = thread::spawn(move || {
        let queued = state_reply("r-1", "queued");
        Peer::expect(&listener, &first_page(handle)).reply(&queued);
        drop(Peer::expect(&listener, &why_request(handle)));
        Peer::expect(&listener, &first_page(handle)).reply(&queued);
        Peer::expect(&listener, &why_request(handle)).reply(&why_reply(
            "r-1",
            waits(0, 1),
            Value::Null,
        ));
    });
    let mut server = fixture.server_with(&["mcp", "--allow-submit"]);
    let poll = |id| {
        let mut request = modern(id, "tasks/get", json!({"taskId":handle}));
        request["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"] =
            json!({"extensions":{"io.modelcontextprotocol/tasks":{}}});
        request
    };
    server.send(&poll(1));
    let error = server.response();
    expect_error(&error, &json!(1), -32603);
    assert_eq!(error["error"]["message"], RETRY);
    server.send(&poll(2));
    let response = server.response();
    let task = &response["result"];
    assert_eq!(task["taskId"], handle);
    assert_eq!(task["status"], "working");
    assert_eq!(task["statusMessage"], "waiting (threads): wait 0");
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn daemon_loss_during_a_call_stays_inside_a_json_tool_error() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        Peer::expect(&listener, &first_page("r-1"));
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
fn each_id_tool_names_the_unknown_id_it_was_asked_for() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        for request in [
            why_request("r-lost"),
            first_page("r-lost"),
            first_page("mcp-lost"),
            first_page("r-lost"),
            first_page("g-lost"),
        ] {
            Peer::expect(&listener, &request)
                .reply(&json!({"type":"error","code":"unknown_id","message":"daemon detail"}));
        }
    });
    let mut server = fixture.server();
    for (name, arguments) in [
        ("why", json!({"id":"r-lost"})),
        ("result", json!({"id":"r-lost"})),
        ("result", json!({"id":"mcp-lost"})),
        ("log", json!({"id":"r-lost"})),
        ("log", json!({"id":"g-lost","step":"test"})),
    ] {
        let asked = arguments["id"].as_str().unwrap().to_owned();
        server.call(1, name, arguments);
        assert_eq!(
            server.response(),
            ok(
                1,
                complete(failure(&format!(
                    "airspace has no request {asked}; results are kept for 24 hours"
                )))
            )
        );
    }
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn log_passes_on_why_the_daemon_has_no_log_to_read() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let missing = "step test of gate g-1 has no shard 9; its shards are 1 to 3";
    let gone = "the log of g-1 is gone; its file was removed";
    let expired = "airspace does not keep the log of g-1 any more; results are kept for 24 hours";
    let cases = [
        ("unknown_shard", missing, missing),
        ("log_gone", gone, gone),
        ("unknown_id", "daemon detail", expired),
    ];
    let daemon = thread::spawn(move || {
        for (code, message, _) in cases {
            Peer::expect(&listener, &first_page("g-1")).reply(&state_reply("g-1", "finished"));
            Peer::expect(&listener, &gate_chunk_request(0, 16_384, 9))
                .reply(&json!({"type":"error","code":code,"message":message}));
        }
    });
    let mut server = fixture.server();
    for (.., answer) in cases {
        server.call(1, "log", json!({"id":"g-1","step":"test","shard":9}));
        assert_eq!(server.response(), ok(1, complete(failure(answer))));
    }
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn log_defaults_to_16384_bytes_and_asks_for_65536_at_most() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        for limit in [16_384, 65_536] {
            Peer::expect(&listener, &first_page("r-1")).reply(&finished_reply("r-1"));
            Peer::expect(&listener, &log_request("r-1", "", 0, 0, limit)).reply(&json!({
                "type":"log","id":"r-1","step":"","shard":0,"path":"/log","offset":0,
                "data":"x".repeat(limit as usize),"eof":false,"size_bytes":70_000}));
        }
    });
    let mut server = fixture.server();
    for (_, arguments) in [
        (16_384, json!({"id":"r-1","offset":0})),
        (65_536, json!({"id":"r-1","offset":0,"max_bytes":65_536})),
    ] {
        server.call(1, "log", arguments);
        let answer = budgeted(&server.response(), 4_000);
        let text = answer["text"].as_str().unwrap();
        assert!((3_700..4_000).contains(&text.len()), "{}", text.len());
        assert_eq!(text, "x".repeat(text.len()));
        assert_eq!(answer["next_offset"], text.len());
        assert_eq!(
            (&answer["cut"], &answer["complete"]),
            (&json!(true), &json!(false))
        );
    }
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn gate_log_cursor_advances_only_by_the_bytes_that_remain() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        Peer::expect(&listener, &first_page("g-1")).reply(&state_reply("g-1", "finished"));
        Peer::expect(&listener, &gate_chunk_request(4, 100, 1))
            .reply(&gate_chunk(4, "ef", 6, true, 1));
    });
    let mut server = fixture.server();
    server.call(
        1,
        "log",
        json!({"id":"g-1","step":"test","offset":4,"max_bytes":100}),
    );
    assert_eq!(
        server.response(),
        ok(
            1,
            complete(content(json!({
                "text":"ef","offset":4,"next_offset":6,"total_bytes":6,"complete":true,
                "state":"finished",
            })))
        )
    );
    server.finish();
    daemon.join().unwrap();
}

fn gate_chunk_request(offset: u64, max_bytes: u32, shard: u32) -> Value {
    log_request("g-1", "test", shard, offset, max_bytes)
}

fn log_request(id: &str, step: &str, shard: u32, offset: u64, max_bytes: u32) -> Value {
    json!({"type":"log","id":id,"step":step,"shard":shard,"offset":offset,"max_bytes":max_bytes})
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
        Peer::expect(&listener, &first_page("g-1")).reply(&state_reply("g-1", "running"));
        Peer::expect(&listener, &log_request("g-1", "", 0, 0, 16_384))
            .reply(&json!({"type":"error","code":"bad_request","message":"daemon detail"}));
        Peer::expect(&listener, &first_page("g-1")).reply(&state_reply("g-1", "running"));
        Peer::expect(&listener, &gate_chunk_request(2, 2, 3))
            .reply(&gate_chunk(2, "�c", 6, false, 3));
        Peer::expect(&listener, &first_page("mcp-gate")).reply(&state_reply("g-1", "finished"));
        Peer::expect(&listener, &gate_chunk_request(0, 2, 1))
            .reply(&gate_chunk(0, "ab", 6, false, 1));
        Peer::expect(&listener, &gate_chunk_request(4, 2, 1))
            .reply(&gate_chunk(4, "ef", 6, true, 1));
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
                "state":"running",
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
                "state":"finished",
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
        Peer::expect(&listener, &first_page("g-1")).reply(&state_reply("g-1", "running"));
        for offset in 0..64 {
            Peer::expect(&listener, &gate_chunk_request(offset, 1, 1)).reply(&gate_chunk(
                offset,
                "x",
                offset + 2,
                false,
                1,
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
                "state":"running",
            })))
        )
    );
    server.finish();
    daemon.join().unwrap();
}

#[test]
fn gate_result_needs_one_why_page_and_includes_retained_failed_shards() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        let finish = json!({"outcome":"failed","cause":"Two shards failed","exit_code":12,"signal":null,
            "log":null,"run_dir":"/run/g-1","started_at":null,"ended_at":"2000-01-01T00:00:02Z",
            "shards":[
                {"step":"test","shard":1,"outcome":"failed","cause":"exit 12","exit_code":12,
                    "signal":null,"log":null,"run_dir":"/run/g-1","started_at":null,"ended_at":null},
                {"step":"other","shard":2,"outcome":"failed","cause":"exit 9","exit_code":9,
                    "signal":null,"log":null,"run_dir":"/run/g-1","started_at":null,"ended_at":null},
            ],"more_shards":2});
        let mut first = why_reply("g-1", vec![], finish);
        first["next"] = json!("24");
        first["state"] = json!("finished");
        Peer::expect(&listener, &first_page("g-1")).reply(&first);
    });
    let mut server = fixture.server();
    let expected = json!({
        "id":"g-1","state":"finished","outcome":"failed","exit_code":12,"reason":"Two shards failed",
        "started_at":null,"ended_at":"2000-01-01T00:00:02Z",
        "failed_shards":[{"step":"test","shard":1,"exit_code":12},{"step":"other","shard":2,"exit_code":9}],
        "more_failed_shards":2,
    });
    server.call(1, "result", json!({"id":"g-1"}));
    assert_eq!(server.response(), ok(1, complete(content(expected))));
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
            let peer = Peer::expect(&listener, &first_page(&format!("r-{id}")));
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

#[test]
fn log_reads_the_tail_again_when_the_file_shrank_between_two_reads() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let daemon = thread::spawn(move || {
        Peer::expect(&listener, &first_page("g-1")).reply(&state_reply("g-1", "finished"));
        for (offset, data, size, eof) in [(0, "ab", 6, false), (4, "", 1, true), (0, "z", 1, true)]
        {
            Peer::expect(&listener, &gate_chunk_request(offset, 2, 1))
                .reply(&gate_chunk(offset, data, size, eof, 1));
        }
    });
    let mut server = fixture.server();
    server.call(
        1,
        "log",
        json!({"id":"g-1","step":"test","shard":1,"max_bytes":2}),
    );
    assert_eq!(
        server.response(),
        ok(
            1,
            complete(content(json!({
                "text":"z","offset":0,"next_offset":1,"total_bytes":1,"complete":true,
                "state":"finished",
            })))
        )
    );
    server.finish();
    daemon.join().unwrap();
}

/// A real daemon whose state folder is not the one that the MCP server is told about.
struct Real {
    fixture: Fixture,
    daemon: Child,
}

impl Drop for Real {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

impl Real {
    fn new() -> Self {
        let fixture = Fixture::new();
        let root = fixture.0.path().to_path_buf();
        fs::write(
            root.join("config/machine.toml"),
            "[enforcement]\nmode = 'advisory'\nconflicts = []\n[dashboard]\nenabled = false\n\
             [queue]\nclient_grace = '1s'\n",
        )
        .unwrap();
        fs::create_dir(root.join("owned")).unwrap();
        let binary = Path::new(env!("CARGO_BIN_EXE_aspc")).with_file_name("airspaced");
        assert!(
            binary.is_file(),
            "missing {}; run cargo build -p airspaced",
            binary.display()
        );
        let log = fs::File::create(root.join("daemon.log")).unwrap();
        let mut command = Command::new(binary);
        command
            .env_clear()
            .envs(
                fixture
                    .command(&[])
                    .get_envs()
                    .filter_map(|(name, value)| Some((name, value?))),
            )
            .env("AIRSPACE_STATE_DIR", root.join("owned"))
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&root)
            .stderr(log);
        let mut real = Self {
            daemon: command.spawn().unwrap(),
            fixture,
        };
        let started = Instant::now();
        while UnixStream::connect(root.join("sock")).is_err() {
            assert!(
                real.daemon.try_wait().unwrap().is_none() && started.elapsed() < TIMEOUT,
                "{}",
                fs::read_to_string(root.join("daemon.log")).unwrap()
            );
            thread::sleep(Duration::from_millis(10));
        }
        real
    }

    fn path(&self, name: &str) -> PathBuf {
        self.fixture.0.path().join(name)
    }

    fn aspc(&self, args: &[&str]) -> Command {
        let mut command = self.fixture.command(args);
        command
            .env("AIRSPACE_STATE_DIR", self.path("owned"))
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    fn expect(&self, args: &[&str], code: i32) {
        assert_eq!(
            self.aspc(args).status().unwrap().code(),
            Some(code),
            "{args:?}"
        );
    }
}

impl Server {
    fn read(&mut self, name: &str, arguments: Value) -> Value {
        self.call(1, name, arguments);
        let mut response = self.response();
        assert_eq!(response["result"]["isError"], false, "{response}");
        response["result"]["structuredContent"].take()
    }

    fn read_until(
        &mut self,
        name: &str,
        arguments: &Value,
        done: impl Fn(&Value) -> bool,
    ) -> Value {
        let start = Instant::now();
        loop {
            let answer = self.read(name, arguments.clone());
            if done(&answer) {
                return answer;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "{answer}");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn a_running_runs_output_comes_from_the_daemon_and_not_from_the_clients_state_folder() {
    let real = Real::new();
    let mut run = real
        .aspc(&[
            "run",
            "--id",
            "r-live",
            "--",
            "sh",
            "-c",
            r"printf 'ab\377'; read line; printf cd",
        ])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut server = real.fixture.server();
    let chunk = |text: &str, offset: u32, next: u32, state: &str| {
        json!({"text":text,"offset":offset,"next_offset":next,"total_bytes":next,
            "complete":state == "finished","state":state})
    };

    server.read_until("status", &json!({}), |status| {
        status["running"] != json!([])
    });
    let first = server.read_until("log", &json!({"id":"r-live"}), |log| log["text"] != "");
    assert_eq!(first, chunk("ab\u{fffd}", 0, 3, "running"));

    let job = server.read("status", json!({}))["running"][0]["job"].take();
    let foreign = real.path("state/runs/r-live");
    fs::create_dir_all(&foreign).unwrap();
    let foreign = foreign.join(format!("{}.log", job.as_str().unwrap()));
    fs::write(foreign, "output of another job").unwrap();
    assert_eq!(server.read("log", json!({"id":"r-live"})), first);
    assert_eq!(
        server.read("log", json!({"id":"r-live","offset":3})),
        chunk("", 3, 3, "running")
    );
    assert_eq!(
        server.read("result", json!({"id":"r-live"}))["state"],
        "running"
    );

    drop(run.stdin.take());
    assert_eq!(run.wait().unwrap().code(), Some(0));
    let ended = server.read("result", json!({"id":"r-live","wait_seconds":20}));
    assert_eq!(ended["outcome"], "passed");
    assert_eq!(
        server.read("log", json!({"id":"r-live","offset":3})),
        chunk("cd", 3, 5, "finished")
    );
    assert_eq!(
        server.read("log", json!({"id":"r-live","max_bytes":1})),
        chunk("d", 4, 5, "finished")
    );

    fs::remove_dir_all(real.path("owned/runs/r-live")).unwrap();
    server.call(9, "log", json!({"id":"r-live"}));
    assert_eq!(
        server.response(),
        ok(
            9,
            complete(failure("the log of r-live is gone; its file was removed"))
        )
    );
    server.finish();
}

#[test]
fn a_run_that_never_started_has_an_empty_log_while_it_waits_and_after_its_cancellation() {
    let real = Real::new();
    real.expect(&["hold", "starts", "--for", "10m"], 0);
    let mut run = real
        .aspc(&["run", "--id", "r-wait", "--", "true"])
        .spawn()
        .unwrap();
    let mut server = real.fixture.server();
    server.read_until("queue", &json!({}), |queue| queue["rows"] != json!([]));
    let empty = |state: &str| {
        json!({"text":"","offset":7,"next_offset":7,"total_bytes":0,
            "complete":state == "finished","state":state})
    };

    assert_eq!(
        server.read("result", json!({"id":"r-wait"})),
        json!({"id":"r-wait","state":"queued"})
    );
    assert_eq!(
        server.read("log", json!({"id":"r-wait","offset":7})),
        empty("queued")
    );

    real.expect(&["cancel", "r-wait"], 0);
    run.wait().unwrap();
    let ended = server.read("result", json!({"id":"r-wait","wait_seconds":20}));
    assert_eq!(ended["outcome"], "cancelled");
    assert_eq!(
        server.read("log", json!({"id":"r-wait","offset":7})),
        empty("finished")
    );
    server.finish();
}

#[test]
fn reading_a_ready_fail_fast_run_reports_ready_and_does_not_start_it() {
    let real = Real::new();
    real.expect(&["hold", "starts", "--for", "10m"], 0);
    real.expect(
        &[
            "run",
            "--fail-fast",
            "--id",
            "r-ready",
            "--",
            "touch",
            "started",
        ],
        75,
    );
    real.expect(&["release", "starts"], 0);
    let mut server = real.fixture.server();
    let ready = json!({"id":"r-ready","state":"ready"});
    server.read_until("result", &json!({"id":"r-ready"}), |result| {
        *result == ready
    });

    let log = server.read("log", json!({"id":"r-ready"}));
    assert_eq!((&log["text"], &log["state"]), (&json!(""), &json!("ready")));

    // An attached client would have started it well within this wait.
    assert_eq!(
        server.read("result", json!({"id":"r-ready","wait_seconds":2})),
        ready
    );
    assert!(!real.path("started").exists());
    real.expect(&["attach", "r-ready"], 0);
    assert!(real.path("started").exists());
    server.finish();
}

#[test]
fn a_gates_log_defaults_to_its_first_shard_and_names_the_shards_it_has() {
    let real = Real::new();
    fs::write(
        real.path("airspace.toml"),
        "version = 1\n[steps.unit]\nrun = 'printf %s {units}'\nunits = ['*.case']\nshards = 1\n\
         [gates]\ndefault = ['unit']\n",
    )
    .unwrap();
    fs::write(real.path("one.case"), "").unwrap();
    let gate = real
        .aspc(&["gate", "--repo", ".", "--guard", "off", "--json"])
        .stdout(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(gate.status.code(), Some(0), "{gate:?}");
    let events = String::from_utf8(gate.stdout).unwrap();
    let result: Value = serde_json::from_str(events.lines().last().unwrap()).unwrap();
    let id = result["id"].as_str().unwrap();
    let mut server = real.fixture.server();

    let log = server.read("log", json!({"id":id,"step":"unit"}));
    assert_eq!(log["text"], "one.case");
    assert_eq!(
        server.read("log", json!({"id":id,"step":"unit","shard":1})),
        log
    );
    assert_eq!(
        (&log["next_offset"], &log["complete"]),
        (&json!(8), &json!(true))
    );
    for (arguments, message) in [
        (
            json!({"id":id,"step":"unit","shard":2}),
            format!("step unit of gate {id} has no shard 2; its shards are 1 to 1"),
        ),
        (
            json!({"id":id,"step":"lint","shard":1}),
            format!("gate {id} has no step lint"),
        ),
    ] {
        server.call(2, "log", arguments);
        assert_eq!(server.response(), ok(2, complete(failure(&message))));
    }
    server.call(3, "log", json!({"id":id}));
    expect_error(&server.response(), &json!(3), -32602);
    server.finish();
}

#[test]
fn reading_a_queued_fail_fast_run_by_its_handle_does_not_cancel_it() {
    let real = Real::new();
    real.expect(&["hold", "starts", "--for", "10m"], 0);
    real.expect(
        &[
            "run",
            "--fail-fast",
            "--submission-token",
            "mcp-held",
            "--id",
            "r-held",
            "--",
            "true",
        ],
        75,
    );
    let recorded = || {
        let ledger = fs::read_to_string(real.path("owned/ledger.jsonl")).unwrap();
        let lines = ledger.lines().filter(|line| line.contains("r-held"));
        lines.map(str::to_owned).collect::<Vec<_>>()
    };
    let before = recorded();
    let mut server = real.fixture.server();
    let queued = json!({"id":"r-held","state":"queued"});

    assert_eq!(server.read("result", json!({"id":"mcp-held"})), queued);
    assert_eq!(
        server.read("log", json!({"id":"mcp-held"}))["state"],
        "queued"
    );
    assert_eq!(
        server.read("why", json!({"id":"mcp-held"}))["finish"],
        Value::Null
    );

    // The daemon gives an absent client one second here.
    let waited = server.read("result", json!({"id":"mcp-held","wait_seconds":3}));
    assert_eq!(waited, queued);
    assert_eq!(recorded(), before);

    server.call(2, "result", json!({"id":"mcp-none"}));
    assert_eq!(
        server.response(),
        ok(
            2,
            complete(failure(
                "airspace has no request mcp-none; results are kept for 24 hours"
            ))
        )
    );
    server.finish();
}

#[test]
fn an_id_over_1024_characters_is_refused_before_the_daemon_is_asked() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let longest = "é".repeat(1024);
    let request = first_page(&longest);
    let daemon = thread::spawn(move || {
        Peer::expect(&listener, &request).reply(&state_reply("r-1", "queued"));
        listener
    });
    let mut server = fixture.server();
    assert_eq!(
        server.read("result", json!({"id":longest}))["state"],
        "queued"
    );
    for tool in ["why", "result", "log"] {
        for length in [1025, 512 * 1024] {
            server.call(2, tool, json!({"id":"x".repeat(length)}));
            expect_error(&server.response(), &json!(2), -32602);
        }
    }
    server.finish();
    assert_no_connection(&daemon.join().unwrap());
}

/// The answer of a tool call, whose text is at most `budget` characters.
fn budgeted(response: &Value, budget: usize) -> Value {
    assert_eq!(response["result"]["isError"], false, "{response}");
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.chars().count() <= budget, "{}", text.chars().count());
    let answer: Value = serde_json::from_str(text).unwrap();
    assert_eq!(answer, response["result"]["structuredContent"]);
    answer
}

fn profiles_reply() -> Value {
    json!({"type":"profiles","default":"desk",
        "active":{"name":"desk","source":"default","until":null,"set_at":null},
        "profiles":[{"name":"desk","builtin":true,"keep_cpus":"1","max_threads":7,
            "cpu":7.0,"memory_bytes":90,"keep_free_cpu":1,"built_in":true,"enforced":true,
            "margin_bytes":10,"new_work":"start","priority":{}}]})
}

fn answer_status(listener: &UnixListener) {
    Peer::expect(listener, &status_request()).reply(&status_reply());
    Peer::expect(listener, &json!({"type":"profile_list"})).reply(&profiles_reply());
}

fn status_summary() -> Value {
    json!({
        "profile":{"name":"desk","source":"default","until":null,
            "limits":{"keep_cpus":"1","max_threads":7,"margin_bytes":10,"new_work":"start",
                "cpu":7.0,"memory_bytes":90,"keep_free_cpu":1,"built_in":true,"enforced":true}},
        "cpu":{"total":8,"free":6,"in_use":1.0},
        "memory_bytes":{"total":100,"free":80,"in_use":20},
        "counts":{"running":0,"waiting":0,"gates":0},
        "wait_reasons":[],"running":[],"waiting":[],
    })
}

fn running_row(n: u32, label: &Value, argv: &str) -> Value {
    json!({"id":format!("r-{n:04}"),"job":format!("j-{n:04}"),"kind":"run","repo":null,
        "gate":null,"step":null,"shard":null,"of":null,"threads":2,
        "started_at":"2000-01-01T00:00:00Z","mem_current":1,"label":label,"argv":[argv]})
}

fn queued_row(n: u32, reason: &str) -> Value {
    json!({"position":n,"id":format!("r-{n:04}"),"job":format!("j-{n:04}"),"kind":"run",
        "repo":null,"gate":null,"step":null,"shard":null,"since":"2000-01-01T00:00:00Z",
        "reason":reason,"detail":format!("waits for {reason}"),
        "need":{"kind":"threads","name":null,"need":4,"free":0,"total":8,"holder":null,
            "eta_ms":null}})
}

fn gate_row(n: u32) -> Value {
    json!({"id":format!("g-{n:04}"),"repo":"/repos/a","gate":"default","label":null,
        "client":null,"state":"running","submitted_at":"2000-01-01T00:00:00Z","started_at":null,
        "threads":4,"limit":null,"mem_current":0,"steps":[{"step":"test","state":"running",
            "threads_max":4,"shards":[{"shard":1,"state":"running","progress":null}]}]})
}

fn serial_row(n: u32, proposals: usize) -> Value {
    let proposal = json!({"step":"test","unit":"a.case","gate":"g-1",
        "observed_at":"2000-01-01T00:00:00Z","failed_in_parallel":true,"passed_alone":true});
    json!({"repo":format!("/repos/{n:03}"),"entries":3,"proposals":vec![proposal; proposals]})
}

/// Gives each connection's request to `reply` until told to stop.
fn serve_until(listener: &UnixListener, stop: &Receiver<()>, reply: impl Fn(&Value) -> Value) {
    let start = Instant::now();
    while stop.try_recv() == Err(mpsc::TryRecvError::Empty) {
        assert!(start.elapsed() < Duration::from_secs(60));
        let mut poll_fds = [PollFd::new(listener, PollFlags::IN)];
        let pause = Timespec {
            tv_sec: 0,
            tv_nsec: 20_000_000,
        };
        if poll(&mut poll_fds, Some(&pause)).unwrap() == 0 {
            continue;
        }
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut peer = Peer(BufReader::new(stream));
        peer.request(&hello_request());
        peer.reply(&hello_reply());
        let mut line = String::new();
        peer.0.read_line(&mut line).unwrap();
        peer.reply(&reply(&serde_json::from_str(&line).unwrap()));
    }
}

/// Runs `test` against a daemon that answers every request with `reply`.
fn with_daemon(reply: impl Fn(&Value) -> Value + Send + 'static, test: impl FnOnce(&mut Server)) {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let (stop, stopped) = mpsc::channel();
    let daemon = thread::spawn(move || serve_until(&listener, &stopped, reply));
    let mut server = fixture.server();
    test(&mut server);
    server.finish();
    stop.send(()).unwrap();
    daemon.join().unwrap();
}

#[test]
fn a_submitting_server_advertises_tasks_on_the_current_specification_only() {
    let fixture = Fixture::new();
    let mut server = fixture.server_with(&["mcp", "--allow-submit"]);
    server.send(&modern(1, "server/discover", json!({})));
    assert_eq!(
        server.response()["result"]["capabilities"],
        json!({"tools":{},"extensions":{"io.modelcontextprotocol/tasks":{}}})
    );
    server.send(&standard(
        2,
        "initialize",
        json!({"protocolVersion":VERSIONS[1],"capabilities":{}}),
    ));
    assert_eq!(
        server.response()["result"]["capabilities"],
        json!({"tools":{}})
    );
    server.finish();
}

#[test]
fn definitions_and_instructions_with_submitting_on_fit_their_budget() {
    let fixture = Fixture::new();
    let mut server = fixture.server_with(&["mcp", "--allow-submit"]);
    server.send(&modern(1, "server/discover", json!({})));
    let discovered = server.response();
    let instructions = discovered["result"]["instructions"].as_str().unwrap();
    server.send(&modern(2, "tools/list", json!({})));
    let tools = server.response()["result"]["tools"].take();
    assert_eq!(tools.as_array().unwrap().len(), 8);
    for name in ["run", "gate"] {
        let tool = tools
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap();
        let properties = &tool["inputSchema"]["properties"];
        assert_eq!(properties["cpus"]["type"], "number", "{name}");
        assert_eq!(properties["memory"]["type"], "string", "{name}");
        assert!(properties.get("mem").is_none(), "{name}");
        assert!(
            !tool["inputSchema"]["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|field| field == "cpus" || field == "memory"),
            "{name}"
        );
    }
    let length = instructions.chars().count() + tools.to_string().chars().count();
    assert!(length <= 4_000, "{length}");
    server.finish();
}

#[test]
fn status_shows_the_active_limits_and_names_the_waiting_jobs() {
    let mut status = status_reply();
    status["profile"] = json!({"name":"gaming","source":"set","until":"2000-01-01T00:15:00Z"});
    status["facts"]["profile"] = json!({"name":"gaming","builtin":true,"keep_cpus":"2",
        "max_threads":4,"cpu":4.5,"memory_bytes":80,"keep_free_cpu":2,"built_in":true,
        "enforced":true,"margin_bytes":20,"new_work":"start","priority":{}});
    let mut labeled = queued_row(1, "profile");
    labeled["need"]["kind"] = json!("profile");
    let mut command = queued_row(2, "memory");
    command["need"]["kind"] = json!("memory");
    status["queued"] = json!([labeled, command, queued_row(3, "threads")]);
    status["facts"]["totals"]["queued"] = json!(3);
    status["facts"]["queued_jobs"] = json!({
        "j-0001":{"label":"unit tests","argv":["true"],"threads":5},
        "j-0002":{"argv":["cargo","test"],"threads":2}
    });
    with_daemon(
        move |request| {
            assert_eq!(*request, status_request());
            status.clone()
        },
        |server| {
            server.call(1, "status", json!({}));
            let mut expected = status_summary();
            expected["profile"] = json!({"name":"gaming","source":"set","until":"2000-01-01T00:15:00Z",
                "limits":{"keep_cpus":"2","max_threads":4,"cpu":4.5,"memory_bytes":80,
                    "keep_free_cpu":2,"built_in":true,"enforced":true,"margin_bytes":20,"new_work":"start"}});
            expected["counts"]["waiting"] = json!(3);
            expected["wait_reasons"] = json!([{"reason":"memory","count":1},
                {"reason":"profile","count":1},{"reason":"threads","count":1}]);
            expected["waiting"] = json!([
                {"id":"r-0001","job":"j-0001","label":"unit tests","threads":5,"reason":"profile"},
                {"id":"r-0002","job":"j-0002","label":"cargo test","threads":2,"reason":"memory"},
                {"id":"r-0003","job":"j-0003","threads":4,"reason":"threads"}
            ]);
            assert_eq!(budgeted(&server.response(), 2_000), expected);
        },
    );
}

#[test]
fn status_of_a_huge_scheduler_is_a_summary_within_the_budget() {
    let queued: Vec<_> = (1..=1_000)
        .map(|n| {
            let reason = match n {
                ..=600 => "threads",
                601..=900 => "memory",
                901..=990 => "hold",
                _ => "profile",
            };
            queued_row(n, reason)
        })
        .collect();
    let mut status = status_reply();
    status["running"] = (1..=20)
        .map(|n| running_row(n, &Value::Null, &"é".repeat(300)))
        .collect();
    status["queued"] = json!(queued[..20]);
    status["gates"] = (1..=20).map(gate_row).collect();
    status["serial"] = (1..=20).map(|n| serial_row(n, 200)).collect();
    status["facts"]["totals"] = json!({"running":30,"queued":1000,"gates":40,"serial":100});
    let reply = move |request: &Value| {
        if *request == status_request() {
            return status.clone();
        }
        if *request == json!({"type":"profile_list"}) {
            return profiles_reply();
        }
        let from = request["after"].as_str().map_or(0, |after| {
            after.strip_prefix("j-").unwrap().parse::<usize>().unwrap()
        });
        let mut asked = json!({"type":"status_page","section":"queued","limit":200});
        if from > 0 {
            asked["after"] = json!(format!("j-{from:04}"));
        }
        assert_eq!(*request, asked);
        let to = (from + 200).min(queued.len());
        let next = (to < queued.len()).then(|| format!("j-{to:04}"));
        json!({"type":"status_page","section":"queued","rows":queued[from..to],"next":next})
    };
    with_daemon(reply, |server| {
        server.call(1, "status", json!({}));
        let mut expected = status_summary();
        expected["counts"] = json!({"running":30,"waiting":1000,"gates":40});
        expected["wait_reasons"] = json!([{"reason":"threads","count":600},
            {"reason":"memory","count":300},{"reason":"hold","count":90}]);
        expected["running"] = (1..=5)
            .map(|n| {
                json!({"id":format!("r-{n:04}"),"job":format!("j-{n:04}"),
                    "label":format!("{}…", "é".repeat(59)),"threads":2})
            })
            .collect();
        expected["waiting"] = (1..=5)
            .map(|n| {
                json!({"id":format!("r-{n:04}"),"job":format!("j-{n:04}"),"threads":4,
                    "reason":"threads"})
            })
            .collect();
        expected["cut"] = json!(true);
        expected["rest"] = json!("call status with section running, waiting, gates or serial");
        assert_eq!(budgeted(&server.response(), 2_000), expected);
    });
}

/// Follows `next` from the first page to the last against a daemon that pages `rows`.
fn walk_section(
    section: &'static str,
    wire: &'static str,
    cursor: &'static str,
    rows: Vec<Value>,
    first: &[Value],
) {
    let all: Vec<_> = rows.iter().map(|row| row[cursor].clone()).collect();
    let reply = move |request: &Value| {
        let from = request["after"].as_str().map_or(0, |after| {
            1 + rows.iter().position(|row| row[cursor] == after).unwrap()
        });
        let mut asked = json!({"type":"status_page","section":wire,"limit":50});
        if from > 0 {
            asked["after"] = rows[from - 1][cursor].clone();
        }
        assert_eq!(*request, asked);
        let to = (from + 50).min(rows.len());
        let next = (to < rows.len()).then(|| rows[to - 1][cursor].clone());
        json!({"type":"status_page","section":wire,"rows":rows[from..to],"next":next})
    };
    with_daemon(reply, |server| {
        let mut arguments = json!({"section":section});
        let mut seen = Vec::new();
        let mut cuts = 0;
        loop {
            server.call(1, "status", arguments.clone());
            let answer = budgeted(&server.response(), 2_000);
            let page = answer["rows"].as_array().unwrap();
            if seen.is_empty() {
                assert_eq!(page[..first.len()], first[..], "{section}");
            }
            seen.extend(page.iter().map(|row| row[cursor].clone()));
            if answer["cut"] == true {
                cuts += 1;
                assert_eq!(
                    answer["rest"], "call status again with this section and after set to next",
                    "{section}"
                );
                assert_eq!(answer["next"], page.last().unwrap()[cursor]);
            }
            assert!(seen.len() <= all.len(), "{section}: a row came twice");
            let Some(next) = answer.get("next") else {
                break;
            };
            arguments["after"] = next.clone();
        }
        assert_eq!(seen, all, "{section}");
        assert!(cuts > 0, "{section}");
    });
}

#[test]
fn every_status_section_lists_each_row_once_across_its_pages() {
    let mut running: Vec<_> = (1..=60)
        .map(|n| running_row(n, &Value::Null, "sleep 1"))
        .collect();
    running[1] = running_row(2, &json!("nightly"), "sleep 1");
    let mut waiting: Vec<_> = (1..=120).map(|n| queued_row(n, "threads")).collect();
    for (name, value) in [("gate", "default"), ("step", "test")] {
        waiting[1][name] = json!(value);
    }
    waiting[1]["shard"] = json!(2);
    let gates: Vec<_> = (1..=40).map(gate_row).collect();
    let serial: Vec<_> = (1..=100).map(|n| serial_row(n, 20)).collect();
    let row = |n: u32| json!({"id":format!("r-{n:04}"),"job":format!("j-{n:04}")});
    let merged = |n: u32, more: Value| {
        let mut row = row(n);
        row.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        row
    };
    for (section, wire, cursor, rows, first) in [
        (
            "running",
            "running",
            "job",
            running,
            vec![
                merged(1, json!({"label":"sleep 1","threads":2})),
                merged(2, json!({"label":"nightly","threads":2})),
            ],
        ),
        (
            "waiting",
            "queued",
            "job",
            waiting,
            vec![
                merged(1, json!({"threads":4,"reason":"threads"})),
                merged(
                    2,
                    json!({"label":"default test 2","threads":4,"reason":"threads"}),
                ),
            ],
        ),
        (
            "gates",
            "gates",
            "id",
            gates,
            vec![
                json!({"id":"g-0001","repo":"/repos/a","gate":"default","state":"running",
                "threads":4,"submitted_at":"2000-01-01T00:00:00Z"}),
            ],
        ),
        (
            "serial",
            "serial",
            "repo",
            serial,
            vec![json!({"repo":"/repos/001","entries":3,"proposals":20})],
        ),
    ] {
        walk_section(section, wire, cursor, rows, &first);
    }
}

#[test]
fn a_section_that_does_not_exist_is_refused_with_the_four_that_do() {
    let fixture = Fixture::new();
    let listener = fixture.daemon();
    let mut server = fixture.server();
    for (arguments, message) in [
        (
            json!({"section":"queued"}),
            "there is no such section; the sections are running, waiting, gates and serial",
        ),
        (
            json!({"section":"x".repeat(5_000)}),
            "there is no such section; the sections are running, waiting, gates and serial",
        ),
        (
            json!({"after":"j-1"}),
            "after needs a section: running, waiting, gates or serial",
        ),
    ] {
        server.call(1, "status", arguments);
        assert_eq!(
            server.response(),
            json!({"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":message}})
        );
    }
    server.finish();
    assert_no_connection(&listener);
}

#[test]
fn a_queue_page_is_cut_at_a_whole_row_and_an_oversize_value_is_left_out_whole() {
    let rows: Vec<_> = (1..=50).map(|n| queued_row(n, "threads")).collect();
    let mut long = queued_row(1, "threads");
    long["detail"] = json!("é".repeat(3_000));
    let (all, one) = (rows.clone(), long.clone());
    let reply = move |request: &Value| {
        let rows = if request["limit"] == 1 {
            vec![one.clone()]
        } else {
            all.clone()
        };
        json!({"type":"status_page","section":"queued","rows":rows,"next":null})
    };
    let rest = "call queue again with after set to next";
    with_daemon(reply, |server| {
        server.call(1, "queue", json!({}));
        let answer = budgeted(&server.response(), 2_000);
        let kept = answer["rows"].as_array().unwrap().len();
        assert!(kept > 1);
        let page = |kept: usize| {
            json!({"type":"status_page","section":"queued","rows":rows[..kept],
                "next":rows[kept - 1]["job"],"cut":true,"rest":rest})
        };
        assert_eq!(answer, page(kept));
        assert!(page(kept + 1).to_string().chars().count() > 2_000);

        server.call(1, "queue", json!({"limit":1}));
        long["detail"] = json!("(left out: too long)");
        assert_eq!(
            budgeted(&server.response(), 2_000),
            json!({"type":"status_page","section":"queued","rows":[long],"next":null,
                "cut":true,"rest":rest})
        );
    });
}

#[test]
fn a_result_with_more_failed_shards_than_fit_counts_the_ones_left_out() {
    let step = "s".repeat(120);
    let shard = |n: u32| {
        json!({"step":step,"shard":n,"outcome":"failed","cause":"exit 1","exit_code":1,
            "signal":null,"log":null,"run_dir":"/run/g-1","started_at":null,"ended_at":null})
    };
    let mut finish = run_finish();
    finish["shards"] = (1..=20).map(shard).collect();
    finish["more_shards"] = json!(2);
    let reply = why_reply("g-1", vec![], finish);
    with_daemon(
        move |_| reply.clone(),
        |server| {
            server.call(1, "result", json!({"id":"g-1"}));
            let answer = budgeted(&server.response(), 2_000);
            let kept = answer["failed_shards"].as_array().unwrap().len();
            assert!(kept > 1);
            let mut expected = run_result("g-1");
            expected["failed_shards"] = (1..=kept)
                .map(|n| json!({"step":step,"shard":n,"exit_code":1}))
                .collect();
            expected["more_failed_shards"] = json!(22 - kept);
            expected["cut"] = json!(true);
            expected["rest"] = json!("run `aspc why g-1 --json` in a terminal for the rest");
            assert_eq!(answer, expected);
        },
    );
}

#[test]
fn a_refusal_longer_than_a_reply_is_cut_at_a_character() {
    let message = "é".repeat(5_000);
    let reply = json!({"type":"error","code":"bad_request","message":message});
    with_daemon(
        move |_| reply.clone(),
        |server| {
            server.call(1, "queue", json!({}));
            assert_eq!(
                server.response(),
                ok(1, complete(failure(&"é".repeat(2_000))))
            );
        },
    );
}

/// Serves `bytes` as the log of the finished run r-1, as the daemon reads it.
fn log_daemon(bytes: Vec<u8>) -> impl Fn(&Value) -> Value + Send + 'static {
    move |request: &Value| {
        if *request == first_page("r-1") {
            return finished_reply("r-1");
        }
        let offset = usize::try_from(request["offset"].as_u64().unwrap()).unwrap();
        let max = usize::try_from(request["max_bytes"].as_u64().unwrap()).unwrap();
        let to = (offset + max).min(bytes.len());
        assert_eq!(
            *request,
            log_request("r-1", "", 0, offset as u64, u32::try_from(max).unwrap())
        );
        json!({"type":"log","id":"r-1","step":"","shard":0,"path":"/log","offset":offset,
            "data":String::from_utf8_lossy(&bytes[offset..to]),"eof":to == bytes.len(),
            "size_bytes":bytes.len()})
    }
}

#[test]
fn a_cut_log_ends_at_whole_lines_and_gives_offsets_in_bytes_of_the_file() {
    // Multi-byte characters and an escape that JSON writes as six, then bytes that are not UTF-8.
    let readable = format!("\u{1b}{}\n", "é".repeat(40)).into_bytes();
    let mut binary = vec![0xff; 40];
    binary.push(b'\n');
    for line in [readable, binary] {
        let bytes = line.repeat(300);
        let shown = String::from_utf8_lossy(&line).into_owned();
        let total = bytes.len();
        let window = bytes[total.saturating_sub(16_384)..]
            .split(|byte| *byte == b'\n')
            .count()
            - 1;
        let line_bytes = line.len();
        with_daemon(log_daemon(bytes), |server| {
            server.call(1, "log", json!({"id":"r-1"}));
            let answer = budgeted(&server.response(), 4_000);
            let text = answer["text"].as_str().unwrap();
            let lines = text.matches('\n').count();
            assert_eq!(text, shown.repeat(lines));
            // One more line would not fit.
            let spare = 4_000 - answer.to_string().chars().count();
            assert!(
                spare < json!(shown).to_string().chars().count() + 30,
                "{spare}"
            );
            assert_eq!(
                answer,
                json!({"text":text,"offset":total - lines * line_bytes,"next_offset":total,
                    "total_bytes":total,"complete":true,"state":"finished","cut":true,
                    "earlier_lines_left_out":window - lines,
                    "rest":"for earlier lines call log with offset 0, then follow next_offset"})
            );

            server.call(2, "log", json!({"id":"r-1","offset":0}));
            let answer = budgeted(&server.response(), 4_000);
            let text = answer["text"].as_str().unwrap();
            let lines = text.matches('\n').count();
            assert!(lines > 1);
            assert_eq!(
                answer,
                json!({"text":shown.repeat(lines),"offset":0,"next_offset":lines * line_bytes,
                    "total_bytes":total,"complete":false,"state":"finished","cut":true,
                    "rest":"call log again with offset set to next_offset"})
            );
        });
    }
}

#[test]
fn a_tail_that_is_one_long_line_is_cut_between_characters() {
    let bytes = "é".repeat(10_000).into_bytes();
    with_daemon(log_daemon(bytes), |server| {
        server.call(1, "log", json!({"id":"r-1"}));
        let answer = budgeted(&server.response(), 4_000);
        let text = answer["text"].as_str().unwrap();
        let kept = text.chars().count();
        assert!((3_700..4_000).contains(&kept), "{kept}");
        assert_eq!(text, "é".repeat(kept));
        assert_eq!(
            (&answer["offset"], &answer["next_offset"]),
            (&json!(20_000 - 2 * kept), &json!(20_000))
        );
        assert_eq!(answer["earlier_lines_left_out"], 0);
    });
}
