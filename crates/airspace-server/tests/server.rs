use std::collections::BTreeMap;
use std::fs::{self, File, Permissions};
use std::io::{self, BufRead, BufReader, ErrorKind, IoSlice, PipeReader, PipeWriter, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use airspace_decl::GoLister;
use airspace_engine::{CallerKind, Engine, EngineDeps};
use airspace_host::fake::{FakeCgroups, FakeClock, FakeHost, FakePorts, FakeSpawner};
use airspace_host::{
    CgroupSupport, Cgroups, Channel, Clock as _, Controllers, ExitRecord, GroupLimits, HeldRequest,
    HeldShim, HostError, MemoryLimits, Signal, SpawnRequest, Spawned, Spawner,
};
use airspace_model::{CounterIds, CpuList, HostFacts, HostSnapshot, MachineConfig, PressureSample};
use airspace_proto::RequestOptions;
use airspace_server::{
    Running, ServeError, ServerConfig, recv_with_fds, send_with_fds, socket_path, start,
};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
use serde_json::{Value, json};

#[path = "../../airspace-host/tests/support/mod.rs"]
mod host_support;

const GIB: u64 = 1 << 30;
const EPOCH: &str = "2026-12-11T00:00:00Z";
const WAIT: Duration = Duration::from_secs(5);
const MACHINE: &str = "\
[memory]
sample_interval = '20ms'
idle_sample_interval = '20ms'
[queue]
client_grace = '30s'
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

struct Jobs {
    fake: FakeSpawner,
    host: Arc<FakeHost>,
    /// The shims' ends of the captured jobs' input.
    inputs: Mutex<BTreeMap<u32, UnixListener>>,
}

impl Spawner for Jobs {
    fn spawn(&self, request: SpawnRequest) -> Result<Spawned, HostError> {
        let spawned = self.fake.spawn(request)?;
        self.host
            .set_start_token(spawned.pid, Some(spawned.start_token.clone()));
        Ok(spawned)
    }

    fn hold(&self, request: HeldRequest) -> Result<HeldShim, HostError> {
        let capture = request.capture.clone();
        let held = self.fake.hold(request)?;
        let Spawned { pid, start_token } = held.spawned.clone();
        self.host.set_start_token(pid, Some(start_token));
        if let Some(capture) = capture {
            let (_folder, short) = host_support::socket_path(&capture.input);
            let listener = UnixListener::bind(short).unwrap();
            self.inputs.lock().unwrap().insert(pid, listener);
        }
        Ok(held)
    }

    fn signal_session(&self, sid: u32, signal: Signal) -> Result<usize, HostError> {
        self.fake.signal_session(sid, signal)
    }

    fn read_exit(&self, path: &Path) -> Result<Option<ExitRecord>, HostError> {
        self.fake.read_exit(path)
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    repo: PathBuf,
    state: PathBuf,
    config: PathBuf,
    socket: PathBuf,
    clock: Arc<FakeClock>,
    jobs: Arc<Jobs>,
    cgroups: Option<Arc<dyn Cgroups>>,
}

fn facts() -> HostFacts {
    HostFacts {
        name: "fake".into(),
        threads: 8,
        mem_total: 16 * GIB,
        l3_cpu0: CpuList::parse("0-7").unwrap(),
    }
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        let config = dir.path().join("machine.toml");
        fs::write(&config, MACHINE).unwrap();
        let host = Arc::new(FakeHost::new(
            facts(),
            HostSnapshot {
                sampled_at: EPOCH.parse().unwrap(),
                cpu_busy: (0..8).map(|cpu| (cpu, 0.0)).collect(),
                mem_available: 16 * GIB,
                mem_total: 16 * GIB,
                psi_cpu: PressureSample::default(),
                psi_memory: PressureSample::default(),
            },
        ));
        Self {
            repo,
            state: dir.path().join("state"),
            config,
            socket: dir.path().join("run/airspace/aspc.sock"),
            clock: Arc::new(FakeClock::new(
                SystemTime::try_from(EPOCH.parse::<Timestamp>().unwrap()).unwrap(),
            )),
            cgroups: None,
            jobs: Arc::new(Jobs {
                fake: FakeSpawner::new(),
                host,
                inputs: Mutex::new(BTreeMap::new()),
            }),
            _dir: dir,
        }
    }

    fn machine(&self) -> MachineConfig {
        MachineConfig::resolve_with_state_dir(Some(MACHINE), &facts(), &self.state).unwrap()
    }

    fn engine(&self) -> Engine {
        Engine::open(EngineDeps {
            state_dir: self.state.clone(),
            config_path: self.config.clone(),
            config: self.machine(),
            clock: self.clock.clone(),
            host: self.jobs.host.clone(),
            cgroups: self.cgroups.clone(),
            spawner: self.jobs.clone(),
            ports: Arc::new(FakePorts::new()),
            ids: Arc::new(CounterIds::default()),
            go: Arc::new(NoGo),
            in_process: false,
            zone: TimeZone::UTC,
        })
        .unwrap()
    }

    fn server_config(&self) -> ServerConfig {
        ServerConfig::new(self.socket.clone(), &self.machine(), &self.state)
    }

    fn start(&self) -> Running {
        start(self.server_config(), self.engine()).unwrap()
    }

    fn raw(&self) -> Client {
        let stream = UnixStream::connect(&self.socket).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        Client {
            reader: BufReader::new(stream.try_clone().unwrap()),
            stream,
        }
    }

    fn client(&self) -> Client {
        let mut client = self.raw();
        assert_eq!(client.hello()["type"], "hello");
        client
    }

    fn ask(&self, request: &Value) -> Value {
        let mut client = self.client();
        client.send(request);
        let reply = client.recv().expect("a reply");
        assert_eq!(client.recv(), None, "a single reply closes the connection");
        reply
    }

    fn run_request(&self, fail_fast: bool) -> Value {
        json!({
            "type": "submit_run", "argv": ["cat"], "cwd": self.repo, "env": {},
            "threads": {"min": 1, "max": 1}, "mem_bytes": null, "label": null,
            "fail_fast": fail_fast, "preemptible": true, "id": null,
        })
    }

    fn unit_gate(&self) -> Value {
        fs::write(
            self.repo.join("airspace.toml"),
            "version = 1\n[steps.unit]\nrun = 'true'\nthreads = '3..6'\n[gates]\ndefault = ['unit']\n",
        )
        .unwrap();
        json!({"type": "submit_gate", "repo": self.repo, "gate": "default",
            "steps": [], "base": null, "env": {}, "fail_fast": false, "guard": "off"})
    }

    fn running_pid(&self) -> u32 {
        wait_for("a spawned job", || self.jobs.fake.running().last().copied())
    }

    fn job_input(&self, pid: u32) -> UnixStream {
        let listener = self.jobs.inputs.lock().unwrap().remove(&pid).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (input, _) = wait_for("the input owner", || listener.accept().ok());
        input
    }

    fn print(&self, pid: u32, channel: Channel, bytes: &[u8]) {
        assert!(self.jobs.fake.push_output(pid, channel, bytes));
    }

    fn finish(&self, pid: u32, code: i32) {
        assert!(self.jobs.fake.finish(
            pid,
            ExitRecord {
                exit_code: Some(code),
                signal: None,
                ended_at: Timestamp::try_from(self.clock.wall()).unwrap(),
                max_rss_kib: 128,
                launch_error: None,
                not_launched: false,
                output_lost: false,
            },
        ));
        self.jobs.host.set_start_token(pid, None);
    }

    fn ledger_has(&self, kind: &str, id: &str) -> bool {
        fs::read_to_string(self.state.join("ledger.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|frame| frame["rec"]["type"] == kind && frame["rec"]["id"] == id)
    }
}

fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Client {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Client {
    fn line(value: &Value) -> Vec<u8> {
        let mut line = serde_json::to_vec(value).unwrap();
        line.push(b'\n');
        line
    }

    fn send(&mut self, value: &Value) {
        self.stream.write_all(&Self::line(value)).unwrap();
    }

    fn send_raw(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).unwrap();
    }

    fn send_with(&mut self, value: &Value, fds: [BorrowedFd<'_>; 3]) {
        let line = Self::line(value);
        let sent = send_with_fds(self.stream.as_fd(), &line, &fds).unwrap();
        self.stream.write_all(&line[sent..]).unwrap();
    }

    /// Sends any number of descriptors, bypassing the library's three-descriptor rule.
    fn send_with_any(&mut self, value: &Value, fds: &[BorrowedFd<'_>]) {
        let line = Self::line(value);
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(8))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        assert!(control.push(SendAncillaryMessage::ScmRights(fds)));
        let sent = sendmsg(
            self.stream.as_fd(),
            &[IoSlice::new(&line)],
            &mut control,
            SendFlags::NOSIGNAL,
        )
        .unwrap();
        self.stream.write_all(&line[sent..]).unwrap();
    }

    fn hello(&mut self) -> Value {
        self.send(&json!({"type": "hello", "proto": 1, "client": "test", "client_version": "0"}));
        self.recv().expect("a hello reply")
    }

    /// `None` once the server has closed the connection.
    fn recv(&mut self) -> Option<Value> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => None,
            Ok(_) => Some(serde_json::from_str(&line).unwrap()),
            Err(error) if error.kind() == ErrorKind::ConnectionReset => None,
            Err(error) => panic!("no reply within {WAIT:?}: {error}"),
        }
    }

    fn recv_until(&mut self, kind: &str) -> Value {
        loop {
            let message = self
                .recv()
                .unwrap_or_else(|| panic!("closed before {kind}"));
            if message["type"] == kind {
                return message;
            }
        }
    }
}

fn read_within(reader: &mut (impl Read + AsFd), len: usize) -> Vec<u8> {
    let deadline = Instant::now() + WAIT;
    let mut bytes = Vec::new();
    while bytes.len() < len {
        assert!(
            Instant::now() < deadline,
            "read only {bytes:?} before the deadline"
        );
        let mut fds = [PollFd::new(&*reader, PollFlags::IN)];
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 50_000_000,
        };
        if poll(&mut fds, Some(&timeout)).unwrap() == 0 {
            continue;
        }
        let mut chunk = vec![0; len - bytes.len()];
        let read = reader.read(&mut chunk).unwrap();
        assert_ne!(read, 0, "stream closed after {bytes:?}");
        bytes.extend_from_slice(&chunk[..read]);
    }
    bytes
}

struct ClientPipes {
    stdin: PipeWriter,
    stdout: PipeReader,
    stderr: PipeReader,
    passed: [File; 3],
}

impl ClientPipes {
    fn new() -> Self {
        let (stdin_r, stdin) = io::pipe().unwrap();
        let (stdout, stdout_w) = io::pipe().unwrap();
        let (stderr, stderr_w) = io::pipe().unwrap();
        Self {
            stdin,
            stdout,
            stderr,
            passed: [
                File::from(std::os::fd::OwnedFd::from(stdin_r)),
                File::from(std::os::fd::OwnedFd::from(stdout_w)),
                File::from(std::os::fd::OwnedFd::from(stderr_w)),
            ],
        }
    }

    fn fds(&self) -> [BorrowedFd<'_>; 3] {
        [
            self.passed[0].as_fd(),
            self.passed[1].as_fd(),
            self.passed[2].as_fd(),
        ]
    }
}

#[test]
fn hello_with_protocol_one_answers_the_protocol_range_version_and_pid() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    let mut client = fixture.raw();
    assert_eq!(
        client.hello(),
        json!({
            "type": "hello", "proto": 1, "min_proto": 1, "submission_tokens": true, "submission_fingerprints": true,
            "repro_env_guard": true, "server_version": env!("CARGO_PKG_VERSION"), "pid": std::process::id(),
            "server": {"commit": airspace_build::COMMIT, "state_dir": fixture.state,
                "options": ["caller_env", "reason", "follow", "rejoin_ms", "parent_job", "limits"],
                "status_pages": true,
                "why_pages": true,
                "why_tokens": true,
                "maintenance": true},
        })
    );
}

