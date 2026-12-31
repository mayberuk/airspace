mod support;

use std::fs;
use std::io::{self, BufRead, BufReader, PipeReader, Read, Write};
use std::net::SocketAddr;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use airspace_decl::GoLister;
use airspace_engine::{Engine, EngineDeps};
use airspace_host::Clock;
use airspace_host::fake::{FakeClock, FakeHost, FakePorts, FakeSpawner};
use airspace_model::{CounterIds, CpuList, HostFacts, HostSnapshot, MachineConfig, PressureSample};
use airspace_proto::{Message, Request, Response};
use airspace_server::{Caller, EngineHandle, Running, ServeError, ServerConfig, start};
use airspace_web::{Backend, WebConfig, serve};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde_json::{Value, json};
use support::{HttpResponse, connect, exchange, post};

const GIB: u64 = 1 << 30;
const EPOCH: &str = "2026-12-11T00:00:00Z";
const MACHINE: &str = "\
[memory]
sample_interval = '20ms'
idle_sample_interval = '20ms'
[enforcement]
conflicts = []
[profiles.gaming]
max_threads = 4
";

struct NoGo;

impl GoLister for NoGo {
    fn list(
        &self,
        _dir: &Path,
        pattern: &str,
        _env: &std::collections::BTreeMap<String, String>,
    ) -> io::Result<Vec<PathBuf>> {
        Err(io::Error::other(format!(
            "unexpected go list for {pattern}"
        )))
    }
}

struct Daemon {
    dir: tempfile::TempDir,
    config: PathBuf,
    running: Running,
    web: SocketAddr,
}

impl Daemon {
    fn start() -> Self {
        Self::with_clock(Arc::new(fake_clock()))
    }

    fn with_clock(clock: Arc<dyn Clock>) -> Self {
        Self::with_machine(clock, MACHINE)
    }

    fn with_machine(clock: Arc<dyn Clock>, machine_toml: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let config = dir.path().join("machine.toml");
        fs::write(&config, machine_toml).unwrap();
        let facts = HostFacts {
            name: "fake".into(),
            threads: 8,
            mem_total: 16 * GIB,
            l3_cpu0: CpuList::parse("0-7").unwrap(),
        };
        let machine =
            MachineConfig::resolve_with_state_dir(Some(machine_toml), &facts, &state).unwrap();
        let host = Arc::new(FakeHost::new(
            facts,
            HostSnapshot {
                sampled_at: EPOCH.parse().unwrap(),
                cpu_busy: (0..8).map(|cpu| (cpu, 0.0)).collect(),
                mem_available: 16 * GIB,
                mem_total: 16 * GIB,
                psi_cpu: PressureSample::default(),
                psi_memory: PressureSample::default(),
            },
        ));
        let server = ServerConfig::new(dir.path().join("run/aspc.sock"), &machine, &state);
        let dashboard = machine.dashboard.clone();
        let engine = Engine::open(EngineDeps {
            temp_root: state.parent().unwrap().to_path_buf(),
            state_dir: state,
            config_path: config.clone(),
            config: machine,
            clock,
            host,
            cgroups: None,
            spawner: Arc::new(FakeSpawner::new()),
            ports: Arc::new(FakePorts::new()),
            ids: Arc::new(CounterIds::default()),
            go: Arc::new(NoGo),
            in_process: false,
            zone: TimeZone::UTC,
        })
        .unwrap();
        let running = start(server, engine).unwrap();
        let web = serve(
            WebConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                lan: None,
                session_absolute_timeout: dashboard.session_absolute_timeout,
                session_idle_timeout: dashboard.session_idle_timeout,
                config_path: config.clone(),
                hosts: dashboard.hosts.clone(),
                zone: TimeZone::UTC,
            },
            running.handle.clone(),
        )
        .unwrap();
        Self {
            dir,
            config,
            running,
            web: web.bound[0],
        }
    }

    fn local(&self, request: Request) -> Response {
        let events = self
            .running
            .handle
            .dispatch(Caller::Local, Message::Request(request))
            .unwrap();
        match events.recv_timeout(Duration::from_secs(5)).unwrap() {
            Message::Response(response) => response,
            Message::Request(request) => panic!("expected a response, got {request:?}"),
        }
    }

    fn mint(&self) -> String {
        match self.local(Request::DashboardToken { rotate: false }) {
            Response::Token { token } => token,
            other => panic!("expected a token, got {other:?}"),
        }
    }

    fn queued_gate(&self) -> String {
        self.local(Request::HoldStarts {
            for_ms: None,
            until: None,
        });
        fs::write(
            self.dir.path().join("airspace.toml"),
            "version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n",
        )
        .unwrap();
        let repo = self.dir.path().to_str().unwrap();
        let Message::Request(request) = serde_json::from_value(json!({
            "type": "submit_gate", "repo": repo, "gate": "default", "steps": [], "base": null,
            "env": {}, "fallback_argv": null, "fail_fast": false, "deadline_ms": null,
            "guard": "off", "label": "history read", "client": "test",
        }))
        .unwrap() else {
            panic!("expected a gate request");
        };
        let Response::Accepted { id, .. } = self.local(request) else {
            panic!("expected a queued gate");
        };
        id
    }

    fn starts_held(&self) -> bool {
        match self.local(Request::Status {}) {
            Response::Status(status) => status.holds.starts.is_some(),
            other => panic!("expected status, got {other:?}"),
        }
    }

    fn write(&self, op: &str, token: Option<&str>, body: &str) -> HttpResponse {
        let authorization = token.map(|token| format!("Bearer {token}"));
        let mut headers = vec![("Content-Type", "application/json")];
        headers.extend(
            authorization
                .as_deref()
                .map(|value| ("Authorization", value)),
        );
        let response = post(self.web, &format!("/api/{op}"), &headers, body.as_bytes());
        if let Some(token) = token {
            assert!(!response.text().contains(token), "{}", response.text());
        }
        response
    }
}

