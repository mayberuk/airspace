use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use airspace_decl::GoLister;
use airspace_engine::{Engine, EngineDeps};
use airspace_host::fake::{FakeClock, FakeHost, FakePorts, FakeSpawner};
use airspace_model::{CounterIds, CpuList, HostFacts, HostSnapshot, MachineConfig, PressureSample};
use airspace_proto::{Guard, Message, Request, Response, Threads};
use airspace_server::{Caller, EngineHandle, Running, ServerConfig, start};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde_json::Value;

const GIB: u64 = 1 << 30;
const EPOCH: &str = "2026-12-11T00:00:00Z";
const WAIT: Duration = Duration::from_secs(5);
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

struct Fixture {
    _dir: tempfile::TempDir,
    repo: PathBuf,
    state: PathBuf,
    config: PathBuf,
    running: Running,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        let state = dir.path().join("state");
        let config = dir.path().join("machine.toml");
        fs::write(&config, MACHINE).unwrap();
        let facts = HostFacts {
            name: "fake".into(),
            threads: 8,
            mem_total: 16 * GIB,
            l3_cpu0: CpuList::parse("0-7").unwrap(),
        };
        let machine = MachineConfig::resolve_with_state_dir(Some(MACHINE), &facts, &state).unwrap();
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
        let engine = Engine::open(EngineDeps {
            temp_root: state.parent().unwrap().to_path_buf(),
            state_dir: state.clone(),
            config_path: config.clone(),
            config: machine,
            clock: Arc::new(FakeClock::new(
                SystemTime::try_from(EPOCH.parse::<Timestamp>().unwrap()).unwrap(),
            )),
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
        Self {
            running: start(server, engine).unwrap(),
            _dir: dir,
            repo,
            state,
            config,
        }
    }

    fn handle(&self) -> &EngineHandle {
        &self.running.handle
    }

    fn reply(&self, caller: Caller, request: Request) -> Response {
        let events = self
            .handle()
            .dispatch(caller, Message::Request(request))
            .unwrap();
        match events.recv_timeout(WAIT).expect("a reply") {
            Message::Response(response) => response,
            Message::Request(request) => panic!("expected a response, got {request:?}"),
        }
    }

    fn local(&self, request: Request) -> Response {
        self.reply(Caller::Local, request)
    }

    fn remote(&self, token: Option<&str>, request: Request) -> Response {
        self.reply(
            Caller::Remote {
                token: token.map(str::to_owned),
            },
            request,
        )
    }

    fn mint(&self, rotate: bool) -> String {
        match self.local(Request::DashboardToken { rotate }) {
            Response::Token { token } => token,
            other => panic!("expected a token, got {other:?}"),
        }
    }

    fn token_file(&self) -> PathBuf {
        self.state.join("dashboard.token")
    }

    fn starts_held(&self) -> bool {
        match self.local(Request::Status {}) {
            Response::Status(status) => status.holds.starts.is_some(),
            other => panic!("expected status, got {other:?}"),
        }
    }

    fn controls(&self) -> Vec<(String, String)> {
        fs::read_to_string(self.state.join("ledger.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|frame| frame["rec"]["type"] == "control")
            .map(|frame| {
                (
                    frame["rec"]["op"].as_str().unwrap().to_owned(),
                    frame["rec"]["caller"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    fn repo(&self) -> String {
        self.repo.display().to_string()
    }

    fn writes(&self) -> Vec<Request> {
        let repo = self.repo();
        vec![
            Request::Cancel { id: "r-1".into() },
            Request::Limit {
                id: "g-1".into(),
                threads: Some(2),
            },
            hold_starts(),
            Request::ReleaseStarts {},
            Request::HoldThreads {
                purpose: "build".into(),
                threads: 2,
                for_ms: Some(60_000),
                until: None,
            },
            Request::ReleaseThreads {
                purpose: "build".into(),
            },
            Request::ProfileUse {
                name: "gaming".into(),
                for_ms: None,
                until: None,
            },
            Request::SerialAdd {
                repo: repo.clone(),
                step: "unit".into(),
                unit: "a".into(),
                reason: "race".into(),
                evidence: None,
                note: None,
            },
            Request::SerialRemove {
                repo: repo.clone(),
                step: "unit".into(),
                unit: "a".into(),
            },
            Request::SerialDismiss {
                repo: repo.clone(),
                step: "unit".into(),
                unit: "a".into(),
            },
            Request::SerialProve {
                submission_token: None,
                repo,
                step: "unit".into(),
                unit: "a".into(),
                runs: 3,
                seed: None,
                label: None,
                client: None,
            },
            Request::ConfigSet {
                key: "profiles.gaming.max_threads".into(),
                value: "12".into(),
            },
        ]
    }

    fn never_remote(&self) -> Vec<Request> {
        vec![
            Request::SubmitRun {
                submission_token: None,
                argv: vec!["true".into()],
                cwd: self.repo(),
                env: BTreeMap::new(),
                threads: Threads { min: 1, max: 1 },
                mem_bytes: None,
                label: None,
                fail_fast: false,
                preemptible: true,
                id: None,
            },
            Request::SubmitGate {
                submission_token: None,
                id: None,
                repo: self.repo(),
                gate: "default".into(),
                steps: vec![],
                base: None,
                env: BTreeMap::new(),
                fallback_argv: Some(vec!["true".into()]),
                fail_fast: false,
                deadline_ms: None,
                guard: Guard::Off,
                label: None,
                client: None,
            },
            Request::SubmitRepro {
                submission_token: None,
                id: "g-1".into(),
                step: None,
                shard: 1,
                label: None,
            },
            Request::Attach { id: "r-1".into() },
            Request::DashboardToken { rotate: true },
            config_set("dashboard.lan", "0.0.0.0:7461"),
            config_set("dashboard.token_file", "/tmp/token"),
            config_set("dashboard", "{ enabled = true }"),
        ]
    }
}

fn hold_starts() -> Request {
    Request::HoldStarts {
        for_ms: None,
        until: None,
    }
}

fn config_set(key: &str, value: &str) -> Request {
    Request::ConfigSet {
        key: key.into(),
        value: value.into(),
    }
}

fn code(response: &Response) -> &str {
    match response {
        Response::Error { code, .. } => code,
        other => panic!("expected an error, got {other:?}"),
    }
}

#[test]
fn custom_totals_require_a_write_token_and_only_apply_to_profile_use() {
    let fixture = Fixture::new();
    let token = fixture.mint(false);
    let ask = |token: Option<&str>, request| {
        let options = serde_json::from_value(serde_json::json!({"limits":{"cpu":2.5}})).unwrap();
        let reply = fixture
            .handle()
            .dispatch_options(
                Caller::Remote {
                    token: token.map(str::to_owned),
                },
                Message::Request(request),
                options,
            )
            .unwrap();
        let Message::Response(response) = reply.recv_timeout(WAIT).unwrap() else {
            panic!()
        };
        response
    };
    let switch = || Request::ProfileUse {
        name: "gaming".into(),
        for_ms: None,
        until: None,
    };
    assert_eq!(code(&ask(None, switch())), "token_required");
    assert_eq!(code(&ask(Some("invalid"), switch())), "forbidden");
    assert_eq!(fixture.controls(), []);
    for request in [
        Request::Status {},
        Request::History { days: 1 },
        hold_starts(),
    ] {
        let Response::Error { code, message } = ask(Some(&token), request) else {
            panic!()
        };
        assert_eq!(
            (code.as_str(), message.as_str()),
            ("bad_request", "limits are not supported here")
        );
    }
    assert!(!fixture.starts_held());
    let _ = ask(Some(&token), switch());
    let Response::Profiles(doc) = fixture.local(Request::ProfileList {}) else {
        panic!()
    };
    assert_eq!(doc.active.name, "custom");
    let row = doc.profiles.iter().find(|p| p.name == "custom").unwrap();
    assert_eq!(
        (row.cpu, row.memory_bytes, row.new_work),
        (2.5, 4 * GIB, airspace_proto::NewWork::HoldHeavy)
    );
}

#[test]
fn remote_reads_need_no_token() {
    let fixture = Fixture::new();
    for token in [None, Some("not-a-token")] {
        assert!(matches!(
            fixture.remote(token, Request::Status {}),
            Response::Status(_)
        ));
        assert!(matches!(
            fixture.remote(token, Request::Queue {}),
            Response::Queue { .. }
        ));
        assert!(matches!(
            fixture.remote(token, Request::ProfileList {}),
            Response::Profiles(_)
        ));
        assert!(matches!(
            fixture.remote(token, Request::History { days: 7 }),
            Response::History(_)
        ));
    }
}

#[test]
fn remote_writes_without_a_token_answer_token_required_and_change_nothing() {
    let fixture = Fixture::new();
    fixture.mint(false);
    let before = fs::read_to_string(&fixture.config).unwrap();
    for request in fixture.writes() {
        let response = fixture.remote(None, request.clone());
        assert_eq!(code(&response), "token_required", "{request:?}");
    }
    assert!(!fixture.starts_held());
    assert_eq!(fs::read_to_string(&fixture.config).unwrap(), before);
    assert!(!fixture.repo.join("airspace.serial.toml").exists());
    assert_eq!(fixture.controls(), []);
}

#[test]
fn remote_writes_with_a_token_that_differs_from_the_file_answer_forbidden_and_change_nothing() {
    let fixture = Fixture::new();
    let other = "0".repeat(64);
    assert_eq!(
        code(&fixture.remote(Some(&other), hold_starts())),
        "forbidden",
        "no token minted yet"
    );

    let token = fixture.mint(false);
    let wrong = if token == other {
        "1".repeat(64)
    } else {
        other
    };
    let mut last_flipped = token.clone();
    let tail = if token.ends_with('0') { "1" } else { "0" };
    last_flipped.replace_range(63.., tail);
    for presented in [
        wrong,
        last_flipped,
        token.to_uppercase(),
        format!("{token}\n"),
        token[..63].to_owned(),
        String::new(),
    ] {
        let response = fixture.remote(Some(&presented), hold_starts());
        assert_eq!(code(&response), "forbidden", "{presented:?}");
    }
    for request in fixture.writes() {
        let response = fixture.remote(Some(&"f".repeat(64)), request.clone());
        assert_eq!(code(&response), "forbidden", "{request:?}");
    }
    assert!(!fixture.starts_held());
    assert_eq!(fs::read_to_string(&fixture.config).unwrap(), MACHINE);
    assert_eq!(fixture.controls(), []);
}

#[test]
fn a_remote_control_write_with_the_current_token_applies_like_the_same_local_request() {
    let fixture = Fixture::new();
    let token = fixture.mint(false);

    let remote = fixture.remote(Some(&token), hold_starts());
    assert!(
        matches!(&remote, Response::Applied { op, .. } if op == "hold_starts"),
        "{remote:?}"
    );
    assert!(fixture.starts_held());
    assert_eq!(
        fixture.controls(),
        [("hold_starts".to_owned(), "remote".to_owned())]
    );
    let ledger = fs::read_to_string(fixture.state.join("ledger.jsonl")).unwrap();
    assert!(ledger.contains(r#""client":"dashboard""#), "{ledger}");

    fixture.local(Request::ReleaseStarts {});
    assert!(!fixture.starts_held());
    let local = fixture.local(hold_starts());
    assert_eq!(remote, local);
    assert!(fixture.starts_held());
    assert_eq!(
        fixture.controls()[2..],
        [("hold_starts".to_owned(), "local".to_owned())]
    );

    let applied = fixture.remote(
        Some(&token),
        config_set("profiles.gaming.max_threads", "12"),
    );
    assert!(
        matches!(&applied, Response::Applied { op, .. } if op == "config_set"),
        "{applied:?}"
    );
    let profiles = fixture.remote(None, Request::ProfileList {});
    let Response::Profiles(profiles) = profiles else {
        panic!("expected profiles, got {profiles:?}");
    };
    let gaming = profiles
        .profiles
        .iter()
        .find(|profile| profile.name == "gaming");
    assert_eq!(gaming.map(|profile| profile.max_threads), Some(12));
}

#[test]
fn a_rotated_token_replaces_the_old_one_at_once() {
    let fixture = Fixture::new();
    let old = fixture.mint(false);
    assert_eq!(
        fixture.mint(false),
        old,
        "a second read returns the same token"
    );
    let new = fixture.mint(true);
    assert_ne!(new, old);
    assert_eq!(
        code(&fixture.remote(Some(&old), hold_starts())),
        "forbidden"
    );
    assert!(!fixture.starts_held());
    assert!(matches!(
        fixture.remote(Some(&new), hold_starts()),
        Response::Applied { .. }
    ));
}

#[test]
fn requests_that_never_run_remotely_answer_forbidden_whatever_token_they_carry() {
    let fixture = Fixture::new();
    let token = fixture.mint(false);
    let before = fs::read_to_string(&fixture.config).unwrap();
    for presented in [Some(token.as_str()), None, Some("wrong")] {
        for request in fixture.never_remote() {
            let response = fixture.remote(presented, request.clone());
            assert_eq!(
                code(&response),
                "forbidden",
                "{request:?} with {presented:?}"
            );
        }
    }
    assert_eq!(fs::read_to_string(fixture.token_file()).unwrap(), token);
    assert_eq!(fs::read_to_string(&fixture.config).unwrap(), before);
    assert_eq!(fixture.controls(), []);
    match fixture.local(Request::Status {}) {
        Response::Status(status) => assert!(status.queued.is_empty() && status.running.is_empty()),
        other => panic!("expected status, got {other:?}"),
    }
}

#[test]
fn the_minted_token_file_is_owner_only_and_holds_64_lowercase_hex() {
    let fixture = Fixture::new();
    assert!(!fixture.token_file().exists(), "minted only on request");
    let token = fixture.mint(false);
    assert_eq!(token.len(), 64);
    assert!(
        token
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
        "{token}"
    );
    assert_eq!(fs::read_to_string(fixture.token_file()).unwrap(), token);
    let mode = fs::metadata(fixture.token_file()).unwrap().mode();
    assert_eq!(mode & 0o777, 0o600);
}