#[test]
fn options_the_daemon_does_not_take_are_refused_by_name_and_nothing_is_accepted() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    let mut submit = fixture.run_request(false);
    submit["submission_token"] = json!("t-1");
    for (options, named) in [
        (json!({"max_cores": 2}), "`max_cores`"),
        (json!({"follow": true, "max_cores": 2}), "`max_cores`"),
        (json!({"follow": true, "rejoin_ms": 1_800_001}), "1800000"),
    ] {
        let reply =
            fixture.ask(&json!({"type": "with_options", "options": options, "request": submit}));
        assert_eq!(
            (&reply["type"], &reply["code"]),
            (&json!("error"), &json!("bad_request")),
            "{reply}"
        );
        let message = reply["message"].as_str().unwrap();
        assert!(message.contains(named), "{named}: {message}");
    }

    let reply = fixture.ask(
        &json!({"type": "with_options", "options": {"limits": {"cpu": 1}},
        "request": {"type": "status"}}),
    );
    assert_eq!(reply["type"], "error");
    assert_eq!(reply["code"], "bad_request");
    assert_eq!(reply["message"], "limits are not supported here");

    let mut client = fixture.raw();
    client.send(&json!({"type": "with_options", "options": {"max_cores": 2},
        "request": {"type": "hello", "proto": 1, "client": "test", "client_version": "0"}}));
    assert_eq!(client.recv().unwrap()["code"], "bad_request");
    assert_eq!(client.recv(), None);
    let mut client = fixture.raw();
    client.send(
        &json!({"type":"with_options","options":{"limits":{"memory":"auto"}},
        "request":{"type":"hello","proto":1,"client":"test","client_version":"0"}}),
    );
    let reply = client.recv().unwrap();
    assert_eq!(reply["code"], "bad_request");
    assert_eq!(reply["message"], "limits are not supported here");
    assert_eq!(client.recv(), None);

    let ledger = fs::read_to_string(fixture.state.join("ledger.jsonl")).unwrap_or_default();
    assert!(!ledger.contains("request_submitted"), "{ledger}");
    assert_eq!(fixture.jobs.fake.spawns().len(), 0);

    // With no option set the frame is an ordinary request.
    let reply =
        fixture.ask(&json!({"type": "with_options", "options": {}, "request": {"type": "status"}}));
    assert_eq!(reply["type"], "status", "{reply}");
}

