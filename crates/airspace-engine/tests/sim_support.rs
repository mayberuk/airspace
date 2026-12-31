#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc::Receiver};
use std::time::Duration;

use airspace_decl::GoLister;
use airspace_engine::{CallerKind, Engine, EngineDeps, InputError, InputStore, Stdio};
use airspace_host::fake::{FakeCgroups, FakeClock, FakeHost, FakePorts, FakeSpawner};
use airspace_host::{CgroupSupport, Clock, ExitRecord, ProtectedFile, SessionUsage};
use airspace_model::{
    CounterIds, CpuList, HostFacts, HostSnapshot, MachineConfig, PressureSample, RequestId,
};
use airspace_proto::{Guard, Message, Request, Response, Threads};
use jiff::{Timestamp, tz::TimeZone};

pub const GIB: u64 = 1 << 30;
pub const EPOCH: &str = "2026-12-11T00:00:00Z";

#[path = "../../airspace-host/tests/support/mod.rs"]
mod host_support;
#[allow(unused_imports)]
pub use host_support::socket_path;

struct NoGo;

impl GoLister for NoGo {
    fn list(
        &self,
        dir: &Path,
        pattern: &str,
        _env: &std::collections::BTreeMap<String, String>,
    ) -> std::io::Result<Vec<PathBuf>> {
        panic!("unexpected go list in {} for {pattern}", dir.display())
    }
}

/// Keeps launch inputs across daemons. It keeps released ones too, since a daemon that died earlier
/// would not have come to release them.
#[derive(Default)]
pub struct KeptInputs(Mutex<BTreeMap<String, Arc<ProtectedFile>>>);

impl InputStore for KeptInputs {
    fn put(&self, name: &str, file: ProtectedFile) -> Result<(), InputError> {
        self.0.lock().unwrap().insert(name.into(), Arc::new(file));
        Ok(())
    }

    fn get(&self, name: &str) -> Option<Arc<ProtectedFile>> {
        self.0.lock().unwrap().get(name).cloned()
    }

    fn release(&self, _: &str) {}

    fn names(&self) -> Vec<String> {
        self.0.lock().unwrap().keys().cloned().collect()
    }
}

pub struct Sim {
    pub dir: tempfile::TempDir,
    pub repo: PathBuf,
    pub state: PathBuf,
    pub config: PathBuf,
    pub temp: PathBuf,
    pub clock: Arc<FakeClock>,
    pub host: Arc<FakeHost>,
    pub groups: Option<Arc<FakeCgroups>>,
    pub spawner: Arc<FakeSpawner>,
    pub ports: Arc<FakePorts>,
    ids: Arc<CounterIds>,
    use_machine_defaults: bool,
}

impl Sim {
    pub fn new(config: &str, groups: Option<CgroupSupport>) -> Self {
        Self::new_in(tempfile::tempdir().unwrap(), config, groups)
    }

    /// Keeps the files in memory. The ledger syncs every record, so on a disk a long simulation
    /// takes as long as the other programs' writes let it.
    pub fn in_memory(config: &str, groups: Option<CgroupSupport>) -> Self {
        Self::new_in(tempfile::tempdir_in("/dev/shm").unwrap(), config, groups)
    }

    fn new_in(dir: tempfile::TempDir, config: &str, groups: Option<CgroupSupport>) -> Self {
        let repo = dir.path().join("repo");
        let state = dir.path().join("state");
        let config_path = dir.path().join("machine.toml");
        let temp = dir.path().join("tmp");
        fs::create_dir(&repo).unwrap();
        fs::create_dir(&temp).unwrap();
        fs::write(&config_path, config).unwrap();
        Self {
            dir,
            repo,
            state,
            config: config_path,
            temp,
            clock: Arc::new(FakeClock::new(
                std::time::SystemTime::try_from(EPOCH.parse::<Timestamp>().unwrap()).unwrap(),
            )),
            host: Arc::new(FakeHost::new(Self::facts(), Self::snapshot(0, 16 * GIB))),
            groups: groups.map(|support| Arc::new(FakeCgroups::new(support))),
            spawner: Arc::new(FakeSpawner::new()),
            ports: Arc::new(FakePorts::new()),
            ids: Arc::new(CounterIds::default()),
            use_machine_defaults: false,
        }
    }

