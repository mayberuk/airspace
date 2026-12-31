//! Runs of real commands followed over the socket of a daemon that is a process of its own.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, IoSliceMut, PipeReader, Read as _, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use airspace_decl::GoLister;
use airspace_engine::{Engine, EngineDeps};
use airspace_host::fake::{FakeHost, FakePorts};
use airspace_host::{
    Channel, CpuTimes, HostError, HostProbe, LinuxHost, LogFollower, MemInfo, Pressure,
    SessionUsage, ShimProgram, StartToken, SystemClock,
};
use airspace_model::{CpuList, HostFacts, HostSnapshot, MachineConfig, PressureSample, WallIds};
use airspace_server::{ServerConfig, send_with_fds, start};
use jiff::tz::TimeZone;
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
use serde_json::{Value, json};

const GIB: u64 = 1 << 30;
const WAIT: Duration = Duration::from_secs(20);
const MACHINE: &str = "[enforcement]\nmode = 'advisory'\nconflicts = []\n";
const DAEMON: &str = "__daemon";
const SHIM: &str = "__shim";

/// Arguments that make this test program run one of the two entries below.
fn entry(name: &str, marker: &str) -> Vec<OsString> {
    let harness = [
        "--exact",
        "--quiet",
        "--nocapture",
        "--test-threads=1",
        "--",
    ];
    let words = [&[name][..], &harness, &[marker]].concat();
    words.into_iter().map(OsString::from).collect()
}

#[test]
fn shim_entry() {
    let args: Vec<OsString> = std::env::args_os().collect();
    if let Some(at) = args.iter().position(|arg| arg == SHIM) {
        std::process::exit(airspace_host::shim_main(args[at + 1..].iter().cloned()));
    }
}

#[test]
fn daemon_entry() {
    if std::env::args_os().any(|arg| arg == DAEMON) {
        let path = |name: &str| PathBuf::from(std::env::var_os(name).unwrap());
        serve(
            &path("AIRSPACE_STATE_DIR"),
            &path("AIRSPACE_SOCKET"),
            &path("AIRSPACE_CONFIG"),
        );
    }
}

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

/// The real processes of a host whose load never delays a start.
struct IdleHost {
    idle: FakeHost,
    real: Arc<LinuxHost>,
}

impl HostProbe for IdleHost {
    fn facts(&self) -> Result<HostFacts, HostError> {
        self.idle.facts()
    }

    fn cpu_times(&self) -> Result<BTreeMap<u32, CpuTimes>, HostError> {
        self.idle.cpu_times()
    }

    fn meminfo(&self) -> Result<MemInfo, HostError> {
        self.idle.meminfo()
    }

    fn pressure(&self) -> Result<Pressure, HostError> {
        self.idle.pressure()
    }

    fn start_token(&self, pid: u32) -> Result<Option<StartToken>, HostError> {
        self.real.start_token(pid)
    }

    fn boot_id(&self) -> Result<String, HostError> {
        self.real.boot_id()
    }

    fn session_usage(&self, sid: u32) -> Result<SessionUsage, HostError> {
        self.real.session_usage(sid)
    }
}

fn serve(state: &Path, socket: &Path, config_path: &Path) {
    let facts = HostFacts {
        name: "idle".into(),
        threads: 8,
        mem_total: 16 * GIB,
        l3_cpu0: CpuList::parse("0-7").unwrap(),
    };
    let snapshot = HostSnapshot {
        sampled_at: "2026-12-11T00:00:00Z".parse().unwrap(),
        cpu_busy: (0..8).map(|cpu| (cpu, 0.0)).collect(),
        mem_available: 16 * GIB,
        mem_total: 16 * GIB,
        psi_cpu: PressureSample::default(),
        psi_memory: PressureSample::default(),
    };
    let text = fs::read_to_string(config_path).unwrap();
    let config = MachineConfig::resolve_with_state_dir(Some(&text), &facts, state).unwrap();
    let real = Arc::new(LinuxHost::with_roots(
        "/proc",
        "/sys",
        ShimProgram {
            program: std::env::current_exe().unwrap(),
            args: entry("shim_entry", SHIM),
        },
    ));
    let server = ServerConfig::new(socket.to_path_buf(), &config, state);
    let engine = Engine::open(EngineDeps {
        temp_root: state.parent().unwrap().to_path_buf(),
        state_dir: state.to_path_buf(),
        config_path: config_path.to_path_buf(),
        config,
        clock: Arc::new(SystemClock::new()),
        host: Arc::new(IdleHost {
            idle: FakeHost::new(facts, snapshot),
            real: real.clone(),
        }),
        cgroups: None,
        spawner: real,
        ports: Arc::new(FakePorts::new()),
        ids: Arc::new(WallIds),
        go: Arc::new(NoGo),
        in_process: false,
        zone: TimeZone::UTC,
    })
    .unwrap();
    panic!("{}", start(server, engine).unwrap().wait());
}