fn fake_clock() -> FakeClock {
    FakeClock::new(SystemTime::try_from(EPOCH.parse::<Timestamp>().unwrap()).unwrap())
}

fn body(response: &HttpResponse) -> Value {
    serde_json::from_slice(&response.body).unwrap()
}

#[test]
fn hold_starts_over_http_obeys_the_servers_token_rule() {
    let daemon = Daemon::start();
    let token = daemon.mint();

    let missing = daemon.write("hold_starts", None, "{}");
    assert_eq!(missing.status, 401, "{}", missing.text());
    assert_eq!(body(&missing)["code"], "token_required");
    assert!(!daemon.starts_held());

    let wrong = if token.starts_with('0') {
        "1".repeat(64)
    } else {
        "0".repeat(64)
    };
    let refused = daemon.write("hold_starts", Some(&wrong), "{}");
    assert_eq!(refused.status, 403, "{}", refused.text());
    assert_eq!(body(&refused)["code"], "forbidden");
    assert!(!daemon.starts_held());

    let held = daemon.write("hold_starts", Some(&token), "{}");
    assert_eq!(held.status, 200, "{}", held.text());
    assert!(daemon.starts_held());

    daemon.local(Request::ReleaseStarts {});
    let Response::Applied { op, detail } = daemon.local(Request::HoldStarts {
        for_ms: None,
        until: None,
    }) else {
        panic!("a local hold_starts applies");
    };
    assert_eq!(body(&held), json!({"op": op, "detail": detail}));
}

struct PausedWrite {
    handle: EngineHandle,
    pause: support::Pause,
}

impl Backend for PausedWrite {
    fn dashboard_token_matches(&self, token: &str) -> bool {
        if std::thread::current().name() == Some("airspace-http-write") {
            self.pause.once();
        }
        self.handle.dashboard_token_matches(token)
    }