    #[must_use]
    pub fn with_machine_defaults(mut self) -> Self {
        self.use_machine_defaults = true;
        self
    }

    pub fn facts() -> HostFacts {
        HostFacts {
            name: "sim".into(),
            threads: 8,
            mem_total: 16 * GIB,
            l3_cpu0: CpuList::parse("0-7").unwrap(),
        }
    }

    pub fn snapshot(busy: u32, mem_available: u64) -> HostSnapshot {
        HostSnapshot {
            sampled_at: EPOCH.parse().unwrap(),
            cpu_busy: (0..8).map(|cpu| (cpu, f64::from(cpu < busy))).collect(),
            mem_available,
            mem_total: 16 * GIB,
            psi_cpu: PressureSample::default(),
            psi_memory: PressureSample::default(),
        }
    }

    pub fn open(&self) -> Engine {
        self.try_open().unwrap()
    }

    pub fn try_open(&self) -> Result<Engine, airspace_engine::EngineError> {
        self.open_with_spawner(self.spawner.clone())
    }

    pub fn open_with_spawner(
        &self,
        spawner: Arc<dyn airspace_host::Spawner>,
    ) -> Result<Engine, airspace_engine::EngineError> {
        Engine::open(EngineDeps {
            spawner,
            ..self.deps()
        })
    }

    /// Opens an engine that can go on with what an earlier one left unfinished.
    pub fn open_keeping(&self, inputs: &Arc<KeptInputs>) -> Engine {
        Engine::open_with_inputs(self.deps(), inputs.clone()).unwrap()
    }

    pub fn deps(&self) -> EngineDeps {
        let text = fs::read_to_string(&self.config).unwrap_or_default();
        let facts = Self::facts();
        let mut config =
            MachineConfig::resolve_with_state_dir(Some(&text), &facts, &self.state).unwrap();
        // Unknown jobs otherwise wait for two settled samples before they can overlap.
        if !self.use_machine_defaults && !text.contains("memory") {
            config.memory.mode = airspace_model::MemoryMode::Shadow;
        }
        let default_config =
            MachineConfig::resolve_with_state_dir(None, &facts, &self.state).unwrap();
        // The built-in conflict points to a host socket, and config edit tests assert fixture bytes.
        if config.enforcement.conflicts == default_config.enforcement.conflicts {
            config.enforcement.conflicts.clear();
        }
        EngineDeps {
            state_dir: self.state.clone(),
            config_path: self.config.clone(),
            temp_root: self.temp.clone(),
            config,
            clock: self.clock.clone(),
            host: self.host.clone(),
            cgroups: self
                .groups
                .clone()
                .map(|groups| groups as Arc<dyn airspace_host::Cgroups>),
            spawner: self.spawner.clone(),
            ports: self.ports.clone(),
            ids: self.ids.clone(),
            go: Arc::new(NoGo),
            in_process: false,
            zone: TimeZone::UTC,
        }
    }

    pub fn tick(&self, engine: &mut Engine, ms: u64) {
        self.clock.advance(Duration::from_millis(ms));
        engine.tick().unwrap();
        for pid in self.spawner.running() {
            self.host
                .set_start_token(pid, Some(FakeSpawner::start_token_for(pid)));
            self.host.set_session_usage(
                pid,
                SessionUsage {
                    processes: 1,
                    rss_bytes: 32 * 1024,
                    cpu_usec: 0,
                },
            );
        }
    }

    pub fn finish(&self, pid: u32, code: i32) {
        self.finish_with_peak(pid, code, 128);
    }

