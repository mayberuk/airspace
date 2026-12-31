use std::fs;
use std::io::{self, BufReader, ErrorKind};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use airspace_decl::GoLister;
use airspace_engine::{Engine, EngineDeps};
use airspace_host::fake::{FakeClock, FakeHost, FakePorts, FakeSpawner};
use airspace_model::{CounterIds, CpuList, HostFacts, HostSnapshot, MachineConfig, PressureSample};
use airspace_proto::{Message, Request, Response, read_line, write_line};
use airspace_server::{Running, ServeError, ServerConfig, start};
use jiff::{Timestamp, tz::TimeZone};

const MACHINE: &str = "[enforcement]\nconflicts = []\n";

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

fn start_server(socket: &Path, state_dir: PathBuf, host_name: &str) -> Result<Running, ServeError> {
    let config_path = state_dir.with_extension("toml");
    fs::write(&config_path, MACHINE).unwrap();
    let facts = HostFacts {
        name: host_name.into(),
        threads: 2,
        mem_total: 8 << 30,
        l3_cpu0: CpuList::parse("0-1").unwrap(),
    };
    let config = MachineConfig::resolve_with_state_dir(Some(MACHINE), &facts, &state_dir).unwrap();
    let server = ServerConfig::new(socket.into(), &config, &state_dir);
    let snapshot = HostSnapshot {
        sampled_at: Timestamp::UNIX_EPOCH,
        cpu_busy: (0..facts.threads).map(|cpu| (cpu, 0.0)).collect(),
        mem_total: facts.mem_total,
        mem_available: facts.mem_total,
        psi_memory: PressureSample::default(),
        psi_cpu: PressureSample::default(),
    };
    let engine = Engine::open(EngineDeps {
        temp_root: state_dir.parent().unwrap().to_path_buf(),
        state_dir,
        config_path,
        config,
        clock: Arc::new(FakeClock::default()),
        host: Arc::new(FakeHost::new(facts, snapshot)),
        cgroups: None,
        spawner: Arc::new(FakeSpawner::new()),
        ports: Arc::new(FakePorts::new()),
        ids: Arc::new(CounterIds::default()),
        go: Arc::new(NoGo),
        in_process: false,
        zone: TimeZone::UTC,
    })
    .unwrap();
    start(server, engine)
}

fn assert_server_answers(socket: &Path, host_name: &str) {
    let stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(&stream);
    let hello = Message::Request(Request::Hello {
        proto: 1,
        client: "test".into(),
        client_version: "0".into(),
    });
    write_line(&mut &stream, &hello).unwrap();
    let reply = read_line(&mut reader).unwrap();
    assert!(
        matches!(reply, Some(Message::Response(Response::Hello { .. }))),
        "{reply:?}"
    );

    write_line(&mut &stream, &Message::Request(Request::Status {})).unwrap();
    match read_line(&mut reader).unwrap() {
        Some(Message::Response(Response::Status(status))) => {
            assert_eq!(status.host.name, host_name);
        }
        reply => panic!("expected status from {host_name}, got {reply:?}"),
    }
}

#[test]
fn second_server_refuses_a_live_socket_with_a_different_state_dir() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("run/aspc.sock");
    let _first = start_server(&socket, dir.path().join("first"), "first").unwrap();
    assert_server_answers(&socket, "first");

    let error = start_server(&socket, dir.path().join("second"), "second")
        .err()
        .expect("a second server must refuse a live socket");
    let message = error.to_string();
    assert!(message.contains(socket.to_str().unwrap()), "{message}");
    assert!(message.contains("another daemon answers"), "{message}");
    assert_server_answers(&socket, "first");
}

#[test]
fn server_replaces_a_socket_whose_listener_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("aspc.sock");
    drop(UnixListener::bind(&socket).unwrap());
    assert_eq!(
        UnixStream::connect(&socket).unwrap_err().kind(),
        ErrorKind::ConnectionRefused
    );

    let _running = start_server(&socket, dir.path().join("state"), "replacement").unwrap();
    assert_server_answers(&socket, "replacement");
}