    fn dispatch(&self, caller: Caller, request: Message) -> Result<Receiver<Message>, ServeError> {
        self.pause.once();
        self.handle.dispatch(caller, request)
    }
}

#[test]
fn logout_before_write_dispatch_leaves_scheduler_unchanged() {
    let daemon = Daemon::start();
    let (pause, waiting, release) = support::Pause::new();
    let addr = serve(
        support::config(),
        PausedWrite {
            handle: daemon.running.handle.clone(),
            pause,
        },
    )
    .unwrap()
    .bound[0];
    let cookie = session(addr, &daemon.mint());
    let write_cookie = cookie.clone();
    let write = std::thread::spawn(move || {
        post(
            addr,
            "/api/hold_starts",
            &[
                ("Origin", &format!("http://{addr}")),
                ("Content-Type", "application/json"),
                ("Cookie", &write_cookie),
            ],
            b"{}",
        )
        .status
    });
    waiting.recv_timeout(Duration::from_secs(3)).unwrap();
    let logout = support::logout(addr, &cookie);
    release.send(()).unwrap();
    let status = write.join().unwrap();
    let Some(Message::Response(Response::Status(scheduler))) =
        request_socket(&daemon, Request::Status {})
    else {
        panic!("expected scheduler status over the Unix socket");
    };
    assert_eq!(logout, 303);
    assert!(scheduler.holds.starts.is_none());
    assert_eq!(status, 401);
}

#[test]
fn config_set_of_a_dashboard_key_is_refused_by_the_server_even_with_the_token() {
    let daemon = Daemon::start();
    let token = daemon.mint();
    let response = daemon.write(
        "config_set",
        Some(&token),
        r#"{"key":"dashboard.lan","value":"0.0.0.0:7461"}"#,
    );
    assert_eq!(response.status, 403, "{}", response.text());
    assert_eq!(body(&response)["code"], "forbidden");
    assert_eq!(fs::read_to_string(&daemon.config).unwrap(), MACHINE);
}

#[test]
fn a_dashboard_token_does_not_allow_socket_submission_tokens_on_serial_prove() {
    let daemon = Daemon::start();
    let token = daemon.mint();
    let response = daemon.write(
        "serial_prove",
        Some(&token),
        r#"{"repo":"/src/repo","step":"unit","unit":"a","runs":3,"submission_token":"socket-only"}"#,
    );
    assert_eq!(response.status, 403, "{}", response.text());
    assert_eq!(body(&response)["code"], "forbidden");
}