#[test]
fn every_planned_submission_runs_with_the_callers_home_and_path_it_was_sent_with() {
    let fixture = Fixture::new();
    write_oversized_lint_repo(&fixture);
    fs::write(
        fixture.repo.join("airspace.toml"),
        "version = 1\n[steps.unit]\nrun = 'true'\nunits = ['*.case']\n[gates]\ndefault = ['unit']\n",
    )
    .unwrap();
    fs::remove_file(fixture.repo.join("large_test.go")).unwrap();
    fs::write(fixture.repo.join("one.case"), "").unwrap();
    fs::write(
        fixture.repo.join("airspace.serial.toml"),
        "version = 1\n[[serial]]\nstep = 'unit'\nunit = 'one.case'\nreason = 'r'\nsince = 2026-12-11\n",
    )
    .unwrap();
    let _running = fixture.start();
    let gate = json!({"type": "submit_gate", "repo": fixture.repo, "gate": "default",
        "steps": [], "base": null, "env": {}, "fail_fast": false, "guard": "off"});
    let mut linted = gate.clone();
    linted["base"] = json!("HEAD");
    let prove = json!({"type": "serial_prove", "repo": fixture.repo, "step": "unit",
        "unit": "one.case", "runs": 1, "seed": 7, "label": null, "client": null});
    let mut original = String::new();
    for (kind, request) in [
        ("gate", Some(gate)),
        ("linted-gate", Some(linted)),
        ("serial-prove", Some(prove)),
        ("repro", None),
    ] {
        let mut request = request.unwrap_or_else(|| {
            json!({"type": "submit_repro", "id": original, "step": "unit", "shard": 1,
                "label": null})
        });
        request["submission_token"] = json!(kind);
        let sent = json!({"HOME": format!("/caller/{kind}"), "PATH": format!("/bin/{kind}")});
        let frame = json!({"type": "with_options", "options": {"caller_env": sent},
            "request": request});
        let started = fixture.jobs.fake.spawns().len();
        let mut owner = fixture.client();
        owner.send(&frame);
        let id = owner.recv_until("accepted")["id"].clone();
        let pid = fixture.running_pid();
        let env = fixture.jobs.fake.spawns()[started].env.clone();
        // A repro keeps what its original was sent while the daemon still holds it.
        let from = if kind == "repro" { "gate" } else { kind };
        assert_eq!(
            (&env["HOME"], &env["PATH"]),
            (&format!("/caller/{from}"), &format!("/bin/{from}")),
            "{kind}"
        );

        let mut retry = fixture.client();
        retry.send(&frame);
        assert_eq!(retry.recv_until("accepted")["id"], id, "{kind}");
        let mut other = frame.clone();
        other["options"]["caller_env"]["PATH"] = json!("/another/bin");
        assert_eq!(fixture.ask(&other)["code"], "submission_conflict", "{kind}");
        assert_eq!(
            fixture.ask(&request)["code"],
            "submission_conflict",
            "{kind}"
        );

        fixture.finish(pid, 0);
        fixture
            .clock
            .advance(fixture.machine().memory.sample_interval);
        for client in [&mut owner, &mut retry] {
            client.recv_until("gate_finished");
        }
        if kind == "gate" {
            original = id.as_str().unwrap().to_owned();
        }
    }
}

#[test]
fn hello_outside_the_protocol_range_gets_version_skew_and_a_close() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    for proto in [0, 2, u64::from(u32::MAX)] {
        let mut client = fixture.raw();
        client.send(
            &json!({"type": "hello", "proto": proto, "client": "test", "client_version": "0"}),
        );
        let reply = client.recv().expect("a skew reply");
        assert_eq!(
            (&reply["type"], &reply["code"]),
            (&json!("error"), &json!("version_skew")),
            "proto {proto}"
        );
        assert_eq!(
            client.recv(),
            None,
            "proto {proto} leaves the connection open"
        );
    }
}

#[test]
fn a_forged_hello_or_a_request_before_hello_gets_bad_request_and_a_close() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    for first in [
        json!({"type": "hello", "proto": 1, "min_proto": 1, "server_version": "9.9.9", "pid": 1}),
        json!({"type": "hello", "proto": "1", "client": "test", "client_version": "0"}),
        json!({"type": "status"}),
    ] {
        let mut client = fixture.raw();
        client.send(&first);
        let reply = client.recv().expect("a refusal");
        assert_eq!(
            (&reply["type"], &reply["code"]),
            (&json!("error"), &json!("bad_request")),
            "{first}"
        );
        assert_eq!(client.recv(), None, "{first} leaves the connection open");
    }
}

#[test]
fn a_malformed_request_line_gets_bad_request_and_a_close() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    for line in [&b"{not json\n"[..], b"[1, 2]\n", b"{\"type\":\"launch\"}\n"] {
        let mut client = fixture.client();
        client.send_raw(line);
        let reply = client.recv().expect("a refusal");
        assert_eq!(
            reply["code"],
            "bad_request",
            "{}",
            String::from_utf8_lossy(line)
        );
        assert_eq!(client.recv(), None);
    }
}

#[test]
fn a_peer_with_another_uid_gets_forbidden_and_a_close() {
    let fixture = Fixture::new();
    let mut config = fixture.server_config();
    config.peer_uid = rustix::process::getuid().as_raw() + 1;
    let _running = start(config, fixture.engine()).unwrap();
    let mut client = fixture.raw();
    let reply = client.recv().expect("a refusal");
    assert_eq!(
        (&reply["type"], &reply["code"]),
        (&json!("error"), &json!("forbidden"))
    );
    assert_eq!(client.recv(), None);
}

#[test]
fn status_and_queue_answer_their_documents_with_the_queued_request() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    let idle = fixture.ask(&json!({"type": "status"}));
    assert_eq!(idle["type"], "status");
    assert_eq!(idle["proto"], 1);
    assert_eq!(idle["mode"], "desk");
    assert_eq!(idle["host"]["name"], "fake");
    assert_eq!(idle["host"]["threads"], 8);
    assert_eq!(idle["running"], json!([]));
    assert_eq!(idle["queued"], json!([]));
    assert_eq!(
        fixture.ask(&json!({"type": "queue"})),
        json!({"type": "queue", "entries": []})
    );

    fixture.ask(&json!({"type": "hold_starts", "for_ms": null, "until": null}));
    let pipes = ClientPipes::new();
    let mut client = fixture.client();
    let mut run = fixture.run_request(false);
    run["label"] = json!("report");
    run["argv"] = json!(["printf", "hello"]);
    run["threads"] = json!({"min": 2, "max": 5});
    client.send_with(&run, pipes.fds());
    let id = client.recv_until("accepted")["id"].clone();
    let status = wait_for("a queued entry", || {
        let status = fixture.ask(&json!({"type": "status"}));
        (status["queued"].as_array().unwrap().len() == 1).then_some(status)
    });
    assert_eq!(
        (&status["queued"][0]["id"], &status["queued"][0]["reason"]),
        (&id, &json!("hold"))
    );
    assert_eq!(status["queued"][0]["label"], "report");
    assert_eq!(status["queued"][0]["command"], json!(["printf", "hello"]));
    assert_eq!(status["queued"][0]["threads"], 2);
    let queue = fixture.ask(&json!({"type": "queue"}));
    assert_eq!(queue["entries"].as_array().unwrap().len(), 1);
    assert_eq!(
        (&queue["entries"][0]["id"], &queue["entries"][0]["reason"]),
        (&id, &json!("hold"))
    );

    let mut gate = fixture.client();
    gate.send(&fixture.unit_gate());
    let gate_id = gate.recv_until("accepted")["id"].clone();
    let shard = wait_for("a queued shard", || {
        let status = fixture.ask(&json!({"type": "status"}));
        status["queued"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == gate_id)
            .cloned()
    });
    assert_eq!(shard["step"], "unit");
    assert_eq!(shard["threads"], 3);
}