    pub fn finish_with_peak(&self, pid: u32, code: i32, max_rss_kib: u64) {
        assert!(self.spawner.finish(
            pid,
            ExitRecord {
                exit_code: Some(code),
                signal: None,
                ended_at: Timestamp::try_from(self.clock.wall()).unwrap(),
                max_rss_kib,
                launch_error: None,
                not_launched: false,
                output_lost: false,
            }
        ));
        self.host.set_start_token(pid, None);
    }

    pub fn declaration(&self, text: &str) {
        fs::write(self.repo.join("airspace.toml"), text).unwrap();
    }

    pub fn run(&self, min: u32, max: u32, fail_fast: bool, preemptible: bool) -> Request {
        Request::SubmitRun {
            submission_token: None,
            argv: vec![
                "printf".into(),
                "%s".into(),
                "two words".into(),
                String::new(),
            ],
            cwd: self.repo.display().to_string(),
            env: BTreeMap::new(),
            threads: Threads { min, max },
            mem_bytes: None,
            label: None,
            fail_fast,
            preemptible,
            id: None,
        }
    }

    pub fn gate(&self, guard: Guard) -> Request {
        Request::SubmitGate {
            submission_token: None,
            id: None,
            repo: self.repo.display().to_string(),
            gate: "default".into(),
            steps: vec![],
            base: None,
            env: BTreeMap::new(),
            fallback_argv: None,
            fail_fast: false,
            deadline_ms: None,
            guard,
            label: None,
            client: None,
        }
    }

    pub fn stdio(&self) -> Stdio {
        let empty = self.dir.path().join("stdin");
        let out = self.dir.path().join("stdout");
        let err = self.dir.path().join("stderr");
        fs::write(&empty, "").unwrap();
        [
            File::open(empty).unwrap().into(),
            File::create(out).unwrap().into(),
            File::create(err).unwrap().into(),
        ]
    }

    pub fn submit_run(
        &self,
        engine: &mut Engine,
        min: u32,
        max: u32,
    ) -> (RequestId, Receiver<Message>) {
        let id = engine
            .submit_run(self.run(min, max, false, true), self.stdio())
            .unwrap();
        let events = engine.attach(id.clone(), None).unwrap();
        (id, events)
    }

    /// Starts a run of another request, so that whatever runs now has something beside it.
    pub fn start_beside(&self, engine: &mut Engine) -> u32 {
        let before = self.spawner.running();
        self.submit_run(engine, 1, 1);
        self.tick(engine, 1);
        let started = self.spawner.running();
        started
            .into_iter()
            .find(|pid| !before.contains(pid))
            .expect("the run started")
    }

    pub fn rows(&self, name: &str) -> Vec<serde_json::Value> {
        fs::read_to_string(self.state.join(name))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

pub fn control(engine: &mut Engine, request: Request) -> Response {
    let Message::Response(response) = engine
        .control(Message::Request(request), CallerKind::Local)
        .unwrap()
    else {
        panic!("expected a control response");
    };
    response
}

pub fn outcome(events: &Receiver<Message>) -> (airspace_proto::Outcome, i32) {
    events
        .try_iter()
        .find_map(|message| match message {
            Message::Response(Response::RunFinished {
                outcome, exit_code, ..
            }) => Some((outcome, exit_code)),
            Message::Response(Response::GateFinished { result, .. }) => {
                Some((result.outcome, result.exit_code))
            }
            _ => None,
        })
        .expect("terminal event")
}

/// `None` when a listed temporary file is gone: the estimates writer thread renames one into place
/// while the engine is alive.
pub fn read_listed(path: &std::path::Path) -> Option<Vec<u8>> {
    match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && path.extension().is_some_and(|extension| extension == "tmp") =>
        {
            None
        }
        Err(error) => panic!("read {}: {error}", path.display()),
    }
}