fn login(addr: SocketAddr, token: &str, origin: &str) -> HttpResponse {
    post(
        addr,
        "/login",
        &[
            ("Origin", origin),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        format!("token={token}").as_bytes(),
    )
}

fn session(addr: SocketAddr, token: &str) -> String {
    let response = login(addr, token, &format!("http://{addr}"));
    assert_eq!(response.status, 303);
    response
        .header("set-cookie")
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

fn profile_read(addr: SocketAddr, header: &str) -> u16 {
    exchange(
        addr,
        format!("GET /profiles HTTP/1.1\r\nHost: {addr}\r\n{header}\r\n\r\n").as_bytes(),
    )
    .status
}

fn session_status(addr: SocketAddr, cookie: &str) -> u16 {
    profile_read(addr, &format!("Cookie: {cookie}"))
}

#[test]
fn login_issues_a_session_and_rejects_a_bearer_cookie() {
    let daemon = Daemon::start();
    let token = daemon.mint();
    let cookie = session(daemon.web, &token);
    let id = cookie.strip_prefix("airspace_session=").unwrap();
    assert_eq!(id.len(), 64);
    assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(id != token, "the cookie carried the bearer token");
    assert_eq!(session_status(daemon.web, &cookie), 200);
    let bearer_cookie = format!("airspace_session={token}");
    assert_eq!(session_status(daemon.web, &bearer_cookie), 401);
    let write = post(
        daemon.web,
        "/api/hold_starts",
        &[
            ("Origin", &format!("http://{}", daemon.web)),
            ("Content-Type", "application/json"),
            ("Cookie", &bearer_cookie),
        ],
        b"{}",
    );
    assert_eq!(write.status, 401);
}

#[test]
fn absolute_and_idle_session_expiry_return_unauthorized() {
    for key in ["session_absolute_timeout", "session_idle_timeout"] {
        let machine = format!("{MACHINE}\n[dashboard]\n{key} = '0s'\n");
        let daemon = Daemon::with_machine(Arc::new(fake_clock()), &machine);
        let cookie = session(daemon.web, &daemon.mint());
        assert_eq!(session_status(daemon.web, &cookie), 401, "{key}");
    }
}

#[test]
fn logout_revokes_only_its_session() {
    let daemon = Daemon::start();
    let token = daemon.mint();
    let cookie = session(daemon.web, &token);
    let other = session(daemon.web, &token);
    assert_eq!(session_status(daemon.web, &cookie), 200);
    let response = post(
        daemon.web,
        "/logout",
        &[("Origin", "http://unknown.example"), ("Cookie", &cookie)],
        b"",
    );
    assert_eq!(response.status, 403);
    assert_eq!(session_status(daemon.web, &cookie), 200);
    let response = post(
        daemon.web,
        "/logout",
        &[
            ("Origin", &format!("http://{}", daemon.web)),
            ("Cookie", &cookie),
        ],
        b"",
    );
    assert_eq!(response.status, 303);
    assert!(response.header("set-cookie").contains("Max-Age=0"));
    assert_eq!(session_status(daemon.web, &cookie), 401);
    assert_eq!(session_status(daemon.web, &other), 200);
}

#[test]
fn the_session_table_evicts_the_oldest_session() {
    let daemon = Daemon::start();
    let token = daemon.mint();
    let cookies: Vec<_> = (0..65).map(|_| session(daemon.web, &token)).collect();
    assert_eq!(session_status(daemon.web, &cookies[0]), 401);
    assert_eq!(session_status(daemon.web, &cookies[1]), 200);
    assert_eq!(session_status(daemon.web, cookies.last().unwrap()), 200);
}

#[test]
fn browser_login_authenticates_reads_and_writes_across_navigation() {
    let daemon = Daemon::start();
    let token = daemon.mint();
    let addr = daemon.web;
    let origin = format!("http://{addr}");
    assert_eq!(login(addr, &token, "http://unknown.example").status, 403);
    let response = login(addr, &token, &origin);
    assert_eq!(response.status, 303);
    assert_eq!(response.header("location"), "/");
    assert!(!response.text().contains(&token));
    let cookie = response.header("set-cookie");
    assert!(cookie.contains("; HttpOnly; SameSite=Strict"));
    let cookie = cookie.split(';').next().unwrap();
    let other = session(addr, &token);
    assert!(cookie != other, "logins must create independent sessions");
    assert_eq!(session_status(addr, cookie), 200);
    assert_eq!(
        profile_read(addr, &format!("Authorization: Bearer {token}")),
        200
    );
    let mut stream = connect(addr);
    write!(
        stream,
        "GET /events?view=%2F HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\n\r\n"
    )
    .unwrap();
    let mut stream = BufReader::new(stream);
    let mut first = String::new();
    stream.read_line(&mut first).unwrap();
    assert_eq!(first, "HTTP/1.1 200 OK\r\n");
    read_event(&mut stream, "regions");
    let write = |extra: &[(&str, &str)]| {
        let mut headers = vec![("Cookie", cookie), ("Content-Type", "application/json")];
        headers.extend_from_slice(extra);
        post(addr, "/api/hold_starts", &headers, b"{}")
    };
    assert_eq!(write(&[]).status, 403);
    assert_eq!(write(&[("Origin", "http://unknown.example")]).status, 403);
    assert_eq!(write(&[("Origin", &origin)]).status, 200);
    assert!(daemon.starts_held());
    let Response::Token { token: rotated } = daemon.local(Request::DashboardToken { rotate: true })
    else {
        panic!("expected a rotated token");
    };
    read_event(&mut stream, "signed-out");
    assert_eq!(session_status(addr, cookie), 401);
    assert_eq!(session_status(addr, &other), 401);
    assert_eq!(session_status(addr, &session(addr, &rotated)), 200);
    assert_eq!(session_status(addr, cookie), 401);
}

fn read_event(stream: &mut impl BufRead, name: &str) {
    let mut line = String::new();
    let event = format!("event: {name}");
    loop {
        line.clear();
        assert_ne!(stream.read_line(&mut line).unwrap(), 0);
        if line.trim_end() == event {
            return;
        }
    }
}

fn request_socket(daemon: &Daemon, request: Request) -> Option<Message> {
    socket_reply(
        &daemon.dir.path().join("run/aspc.sock"),
        request,
        // Under the 5 s history timeout, so a request queued behind a stalled read still fails.
        Duration::from_secs(2),
    )
    .expect("socket request stalled during the archive read")
}

fn socket_reply(path: &Path, request: Request, timeout: Duration) -> io::Result<Option<Message>> {
    let mut socket = UnixStream::connect(path)?;
    socket.set_read_timeout(Some(timeout))?;
    let hello = Request::Hello {
        proto: airspace_proto::PROTOCOL,
        client: "test".into(),
        client_version: "0".into(),
    };
    airspace_proto::write_line(&mut socket, &Message::Request(hello)).unwrap();
    let mut socket = BufReader::new(socket);
    assert!(matches!(
        airspace_proto::read_line(&mut socket).unwrap(),
        Some(Message::Response(Response::Hello { .. }))
    ));
    airspace_proto::write_line(socket.get_mut(), &Message::Request(request)).unwrap();
    airspace_proto::read_line(&mut socket)
}

#[test]
fn history_archive_cannot_stall_socket_status_or_cancel() {
    let daemon = Daemon::start();
    let token = daemon.mint();
    let archive = daemon.dir.path().join("state/ledger.blocked.jsonl");
    rustix::fs::mkfifoat(
        rustix::fs::CWD,
        &archive,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
    )
    .unwrap();
    let writer = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&archive)
        .unwrap();
    let (reply, waiting) = mpsc::channel();
    let addr = daemon.web;
    std::thread::spawn(move || {
        let request = format!(
            "GET /history HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\n\r\n"
        );
        let _ = reply.send(exchange(addr, request.as_bytes()).status);
    });
    let deadline = Instant::now() + Duration::from_millis(400);
    loop {
        assert!(matches!(
            request_socket(&daemon, Request::Status {}),
            Some(Message::Response(Response::Status(_)))
        ));
        assert!(
            matches!(request_socket(&daemon, Request::Cancel { id: "missing".into() }), Some(Message::Response(Response::Error { code, .. })) if code == "unknown_id")
        );
        if let Ok(status) = waiting.try_recv() {
            assert_eq!(status, 503);
            break;
        }
        assert!(Instant::now() < deadline, "archive read never returned");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(writer);
}

struct HistoryClock {
    clock: FakeClock,
    entered: Sender<()>,
    paused: PipeReader,
    remaining: Mutex<usize>,
}

impl HistoryClock {
    fn take_read(&self) -> bool {
        let mut remaining = self.remaining.lock().unwrap();
        if let Some(next) = remaining.checked_sub(1) {
            *remaining = next;
            return true;
        }
        false
    }
}

impl Clock for HistoryClock {
    fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    fn wall(&self) -> SystemTime {
        if matches!(
            std::thread::current().name(),
            Some("airspace-http-dispatch" | "airspace-conn" | "airspace-history")
        ) && self.take_read()
        {
            let _ = self.entered.send(());
            let _ = (&self.paused).read(&mut [0]).unwrap();
        }
        self.clock.wall()
    }
}

#[test]
fn stalled_history_reads_release_slots_and_leave_controls_responsive() {
    let (entered, entering) = mpsc::channel();
    let (paused, resume) = io::pipe().unwrap();
    let daemon = Daemon::with_clock(Arc::new(HistoryClock {
        clock: fake_clock(),
        entered,
        paused,
        remaining: Mutex::new(2),
    }));
    let id = daemon.queued_gate();
    let addr = daemon.web;
    let token = daemon.mint();
    let get_history = move || {
        let request = format!(
            "GET /history HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\n\r\n"
        );
        exchange(addr, request.as_bytes()).status
    };
    let pending_http = std::thread::spawn(get_history.clone());
    let path = daemon.dir.path().join("run/aspc.sock");
    let pending_socket = std::thread::spawn(move || {
        socket_reply(&path, Request::History { days: 7 }, Duration::from_secs(7))
    });
    for _ in 0..2 {
        entering.recv_timeout(Duration::from_secs(1)).unwrap();
    }

    let (extra, refused) = mpsc::channel();
    let third = get_history.clone();
    std::thread::spawn(move || {
        let _ = extra.send(third());
    });
    assert_eq!(
        refused.recv_timeout(Duration::from_millis(250)).unwrap(),
        503
    );
    assert!(entering.try_recv().is_err());
    assert!(matches!(
        request_socket(&daemon, Request::Status {}),
        Some(Message::Response(Response::Status(_)))
    ));
    assert!(
        matches!(request_socket(&daemon, Request::Cancel { id }), Some(Message::Response(Response::Applied { op, .. })) if op == "cancel")
    );

    assert_eq!(pending_http.join().unwrap(), 503);
    assert!(matches!(
        request_socket(&daemon, Request::History { days: 7 }),
        Some(Message::Response(Response::History(_)))
    ));
    assert!(matches!(
        pending_socket.join().unwrap(),
        Ok(Some(Message::Response(Response::Error { message, .. })))
            if message.contains("history scan timed out")
    ));
    assert_eq!(get_history(), 200);
    drop(resume);
}

#[test]
fn history_refuses_work_at_the_abandoned_reader_limit_and_recovers() {
    let (entered, entering) = mpsc::channel();
    let (paused, resume) = io::pipe().unwrap();
    let daemon = Daemon::with_clock(Arc::new(HistoryClock {
        clock: fake_clock(),
        entered,
        paused,
        remaining: Mutex::new(4),
    }));
    for _ in 0..4 {
        let handle = daemon.running.handle.clone();
        let pending = std::thread::Builder::new()
            .name("airspace-http-dispatch".into())
            .spawn(move || {
                let deadline = Instant::now() + Duration::from_millis(250);
                let events = handle
                    .dispatch_before(
                        Caller::Remote { token: None },
                        Message::Request(Request::History { days: 7 }),
                        deadline,
                    )
                    .unwrap();
                events.recv_timeout(Duration::from_secs(1)).unwrap()
            })
            .unwrap();
        entering.recv_timeout(Duration::from_secs(1)).unwrap();
        let start = Instant::now();
        while !pending.is_finished() {
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "dispatch exceeded the history deadline"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(matches!(
            pending.join().unwrap(),
            Message::Response(Response::Error { message, .. }) if message.contains("history scan timed out")
        ));
    }
    assert!(matches!(
        request_socket(&daemon, Request::History { days: 7 }),
        Some(Message::Response(Response::Error { code, message })) if code == "engine_busy" && message.contains("history busy")
    ));
    drop(resume);
    let until = Instant::now() + Duration::from_secs(1);
    loop {
        if matches!(
            request_socket(&daemon, Request::History { days: 7 }),
            Some(Message::Response(Response::History(_)))
        ) {
            break;
        }
        assert!(
            Instant::now() < until,
            "released history readers kept their slots"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}