#[test]
fn submit_run_and_gate_apply_exact_limits_over_the_socket() {
    let mut fixture = Fixture::new();
    let groups = Arc::new(FakeCgroups::new(CgroupSupport {
        controllers: Controllers {
            cpu: true,
            memory: true,
            pids: true,
        },
        can_create_child: true,
    }));
    fixture.cgroups = Some(groups.clone());
    let gate = fixture.unit_gate();
    let _running = fixture.start();

    let mut run = fixture.client();
    let pipes = ClientPipes::new();
    run.send_with(
        &json!({"type": "with_options", "options": {"limits": {"cpu": 2.5, "memory": "64MiB"}},
            "request": fixture.run_request(false)}),
        pipes.fds(),
    );
    let accepted = run.recv().unwrap();
    assert_eq!(accepted["type"], "accepted", "{accepted}");
    let pid = fixture.running_pid();
    let spawn = &fixture.jobs.fake.spawns()[0];
    let leaf = groups
        .leaf_of(spawn.cgroup_procs.as_ref().unwrap())
        .unwrap();
    assert_eq!(groups.leaf_limits()[&leaf].cpus, Some(2.5));
    // A stated run size gets at least 512 MiB of headroom.
    assert_eq!(
        groups.leaves()[&leaf].memory,
        Some(MemoryLimits {
            max_bytes: (64 + 512) << 20,
            swap_max_bytes: 0,
        })
    );
    fixture.finish(pid, 0);
    assert_eq!(run.recv_until("run_finished")["outcome"], "passed");
    fixture
        .clock
        .advance(fixture.machine().memory.sample_interval);

    let mut client = fixture.client();
    client.send(
        &json!({"type": "with_options", "options": {"limits": {"cpu": 8, "memory": "2GiB"}},
        "request": gate}),
    );
    let accepted = client.recv().unwrap();
    assert_eq!(accepted["type"], "accepted", "{accepted}");
    let pid = fixture.running_pid();
    assert_eq!(
        groups.request_limits()[accepted["id"].as_str().unwrap()],
        GroupLimits {
            cpus: Some(8.0),
            memory: Some(MemoryLimits {
                max_bytes: 2 * GIB,
                swap_max_bytes: 0
            }),
            weight: None,
        }
    );
    fixture.finish(pid, 0);
    assert_eq!(
        client.recv_until("gate_finished")["result"]["outcome"],
        "passed"
    );
}

#[test]
fn submit_run_relays_the_command_over_the_three_passed_descriptors_in_order() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    let mut pipes = ClientPipes::new();
    let mut client = fixture.client();
    client.send_with(&fixture.run_request(false), pipes.fds());
    assert_eq!(client.recv_until("accepted")["type"], "accepted");
    let pid = fixture.running_pid();
    let mut job_in = fixture.job_input(pid);

    fixture.print(pid, Channel::Stdout, b"to stdout\n");
    fixture.print(pid, Channel::Stderr, b"to stderr\n");
    pipes.stdin.write_all(b"from stdin\n").unwrap();
    assert_eq!(read_within(&mut pipes.stdout, 10), b"to stdout\n");
    assert_eq!(read_within(&mut pipes.stderr, 10), b"to stderr\n");
    assert_eq!(read_within(&mut job_in, 15), b"\x0b\0\0\0from stdin\n");

    fixture.print(pid, Channel::Stdout, b"last");
    fixture.finish(pid, 0);
    let finished = client.recv_until("run_finished");
    assert_eq!(
        (&finished["outcome"], &finished["exit_code"]),
        (&json!("passed"), &json!(0))
    );
    assert_eq!(client.recv(), None);
    assert_eq!(read_within(&mut pipes.stdout, 4), b"last");
}

#[test]
fn submit_run_without_exactly_three_descriptors_is_refused() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    let pipes = ClientPipes::new();
    let [a, b, c] = pipes.fds();
    for fds in [&[][..], &[a, b], &[a, b, c, a]] {
        let mut client = fixture.client();
        if fds.is_empty() {
            client.send(&fixture.run_request(false));
        } else {
            client.send_with_any(&fixture.run_request(false), fds);
        }
        let reply = client.recv().expect("a refusal");
        assert_eq!(reply["code"], "bad_request", "{} descriptors", fds.len());
        assert_eq!(client.recv(), None);
    }
    let reply = fixture.ask(
        &json!({"type": "with_options", "options": {"limits": {"cpu": 1}},
        "request": fixture.run_request(false)}),
    );
    assert_eq!(reply["type"], "error");
    assert_eq!(reply["code"], "bad_request");
    assert_eq!(
        reply["message"],
        "submit_run requires three descriptors, or none with `follow`"
    );

    let follow = json!({"type": "with_options", "options": {"follow": true},
        "request": fixture.run_request(false)});
    let mut client = fixture.client();
    client.send_with(&follow, pipes.fds());
    assert_eq!(client.recv().expect("a refusal")["code"], "bad_request");
    assert_eq!(client.recv(), None);
    assert_eq!(fixture.jobs.fake.spawns().len(), 0);

    let mut client = fixture.client();
    client.send_with(&json!({"type": "status"}), pipes.fds());
    assert_eq!(client.recv().expect("a refusal")["code"], "bad_request");
}

#[test]
fn fail_fast_run_that_cannot_start_answers_queued_and_closes() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    fixture.ask(&json!({"type": "hold_starts", "for_ms": null, "until": null}));
    let pipes = ClientPipes::new();
    let mut client = fixture.client();
    client.send_with(&fixture.run_request(true), pipes.fds());
    let accepted = client.recv().expect("accepted");
    assert_eq!(
        (&accepted["type"], &accepted["state"]),
        (&json!("accepted"), &json!("queued"))
    );
    let finished = client.recv_until("run_finished");
    assert_eq!(
        (
            &finished["id"],
            &finished["outcome"],
            &finished["exit_code"]
        ),
        (&accepted["id"], &json!("queued"), &json!(75))
    );
    assert_eq!(client.recv(), None);
}

#[test]
fn a_client_that_disconnects_and_attaches_within_client_grace_resumes_the_stream() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    fixture.ask(&json!({"type": "hold_starts", "for_ms": null, "until": null}));
    let first = ClientPipes::new();
    let mut client = fixture.client();
    client.send_with(&fixture.run_request(false), first.fds());
    let id = client.recv_until("accepted")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // With no event left to write, only the hang-up check can notice the disconnect.
    assert_eq!(client.recv_until("queued")["reason"], "hold");
    drop((client, first));
    wait_for("the detach", || {
        fixture.ledger_has("detached", &id).then_some(())
    });
    fixture.clock.advance(Duration::from_secs(20));

    let mut second = ClientPipes::new();
    let mut client = fixture.client();
    client.send_with(&json!({"type": "attach", "id": id}), second.fds());
    let accepted = client.recv().expect("accepted");
    assert_eq!(
        (&accepted["type"], &accepted["id"], &accepted["state"]),
        (&json!("accepted"), &json!(id), &json!("queued"))
    );
    // Past the grace measured from the disconnect, so only the re-attach keeps the request.
    fixture.clock.advance(Duration::from_secs(20));
    fixture.ask(&json!({"type": "release_starts"}));

    let pid = fixture.running_pid();
    fixture.print(pid, Channel::Stdout, b"resumed\n");
    assert_eq!(read_within(&mut second.stdout, 8), b"resumed\n");
    fixture.finish(pid, 0);
    let finished = client.recv_until("run_finished");
    assert_eq!(
        (
            &finished["id"],
            &finished["outcome"],
            &finished["exit_code"]
        ),
        (&json!(id), &json!("passed"), &json!(0))
    );
}

#[test]
fn a_disconnected_request_is_cancelled_after_client_grace_or_its_own_rejoin_time() {
    for (options, limit) in [
        (json!({}), 30),
        (json!({"rejoin_ms": 5000}), 5),
        (json!({"rejoin_ms": 60_000}), 60),
    ] {
        assert_cancelled_after(&options, limit * 1000);
    }
}

