#![allow(
    dead_code,
    reason = "Each integration test binary uses a subset of the support helpers"
)]

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use airspace_proto::{HistoryDoc, LogChunk, Message, ProfilesDoc, Request, Response, StatusDoc};
use airspace_server::{Caller, ServeError};
use airspace_web::{Backend, WebConfig, serve};

pub const TEST_AUTH: &str = "Authorization: Bearer unit-test-token";
pub const LOGIN_TOKEN: &str = "abababababababababababababababababababababababababababababababab";
pub const TEST_TOKEN: &str = "unit-test-token";

pub enum Reply {
    Document(Response),
    Fail,
    Closed,
    Never,
    Wait(Receiver<Message>),
    WaitBeforeDispatchReturns(Receiver<Message>),
}

impl From<Response> for Reply {
    fn from(response: Response) -> Self {
        Self::Document(response)
    }
}

#[derive(Default)]
struct Script {
    replies: VecDeque<(Request, Reply)>,
    calls: Vec<(Caller, Message)>,
    pending: Vec<Sender<Message>>,
}

#[derive(Clone, Default)]
pub struct ScriptedBackend(Arc<Mutex<Script>>, Option<jiff::Timestamp>);

impl ScriptedBackend {
    pub fn reading() -> Self {
        Self::script([
            (
                Request::Status {},
                Response::Status(Box::new(status_fixture())).into(),
            ),
            (
                Request::ProfileList {},
                Response::Profiles(profiles_fixture()).into(),
            ),
        ])
    }

    pub fn script(replies: impl IntoIterator<Item = (Request, Reply)>) -> Self {
        Self(
            Arc::new(Mutex::new(Script {
                replies: replies.into_iter().collect(),
                ..Script::default()
            })),
            None,
        )
    }

    pub fn with_time(mut self, now: jiff::Timestamp) -> Self {
        self.1 = Some(now);
        self
    }

    pub fn assert_calls(&self, expected: &[Request]) {
        let script = self.0.lock().unwrap();
        assert_eq!(script.calls.len(), expected.len());
        for ((caller, message), request) in script.calls.iter().zip(expected) {
            assert!(*caller == Caller::Remote { token: None });
            assert_eq!(message, &Message::Request(request.clone()));
        }
        assert!(script.replies.is_empty(), "unused scripted replies");
    }