struct Daemon {
    dir: tempfile::TempDir,
    process: Child,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.kill();
    }
}

impl Daemon {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("machine.toml"), MACHINE).unwrap();
        let process = Self::launch(dir.path());
        Self { dir, process }
    }

    fn paths(dir: &Path) -> [(&'static str, PathBuf); 3] {
        [
            ("AIRSPACE_STATE_DIR", dir.join("state")),
            ("AIRSPACE_SOCKET", dir.join("run/aspc.sock")),
            ("AIRSPACE_CONFIG", dir.join("machine.toml")),
        ]
    }

    fn launch(dir: &Path) -> Child {
        let mut process = Command::new(std::env::current_exe().unwrap())
            .args(entry("daemon_entry", DAEMON))
            .envs(Self::paths(dir))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + WAIT;
        while UnixStream::connect(dir.join("run/aspc.sock")).is_err() {
            assert_eq!(process.try_wait().unwrap(), None, "the daemon ended");
            assert!(Instant::now() < deadline, "the daemon does not listen");
            thread::sleep(Duration::from_millis(5));
        }
        process
    }

    fn kill(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }

    fn restart(&mut self) {
        self.kill();
        self.process = Self::launch(self.dir.path());
    }

    fn client(&self) -> Client {
        let stream = UnixStream::connect(self.dir.path().join("run/aspc.sock")).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut client = Client(stream);
        client.send(&json!({"type": "hello", "proto": 1, "client": "test",
            "client_version": "0"}));
        assert_eq!(client.next().0["type"], "hello");
        client
    }

    /// Ends by itself after 20 s, so a failed test leaves no command behind.
    fn run(&self, script: &str) -> Value {
        let mut env = BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]);
        for (key, path) in Self::paths(self.dir.path()) {
            env.insert(key.into(), path.display().to_string());
        }
        json!({
            "type": "submit_run", "argv": ["timeout", "20", "/bin/sh", "-c", script],
            "cwd": self.dir.path(), "env": env, "threads": {"min": 1, "max": 1},
            "mem_bytes": null, "label": null, "fail_fast": false, "preemptible": true, "id": null,
        })
    }

    fn follow(&self, request: &Value) -> Client {
        let mut client = self.client();
        client.send(&json!({"type": "with_options", "options": {"follow": true},
            "request": request}));
        client
    }

    fn starts(&self) -> Vec<Value> {
        let ledger = fs::read_to_string(self.dir.path().join("state/ledger.jsonl")).unwrap();
        start_rows(&ledger)
    }
}

fn start_rows(ledger: &str) -> Vec<Value> {
    ledger
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["rec"].take())
        .filter(|record| record["type"] == "job_started")
        .collect()
}

struct Client(UnixStream);

impl Client {
    fn send(&mut self, value: &Value) {
        self.0.write_all(format!("{value}\n").as_bytes()).unwrap();
    }

    fn send_with(&mut self, value: &Value, stdio: &[OwnedFd; 3]) {
        let line = format!("{value}\n");
        let fds: Vec<_> = stdio.iter().map(|fd| fd.as_fd()).collect();
        let sent = send_with_fds(self.0.as_fd(), line.as_bytes(), &fds).unwrap();
        self.0.write_all(&line.as_bytes()[sent..]).unwrap();
    }

    /// The next message with the descriptors that came beside it.
    fn next(&mut self) -> (Value, Vec<OwnedFd>) {
        let (mut line, mut fds) = (Vec::new(), Vec::new());
        while line.last() != Some(&b'\n') {
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
            let mut control = RecvAncillaryBuffer::new(&mut space);
            let mut byte = [0];
            let read = recvmsg(
                &self.0,
                &mut [IoSliceMut::new(&mut byte)],
                &mut control,
                RecvFlags::CMSG_CLOEXEC,
            )
            .unwrap();
            assert_eq!(read.bytes, 1, "the daemon closed the connection");
            line.push(byte[0]);
            for message in control.drain() {
                if let RecvAncillaryMessage::ScmRights(rights) = message {
                    fds.extend(rights);
                }
            }
        }
        (serde_json::from_slice(&line).unwrap(), fds)
    }