fn assert_cancelled_after(options: &Value, limit_ms: u64) {
    let fixture = Fixture::new();
    let _running = fixture.start();
    fixture.ask(&json!({"type": "hold_starts", "for_ms": null, "until": null}));
    let pipes = ClientPipes::new();
    let mut client = fixture.client();
    let submit = json!({"type": "with_options", "options": options,
        "request": fixture.run_request(false)});
    client.send_with(&submit, pipes.fds());
    let id = client.recv_until("accepted")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(client.recv_until("queued")["reason"], "hold");
    drop((client, pipes));
    wait_for("the detach", || {
        fixture.ledger_has("detached", &id).then_some(())
    });
    let waiting = |status: &Value| status["queued"].as_array().unwrap().len();
    fixture.clock.advance(Duration::from_millis(limit_ms - 1));
    for _ in 0..3 {
        assert_eq!(waiting(&fixture.ask(&json!({"type": "status"}))), 1);
    }
    fixture.clock.advance(Duration::from_millis(1));

    // Polled through status, since an attach would itself end the detached state.
    wait_for("the cancellation", || {
        (waiting(&fixture.ask(&json!({"type": "status"}))) == 0).then_some(())
    });
    let mut client = fixture.client();
    client.send(&json!({"type": "attach", "id": id}));
    let accepted = client.recv().expect("accepted");
    assert_eq!(accepted["state"], "finished");
    let finished = client.recv_until("run_finished");
    assert_eq!(
        (&finished["outcome"], &finished["exit_code"]),
        (&json!("cancelled"), &json!(130))
    );
    assert_eq!(fixture.jobs.fake.spawns().len(), 0);
}

#[test]
fn profile_use_then_status_shows_the_profile() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    let applied = fixture
        .ask(&json!({"type": "profile_use", "name": "gaming", "for_ms": null, "until": null}));
    assert_eq!(
        (&applied["type"], &applied["op"]),
        (&json!("applied"), &json!("profile_use"))
    );
    let status = fixture.ask(&json!({"type": "status"}));
    assert_eq!(status["mode"], "gaming");
    assert_eq!(
        status["profile"],
        json!({"name": "gaming", "source": "set", "until": null})
    );

    let unknown = fixture
        .ask(&json!({"type": "profile_use", "name": "absent", "for_ms": null, "until": null}));
    assert_eq!(unknown["code"], "unknown_profile");
    assert_eq!(fixture.ask(&json!({"type": "status"}))["mode"], "gaming");
}

#[test]
fn hold_starts_answers_applied_and_shows_in_status() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    assert_eq!(
        fixture.ask(&json!({"type": "status"}))["holds"]["starts"],
        Value::Null
    );
    let applied = fixture.ask(&json!({"type": "hold_starts", "for_ms": null, "until": null}));
    assert_eq!(
        (&applied["type"], &applied["op"]),
        (&json!("applied"), &json!("hold_starts"))
    );
    assert!(
        applied["detail"]
            .as_str()
            .is_some_and(|detail| !detail.is_empty())
    );
    assert_eq!(
        fixture.ask(&json!({"type": "status"}))["holds"]["starts"],
        json!({"until": null})
    );
}

#[test]
fn gate_detail_describes_a_finished_gate() {
    let fixture = Fixture::new();
    fs::write(
        fixture.repo.join("airspace.toml"),
        "version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n",
    )
    .unwrap();
    let _running = fixture.start();
    let mut client = fixture.client();
    client.send(&json!({
        "type": "submit_gate", "repo": fixture.repo, "gate": "default", "steps": [],
        "base": null, "env": {}, "fallback_argv": null, "fail_fast": false,
        "deadline_ms": null, "guard": "off", "label": "detail", "client": "test",
    }));
    let id = client.recv_until("accepted")["id"].clone();
    let pid = fixture.running_pid();
    fixture.finish(pid, 0);
    let finished = client.recv_until("gate_finished");
    assert_eq!(
        (
            &finished["result"]["outcome"],
            &finished["result"]["exit_code"]
        ),
        (&json!("passed"), &json!(0))
    );

    let detail = fixture.ask(&json!({"type": "gate_detail", "id": id}));
    assert_eq!(detail["type"], "gate_detail");
    assert_eq!(detail["id"], id);
    assert_eq!(detail["repo"], json!(fixture.repo));
    assert_eq!(detail["gate"], "default");
    assert_eq!(detail["label"], "detail");
    assert_eq!(detail["client"], "test");
    assert_eq!(
        (&detail["state"], &detail["outcome"]),
        (&json!("finished"), &json!("passed"))
    );
    assert_eq!(detail["steps"].as_array().unwrap().len(), 1);
    assert_eq!(
        (&detail["steps"][0]["step"], &detail["steps"][0]["state"]),
        (&json!("unit"), &json!("passed"))
    );
    assert_eq!(detail["result"], finished["result"]);
}

#[test]
fn start_makes_the_directory_private_and_the_socket_owner_only() {
    let fixture = Fixture::new();
    let dir = fixture.socket.parent().unwrap();
    fs::create_dir_all(dir).unwrap();
    fs::set_permissions(dir, Permissions::from_mode(0o755)).unwrap();
    let stale = UnixListener::bind(&fixture.socket).unwrap();
    drop(stale);
    let _running = fixture.start();
    assert_eq!(fs::metadata(dir).unwrap().mode() & 0o777, 0o700);
    let socket = fs::symlink_metadata(&fixture.socket).unwrap();
    assert!(socket.file_type().is_socket());
    assert_eq!(socket.mode() & 0o777, 0o600);
    assert_eq!(fixture.ask(&json!({"type": "status"}))["type"], "status");
}

#[test]
fn start_creates_a_missing_socket_directory_with_mode_0700() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    assert_eq!(
        fs::metadata(fixture.socket.parent().unwrap())
            .unwrap()
            .mode()
            & 0o777,
        0o700
    );
}

#[test]
fn start_leaves_a_file_that_is_not_a_socket_and_fails() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.socket.parent().unwrap()).unwrap();
    fs::write(&fixture.socket, "keep").unwrap();
    let error = start(fixture.server_config(), fixture.engine())
        .err()
        .unwrap();
    assert!(
        matches!(error, ServeError::NotASocket(ref path) if *path == fixture.socket),
        "{error}"
    );
    assert_eq!(fs::read_to_string(&fixture.socket).unwrap(), "keep");
}

#[test]
fn start_refuses_a_socket_directory_owned_by_another_uid() {
    let dir = Path::new("/");
    let expected_owner = fs::metadata(dir).unwrap().uid();
    if rustix::process::getuid().as_raw() == expected_owner {
        return;
    }
    let fixture = Fixture::new();
    let mut config = fixture.server_config();
    config.socket = dir.join("airspace-server-test.sock");
    let error = start(config, fixture.engine()).err().unwrap();
    assert!(
        matches!(error, ServeError::ForeignDirectory { ref path, owner } if path == dir && owner == expected_owner),
        "{error}"
    );
}

#[test]
fn socket_path_follows_the_names_and_paths_contract() {
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).into())
        }
    };
    assert_eq!(
        socket_path(env(&[
            ("AIRSPACE_SOCKET", "/x/s.sock"),
            ("XDG_RUNTIME_DIR", "/r")
        ])),
        Path::new("/x/s.sock")
    );
    assert_eq!(
        socket_path(env(&[("AIRSPACE_SOCKET", ""), ("XDG_RUNTIME_DIR", "/r")])),
        Path::new("/r/airspace/aspc.sock")
    );
    let uid = rustix::process::getuid().as_raw();
    assert_eq!(
        socket_path(env(&[("XDG_RUNTIME_DIR", "")])),
        PathBuf::from(format!("/run/user/{uid}/airspace/aspc.sock"))
    );
    assert_eq!(
        socket_path(env(&[])),
        PathBuf::from(format!("/run/user/{uid}/airspace/aspc.sock"))
    );
}

#[test]
fn send_with_fds_refuses_any_count_but_three() {
    let (left, mut right) = UnixStream::pair().unwrap();
    let file = tempfile::tempfile().unwrap();
    for count in [0, 1, 2, 4] {
        let fds = vec![file.as_fd(); count];
        let error = send_with_fds(left.as_fd(), b"x\n", &fds).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidInput, "{count} descriptors");
    }
    right.set_nonblocking(true).unwrap();
    assert_eq!(
        right.read(&mut [0; 4]).unwrap_err().kind(),
        ErrorKind::WouldBlock
    );
}