    pub fn wait_for_calls(&self, count: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while self.0.lock().unwrap().calls.len() < count {
            assert!(
                std::time::Instant::now() < deadline,
                "only {} calls received",
                self.0.lock().unwrap().calls.len()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Backend for ScriptedBackend {
    fn dashboard_token_matches(&self, token: &str) -> bool {
        token == TEST_TOKEN || token == LOGIN_TOKEN
    }

    fn dashboard_now(&self) -> jiff::Timestamp {
        self.1.unwrap_or_else(jiff::Timestamp::now)
    }

    fn dispatch(&self, caller: Caller, request: Message) -> Result<Receiver<Message>, ServeError> {
        let mut script = self.0.lock().unwrap();
        script.calls.push((caller.clone(), request.clone()));
        assert!(caller == Caller::Remote { token: None });
        let (expected, reply) = script
            .replies
            .pop_front()
            .expect("unexpected daemon request");
        assert_eq!(request, Message::Request(expected));
        let (send, receive) = mpsc::channel();
        match reply {
            Reply::Document(response) => send.send(Message::Response(response)).unwrap(),
            Reply::Fail => return Err(ServeError::EngineStopped),
            Reply::Closed => {}
            Reply::Never => script.pending.push(send),
            Reply::Wait(receive) => return Ok(receive),
            Reply::WaitBeforeDispatchReturns(reply) => {
                drop(script);
                let message = reply.recv().map_err(|_| ServeError::EngineStopped)?;
                send.send(message).unwrap();
            }
        }
        Ok(receive)
    }
}

pub fn status_fixture() -> StatusDoc {
    let mut status: StatusDoc =
        serde_json::from_str(include_str!("../fixtures/status.json")).unwrap();
    status.facts.profile = None;
    status
}

pub fn limits_status_fixture() -> StatusDoc {
    let mut status: StatusDoc =
        serde_json::from_str(include_str!("../fixtures/status.json")).unwrap();
    for job in &mut status.running {
        job.threads = 2;
        job.mem_current = 4 << 30;
    }
    status
}

pub fn profiles_fixture() -> ProfilesDoc {
    let mut doc = limits_profiles_fixture();
    for profile in &mut doc.profiles {
        profile.built_in = false;
        profile.cpu = 0.0;
        profile.memory_bytes = 0;
        profile.keep_free_cpu = 0;
        profile.enforced = false;
        if profile.name == "server" {
            profile.name = "away".into();
        }
    }
    doc
}

pub fn limits_profiles_fixture() -> ProfilesDoc {
    serde_json::from_str(include_str!("../fixtures/profiles.json")).unwrap()
}

pub fn history_fixture() -> HistoryDoc {
    serde_json::from_str(include_str!("../fixtures/history.json")).unwrap()
}

pub fn history_reading() -> [(Request, Reply); 3] {
    [
        (
            Request::Status {},
            Response::Status(Box::new(status_fixture())).into(),
        ),
        (
            Request::ProfileList {},
            Response::Profiles(profiles_fixture()).into(),
        ),
        (
            Request::History { days: 7 },
            Response::History(Box::new(history_fixture())).into(),
        ),
    ]
}

pub fn log_read(offset: u64, shard: u32) -> Request {
    Request::Log {
        id: "g-91c0".into(),
        step: "unit + test".into(),
        shard,
        offset,
        max_bytes: 524_288,
    }
}

pub fn log_reply(offset: u64, shard: u32, data: String, eof: bool, size_bytes: u64) -> Reply {
    Response::Log(LogChunk {
        id: "g-91c0".into(),
        step: "unit + test".into(),
        shard,
        path: "/tmp/unused".into(),
        offset,
        data,
        eof,
        size_bytes,
    })
    .into()
}

pub fn log_backend(reads: impl IntoIterator<Item = (Request, Reply)>) -> ScriptedBackend {
    ScriptedBackend::script(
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
        .into_iter()
        .chain(reads),
    )
}

pub fn run(backend: &ScriptedBackend) -> SocketAddr {
    let running = serve(config(), backend.clone()).unwrap();
    assert_eq!(running.bound.len(), 1);
    assert!(running.bound[0].ip().is_loopback());
    assert_ne!(running.bound[0].port(), 0);
    running.bound[0]
}

pub struct ProfileDaemon {
    _scratch: tempfile::TempDir,
    daemon: airspace_server::Running,
    addr: SocketAddr,

    pub token: String,
}

impl ProfileDaemon {
    pub fn start(machine: &str) -> Self {
        use airspace_engine::{Engine, EngineDeps};
        use airspace_host::fake::{FakeClock, FakeHost, FakePorts, FakeSpawner};
        use airspace_model::{
            CounterIds, CpuList, HostFacts, HostSnapshot, MachineConfig, PressureSample,
        };

        let scratch = tempfile::tempdir().unwrap();
        let state = scratch.path().join("state");
        let config_path = scratch.path().join("machine.toml");
        std::fs::write(&config_path, machine).unwrap();
        let wall: jiff::Timestamp = "2026-12-11T00:00:00Z".parse().unwrap();
        let clock = Arc::new(FakeClock::new(wall.try_into().unwrap()));
        let facts = HostFacts {
            name: "fake".into(),
            threads: 32,
            mem_total: 100 << 30,
            l3_cpu0: CpuList::parse("0-31").unwrap(),
        };
        let config = MachineConfig::resolve_with_state_dir(Some(machine), &facts, &state).unwrap();
        let server = airspace_server::ServerConfig::new(
            scratch.path().join("airspace.sock"),
            &config,
            &state,
        );
        let host = FakeHost::new(
            facts,
            HostSnapshot {
                sampled_at: wall,
                cpu_busy: (0..32).map(|cpu| (cpu, 0.0)).collect(),
                mem_available: 100 << 30,
                mem_total: 100 << 30,
                psi_cpu: PressureSample::default(),
                psi_memory: PressureSample::default(),
            },
        );
        let engine = Engine::open(EngineDeps {
            config,
            temp_root: state.parent().unwrap().to_path_buf(),
            state_dir: state,
            config_path: config_path.clone(),
            clock,
            host: Arc::new(host),
            cgroups: None,
            spawner: Arc::new(FakeSpawner::new()),
            ports: Arc::new(FakePorts::new()),
            ids: Arc::new(CounterIds::default()),
            go: Arc::new(airspace_decl::GoList),
            in_process: false,
            zone: jiff::tz::TimeZone::UTC,
        })
        .unwrap();
        let daemon = airspace_server::start(server, engine).unwrap();
        let Response::Token { token } =
            Self::local(&daemon, Request::DashboardToken { rotate: false })
        else {
            panic!("expected dashboard token");
        };
        let addr = serve(
            WebConfig {
                config_path,
                ..self::config()
            },
            daemon.handle.clone(),
        )
        .unwrap()
        .bound[0];
        Self {
            _scratch: scratch,
            daemon,
            addr,
            token,
        }
    }

    fn local(daemon: &airspace_server::Running, request: Request) -> Response {
        let events = daemon
            .handle
            .dispatch(Caller::Local, Message::Request(request))
            .unwrap();
        let Message::Response(response) = events.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected a response");
        };
        response
    }

    pub fn query(&self, request: Request) -> Response {
        Self::local(&self.daemon, request)
    }

    pub fn page(&self) -> HttpResponse {
        exchange(
            self.addr,
            format!(
                "GET /profiles HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\r\n",
                self.addr, self.token
            )
            .as_bytes(),
        )
    }

    pub fn write_limits(&self, token: Option<&str>, body: &str) -> HttpResponse {
        let bearer = token.map(|token| format!("Bearer {token}"));
        let mut headers = vec![("Content-Type", "application/json")];
        headers.extend(bearer.as_deref().map(|token| ("Authorization", token)));
        post(self.addr, "/api/profile_use", &headers, body.as_bytes())
    }
}

pub fn config() -> WebConfig {
    WebConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        lan: None,
        session_absolute_timeout: Duration::from_secs(12 * 3600),
        session_idle_timeout: Duration::from_secs(3600),
        config_path: "unused-machine.toml".into(),
        hosts: Vec::new(),
        zone: jiff::tz::TimeZone::UTC,
    }
}

pub fn connect(addr: SocketAddr) -> TcpStream {
    let stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(13)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
}

pub fn get(addr: SocketAddr, path: &str) -> HttpResponse {
    exchange(
        addr,
        format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n{TEST_AUTH}\r\n\r\n").as_bytes(),
    )
}

pub fn post(addr: SocketAddr, path: &str, headers: &[(&str, &str)], body: &[u8]) -> HttpResponse {
    let mut request = Vec::new();
    write!(request, "POST {path} HTTP/1.1\r\nHost: {addr}\r\n").unwrap();
    for (name, value) in headers {
        write!(request, "{name}: {value}\r\n").unwrap();
    }
    write!(request, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
    request.extend_from_slice(body);
    exchange(addr, &request)
}

pub fn session(addr: SocketAddr, token: &str) -> String {
    let response = post(
        addr,
        "/login",
        &[
            ("Origin", &format!("http://{addr}")),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        format!("token={token}").as_bytes(),
    );
    assert_eq!(response.status, 303);
    response
        .header("set-cookie")
        .split(';')
        .next()
        .unwrap()
        .into()
}

pub fn logout(addr: SocketAddr, cookie: &str) -> u16 {
    post(
        addr,
        "/logout",
        &[("Origin", &format!("http://{addr}")), ("Cookie", cookie)],
        b"",
    )
    .status
}

pub fn session_get(addr: SocketAddr, path: &str, cookie: &str) -> HttpResponse {
    exchange(
        addr,
        format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nCookie: {cookie}\r\n\r\n").as_bytes(),
    )
}

pub struct Pause(Mutex<Option<(Sender<()>, Receiver<()>)>>);

impl Pause {
    pub fn new() -> (Self, Receiver<()>, Sender<()>) {
        let (entered, waiting) = mpsc::channel();
        let (release, paused) = mpsc::channel();
        (Self(Mutex::new(Some((entered, paused)))), waiting, release)
    }

    pub fn once(&self) {
        let pause = self.0.lock().unwrap().take();
        if let Some((entered, paused)) = pause {
            let _ = entered.send(());
            let _ = paused.recv_timeout(Duration::from_secs(5));
        }
    }
}

pub fn exchange(addr: SocketAddr, request: &[u8]) -> HttpResponse {
    let mut stream = connect(addr);
    stream.write_all(request).unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    read_response(stream)
}

pub struct HttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }

    pub fn header(&self, name: &str) -> &str {
        &self.headers[name]
    }
}

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

pub fn read_response(mut stream: TcpStream) -> HttpResponse {
    let mut wire = Vec::new();
    stream.read_to_end(&mut wire).unwrap();
    let split = wire
        .windows(4)
        .position(|pair| pair == b"\r\n\r\n")
        .unwrap();
    let head = std::str::from_utf8(&wire[..split]).unwrap();
    let mut lines = head.split("\r\n");
    let mut status_line = lines.next().unwrap().splitn(3, ' ');
    assert_eq!(status_line.next(), Some("HTTP/1.1"));
    let status = status_line.next().unwrap().parse().unwrap();
    assert!(status_line.next().is_some_and(|reason| !reason.is_empty()));
    let mut headers = BTreeMap::new();
    for line in lines {
        let (name, value) = line.split_once(": ").unwrap();
        assert!(
            headers
                .insert(name.to_ascii_lowercase(), value.to_owned())
                .is_none()
        );
    }
    let body = wire.split_off(split + 4);
    assert_eq!(headers["connection"], "close");
    assert_eq!(headers["content-security-policy"], CSP);
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["referrer-policy"], "same-origin");
    assert_eq!(headers["x-frame-options"], "DENY");
    if let Some(length) = headers.get("content-length") {
        assert_eq!(length.parse::<usize>().unwrap(), body.len());
    }
    HttpResponse {
        status,
        headers,
        body,
    }
}