    fn until(&mut self, kind: &str) -> (Value, Vec<OwnedFd>) {
        loop {
            let (message, fds) = self.next();
            if message["type"] == kind {
                return (message, fds);
            }
            assert!(fds.is_empty(), "descriptors beside {message}");
            assert_ne!(message["type"], "error", "{message}");
            assert_ne!(message["type"], "run_finished", "{message}");
        }
    }

    /// The log and index of the run.
    fn files(&mut self) -> [OwnedFd; 2] {
        let (message, fds) = self.until("output");
        assert_eq!(message["input"], false, "{message}");
        fds.try_into().unwrap()
    }

    fn input(&mut self) -> UnixStream {
        let (message, mut fds) = self.until("output");
        assert_eq!((&message["input"], fds.len()), (&json!(true), 3));
        UnixStream::from(fds.pop().unwrap())
    }

    /// The run's outcome, its exit code and its whole output, read only after the result came.
    fn finish(&mut self, files: [OwnedFd; 2]) -> (String, i64, [String; 2]) {
        let result = loop {
            let (message, _) = self.next();
            assert_ne!(message["type"], "output_lost");
            if message["type"] == "run_finished" {
                break message;
            }
        };
        let outcome = result["outcome"].as_str().unwrap().to_owned();
        (
            outcome,
            result["exit_code"].as_i64().unwrap(),
            read_all(files),
        )
    }
}

fn read_all([log, index]: [OwnedFd; 2]) -> [String; 2] {
    let mut follower = LogFollower::new(log, index);
    let mut output = [Vec::new(), Vec::new()];
    let mut chunk = Vec::new();
    while let Some(channel) = follower.next_chunk(&mut chunk).unwrap() {
        output[usize::from(channel == Channel::Stderr)].extend_from_slice(&chunk);
    }
    output.map(|bytes| String::from_utf8(bytes).unwrap())
}

fn frame(text: &str) -> Vec<u8> {
    let length = u32::try_from(text.len()).unwrap();
    [&length.to_le_bytes()[..], text.as_bytes()].concat()
}

/// A client's own descriptors, and the ends it reads its output from.
fn stdio(input: &str) -> ([OwnedFd; 3], [PipeReader; 2]) {
    let (stdin, mut writer) = io::pipe().unwrap();
    writer.write_all(input.as_bytes()).unwrap();
    let (stdout, stdout_writer) = io::pipe().unwrap();
    let (stderr, stderr_writer) = io::pipe().unwrap();
    let passed = [stdin.into(), stdout_writer.into(), stderr_writer.into()];
    (passed, [stdout, stderr])
}

fn read_pipes(pipes: [PipeReader; 2]) -> [String; 2] {
    pipes.map(|mut pipe| {
        let mut text = String::new();
        pipe.read_to_string(&mut text).unwrap();
        text
    })
}

#[test]
fn a_command_finds_its_own_start_in_the_ledger() {
    let daemon = Daemon::new();
    let mut client = daemon.follow(&daemon.run("cat state/ledger.jsonl"));
    let (started, _) = client.until("started");
    let files = client.files();
    let (outcome, code, [seen, errors]) = client.finish(files);
    assert_eq!((outcome.as_str(), code, errors.as_str()), ("passed", 0, ""));
    let rows = start_rows(&seen);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (&rows[0]["job"], &rows[0]["pid"]),
        (&started["job"], &started["pid"])
    );
    assert!(rows[0]["start_token"]["starttime"].as_u64().unwrap() > 0);
}

#[test]
fn the_result_comes_after_the_last_output_is_in_the_log() {
    let daemon = Daemon::new();
    let script = "head -c 300000 /dev/zero | tr '\\0' x; printf end; printf bad >&2; exit 3";
    for _ in 0..5 {
        let mut client = daemon.follow(&daemon.run(script));
        let files = client.files();
        let (outcome, code, [out, err]) = client.finish(files);
        assert_eq!((outcome.as_str(), code, err.as_str()), ("failed", 3, "bad"));
        let complete = out == "x".repeat(300_000) + "end";
        assert!(complete, "{} bytes", out.len());
    }
}