#[test]
fn recv_with_fds_accepts_three_or_none_and_refuses_other_counts() {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<File> = (0..4)
        .map(|index| File::create(dir.path().join(index.to_string())).unwrap())
        .collect();
    let fds: Vec<BorrowedFd<'_>> = files.iter().map(AsFd::as_fd).collect();

    let (left, right) = UnixStream::pair().unwrap();
    send_with_fds(left.as_fd(), b"abc", &fds[..3]).unwrap();
    let mut buf = [0; 8];
    let (read, received) = recv_with_fds(right.as_fd(), &mut buf).unwrap();
    assert_eq!(&buf[..read], b"abc");
    let received = received.expect("three descriptors");
    for (index, fd) in received.into_iter().enumerate() {
        File::from(fd).write_all(b"seen").unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join(index.to_string())).unwrap(),
            "seen"
        );
    }

    (&left).write_all(b"plain").unwrap();
    let (read, received) = recv_with_fds(right.as_fd(), &mut buf).unwrap();
    assert_eq!((&buf[..read], received.is_none()), (&b"plain"[..], true));

    for count in [1, 2, 4] {
        let mut sender = Client {
            reader: BufReader::new(left.try_clone().unwrap()),
            stream: left.try_clone().unwrap(),
        };
        sender.send_with_any(&json!({}), &fds[..count]);
        let error = recv_with_fds(right.as_fd(), &mut buf).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData, "{count} descriptors");
    }
}

#[test]
fn retrying_a_gate_token_follows_the_original_request() {
    let fixture = Fixture::new();
    let request = json!({
        "type":"submit_gate", "submission_token":"one-gate", "repo":fixture.repo,
        "gate":"default", "steps":[], "env":{}, "fallback_argv":["true"],
        "fail_fast":false, "guard":"off"
    });
    let mut engine = fixture.engine();
    let id = engine
        .submit_gate(serde_json::from_value(request.clone()).unwrap())
        .unwrap();
    let _running = start(fixture.server_config(), engine).unwrap();
    let pid = fixture.running_pid();
    let mut retry = fixture.client();
    retry.send(&request);
    assert_eq!(retry.recv_until("accepted")["id"], id.as_str());
    fixture.finish(pid, 0);
    let finished = retry.recv_until("gate_finished");
    assert_eq!(finished["result"]["outcome"], "passed");
    assert_eq!(fixture.jobs.fake.spawns().len(), 1);
}

#[test]
fn rejected_token_cannot_cancel_the_owner_of_an_explicit_id() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    let pipes = ClientPipes::new();
    let mut request = fixture.run_request(false);
    request["id"] = json!("r-reused");
    request["submission_token"] = json!("first");
    let mut owner = fixture.client();
    owner.send_with(&request, pipes.fds());
    let pid = fixture.running_pid();
    let mut other = fixture.client();
    request["submission_token"] = json!("second");
    request["argv"] = json!(["false"]);
    other.send_with(&request, pipes.fds());
    assert_eq!(other.recv_until("error")["code"], "bad_request");
    let cancel = fixture.ask(&json!({"type":"cancel_submission","submission_token":"second", "fingerprint":fingerprint(&request)}));
    assert_eq!(cancel["code"], "unknown_id");
    assert_eq!(fixture.jobs.fake.signals(), []);
    fixture.finish(pid, 0);
    assert_eq!(owner.recv_until("run_finished")["outcome"], "passed");
}

#[test]
fn token_cancel_waits_for_exit_and_preserves_the_owner_stream() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    let pipes = ClientPipes::new();
    let mut request = fixture.run_request(false);
    request["submission_token"] = json!("cancel-me");
    let mut owner = fixture.client();
    owner.send_with(&request, pipes.fds());
    let pid = fixture.running_pid();
    let mut cancel = fixture.client();
    cancel.send(&json!({"type":"cancel_submission","submission_token":"cancel-me", "fingerprint":fingerprint(&request)}));
    wait_for("stop signal", || fixture.jobs.fake.signals().pop());
    assert_eq!(
        poll(
            &mut [PollFd::new(&cancel.stream, PollFlags::IN)],
            Some(&Timespec::default())
        )
        .unwrap(),
        0
    );
    fixture.finish(pid, 0);
    let result = cancel.recv_until("run_finished");
    assert_eq!(result["outcome"], "cancelled");
    assert_eq!(result["exit_code"], 130);
    assert_eq!(owner.recv_until("run_finished"), result);
}

fn fingerprint(value: &Value) -> String {
    serde_json::from_value::<airspace_proto::Request>(value.clone())
        .unwrap()
        .submission_fingerprint()
        .unwrap()
}

#[test]
fn conflicting_token_cannot_follow_or_cancel_the_original_submission() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    let pipes = ClientPipes::new();
    let mut request = fixture.run_request(false);
    request["submission_token"] = json!("shared");
    let mut owner = fixture.client();
    owner.send_with(&request, pipes.fds());
    let pid = fixture.running_pid();
    request["argv"] = json!(["false"]);
    for op in ["cancel_submission", "attach_submission"] {
        let reply = fixture.ask(&json!({
            "type":op, "submission_token":"shared", "fingerprint":fingerprint(&request)
        }));
        assert_eq!(reply["code"], "submission_conflict");
    }
    let missing = fixture.ask(&json!({"type":"cancel_submission", "submission_token":"shared"}));
    assert_eq!(missing["code"], "bad_request");
    assert_eq!(fixture.jobs.fake.signals(), []);
    fixture.finish(pid, 0);
    assert_eq!(owner.recv_until("run_finished")["outcome"], "passed");
}

fn write_oversized_lint_repo(fixture: &Fixture) {
    fs::write(
        fixture.repo.join("airspace.toml"),
        "version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n[lint]\ngate = 'fail'\n",
    )
    .unwrap();
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "commit",
            "--allow-empty",
            "-qm",
            "base",
        ],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&fixture.repo)
                .status()
                .unwrap()
                .success()
        );
    }
    fs::write(
        fixture.repo.join("large_test.go"),
        format!(
            "package large\n{}",
            "var _ = \"/tmp/shared\"\n".repeat(10_000)
        ),
    )
    .unwrap();
}

#[test]
fn oversized_gate_result_fits_socket_and_keeps_full_ledger_record() {
    let fixture = Fixture::new();
    write_oversized_lint_repo(&fixture);

    let _running = fixture.start();
    let mut owner = fixture.client();
    owner.send(&json!({
        "type":"submit_gate", "submission_token":"large", "repo":fixture.repo,
        "gate":"default", "steps":[], "base":"HEAD", "env":{},
        "fail_fast":false, "guard":"off"
    }));
    let id = owner.recv_until("accepted")["id"].clone();
    let terminal = owner.recv_until("gate_finished");
    assert!(Client::line(&terminal).len() <= airspace_proto::MAX_LINE_BYTES);
    assert!(matches!(
        serde_json::from_value::<airspace_proto::Message>(terminal.clone()).unwrap(),
        airspace_proto::Message::Response(airspace_proto::Response::GateFinishedSummary(_))
    ));
    let result = &terminal["result"];
    assert_eq!(result["id"], id);
    assert_eq!(result["outcome"], "failed");
    assert_eq!(result["exit_code"], 1);
    assert_eq!(
        result["ledger_record"]["path"],
        json!(fixture.state.join("ledger.jsonl"))
    );
    assert_eq!(result["ledger_record"]["id"], id);
    assert_eq!(result["lint"][0]["severity"], "error");

    let mut follower = fixture.client();
    follower.send(&json!({"type":"attach", "id":id}));
    assert_eq!(&follower.recv_until("gate_finished")["result"], result);
    let ledger = fs::read_to_string(fixture.state.join("ledger.jsonl")).unwrap();
    let full = ledger
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|line| line["rec"]["type"] == "request_finished")
        .unwrap();
    assert_eq!(
        full["rec"]["result"]["lint"].as_array().unwrap().len(),
        10_000
    );
    assert!(full["rec"]["result"].get("ledger_record").is_none());
}

#[test]
fn oversized_read_only_reply_is_a_truncation_not_an_unknown_outcome() {
    let fixture = Fixture::new();
    write_oversized_lint_repo(&fixture);
    let _running = fixture.start();
    let mut owner = fixture.client();
    owner.send(&json!({
        "type":"submit_gate", "submission_token":"large-detail", "repo":fixture.repo,
        "gate":"default", "steps":[], "base":"HEAD", "env":{},
        "fail_fast":false, "guard":"off"
    }));
    let id = owner.recv_until("accepted")["id"].clone();
    owner.recv_until("gate_finished");

    let reply = fixture.ask(&json!({"type":"gate_detail", "id":id}));
    assert_eq!(reply["type"], "error");
    assert_eq!(reply["code"], "result_truncated");
}

#[test]
fn a_control_row_names_the_caller_from_the_socket_and_the_sent_reason() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    let hold = json!({"type": "hold_starts", "for_ms": null, "until": null});
    let last_control = || {
        let ledger = fs::read_to_string(fixture.state.join("ledger.jsonl")).unwrap();
        let mut row = ledger
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["rec"].take())
            .rfind(|record| record["type"] == "control")
            .unwrap();
        row.as_object_mut().unwrap().remove("ts");
        row
    };

    let refused = fixture.ask(
        &json!({"type": "with_options", "options": {"reason": "a\nb"},
        "request": hold}),
    );
    assert_eq!(refused["code"], "bad_request", "{refused}");
    assert_eq!(
        fixture.ask(&json!({"type": "status"}))["holds"]["starts"],
        Value::Null
    );
    let row = last_control();
    assert_eq!(row.get("reason"), None);
    assert!(
        row["result"]
            .as_str()
            .unwrap()
            .contains("control characters"),
        "{row}"
    );

    let applied = fixture.ask(
        &json!({"type": "with_options", "options": {"reason": "testing"},
        "request": hold}),
    );
    assert_eq!(applied["type"], "applied", "{applied}");
    assert_eq!(
        last_control(),
        json!({"type": "control", "op": "hold_starts", "caller": "local", "target": "starts",
            "uid": rustix::process::getuid().as_raw(), "pid": std::process::id(),
            "client": "aspc", "reason": "testing", "result": "applied"})
    );
}

#[test]
fn a_cancel_through_the_daemon_is_recorded_with_who_asked_and_why() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    let pipes = ClientPipes::new();
    let mut owner = fixture.client();
    owner.send_with(&fixture.run_request(false), pipes.fds());
    let id = owner.recv_until("accepted")["id"].clone();
    let pid = fixture.running_pid();

    let mut canceller = fixture.client();
    canceller.send(
        &json!({"type": "with_options", "options": {"reason": "testing"},
        "request": {"type": "cancel", "id": id}}),
    );
    let row = wait_for("the control row", || {
        let ledger = fs::read_to_string(fixture.state.join("ledger.jsonl")).unwrap();
        ledger
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .map(|mut frame| frame["rec"].take())
            .find(|record| record["type"] == "control")
    });
    assert_eq!(
        (
            &row["op"],
            &row["target"],
            &row["client"],
            &row["reason"],
            &row["result"]
        ),
        (
            &json!("cancel"),
            &id,
            &json!("aspc"),
            &json!("testing"),
            &json!("applied")
        )
    );
    assert_eq!(row["uid"], rustix::process::getuid().as_raw());
    assert_eq!(row["pid"], std::process::id());
    fixture.finish(pid, 0);
}

#[test]
fn a_status_over_one_frame_is_named_and_can_still_be_read_in_pages() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    let mut request = fixture.run_request(false);
    request["argv"] = json!(["cat", "x".repeat(600 * 1024)]);
    let pipes: Vec<_> = (0..2).map(|_| ClientPipes::new()).collect();
    let _owners: Vec<_> = pipes
        .iter()
        .map(|pipes| {
            let mut owner = fixture.client();
            owner.send_with(&request, pipes.fds());
            owner.recv_until("accepted");
            owner
        })
        .collect();
    fixture.running_pid();
    fixture
        .clock
        .advance(fixture.machine().memory.startup_settle);
    wait_for("both jobs", || {
        (fixture.jobs.fake.running().len() == 2).then_some(())
    });

    let full = fixture.ask(&json!({"type": "status"}));
    assert_eq!(full["code"], "result_truncated", "{full}");
    let message = full["message"].as_str().unwrap();
    assert!(message.contains("--section"), "{message}");

    let short = fixture.ask(&json!({"type": "status_page", "limit": 1}));
    assert_eq!(short["type"], "status");
    assert_eq!(short["running"].as_array().unwrap().len(), 1);
    assert_eq!(short["facts"]["totals"]["running"], 2);

    let first = fixture.ask(&json!({"type": "status_page", "section": "running", "limit": 1}));
    let second = fixture.ask(&json!({"type": "status_page", "section": "running",
        "after": first["next"], "limit": 1}));
    assert_eq!(first["next"], first["rows"][0]["job"]);
    // Two such rows exceed one page, so it ends early however many rows were asked for.
    let capped = fixture.ask(&json!({"type": "status_page", "section": "running", "limit": 200}));
    assert_eq!(
        capped["rows"].as_array().map(Vec::len),
        Some(1),
        "{}",
        capped["type"]
    );
    assert_eq!(capped["next"], first["next"]);
    assert_eq!(second["next"], Value::Null);
    assert_ne!(first["rows"][0]["job"], second["rows"][0]["job"]);

    for refused in [
        json!({"type": "status_page", "section": "holds", "limit": 20}),
        json!({"type": "status_page", "limit": 0}),
        json!({"type": "status_page", "limit": 201}),
    ] {
        assert_eq!(fixture.ask(&refused)["code"], "bad_request", "{refused}");
    }
    let ledger = fs::read_to_string(fixture.state.join("ledger.jsonl")).unwrap();
    assert!(!ledger.contains("status_page"));
}

fn block(fixture: &Fixture, level: &str) {
    let reply = fixture.ask(
        &json!({"type": "maintenance", "action": "block", "level": level,
        "owner": "upgrade-1", "for_ms": 60_000}),
    );
    assert_eq!(
        (&reply["type"], &reply["op"]),
        (&json!("applied"), &json!("maintenance_block")),
        "{reply}"
    );
}