#[test]
fn followers_share_a_run_and_the_next_one_gets_its_input_when_the_owner_leaves() {
    let daemon = Daemon::new();
    let script = "read a; echo \"1 $a\"; read b; echo \"2 $b\" >&2; cat; echo end";
    let mut owner = daemon.follow(&daemon.run(script));
    let id = owner.until("accepted").0["id"].clone();
    owner.files();
    let mut input = owner.input();
    let attach = json!({"type": "attach", "id": id});
    let mut next = daemon.follow(&attach);
    let next_files = next.files();
    let mut last = daemon.follow(&attach);
    let last_files = last.files();
    input.write_all(&frame("one\n")).unwrap();
    drop((owner, input));

    let mut input = next.input();
    input.write_all(&frame("two\nthree\n")).unwrap();
    input.write_all(&frame("")).unwrap();
    let expected = ["1 one\nthree\nend\n", "2 two\n"].map(String::from);
    for (client, files) in [(&mut next, next_files), (&mut last, last_files)] {
        let result = client.finish(files);
        assert_eq!(result, ("passed".into(), 0, expected.clone()));
    }
    assert_eq!(daemon.starts().len(), 1);
}

#[test]
fn a_client_with_three_descriptors_joins_the_run_of_a_follower() {
    let daemon = Daemon::new();
    let mut request = daemon.run("cat; echo bad >&2; exit 3");
    request["submission_token"] = json!("t-1");
    let mut old = daemon.client();
    let (passed, pipes) = stdio("from stdin");
    old.send_with(&request, &passed);
    drop(passed);
    let id = old.until("accepted").0["id"].clone();
    // The same submission again, in the other output mode and with a rejoin time.
    let mut new = daemon.client();
    new.send(&json!({"type": "with_options",
        "options": {"follow": true, "rejoin_ms": 1000}, "request": request}));
    assert_eq!(new.until("accepted").0["id"], id);
    let files = new.files();
    let expected = ["from stdin", "bad\n"].map(String::from);
    assert_eq!(new.finish(files), ("failed".into(), 3, expected.clone()));
    assert_eq!(old.until("run_finished").0["exit_code"], 3);
    assert_eq!(read_pipes(pipes), expected);
    assert_eq!(daemon.starts().len(), 1);
}

#[test]
fn a_run_keeps_its_input_and_output_when_the_daemon_is_killed() {
    let mut daemon = Daemon::new();
    let script = "echo before; read a; echo \"after $a\"; exit 3";
    let mut first = daemon.follow(&daemon.run(script));
    let id = first.until("accepted").0["id"].clone();
    let [log, index] = first.files();
    let mut follower = LogFollower::new(log, index);
    let mut chunk = Vec::new();
    let deadline = Instant::now() + WAIT;
    while follower.next_chunk(&mut chunk).unwrap().is_none() {
        assert!(Instant::now() < deadline, "no output");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(chunk, b"before\n");
    daemon.restart();
    // It may hold the input channel unread, and the shim serves one owner at a time.
    drop(first);

    let attach = json!({"type": "attach", "id": id});
    let mut new = daemon.follow(&attach);
    let files = new.files();
    let mut input = new.input();
    let mut old = daemon.client();
    let (passed, pipes) = stdio("");
    old.send_with(&attach, &passed);
    drop(passed);
    old.until("accepted");
    input.write_all(&frame("it\n")).unwrap();
    let expected = ["before\nafter it\n", ""].map(String::from);
    assert_eq!(new.finish(files), ("failed".into(), 3, expected.clone()));
    assert_eq!(old.until("run_finished").0["exit_code"], 3);
    assert_eq!(read_pipes(pipes), expected);
    assert_eq!(daemon.starts().len(), 1);
}

#[test]
fn a_waiting_run_is_cancelled_once_its_rejoin_time_is_over() {
    let daemon = Daemon::new();
    daemon
        .client()
        .send(&json!({"type": "hold_starts", "for_ms": null, "until": null}));
    let mut ids = Vec::new();
    for rejoin_ms in [50, 60_000] {
        let mut client = daemon.client();
        client.send(&json!({"type": "with_options",
            "options": {"follow": true, "rejoin_ms": rejoin_ms}, "request": daemon.run("true")}));
        ids.push(client.until("queued").0["id"].clone());
    }
    let deadline = Instant::now() + WAIT;
    loop {
        let mut client = daemon.client();
        client.send(&json!({"type": "status"}));
        let (status, _) = client.next();
        let queued: Vec<_> = status["queued"].as_array().unwrap().iter().collect();
        if queued.len() == 1 {
            assert_eq!(queued[0]["id"], ids[1]);
            break;
        }
        assert!(Instant::now() < deadline, "{status}");
        thread::sleep(Duration::from_millis(10));
    }
    let mut client = daemon.follow(&json!({"type": "attach", "id": ids[0]}));
    let (result, _) = client.until("run_finished");
    assert_eq!(
        (&result["outcome"], &result["exit_code"]),
        (&json!("cancelled"), &json!(130))
    );
    assert_eq!(daemon.starts(), [] as [Value; 0]);
}