#[test]
fn every_new_submission_is_refused_while_the_block_is_set_and_takes_no_token() {
    let fixture = Fixture::new();
    fs::write(
        fixture.repo.join("airspace.toml"),
        "version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n",
    )
    .unwrap();
    let _running = fixture.start();
    let mut run = fixture.run_request(false);
    run["submission_token"] = json!("t-run");
    let gate = json!({"type": "submit_gate", "submission_token": "t-gate", "repo": fixture.repo,
        "gate": "default", "steps": [], "base": null, "env": {}, "fallback_argv": null,
        "fail_fast": false, "deadline_ms": null, "guard": "off", "label": null, "client": null});
    // A scan of this unknown base would fail with another code.
    let mut linted = gate.clone();
    linted["base"] = json!("no-such-base");
    let repro = json!({"type": "submit_repro", "submission_token": "t-repro", "id": "g-1",
        "step": null, "shard": 1, "label": null});
    let prove = json!({"type": "serial_prove", "submission_token": "t-prove",
        "repo": fixture.repo, "step": "unit", "unit": "one", "runs": 1, "seed": null,
        "label": null, "client": null});
    let null = File::open("/dev/null").unwrap();
    let submit = |request: &Value| {
        let mut client = fixture.client();
        if request["type"] == "submit_run" {
            client.send_with(request, [null.as_fd(); 3]);
        } else {
            client.send(request);
        }
        client.recv().unwrap()
    };
    for level in ["drain", "stop"] {
        block(&fixture, level);
        for request in [&run, &gate, &linted, &repro, &prove] {
            assert_eq!(
                submit(request),
                json!({"type": "error", "code": "maintenance", "message":
                    "airspace is being upgraded and accepts no new work until \
                     2026-12-11T00:01:00Z at the latest"}),
                "{request}"
            );
            let attach = json!({"type": "attach_submission",
                "submission_token": request["submission_token"]});
            assert_eq!(fixture.ask(&attach)["code"], "unknown_id");
        }
    }
    let ledger = fs::read_to_string(fixture.state.join("ledger.jsonl")).unwrap();
    assert!(!ledger.contains("request_submitted"), "{ledger}");

    let open = json!({"type": "maintenance", "action": "open", "owner": "upgrade-1"});
    assert_eq!(fixture.ask(&open)["type"], "applied");
    assert_eq!(submit(&run)["type"], "accepted");
    fixture.finish(fixture.running_pid(), 0);
}

#[test]
fn accepted_work_is_attached_retried_and_cancelled_during_the_block() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    let mut submit = fixture.run_request(false);
    submit["submission_token"] = json!("t-1");
    let null = File::open("/dev/null").unwrap();
    let mut first = fixture.client();
    first.send_with(&submit, [null.as_fd(); 3]);
    let accepted = first.recv().unwrap();
    assert_eq!(accepted["type"], "accepted");
    let pid = fixture.running_pid();
    block(&fixture, "stop");

    let mut again = fixture.client();
    again.send_with(&submit, [null.as_fd(); 3]);
    assert_eq!(again.recv().unwrap()["id"], accepted["id"]);
    let mut attached = fixture.client();
    attached.send(&json!({"type": "attach", "id": accepted["id"]}));
    assert_eq!(attached.recv().unwrap()["id"], accepted["id"]);
    let status = fixture.ask(&json!({"type": "status"}));
    assert_eq!(
        status["facts"]["notes"],
        json!([
            "airspace is being upgraded: nothing new is accepted or started until \
                2026-12-11T00:01:00Z; set by upgrade-1: aspc upgrade"
        ])
    );
    assert_eq!(fixture.jobs.fake.spawns().len(), 1);
    let mut cancel = fixture.client();
    cancel.send(&json!({"type": "cancel", "id": accepted["id"]}));
    wait_for("the signal", || {
        (!fixture.jobs.fake.signals().is_empty()).then_some(())
    });
    fixture.finish(pid, 143);
    assert_eq!(cancel.recv().unwrap()["type"], "applied");
    assert_eq!(first.recv_until("run_finished")["outcome"], "cancelled");
    assert_eq!(attached.recv_until("run_finished")["outcome"], "cancelled");
}

#[test]
fn a_second_owner_is_refused_over_the_socket_with_the_first_one_named() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    block(&fixture, "drain");
    for action in ["block", "open"] {
        let reply = fixture.ask(&json!({"type": "maintenance", "action": action,
            "level": "stop", "owner": "upgrade-2"}));
        assert_eq!(
            reply,
            json!({"type": "error", "code": "forbidden", "message":
                "the maintenance block belongs to upgrade-1; it ends at 2026-12-11T00:01:00Z"})
        );
    }
}

#[test]
fn a_restarted_daemon_keeps_the_block_and_accepts_work_once_it_ends() {
    let fixture = Fixture::new();
    let mut before = fixture.engine();
    let request = json!({"type": "maintenance", "action": "block", "level": "drain",
        "owner": "upgrade-1", "for_ms": 60_000});
    before
        .control(serde_json::from_value(request).unwrap(), CallerKind::Local)
        .unwrap();
    drop(before);
    let _running = fixture.start();
    let mut submit = fixture.run_request(false);
    submit["submission_token"] = json!("t-1");
    let null = File::open("/dev/null").unwrap();
    let send = || {
        let mut client = fixture.client();
        client.send_with(&submit, [null.as_fd(); 3]);
        client.recv().unwrap()
    };
    assert_eq!(send()["code"], "maintenance");
    fixture.clock.advance(Duration::from_secs(60));
    assert_eq!(send()["type"], "accepted");
    fixture.finish(fixture.running_pid(), 0);
}

#[test]
fn a_repro_of_a_pruned_run_says_that_its_files_are_gone() {
    let fixture = Fixture::new();
    let _running = fixture.start();
    let null = File::open("/dev/null").unwrap();
    let mut client = fixture.client();
    client.send_with(&fixture.run_request(false), [null.as_fd(); 3]);
    let id = client.recv().unwrap()["id"].as_str().unwrap().to_owned();
    fixture.finish(fixture.running_pid(), 0);
    client.recv_until("run_finished");
    drop(client);
    fixture.clock.advance(Duration::from_secs(8 * 24 * 60 * 60));
    let folder = fixture.state.join("runs").join(&id);
    wait_for("the folder to go", || (!folder.exists()).then_some(()));
    let reply = fixture.ask(
        &json!({"type": "submit_repro", "id": id, "step": null, "shard": 1,
        "label": null}),
    );
    assert_eq!(reply["code"], "bad_request");
    assert_eq!(
        reply["message"],
        format!(
            "the files of {id} are gone, so it cannot be run again; airspace removes a run's \
             files 7 days after it ends"
        )
    );
    let why = fixture.ask(&json!({"type": "why", "id": id}));
    assert_eq!(why["finish"]["run_dir_gone"], true, "{why}");
}

#[test]
fn a_wait_history_over_one_frame_is_refused_whole_and_read_in_pages() {
    let fixture = Fixture::new();
    let mut before = fixture.engine();
    let mut request = fixture.run_request(false);
    request["id"] = json!("big");
    before
        .submit_run_with(
            serde_json::from_value(request).unwrap(),
            &RequestOptions::default(),
            None,
        )
        .unwrap();
    drop(before);
    // The history of a request the daemon knows, too long to write by waiting.
    let rows: String = (0..400)
        .map(|at| {
            let row = json!({"ts": EPOCH, "event": "wait", "id": "big", "job": "big",
                "kind": "run", "repo": null, "gate": null, "step": null, "shard": null,
                "reason": "cpu", "detail": format!("{at} {}", "x".repeat(5_000)), "position": 1,
                "queue_depth": 1, "busy_threads": 0.0, "threads": 8, "mem_available": 0,
                "mode": "default", "waited_ms": null});
            format!("{row}\n")
        })
        .collect::<Vec<_>>()
        .concat();
    fs::write(fixture.state.join("waits.jsonl"), rows).unwrap();
    let _running = fixture.start();

    let whole = fixture.ask(&json!({"type": "why", "id": "big"}));
    assert_eq!(whole["code"], "result_truncated", "{whole}");

    let mut details = Vec::new();
    let mut after = Value::Null;
    let mut pages = 0;
    loop {
        let page =
            fixture.ask(&json!({"type": "why_page", "id": "big", "after": after, "limit": 200}));
        assert_eq!(page["type"], "why_page", "{page}");
        pages += 1;
        details.extend(page["waits"].as_array().unwrap().iter().map(|wait| {
            let detail = wait["detail"].as_str().unwrap();
            detail.split(' ').next().unwrap().to_owned()
        }));
        after = page["next"].clone();
        if after.is_null() {
            break;
        }
    }
    assert!(pages > 2, "the byte limit must end pages early: {pages}");
    let expected: Vec<String> = (0..400).map(|at| at.to_string()).collect();
    assert_eq!(details, expected);
}
