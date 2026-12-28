mod sim_support;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

use airspace_engine::{Engine, EngineDeps, InputError, InputStore, LaunchInputs, ServiceStore};
use airspace_host::fake::{FakeClock, FakeSpawn, FakeSpawner};
use airspace_host::{
    CgroupSupport, CgroupUsage, Clock, Controllers, ExitRecord, FdStore, HeldRequest, HeldShim,
    HostError, ProtectedFile, Signal, SpawnRequest, Spawned, Spawner,
};
use airspace_model::{PressureLine, RequestId};
use airspace_proto::{AcceptedState, Guard, Message, Outcome, Request, RequestOptions, Response};
use jiff::Timestamp;
use serde_json::Value;
use sim_support::{GIB, Sim, control, outcome};

const VARIABLE: &str = "SERVICE_API_TOKEN";
const SECRET: &str = "private-credential-729";
const LOST: &str = "launch environment lost on restart, resubmit the request";
const ONE_STEP: &str = "version = 1\n[steps.unit]\nrun = 'unit'\nenv = { EXTRA = 'template-331' }\n\
     [gates]\ndefault = ['unit']\n";
const TWO_STEPS: &str = "version = 1\n[steps.first]\nrun = 'first'\n[steps.second]\n\
     run = 'second'\nneeds = ['first']\n[gates]\ndefault = ['second']\n";
const HOOKED: &str = "version = 1\n[resources.db]\nsetup = 'make {name}'\n\
     teardown = 'drop {name}'\n[steps.unit]\nrun = 'unit'\nuses = ['db']\n\
     env = { EXTRA = 'template-331' }\n[gates]\ndefault = ['unit']\n";
/// One job at a time, so that the order of the queue is the order of the starts.
const ONE_AT_A_TIME: &str = "[cpu]\nwindow = '1ms'\nstart_charge = '0s'\nheadroom_threads = 1\n";
const DELEGATED: CgroupSupport = CgroupSupport {
    controllers: Controllers {
        cpu: true,
        memory: true,
        pids: true,
    },
    can_create_child: true,
};
#[test]
fn two_hour_limits_survive_reload_and_restart() {
    let sim = Sim::new(
        "[profiles.work]\nkeep_free = {cpu=2, memory='3GiB'}\n",
        Some(DELEGATED),
    );
    let mut engine = sim.open();
    let options: RequestOptions =
        serde_json::from_value(serde_json::json!({"limits":{"cpu":"50%","memory":"16GiB"}}))
            .unwrap();
    engine
        .control_with(
            Message::Request(Request::ProfileUse {
                name: "work".into(),
                for_ms: Some(7_200_000),
                until: None,
            }),
            airspace_engine::CallerKind::Local,
            airspace_engine::CallerInfo::default(),
            &options,
        )
        .unwrap();
    let groups = sim.groups.as_ref().unwrap();
    assert_eq!(groups.jobs_limits(), [None, Some(4.0)]);
    let rows = sim.rows("ledger.jsonl");
    let names: Vec<_> = rows
        .iter()
        .filter(|r| r["rec"]["type"] == "profile_set")
        .map(|r| r["rec"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["desk", "custom"]);
    let check = |engine: &Engine| {
        let status = engine.status();
        assert_eq!(status.mode, "custom");
        assert_eq!(
            status.profile.until.as_deref(),
            Some("2026-12-11T02:00:00Z")
        );
        let row = status.facts.profile.unwrap();
        assert_eq!(
            (
                row.cpu,
                row.memory_bytes,
                row.keep_free_cpu,
                row.margin_bytes,
                row.enforced
            ),
            (4.0, 16 * GIB, 2, 3 * GIB, true)
        );
    };
    check(&engine);
    control(
        &mut engine,
        Request::ConfigSet {
            key: "profiles.work.keep_free.cpu".into(),
            value: "1".into(),
        },
    );
    check(&engine);
    sim.tick(&mut engine, 3_600_000);
    drop(engine);
    let mut engine = sim.open();
    check(&engine);
    sim.tick(&mut engine, 3_599_999);
    check(&engine);
    sim.tick(&mut engine, 1);
    assert_eq!(engine.status().mode, "desk");
    assert_eq!(groups.jobs_limits().last(), Some(&None));
}

const GRACE_MS: u64 = 30_000;
const READY_HOLD_MS: u64 = 120_000;

/// Holds files as the service manager would, whatever becomes of the engine.
#[derive(Default)]
struct Held {
    files: Mutex<BTreeMap<String, Arc<ProtectedFile>>>,
    ever: Mutex<BTreeMap<String, Arc<ProtectedFile>>>,
    clock: Option<Arc<FakeClock>>,
}

impl Held {
    fn only_name(&self) -> String {
        let names = self.names();
        assert_eq!(names.len(), 1, "{names:?}");
        names[0].clone()
    }

    fn put_back(&self, name: &str, payload: &[u8]) {
        let file = Arc::new(ProtectedFile::create(payload, 0).unwrap());
        self.files.lock().unwrap().insert(name.into(), file);
    }

    fn change(&self, name: &str, change: impl FnOnce(&mut LaunchInputs)) {
        let payload = self.get(name).unwrap().payload().unwrap();
        let mut inputs = serde_json::from_slice(&payload).unwrap();
        change(&mut inputs);
        self.put_back(name, &serde_json::to_vec(&inputs).unwrap());
    }

    /// Undoes every release, since a daemon that died earlier would not have come to them.
    fn forget_releases(&self) {
        self.files
            .lock()
            .unwrap()
            .clone_from(&self.ever.lock().unwrap());
    }
}

impl InputStore for Held {
    fn put(&self, name: &str, file: ProtectedFile) -> Result<(), InputError> {
        let file = Arc::new(file);
        let taken = self.ever.lock().unwrap().insert(name.into(), file.clone());
        assert!(taken.is_none(), "{name} put twice");
        self.files.lock().unwrap().insert(name.into(), file);
        Ok(())
    }

    fn get(&self, name: &str) -> Option<Arc<ProtectedFile>> {
        self.files.lock().unwrap().get(name).cloned()
    }

    fn release(&self, name: &str) {
        let held = self.files.lock().unwrap().remove(name);
        assert!(held.is_some(), "released {name}, which is not held");
    }

    fn names(&self) -> Vec<String> {
        self.files.lock().unwrap().keys().cloned().collect()
    }

    fn boot_clock(&self) -> Option<Arc<dyn Clock>> {
        self.clock.clone().map(|clock| clock as Arc<dyn Clock>)
    }
}

fn open(sim: &Sim, store: &Arc<Held>) -> Engine {
    let engine = Engine::open_with_inputs(sim.deps(), store.clone()).unwrap();
    // A teardown may have been started already, and a process without a token counts as gone.
    for pid in sim.spawner.running() {
        let token = FakeSpawner::start_token_for(pid);
        sim.host.set_start_token(pid, Some(token));
    }
    engine
}

/// Kills the daemon, lets `down_ms` pass and starts another one.
fn restart(sim: &Sim, store: &Arc<Held>, engine: Engine, down_ms: u64) -> Engine {
    drop(engine);
    sim.clock.advance(Duration::from_millis(down_ms));
    open(sim, store)
}

/// An engine on a host whose CPUs are all in use, so that everything submitted waits.
fn waiting_world() -> (Sim, Arc<Held>, Engine) {
    let sim = Sim::new(ONE_AT_A_TIME, None);
    let store = Arc::new(Held::default());
    let mut engine = open(&sim, &store);
    busy(&sim, &mut engine);
    (sim, store, engine)
}

/// All CPUs are in use, so nothing more starts until `idle`.
fn busy(sim: &Sim, engine: &mut Engine) {
    sim.host.set_snapshot(Sim::snapshot(8, 16 * GIB));
    sim.tick(engine, 1);
}

fn idle(sim: &Sim, engine: &mut Engine) {
    sim.host.set_snapshot(Sim::snapshot(0, 16 * GIB));
    sim.tick(engine, 1);
}

fn records(sim: &Sim, kind: &str) -> Vec<Value> {
    sim.rows("ledger.jsonl")
        .into_iter()
        .map(|row| row["rec"].clone())
        .filter(|record| record["type"] == kind)
        .collect()
}

/// How each finished request ended, by its id.
fn results(sim: &Sim) -> BTreeMap<String, (String, i64)> {
    let mut results = BTreeMap::new();
    for record in records(sim, "request_finished") {
        let result = &record["result"];
        let ended = (
            result["outcome"].as_str().unwrap().to_owned(),
            result["exit_code"].as_i64().unwrap(),
        );
        let again = results.insert(result["id"].as_str().unwrap().to_owned(), ended);
        assert!(again.is_none(), "finished twice: {result}");
    }
    results
}

fn ended(sim: &Sim, id: &RequestId) -> (String, i64) {
    results(sim)
        .remove(id.as_str())
        .unwrap_or_else(|| panic!("{id} has not finished"))
}

fn as_ended(outcome: &str, code: i64) -> (String, i64) {
    (outcome.into(), code)
}

fn set_env(request: &mut Request, key: &str, value: &str) {
    let (Request::SubmitRun { env, .. } | Request::SubmitGate { env, .. }) = request else {
        unreachable!()
    };
    env.insert(key.into(), value.into());
}

fn set_token(request: &mut Request, value: &str) {
    let (Request::SubmitRun {
        submission_token, ..
    }
    | Request::SubmitGate {
        submission_token, ..
    }
    | Request::SerialProve {
        submission_token, ..
    }
    | Request::SubmitRepro {
        submission_token, ..
    }) = request
    else {
        unreachable!()
    };
    *submission_token = Some(value.into());
}

fn secret_run(sim: &Sim, fail_fast: bool) -> Request {
    let mut request = sim.run(1, 1, fail_fast, false);
    set_env(&mut request, VARIABLE, SECRET);
    request
}

fn secret_gate(sim: &Sim, declaration: &str) -> Request {
    sim.declaration(declaration);
    let mut request = sim.gate(Guard::Off);
    set_env(&mut request, VARIABLE, SECRET);
    request
}

fn submit(sim: &Sim, engine: &mut Engine, request: Request) -> RequestId {
    match &request {
        Request::SubmitRun { .. } => engine.submit_run(request, sim.stdio()),
        Request::SubmitGate { .. } => engine.submit_gate(request),
        Request::SerialProve { .. } => engine.submit_prove(request),
        _ => engine.submit_repro(request),
    }
    .unwrap()
}

fn finish_newest(sim: &Sim, engine: &mut Engine, code: i32) -> FakeSpawn {
    let spawn = sim.spawner.spawns().pop().unwrap();
    sim.finish(spawn.pid, code);
    sim.tick(engine, 1);
    spawn
}

fn files_hold(dir: &Path, needle: &str) -> bool {
    fs::read_dir(dir).unwrap().any(|entry| {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files_hold(&path, needle)
        } else {
            sim_support::read_listed(&path)
                .is_some_and(|bytes| String::from_utf8_lossy(&bytes).contains(needle))
        }
    })
}

fn is_read_by_the_installed_version(sim: &Sim) {
    let ledger = fs::read_to_string(sim.state.join("ledger.jsonl")).unwrap();
    for line in ledger.lines() {
        let row: installed::Frame = serde_json::from_str(line)
            .unwrap_or_else(|error| panic!("the installed version cannot read {line}: {error}"));
        assert_eq!(row.v, 1);
    }
}

const EVERY_KIND: &str = "version = 1\n\
    [steps.first]\nrun = 'first {units}'\nunits = ['*.first']\nshards = 2\nthreads = 7\nenv = { EXTRA = 'template-331' }\n\
    [steps.second]\nrun = 'second {units}'\nunits = ['*.second']\nshards = 2\nthreads = 7\nneeds = ['first']\n\
    [steps.unit]\nrun = 'unit {units}'\nunits = ['*.case']\nthreads = 7\nenv = { EXTRA = 'template-of-prove' }\n\
    [gates]\ndefault = ['second']\nother = ['unit']\n";

/// A daemon that dies after a given number of ledger rows, and the clients of a gate, a run, a
/// fail-fast run and a prove, who all come back.
struct Outage {
    sim: Sim,
    store: Arc<Held>,
    /// What really ran, in order.
    ran: Vec<String>,
    /// Processes already counted in `ran`.
    seen: usize,
}

impl Outage {
    fn new() -> (Self, Engine) {
        let sim = Sim::new(
            &format!("{ONE_AT_A_TIME}max_jobs = 1\n[queue]\nbackfill_age_limit = '5ms'\n"),
            None,
        );
        sim.declaration(EVERY_KIND);
        for unit in ["a.first", "b.first", "a.second", "b.second", "one.case"] {
            fs::write(sim.repo.join(unit), "").unwrap();
        }
        let store = Arc::new(Held::default());
        let mut engine = open(&sim, &store);
        control(
            &mut engine,
            Request::SerialAdd {
                repo: sim.repo.display().to_string(),
                step: "unit".into(),
                unit: "one.case".into(),
                reason: "interference".into(),
                evidence: None,
                note: None,
            },
        );
        let world = Self {
            sim,
            store,
            ran: Vec::new(),
            seen: 0,
        };
        (world, engine)
    }

    fn rows(&self) -> usize {
        fs::read_to_string(self.sim.state.join("ledger.jsonl"))
            .unwrap()
            .lines()
            .count()
    }

    fn requests(&self) -> [Request; 4] {
        let mut gate = self.sim.gate(Guard::Off);
        set_env(&mut gate, VARIABLE, "of-the-gate");
        let run = |name: &str, fail_fast| {
            let mut request = self.sim.run(7, 7, fail_fast, false);
            let Request::SubmitRun { argv, .. } = &mut request else {
                unreachable!()
            };
            *argv = vec![name.into()];
            set_env(&mut request, VARIABLE, &format!("of-{name}"));
            request
        };
        let prove = Request::SerialProve {
            submission_token: None,
            repo: self.sim.repo.display().to_string(),
            step: "unit".into(),
            unit: "one.case".into(),
            runs: 2,
            seed: Some(12),
            label: None,
            client: None,
        };
        let mut requests = [
            gate,
            run("queued-run", false),
            run("fail-fast-run", true),
            prove,
        ];
        for (index, request) in requests.iter_mut().enumerate() {
            set_token(request, &format!("submission-{index}"));
        }
        requests
    }

    /// Submits everything, or joins what is there already, and works through the queue. Stops
    /// early once the ledger has `until` rows.
    fn drive(&mut self, engine: &mut Engine, until: usize) {
        self.note_starts();
        for request in self.requests() {
            let id = submit(&self.sim, engine, request);
            if self.rows() >= until {
                return;
            }
            let _events = engine.attach(id.clone(), None).unwrap();
            self.sim.tick(engine, 1);
            self.note_starts();
            if self.rows() >= until {
                return;
            }
            let told = records(&self.sim, "detached");
            if told.iter().any(|row| row["id"] == id.as_str())
                && !results(&self.sim).contains_key(id.as_str())
            {
                engine.attach(id, Some(self.sim.stdio())).unwrap();
            }
        }
        for _ in 0..100 {
            if let Some(&pid) = self.sim.spawner.running().first() {
                let name = name_of(&self.spawn(pid));
                self.sim.finish(pid, exit_code_of(&name));
            } else if engine.queue().is_empty() {
                return;
            }
            self.sim.tick(engine, 1000);
            self.note_starts();
            if self.rows() >= until {
                return;
            }
        }
        panic!("still waiting: {:?}", engine.queue());
    }

    fn spawn(&self, pid: u32) -> FakeSpawn {
        let spawns = self.sim.spawner.spawns();
        spawns.into_iter().find(|spawn| spawn.pid == pid).unwrap()
    }

    fn note_starts(&mut self) {
        for spawn in &self.sim.spawner.spawns()[self.seen..] {
            let name = name_of(spawn);
            let (value, extra) = match name.split(' ').next().unwrap() {
                "first" => ("of-the-gate", Some("template-331")),
                "second" => ("of-the-gate", None),
                "queued-run" => ("of-queued-run", None),
                "fail-fast-run" => ("of-fail-fast-run", None),
                "unit" => {
                    assert_eq!(spawn.env["EXTRA"], "template-of-prove");
                    assert!(!spawn.env.contains_key(VARIABLE));
                    self.ran.push(name);
                    continue;
                }
                other => panic!("unexpected command {other}"),
            };
            assert_eq!(spawn.env[VARIABLE], value, "{name}");
            assert_eq!(spawn.env.get("EXTRA").map(String::as_str), extra);
            self.ran.push(name);
        }
        self.seen = self.sim.spawner.spawns().len();
    }

    /// Kills the daemon when it had written `rows` rows. A held process that the ledger does not
    /// name was never let go, so it did not run.
    fn cut(&mut self, engine: Engine, rows: usize, last_start_was_released: bool) {
        drop(engine);
        self.store.forget_releases();
        let path = self.sim.state.join("ledger.jsonl");
        let text = fs::read_to_string(&path).unwrap();
        let kept: String = text.split_inclusive('\n').take(rows).collect();
        fs::write(&path, kept).unwrap();
        let mut started: Vec<u32> = records(&self.sim, "job_started")
            .iter()
            .map(|row| u32::try_from(row["pid"].as_u64().unwrap()).unwrap())
            .collect();
        if !last_start_was_released {
            let pid = started.pop().unwrap();
            end_unreleased(&self.sim, pid);
        }
        for pid in self.sim.spawner.running() {
            if !started.contains(&pid) {
                self.sim.spawner.lose_shim(pid);
                self.sim.host.set_start_token(pid, None);
            }
        }
        self.ran = started
            .iter()
            .map(|pid| name_of(&self.spawn(*pid)))
            .collect();
        self.seen = self.sim.spawner.spawns().len();
    }

    fn check(&self, case: &str, orders: &[[&str; 8]]) {
        assert!(
            orders.iter().any(|order| self.ran == order),
            "{case}: {:?}",
            self.ran
        );
        let mut ends: Vec<_> = results(&self.sim).into_values().collect();
        ends.sort();
        assert_eq!(
            ends,
            [
                as_ended("failed", 1),
                as_ended("failed", 5),
                as_ended("failed", 7),
                as_ended("passed", 0),
            ],
            "{case}"
        );
        let gate = records(&self.sim, "request_finished")
            .into_iter()
            .map(|row| row["result"].clone())
            .find(|result| result["exit_code"] == 1)
            .unwrap();
        let shards: Vec<_> = gate["steps"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|step| step["shards"].as_array().unwrap())
            .map(|shard| (shard["exit_code"].as_i64(), shard["attempts"].as_u64()))
            .collect();
        assert_eq!(
            shards,
            [
                (Some(0), Some(1)),
                (Some(0), Some(1)),
                (Some(0), Some(1)),
                (Some(3), Some(1)),
            ],
            "{case}"
        );
        let serial = fs::read_to_string(self.sim.repo.join("airspace.serial.toml")).unwrap();
        assert!(!serial.contains("one.case"), "{case}: {serial}");
        assert_eq!(self.store.names(), Vec::<String>::new(), "{case}");
        for value in ["of-the-gate", "of-queued-run", "template-331"] {
            assert!(!files_hold(&self.sim.state, value), "{case}: {value}");
        }
        is_read_by_the_installed_version(&self.sim);
    }
}

/// The command as the declaration or the caller gave it.
fn name_of(spawn: &FakeSpawn) -> String {
    spawn.command.replace("exec ", "").replace('\'', "")
}

fn exit_code_of(name: &str) -> i32 {
    match name {
        "queued-run" => 7,
        "fail-fast-run" => 5,
        "second b.second" => 3,
        _ => 0,
    }
}

// Each completion advances the clock past the age limit, so the longest-waiting request goes first.
const UNDISTURBED: [&str; 8] = [
    "first a.first",
    "first b.first",
    "queued-run",
    "fail-fast-run",
    "unit one.case",
    "second a.second",
    "second b.second",
    "unit one.case",
];

/// `second a.second` starts in the instant that the last `unit one.case` is queued, so both requests
/// then wait equally long. A restart that delays that start leaves the gate with the shorter wait.
const TIE_BROKEN: [&str; 8] = [
    "first a.first",
    "first b.first",
    "queued-run",
    "fail-fast-run",
    "unit one.case",
    "second a.second",
    "unit one.case",
    "second b.second",
];

#[test]
fn a_restart_after_any_row_changes_neither_what_runs_nor_how_it_ends() {
    let (mut world, mut engine) = Outage::new();
    let first = world.rows();
    world.drive(&mut engine, usize::MAX);
    drop(engine);
    world.check("undisturbed", &[UNDISTURBED]);
    let rows = world.sim.rows("ledger.jsonl");
    let next = AtomicUsize::new(first);
    // Nearly all of a cut's time is spent waiting for the disk.
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                loop {
                    let cut = next.fetch_add(1, Ordering::Relaxed);
                    let Some(last) = rows.get(cut - 1) else {
                        return;
                    };
                    let kind = last["rec"]["type"].as_str().unwrap();
                    restart_after(first, cut, kind, true);
                    if kind == "job_started" {
                        restart_after(first, cut, kind, false);
                    }
                }
            });
        }
    });
}

fn restart_after(first: usize, cut: usize, kind: &str, released: bool) {
    let case = format!("{cut} rows, the last {kind}, released: {released}");
    let (mut world, mut engine) = Outage::new();
    if cut > first {
        world.drive(&mut engine, cut);
    }
    world.cut(engine, cut, released);
    let engine = open(&world.sim, &world.store);
    // Dies again before anybody is back.
    let mut engine = restart(&world.sim, &world.store, engine, 1);
    world.drive(&mut engine, usize::MAX);
    drop(engine);
    world.check(&case, &[UNDISTURBED, TIE_BROKEN]);
}

#[test]
fn inputs_that_do_not_match_are_released_and_the_request_says_which_check_failed() {
    type Change = fn(&mut LaunchInputs);
    let reason = |check: &str| {
        format!(
            "stored launch environment refused: its {check} does not match, resubmit the request"
        )
    };
    let everywhere: [(&str, Change); 5] = [
        ("format", |inputs| inputs.format = 2),
        ("boot id", |inputs| inputs.boot_id = "another".into()),
        ("state folder", |inputs| {
            inputs.state_dir = "/elsewhere".into();
        }),
        ("submission token", |inputs| {
            inputs.submission_token = Some("another".into());
        }),
        ("fingerprint", |inputs| {
            set_env(&mut inputs.request, VARIABLE, "another");
        }),
    ];
    let gate_only: [(&str, Change); 1] = [("plan", |inputs| inputs.templates.clear())];
    let cases = everywhere
        .iter()
        .flat_map(|case| [(false, case), (true, case)])
        .chain(gate_only.iter().map(|case| (true, case)));
    for (gate, (check, change)) in cases {
        let (sim, store, mut engine) = waiting_world();
        let mut request = if gate {
            secret_gate(&sim, ONE_STEP)
        } else {
            secret_run(&sim, false)
        };
        set_token(&mut request, "once");
        let id = submit(&sim, &mut engine, request);
        let name = store.only_name();
        let other = submit(&sim, &mut engine, secret_run(&sim, false));
        store.change(&name, change);

        let mut engine = restart(&sim, &store, engine, 0);
        assert!(!store.names().contains(&name), "{check}: still held");
        assert_eq!(store.names().len(), 1, "{check}: the other one is gone");
        let result = &records(&sim, "request_finished")[0]["result"];
        assert_eq!(result["id"], id.as_str());
        if gate {
            assert_eq!(result["outcome"], "resource_interrupted", "{check}");
            assert_eq!(result["exit_code"], 71);
            let interrupted = &result["resource_interruptions"][0];
            assert_eq!(interrupted["kind"], "environment");
            assert_eq!(interrupted["detail"], reason(check));
        } else {
            assert_eq!(result["outcome"], "error", "{check}");
            assert_eq!(result["exit_code"], 70);
            assert_eq!(result["reason"], reason(check));
        }
        idle(&sim, &mut engine);
        assert_eq!(sim.spawner.spawns().len(), 1, "{check}: only the other one");
        assert_eq!(engine.status().running[0].id, other.as_str());
        drop(engine);
        assert!(!files_hold(&sim.state, SECRET));
    }
}

#[test]
fn a_request_with_no_job_recorded_says_which_check_refused_its_inputs() {
    for gate in [false, true] {
        let (sim, store, mut engine) = waiting_world();
        let request = if gate {
            secret_gate(&sim, ONE_STEP)
        } else {
            secret_run(&sim, false)
        };
        let id = submit(&sim, &mut engine, request);
        store.change(&store.only_name(), |inputs| {
            inputs.boot_id = "another".into();
        });
        drop(engine);
        truncate_after(&sim, "request_submitted");
        let _engine = open(&sim, &store);
        assert_eq!(store.names(), Vec::<String>::new());
        assert_eq!(ended(&sim, &id), as_ended("error", 70));
        let result = &records(&sim, "request_finished")[0]["result"];
        let reason = if gate {
            &result["resource_interruptions"][0]["detail"]
        } else {
            &result["reason"]
        };
        assert_eq!(
            reason,
            "stored launch environment refused: its boot id does not match, resubmit the request",
            "{gate}"
        );
    }
}

#[test]
fn refused_inputs_are_released_at_once_while_their_run_goes_on() {
    let sim = Sim::new(ONE_AT_A_TIME, None);
    let store = Arc::new(Held::default());
    let mut engine = open(&sim, &store);
    let id = submit(&sim, &mut engine, secret_run(&sim, false));
    sim.tick(&mut engine, 1);
    store.change(&store.only_name(), |inputs| {
        inputs.boot_id = "another".into();
    });
    let mut engine = restart(&sim, &store, engine, 0);
    assert_eq!(store.names(), Vec::<String>::new());
    finish_newest(&sim, &mut engine, 9);
    assert_eq!(ended(&sim, &id), as_ended("failed", 9));
}

#[test]
fn an_unreadable_file_or_another_request_in_it_is_refused() {
    for (check, other_command) in [("content", false), ("request", true)] {
        let (sim, store, mut engine) = waiting_world();
        // Without a token there is no fingerprint to tell the two requests apart.
        let id = submit(&sim, &mut engine, secret_run(&sim, false));
        let name = store.only_name();
        if other_command {
            store.change(&name, |inputs| {
                let Request::SubmitRun { argv, .. } = &mut inputs.request else {
                    unreachable!()
                };
                *argv = vec!["another".into()];
            });
        } else {
            store.put_back(&name, b"{\"format\":1,\"boot_id\":");
        }
        let _engine = restart(&sim, &store, engine, 0);
        assert_eq!(ended(&sim, &id), as_ended("error", 70));
        let reason = records(&sim, "request_finished")[0]["result"]["reason"].clone();
        assert_eq!(
            reason,
            format!(
                "stored launch environment refused: its {check} does not match, resubmit the request"
            )
        );
        assert_eq!(store.names(), Vec::<String>::new());
    }
}

#[test]
fn a_request_whose_entry_is_missing_ends_with_the_missing_environment_error() {
    for gate in [false, true] {
        let (sim, store, mut engine) = waiting_world();
        let request = if gate {
            secret_gate(&sim, ONE_STEP)
        } else {
            secret_run(&sim, false)
        };
        let id = submit(&sim, &mut engine, request);
        store.release(&store.only_name());
        let mut engine = restart(&sim, &store, engine, 0);
        idle(&sim, &mut engine);
        assert_eq!(sim.spawner.spawns().len(), 0);
        let result = &records(&sim, "request_finished")[0]["result"];
        if gate {
            assert_eq!(ended(&sim, &id), as_ended("resource_interrupted", 71));
            assert_eq!(result["resource_interruptions"][0]["detail"], LOST);
        } else {
            assert_eq!(ended(&sim, &id), as_ended("error", 70));
            assert_eq!(result["reason"], LOST);
        }
    }
}

#[test]
fn a_deadline_goes_on_while_no_daemon_runs() {
    let submit_gate = |sim: &Sim, engine: &mut Engine, declaration: &str| {
        let mut request = secret_gate(sim, declaration);
        let Request::SubmitGate { deadline_ms, .. } = &mut request else {
            unreachable!()
        };
        *deadline_ms = Some(60_000);
        submit(sim, engine, request)
    };
    for down_ms in [59_999, 60_000] {
        let (sim, store, mut engine) = waiting_world();
        let id = submit_gate(&sim, &mut engine, ONE_STEP);
        let mut engine = restart(&sim, &store, engine, down_ms);
        if down_ms == 59_999 {
            assert!(results(&sim).is_empty());
            sim.tick(&mut engine, 1);
        }
        assert_eq!(ended(&sim, &id), as_ended("deadline", 124), "{down_ms}");
        assert_eq!(sim.spawner.spawns().len(), 0);
    }

    // The last step ends while no daemon runs, one millisecond before the deadline or at it.
    for (ran_ms, expected) in [
        (59_998, as_ended("passed", 0)),
        (59_999, as_ended("deadline", 124)),
    ] {
        let sim = Sim::new(ONE_AT_A_TIME, None);
        let store = Arc::new(Held::default());
        let mut engine = open(&sim, &store);
        let id = submit_gate(&sim, &mut engine, ONE_STEP);
        sim.tick(&mut engine, 1);
        drop(engine);
        sim.clock.advance(Duration::from_millis(ran_ms));
        sim.finish(sim.spawner.running()[0], 0);
        sim.clock.advance(Duration::from_secs(5));
        let mut engine = open(&sim, &store);
        sim.tick(&mut engine, 1);
        assert_eq!(ended(&sim, &id), expected, "{ran_ms}");
    }
}

#[test]
fn a_queued_repro_runs_with_the_environment_of_the_gate_it_repeats() {
    let sim = Sim::new(
        &format!("{ONE_AT_A_TIME}[resources]\nidle_teardown = '1ms'\n"),
        None,
    );
    let store = Arc::new(Held::default());
    let mut engine = open(&sim, &store);
    let home = |value: &str| RequestOptions {
        caller_env: BTreeMap::from([("HOME".into(), value.into())]),
        ..RequestOptions::default()
    };
    let gate = engine
        .submit_gate_with(secret_gate(&sim, HOOKED), &home("/home/of-the-gate"))
        .unwrap();
    sim.tick(&mut engine, 1);
    for command in ["make", "unit", "drop"] {
        let spawn = finish_newest(&sim, &mut engine, 0);
        assert!(spawn.command.starts_with(command), "{}", spawn.command);
        sim.tick(&mut engine, 10);
    }
    assert_eq!(ended(&sim, &gate), as_ended("passed", 0));

    busy(&sim, &mut engine);
    let mut request = Request::SubmitRepro {
        submission_token: None,
        id: gate.to_string(),
        step: None,
        shard: 1,
        label: None,
    };
    set_token(&mut request, "repro-once");
    let repro = engine
        .submit_repro_with(request.clone(), &home("/home/of-the-repro"))
        .unwrap();
    let mut engine = restart(&sim, &store, engine, 1000);
    // The client that comes back is matched by what it sent, which has its own HOME.
    let joined = engine
        .submit_repro_with(request, &home("/home/of-the-repro"))
        .unwrap();
    assert_eq!(joined, repro);
    idle(&sim, &mut engine);
    let setup = finish_newest(&sim, &mut engine, 0);
    assert!(setup.command.starts_with("make "), "{}", setup.command);
    let unit = finish_newest(&sim, &mut engine, 4);
    assert_eq!(unit.command, "unit");
    for spawn in [&setup, &unit] {
        assert_eq!(spawn.env[VARIABLE], SECRET, "{}", spawn.command);
        assert_eq!(spawn.env["HOME"], "/home/of-the-gate", "{}", spawn.command);
    }
    assert_eq!(unit.env["EXTRA"], "template-331");
    assert_eq!(ended(&sim, &repro), as_ended("failed", 1));
}

#[test]
fn a_request_whose_client_does_not_come_back_is_cancelled() {
    #[derive(Clone, Copy, Debug)]
    enum Left {
        /// Waiting before and after the restart.
        Queued,
        /// Waiting at the restart, started since by the next daemon.
        Started,
        /// Between the two steps of a gate, the second of which the next daemon starts.
        HalfDone,
        /// Recorded as started, but never let go.
        Unreleased,
    }
    for left in [
        Left::Queued,
        Left::Started,
        Left::HalfDone,
        Left::Unreleased,
    ] {
        for (rejoin_ms, limit) in [(None, GRACE_MS), (Some(7_000), 7_000)] {
            for (back, detached) in [(false, false), (true, false), (false, true), (true, true)] {
                let case = format!("{left:?} {rejoin_ms:?} back: {back}, detached: {detached}");
                let options = RequestOptions {
                    rejoin_ms,
                    ..RequestOptions::default()
                };
                let (sim, store, mut engine) = waiting_world();
                let id = if matches!(left, Left::HalfDone) {
                    let request = secret_gate(&sim, TWO_STEPS);
                    engine.submit_gate_with(request, &options).unwrap()
                } else {
                    let request = secret_run(&sim, false);
                    engine
                        .submit_run_with(request, &options, Some(sim.stdio()))
                        .unwrap()
                };
                // It is there until the daemon is killed, so no row says that it left.
                let _events = engine.attach_with(id.clone(), &options, None).unwrap();
                if matches!(left, Left::HalfDone) {
                    idle(&sim, &mut engine);
                    busy(&sim, &mut engine);
                    assert_eq!(finish_newest(&sim, &mut engine, 0).command, "first");
                }
                if matches!(left, Left::Unreleased) {
                    idle(&sim, &mut engine);
                }
                if detached {
                    engine.detach(id.clone()).unwrap();
                }
                if matches!(left, Left::Unreleased) {
                    end_unreleased(&sim, sim.spawner.running()[0]);
                }
                let before = sim.spawner.spawns().len();
                let mut engine = restart(&sim, &store, engine, 3 * GRACE_MS);
                let rows = records(&sim, "detached").len();
                assert_eq!(rows, usize::from(detached), "{case}");
                // A launch that did not happen is tried again after a pause.
                let waited = match left {
                    Left::Queued => 0,
                    Left::Started | Left::HalfDone => 1,
                    Left::Unreleased => 100,
                };
                if waited > 0 {
                    sim.host.set_snapshot(Sim::snapshot(0, 16 * GIB));
                    sim.tick(&mut engine, waited);
                    assert_eq!(sim.spawner.spawns().len(), before + 1, "{case}");
                }
                sim.tick(&mut engine, limit - 1 - waited);
                assert!(!results(&sim).contains_key(id.as_str()), "{case}");
                assert!(!engine.cancelling(&id), "{case}");
                if back {
                    engine.attach_with(id.clone(), &options, None).unwrap();
                }
                sim.tick(&mut engine, 1);
                if !matches!(left, Left::Queued) {
                    assert_eq!(engine.cancelling(&id), !back, "{case}");
                    let stopped = sim.spawner.signals().len();
                    assert_eq!(stopped, usize::from(!back), "{case}");
                    finish_newest(&sim, &mut engine, 0);
                }
                match (left, back) {
                    (Left::Queued, true) => assert!(results(&sim).is_empty(), "{case}"),
                    (_, true) => assert_eq!(ended(&sim, &id), as_ended("passed", 0), "{case}"),
                    (_, false) => {
                        assert_eq!(ended(&sim, &id), as_ended("cancelled", 130), "{case}");
                    }
                }
            }
        }
    }
}

#[test]
fn a_rejoin_time_given_at_an_attach_counts_after_a_restart() {
    let attach = |engine: &mut Engine, id: &RequestId, rejoin_ms| {
        let options = RequestOptions {
            rejoin_ms,
            ..RequestOptions::default()
        };
        engine.attach_with(id.clone(), &options, None).unwrap();
    };
    for (submitted, limit) in [(None, 1_200_000), (Some(7_000), 1_200_000)] {
        let (sim, store, mut engine) = waiting_world();
        let options = RequestOptions {
            rejoin_ms: submitted,
            ..RequestOptions::default()
        };
        let request = secret_gate(&sim, ONE_STEP);
        let id = engine.submit_gate_with(request, &options).unwrap();
        attach(&mut engine, &id, Some(limit));
        // A client that states no time does not take the other's back.
        attach(&mut engine, &id, None);
        let mut engine = restart(&sim, &store, engine, 0);
        sim.tick(&mut engine, limit - 1);
        assert!(results(&sim).is_empty(), "{submitted:?}");
        sim.tick(&mut engine, 1);
        assert_eq!(ended(&sim, &id), as_ended("cancelled", 130));
    }
}

/// Ends a held command as its shim does when the daemon dies before releasing it.
fn end_unreleased(sim: &Sim, pid: u32) {
    let record = ExitRecord {
        exit_code: None,
        signal: None,
        ended_at: Timestamp::UNIX_EPOCH,
        max_rss_kib: 0,
        launch_error: None,
        not_launched: true,
        output_lost: false,
    };
    assert!(sim.spawner.finish(pid, record));
    sim.host.set_start_token(pid, None);
}

#[test]
fn a_run_that_was_running_at_the_restart_goes_on_without_its_client() {
    let sim = Sim::new(ONE_AT_A_TIME, None);
    let store = Arc::new(Held::default());
    let mut engine = open(&sim, &store);
    let id = submit(&sim, &mut engine, secret_run(&sim, false));
    sim.tick(&mut engine, 1);
    let mut engine = restart(&sim, &store, engine, 0);
    sim.tick(&mut engine, 2 * GRACE_MS);
    finish_newest(&sim, &mut engine, 9);
    assert_eq!(ended(&sim, &id), as_ended("failed", 9));
}

#[test]
fn a_fail_fast_request_answered_with_75_is_kept_after_a_restart() {
    for gate in [false, true] {
        let (sim, store, mut engine) = waiting_world();
        let mut request = if gate {
            secret_gate(&sim, ONE_STEP)
        } else {
            secret_run(&sim, true)
        };
        if let Request::SubmitGate { fail_fast, .. } = &mut request {
            *fail_fast = true;
        }
        let id = submit(&sim, &mut engine, request);
        let events = engine.attach(id.clone(), None).unwrap();
        // The caller is told only once the ledger says so.
        engine.ledger_mut().fail_next_append("detached");
        sim.tick(&mut engine, 1);
        assert!(!events.try_iter().any(|event| is_queued_reply(&event)));
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events), (Outcome::Queued, 75));

        let mut engine = restart(&sim, &store, engine, 2 * GRACE_MS);
        let retry = engine.queued_retry(&id).expect("the same answer again");
        assert_eq!(outcome(&retry), (Outcome::Queued, 75));
        sim.tick(&mut engine, 2 * GRACE_MS);
        assert_eq!(engine.queue()[0].id, id.as_str());
        idle(&sim, &mut engine);
        finish_newest(&sim, &mut engine, 0);
        assert_eq!(ended(&sim, &id), as_ended("passed", 0));
    }
}

fn is_queued_reply(event: &Message) -> bool {
    match event {
        Message::Response(Response::RunFinished { outcome, .. }) => *outcome == Outcome::Queued,
        Message::Response(Response::GateFinished { result, .. }) => {
            result.outcome == Outcome::Queued
        }
        _ => false,
    }
}

#[test]
fn a_fail_fast_caller_that_was_not_answered_is_told_when_it_comes_back() {
    let (sim, store, mut engine) = waiting_world();
    let id = submit(&sim, &mut engine, secret_run(&sim, true));
    let mut engine = restart(&sim, &store, engine, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(records(&sim, "detached"), Vec::<Value>::new());
    assert!(engine.queued_retry(&id).is_none());
    let events = engine.attach(id.clone(), Some(sim.stdio())).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Queued, 75));
    sim.tick(&mut engine, 2 * GRACE_MS);
    assert_eq!(engine.queue()[0].id, id.as_str());
}

fn state(engine: &mut Engine, id: &RequestId) -> Option<AcceptedState> {
    let page = Request::WhyPage {
        id: id.to_string(),
        after: None,
        limit: 1,
    };
    match control(engine, page) {
        Response::WhyPage { state, .. } => state,
        other => panic!("expected a page, got {other:?}"),
    }
}

#[test]
fn why_pages_name_the_state_and_leave_a_ready_run_waiting() {
    let (sim, _store, mut engine) = waiting_world();
    let id = submit(&sim, &mut engine, secret_run(&sim, true));
    engine.attach(id.clone(), None).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(state(&mut engine, &id), Some(AcceptedState::Queued));
    idle(&sim, &mut engine);

    let before = sim.rows("ledger.jsonl").len();
    for _ in 0..2 {
        assert_eq!(state(&mut engine, &id), Some(AcceptedState::Ready));
        sim.tick(&mut engine, 1);
    }
    assert_eq!(sim.rows("ledger.jsonl").len(), before);
    assert_eq!(sim.spawner.spawns().len(), 0);

    engine.attach(id.clone(), Some(sim.stdio())).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(state(&mut engine, &id), Some(AcceptedState::Running));
    finish_newest(&sim, &mut engine, 0);
    assert_eq!(state(&mut engine, &id), Some(AcceptedState::Finished));
}

#[test]
fn a_ready_run_waits_for_its_client_as_long_as_without_a_restart() {
    let start = || {
        let (sim, store, mut engine) = waiting_world();
        let id = submit(&sim, &mut engine, secret_run(&sim, true));
        engine.attach(id.clone(), None).unwrap();
        sim.tick(&mut engine, 1);
        idle(&sim, &mut engine);
        assert_eq!(engine.queue()[0].reason, "not_attached");
        (sim, store, engine, id)
    };

    let (sim, store, engine, id) = start();
    let mut engine = restart(&sim, &store, engine, READY_HOLD_MS - 2);
    sim.tick(&mut engine, 1);
    assert!(results(&sim).is_empty());
    sim.tick(&mut engine, 1);
    assert_eq!(ended(&sim, &id), as_ended("cancelled", 130));
    assert_eq!(sim.spawner.spawns().len(), 0);

    // The client is back in time, before the restart or after it.
    for before in [true, false] {
        let (sim, store, mut engine, id) = start();
        if before {
            busy(&sim, &mut engine);
            engine.attach(id.clone(), Some(sim.stdio())).unwrap();
        }
        let mut engine = restart(&sim, &store, engine, 1);
        if !before {
            sim.tick(&mut engine, 1);
            assert_eq!(sim.spawner.spawns().len(), 0);
            engine.attach(id.clone(), Some(sim.stdio())).unwrap();
        }
        idle(&sim, &mut engine);
        finish_newest(&sim, &mut engine, 0);
        assert_eq!(ended(&sim, &id), as_ended("passed", 0), "{before}");
    }
}

#[test]
fn a_ready_run_submitted_again_by_its_id_is_not_stopped_after_a_restart() {
    let (sim, store, mut engine) = waiting_world();
    let mut request = secret_run(&sim, true);
    let Request::SubmitRun { id, .. } = &mut request else {
        unreachable!()
    };
    *id = Some("nightly".into());
    let id = submit(&sim, &mut engine, request.clone());
    engine.attach(id.clone(), None).unwrap();
    sim.tick(&mut engine, 1);
    idle(&sim, &mut engine);
    assert_eq!(engine.queue()[0].reason, "not_attached");

    busy(&sim, &mut engine);
    // A client that sends no submission token, as the server handles it.
    assert_eq!(submit(&sim, &mut engine, request), id);
    engine.attach(id.clone(), None).unwrap();
    idle(&sim, &mut engine);
    assert_eq!(sim.spawner.spawns().len(), 1);
    let mut engine = restart(&sim, &store, engine, 1);
    sim.tick(&mut engine, READY_HOLD_MS);
    assert!(results(&sim).is_empty(), "{:?}", results(&sim));
    finish_newest(&sim, &mut engine, 0);
    assert_eq!(ended(&sim, &id), as_ended("passed", 0));
}

/// The simulated clock with a wall clock that somebody sets.
struct SetWall {
    clock: Arc<FakeClock>,
    behind_ms: AtomicU64,
}

impl Clock for SetWall {
    fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    fn wall(&self) -> SystemTime {
        self.clock.wall() - Duration::from_millis(self.behind_ms.load(Ordering::SeqCst))
    }
}

#[test]
fn waiting_requests_keep_their_place_and_age_when_the_wall_clock_was_set_back() {
    let sim = Sim::new(ONE_AT_A_TIME, None);
    let store = Arc::new(Held::default());
    let clock = Arc::new(SetWall {
        clock: sim.clock.clone(),
        behind_ms: AtomicU64::new(0),
    });
    let open = || {
        let deps = EngineDeps {
            clock: clock.clone(),
            ..sim.deps()
        };
        Engine::open_with_inputs(deps, store.clone()).unwrap()
    };
    let mut engine = open();
    busy(&sim, &mut engine);
    let mut request = secret_gate(&sim, ONE_STEP);
    let Request::SubmitGate { deadline_ms, .. } = &mut request else {
        unreachable!()
    };
    *deadline_ms = Some(90_000);
    let gate = submit(&sim, &mut engine, request);
    sim.tick(&mut engine, 1000);
    clock.behind_ms.store(3_600_000, Ordering::SeqCst);
    let run = submit(&sim, &mut engine, secret_run(&sim, false));
    drop(engine);
    sim.clock.advance(Duration::from_secs(59));

    let mut engine = open();
    let last = submit(&sim, &mut engine, secret_run(&sim, false));
    for id in [&gate, &run] {
        engine.attach(id.clone(), None).unwrap();
    }
    let places = |engine: &Engine| -> Vec<String> {
        engine.queue().into_iter().map(|entry| entry.id).collect()
    };
    let expected = [&gate, &run, &last].map(ToString::to_string);
    sim.tick(&mut engine, 1);
    assert_eq!(places(&engine), expected);
    sim.tick(&mut engine, 29_998);
    assert!(results(&sim).is_empty());
    sim.tick(&mut engine, 1);
    assert_eq!(ended(&sim, &gate), as_ended("deadline", 124));
}

#[test]
fn a_ready_hold_lasts_as_long_when_the_wall_clock_was_set_back() {
    let sim = Sim::new(ONE_AT_A_TIME, None);
    let store = Arc::new(Held::default());
    let clock = Arc::new(SetWall {
        clock: sim.clock.clone(),
        behind_ms: AtomicU64::new(0),
    });
    let open = || {
        let deps = EngineDeps {
            clock: clock.clone(),
            ..sim.deps()
        };
        Engine::open_with_inputs(deps, store.clone()).unwrap()
    };
    let mut engine = open();
    busy(&sim, &mut engine);
    let id = submit(&sim, &mut engine, secret_run(&sim, true));
    engine.attach(id.clone(), None).unwrap();
    sim.tick(&mut engine, 1);
    idle(&sim, &mut engine);
    assert_eq!(engine.queue()[0].reason, "not_attached");
    clock.behind_ms.store(3_600_000, Ordering::SeqCst);
    drop(engine);
    sim.clock.advance(Duration::from_millis(READY_HOLD_MS - 2));

    let mut engine = open();
    sim.tick(&mut engine, 1);
    assert!(results(&sim).is_empty());
    sim.tick(&mut engine, 1);
    assert_eq!(ended(&sim, &id), as_ended("cancelled", 130));
}

#[test]
fn the_clock_of_the_service_store_goes_on_from_one_daemon_to_the_next() {
    let uptime_ms = || -> u64 {
        let text = fs::read_to_string("/proc/uptime").unwrap();
        let (seconds, rest) = text.split_once('.').unwrap();
        seconds.parse::<u64>().unwrap() * 1000 + rest[..2].parse::<u64>().unwrap() * 10
    };
    let fds = FdStore::from_env(|key| match key {
        "NOTIFY_SOCKET" => Some("@airspace-nobody-listens".into()),
        "FDSTORE" => Some("8".into()),
        _ => None,
    });
    let store = ServiceStore::new(fds.unwrap(), Vec::new());
    let clock = store.boot_clock().expect("a clock of its own");
    let before = uptime_ms();
    let now = clock.now_ms();
    assert!((before..=uptime_ms() + 10).contains(&now), "{before} {now}");
}

#[test]
fn a_daemon_whose_own_clock_starts_again_goes_by_the_clock_of_the_store() {
    let sim = Sim::new(ONE_AT_A_TIME, None);
    sim.clock.advance(Duration::from_secs(3600));
    let store = Arc::new(Held {
        clock: Some(sim.clock.clone()),
        ..Held::default()
    });
    let open = || {
        let deps = EngineDeps {
            clock: Arc::new(FakeClock::new(SystemTime::UNIX_EPOCH)),
            ..sim.deps()
        };
        Engine::open_with_inputs(deps, store.clone()).unwrap()
    };
    let mut engine = open();
    busy(&sim, &mut engine);
    let mut request = secret_gate(&sim, ONE_STEP);
    let Request::SubmitGate { deadline_ms, .. } = &mut request else {
        unreachable!()
    };
    *deadline_ms = Some(60_000);
    let id = submit(&sim, &mut engine, request);
    for kind in ["request_submitted", "job_queued"] {
        let boot = &records(&sim, kind)[0]["boot"];
        assert_eq!(boot["ms"], 3_600_001, "{kind}");
        assert_eq!(boot["boot_id"], "fake-boot");
    }
    drop(engine);
    sim.clock.advance(Duration::from_millis(59_999));
    let mut engine = open();
    assert!(results(&sim).is_empty());
    sim.tick(&mut engine, 1);
    assert_eq!(ended(&sim, &id), as_ended("deadline", 124));
}

#[test]
fn work_that_was_not_recorded_as_queued_has_waited_since_its_request_came() {
    for (gate, last, jobs) in [
        (false, "request_submitted", 1),
        (true, "request_submitted", 2),
        (true, "job_queued", 2),
    ] {
        let (sim, store, mut engine) = waiting_world();
        for unit in ["a.first", "b.first", "one.second"] {
            fs::write(sim.repo.join(unit), "").unwrap();
        }
        let request = if gate {
            secret_gate(&sim, EVERY_KIND)
        } else {
            secret_run(&sim, false)
        };
        submit(&sim, &mut engine, request);
        drop(engine);
        truncate_after(&sim, last);
        sim.clock.advance(Duration::from_millis(5000));
        let _engine = open(&sim, &store);
        let submitted = records(&sim, "request_submitted")[0]["boot"].clone();
        assert_eq!(submitted["ms"], 1);
        let queued: Vec<_> = records(&sim, "job_queued")
            .into_iter()
            .map(|row| row["boot"].clone())
            .collect();
        assert_eq!(queued, vec![submitted; jobs], "{gate} {last}");
    }
}

#[test]
fn a_next_step_that_was_not_recorded_as_queued_has_waited_since_the_step_before_it_ended() {
    for ended_while_down in [false, true] {
        let sim = Sim::new(ONE_AT_A_TIME, None);
        let store = Arc::new(Held::default());
        let mut engine = open(&sim, &store);
        submit(&sim, &mut engine, secret_gate(&sim, TWO_STEPS));
        sim.tick(&mut engine, 500);
        busy(&sim, &mut engine);
        let ended_ms = sim.clock.now_ms();
        if ended_while_down {
            drop(engine);
            sim.finish(sim.spawner.running()[0], 0);
        } else {
            finish_newest(&sim, &mut engine, 0);
            drop(engine);
            truncate_after(&sim, "job_finished");
        }
        sim.clock.advance(Duration::from_millis(5000));
        let _engine = open(&sim, &store);
        let queued = records(&sim, "job_queued");
        assert_eq!(queued.len(), 2, "{ended_while_down}");
        assert_eq!(queued[1]["boot"]["ms"], ended_ms, "{ended_while_down}");
        assert_eq!(queued[1]["ts"], records(&sim, "job_finished")[0]["ts"]);
    }
}

#[test]
fn a_step_that_becomes_ready_at_a_restart_has_waited_since_the_steps_it_needs_ended() {
    const A_ENDS_MS: u64 = 10_000;
    const C_ENDS_MS: u64 = 100_000;
    // A serial step also has to wait for `c`, because it runs alone.
    for (serial, since) in [(false, A_ENDS_MS), (true, C_ENDS_MS)] {
        for order in ["'b', 'c'", "'c', 'b'"] {
            let sim = Sim::new("", None);
            let store = Arc::new(Held::default());
            let mut engine = open(&sim, &store);
            fs::write(sim.repo.join("one.case"), "").unwrap();
            let declaration = format!(
                "version = 1\n[steps.a]\nrun = 'a'\n[steps.c]\nrun = 'c'\n\
                 [steps.b]\nrun = 'b {{units}}'\nunits = ['*.case']\nneeds = ['a']\n\
                 [gates]\ndefault = [{order}]\n"
            );
            sim.declaration(&declaration);
            if serial {
                let entry = Request::SerialAdd {
                    repo: sim.repo.display().to_string(),
                    step: "b".into(),
                    unit: "one.case".into(),
                    reason: "interference".into(),
                    evidence: None,
                    note: None,
                };
                control(&mut engine, entry);
            }
            submit(&sim, &mut engine, secret_gate(&sim, &declaration));
            sim.tick(&mut engine, 1);
            let started = sim.spawner.spawns();
            assert_eq!(started.len(), 2);
            drop(engine);
            for (command, at) in [("a", A_ENDS_MS), ("c", C_ENDS_MS)] {
                sim.clock
                    .advance(Duration::from_millis(at - sim.clock.now_ms()));
                let mut spawns = started.iter();
                let spawn = spawns.find(|spawn| spawn.command == command).unwrap();
                sim.finish(spawn.pid, 0);
            }
            sim.clock.advance(Duration::from_secs(60));
            let _engine = open(&sim, &store);
            let queued = records(&sim, "job_queued");
            let next = queued.last().unwrap();
            assert_eq!((queued.len(), &next["job"]["step"]), (3, &"b".into()));
            assert_eq!(next["boot"]["ms"], since, "serial: {serial}, {order}");
        }
    }
}

const ENFORCE_PRESSURE: &str = "[memory]\nmode = 'enforce'\n[pressure]\nwindow = '100ms'\n\
     stop_windows = 2\nresume_windows = 1\n";
/// Only `unit` may be stopped to free memory.
const RERUNNABLE: &str = "version = 1\n[steps.unit]\nrun = 'unit'\nrerunnable = true\n\
     [steps.other]\nrun = 'other'\nrerunnable = false\n[gates]\ndefault = ['other', 'unit']\n";

fn under_pressure(sim: &Sim, engine: &mut Engine) {
    for total_us in [0, 50_000, 100_000] {
        let mut snapshot = Sim::snapshot(0, GIB);
        snapshot.psi_memory.some = Some(PressureLine {
            avg10: 50.0,
            total_us,
        });
        snapshot.psi_memory.full = Some(PressureLine {
            avg10: 0.0,
            total_us: 0,
        });
        sim.host.set_snapshot(snapshot);
        sim.tick(engine, 100);
    }
    sim.host.set_snapshot(Sim::snapshot(0, 16 * GIB));
}

/// Ends a process as a kill of its group does.
fn end_killed(sim: &Sim, pid: u32) {
    let record = ExitRecord {
        exit_code: None,
        signal: Some(Signal::KILL.as_raw()),
        ended_at: Timestamp::try_from(sim.clock.wall()).unwrap(),
        max_rss_kib: 0,
        launch_error: None,
        not_launched: false,
        output_lost: false,
    };
    assert!(sim.spawner.finish(pid, record));
    sim.host.set_start_token(pid, None);
}

#[test]
fn a_job_killed_for_memory_pressure_just_before_a_restart_has_not_failed() {
    for gate in [true, false] {
        let sim = Sim::new(ENFORCE_PRESSURE, Some(DELEGATED));
        let groups = sim.groups.clone().unwrap();
        let store = Arc::new(Held::default());
        let mut engine = open(&sim, &store);
        sim.tick(&mut engine, 1);
        let request = if gate {
            secret_gate(&sim, RERUNNABLE)
        } else {
            sim.run(1, 1, false, true)
        };
        let id = submit(&sim, &mut engine, request);
        let mut leaves = Vec::new();
        for _ in 0..if gate { 2 } else { 1 } {
            // A start counts against the memory for 2 s.
            sim.tick(&mut engine, 2_001);
            sim.tick(&mut engine, 1);
            let spawn = sim.spawner.spawns().pop().unwrap();
            let leaf = groups.leaf_of(spawn.cgroup_procs.as_ref().unwrap());
            let usage = CgroupUsage {
                anon: GIB,
                memory_current: GIB,
                ..CgroupUsage::default()
            };
            groups.script_usage(leaf.as_ref().unwrap(), [usage]);
            leaves.push((spawn, leaf.unwrap()));
        }
        let (stopped, leaf) = leaves.pop().unwrap();
        under_pressure(&sim, &mut engine);
        assert_eq!(groups.kills(), [leaf]);
        drop(engine);
        end_killed(&sim, stopped.pid);
        let killed_ms = sim.clock.now_ms();
        sim.clock.advance(Duration::from_secs(5));
        if let Some((other, _)) = leaves.pop() {
            assert_eq!([&*other.command, &*stopped.command], ["other", "unit"]);
            sim.finish(other.pid, 0);
        }

        let mut engine = open(&sim, &store);
        if !gate {
            assert_eq!(ended(&sim, &id), as_ended("preempted", 76));
            continue;
        }
        let finished = records(&sim, "job_finished");
        let stopped = finished.iter().find(|row| row["requeue"] == "pressure");
        assert_eq!(stopped.unwrap()["exit_code"], 76);
        let again = records(&sim, "job_queued").pop().unwrap();
        assert_eq!(again["job"]["step"], "unit");
        assert_eq!(again["boot"]["ms"], killed_ms);
        sim.tick(&mut engine, 1);
        assert_eq!(finish_newest(&sim, &mut engine, 0).command, "unit");
        assert_eq!(sim.spawner.spawns().len(), 3);
        assert_eq!(ended(&sim, &id), as_ended("passed", 0));
    }
}

const TIME_LIMITED: &str = "version = 1\n[steps.unit]\nrun = 'unit'\ntimeout = '1m'\n[gates]\n\
     default = ['unit']\n";

#[test]
fn a_step_stopped_at_its_time_limit_has_failed_even_if_it_exits_0_after_a_restart() {
    for ended_while_down in [true, false] {
        let sim = Sim::new("[stop]\ngrace = '10s'\n", None);
        let store = Arc::new(Held::default());
        let mut engine = open(&sim, &store);
        let id = submit(&sim, &mut engine, secret_gate(&sim, TIME_LIMITED));
        sim.tick(&mut engine, 1);
        sim.tick(&mut engine, 60_000);
        let pid = sim.spawner.running()[0];
        assert_eq!(sim.spawner.signals(), [(pid, Signal::TERM)]);
        drop(engine);
        if ended_while_down {
            sim.finish(pid, 0);
        }
        let mut engine = open(&sim, &store);
        if !ended_while_down {
            engine.attach(id.clone(), None).unwrap();
            sim.tick(&mut engine, 9_999);
            assert_eq!(sim.spawner.signals(), [(pid, Signal::TERM)]);
            sim.tick(&mut engine, 1);
            let sent = [(pid, Signal::TERM), (pid, Signal::KILL)];
            assert_eq!(sim.spawner.signals(), sent);
            sim.finish(pid, 0);
            sim.tick(&mut engine, 1);
        }
        let finished = &records(&sim, "job_finished")[0];
        assert_eq!(finished["reason"], "timeout", "{ended_while_down}");
        assert_eq!(finished["exit_code"], 124);
        assert_eq!(ended(&sim, &id), as_ended("failed", 1));
        assert_eq!(sim.spawner.spawns().len(), 1);
    }
}

/// Notes, at each signal, whether the reason for it could be read by a later daemon.
struct ReasonAtSignal {
    spawner: Arc<FakeSpawner>,
    on_disk: Mutex<Vec<bool>>,
}

impl Spawner for ReasonAtSignal {
    fn spawn(&self, request: SpawnRequest) -> Result<Spawned, HostError> {
        self.spawner.spawn(request)
    }

    fn hold(&self, request: HeldRequest) -> Result<HeldShim, HostError> {
        self.spawner.hold(request)
    }

    fn signal_session(&self, sid: u32, signal: Signal) -> Result<usize, HostError> {
        let spawns = self.spawner.spawns();
        let exit = &spawns
            .iter()
            .find(|spawn| spawn.pid == sid)
            .unwrap()
            .exit_file;
        let written = exit.with_extension("stop-reason").is_file();
        self.on_disk.lock().unwrap().push(written);
        self.spawner.signal_session(sid, signal)
    }

    fn read_exit(&self, exit_file: &Path) -> Result<Option<ExitRecord>, HostError> {
        self.spawner.read_exit(exit_file)
    }
}

#[test]
fn the_reason_is_written_before_a_job_is_signalled() {
    let sim = Sim::new("", None);
    let store = Arc::new(Held::default());
    let watching = Arc::new(ReasonAtSignal {
        spawner: sim.spawner.clone(),
        on_disk: Mutex::default(),
    });
    let mut deps = sim.deps();
    deps.spawner = watching.clone();
    let mut engine = Engine::open_with_inputs(deps, store).unwrap();
    submit(&sim, &mut engine, secret_gate(&sim, TIME_LIMITED));
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 60_000);
    assert_eq!(*watching.on_disk.lock().unwrap(), [true]);
}

#[test]
fn a_reason_that_cannot_be_written_does_not_hold_the_signal_back() {
    let sim = Sim::new("", None);
    let store = Arc::new(Held::default());
    let mut engine = open(&sim, &store);
    let id = submit(&sim, &mut engine, secret_gate(&sim, TIME_LIMITED));
    sim.tick(&mut engine, 1);
    let exit = sim.spawner.spawns()[0].exit_file.clone();
    // A folder in its place refuses the file.
    fs::create_dir(exit.with_extension("stop-reason")).unwrap();
    sim.clock.advance(Duration::from_secs(60));
    engine.tick().unwrap();
    let pid = sim.spawner.running()[0];
    assert_eq!(sim.spawner.signals(), [(pid, Signal::TERM)]);

    sim.finish(pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(records(&sim, "job_finished")[0]["reason"], "timeout");
    assert_eq!(ended(&sim, &id), as_ended("failed", 1));
}

const MIB: u64 = 1 << 20;

#[test]
fn a_shard_to_run_again_keeps_its_count_and_its_larger_estimate() {
    // The ledger ends after the finish, before the row that queues it again, or after the restart
    // of the shard.
    for cut in ["job_finished", "job_requeued", "nothing"] {
        let sim = Sim::new(
            "[memory]\nmode = 'shadow'\nunstated_ceiling = '64MiB'\nunknown_estimate = '1MiB'\n\
             [queue]\nmax_requeues = 1\n[enforcement]\nconflicts = []\n",
            Some(DELEGATED),
        );
        let store = Arc::new(Held::default());
        let mut engine = open(&sim, &store);
        sim.tick(&mut engine, 1);
        let id = submit(&sim, &mut engine, secret_gate(&sim, ONE_STEP));
        sim.tick(&mut engine, 1);
        kill_from_outside(&sim, &mut engine);
        assert_eq!(records(&sim, "job_requeued").len(), 1);
        if cut == "nothing" {
            engine = restart(&sim, &store, engine, 1);
        } else {
            for pid in sim.spawner.running() {
                sim.spawner.lose_shim(pid);
                sim.host.set_start_token(pid, None);
            }
            drop(engine);
            truncate_after(&sim, cut);
            engine = open(&sim, &store);
        }
        engine.attach(id.clone(), None).unwrap();
        for _ in 0..3 {
            sim.tick(&mut engine, 100);
        }
        assert_eq!(records(&sim, "job_requeued").len(), 1, "{cut}");
        assert_eq!(sim.spawner.running().len(), 1, "{cut}");
        let caps: Vec<_> = sim
            .rows("decisions.jsonl")
            .into_iter()
            .filter(|row| row["kind"] == "cap")
            .map(|row| row["estimate"].as_u64().unwrap())
            .collect();
        // The 8 MiB it used by the default retry factor of 1.25.
        assert_eq!(caps.last(), Some(&(10 * MIB)), "{cut}");
        kill_from_outside(&sim, &mut engine);
        assert_eq!(sim.spawner.running(), Vec::<u32>::new(), "{cut}");
        assert_eq!(ended(&sim, &id), as_ended("resource_interrupted", 71));
    }
}

fn truncate_after(sim: &Sim, kind: &str) {
    let path = sim.state.join("ledger.jsonl");
    let rows = sim.rows("ledger.jsonl");
    let last = rows.iter().position(|row| row["rec"]["type"] == kind);
    let text = fs::read_to_string(&path).unwrap();
    let kept: String = text.split_inclusive('\n').take(last.unwrap() + 1).collect();
    fs::write(&path, kept).unwrap();
}

/// Kills the only running command for memory, but not at a limit of its own.
fn kill_from_outside(sim: &Sim, engine: &mut Engine) {
    let pid = sim.spawner.running()[0];
    let spawns = sim.spawner.spawns();
    let spawn = spawns.iter().find(|spawn| spawn.pid == pid).unwrap();
    let groups = sim.groups.as_ref().unwrap();
    let leaf = groups.leaf_of(spawn.cgroup_procs.as_ref().unwrap());
    groups.script_usage(
        &leaf.unwrap(),
        [CgroupUsage {
            memory_peak: Some(8 * MIB),
            events_oom: 0,
            events_oom_kill: 1,
            ..CgroupUsage::default()
        }],
    );
    let record = ExitRecord {
        exit_code: None,
        signal: Some(Signal::KILL.as_raw()),
        ended_at: Timestamp::try_from(sim.clock.wall()).unwrap(),
        max_rss_kib: 128,
        launch_error: None,
        not_launched: false,
        output_lost: false,
    };
    assert!(sim.spawner.finish(pid, record));
    sim.host.set_start_token(pid, None);
    for _ in 0..3 {
        sim.tick(engine, 100);
    }
}

#[test]
fn a_setup_is_taken_over_and_only_a_failed_one_ends_its_request() {
    for setup_ended in [None, Some(0), Some(6)] {
        let sim = Sim::new(ONE_AT_A_TIME, None);
        let store = Arc::new(Held::default());
        let mut engine = open(&sim, &store);
        let id = submit(&sim, &mut engine, secret_gate(&sim, HOOKED));
        sim.tick(&mut engine, 1);
        let setup = sim.spawner.spawns().pop().unwrap();
        let name = setup.command.strip_prefix("make ").unwrap();
        if let Some(code) = setup_ended {
            sim.finish(setup.pid, code);
        }
        let mut engine = restart(&sim, &store, engine, 1);
        engine.attach(id.clone(), None).unwrap();
        sim.tick(&mut engine, 1);
        if setup_ended.is_none() {
            assert_eq!(sim.spawner.spawns().len(), 1, "the setup still runs");
            sim.finish(setup.pid, 0);
            sim.tick(&mut engine, 1);
        }
        let next = finish_newest(&sim, &mut engine, 0);
        assert_eq!(sim.spawner.spawns().len(), 2, "{setup_ended:?}");
        if setup_ended == Some(6) {
            assert_eq!(next.command, format!("drop {name}"));
            assert_eq!(ended(&sim, &id), as_ended("resource_interrupted", 71));
            let result = &records(&sim, "request_finished")[0]["result"];
            let detail = &result["resource_interruptions"][0]["detail"];
            assert_eq!(detail, "setup hook exited 6");
        } else {
            assert_eq!(next.command, "unit");
            assert_eq!(next.env[VARIABLE], SECRET);
            assert_eq!(ended(&sim, &id), as_ended("passed", 0));
        }
    }
}

#[test]
fn a_finished_teardown_is_not_repeated_when_the_daemon_dies_as_its_instance_goes() {
    let sim = Sim::new(ONE_AT_A_TIME, None);
    let store = Arc::new(Held::default());
    let mut engine = open(&sim, &store);
    let id = submit(&sim, &mut engine, secret_gate(&sim, HOOKED));
    sim.tick(&mut engine, 1);
    finish_newest(&sim, &mut engine, 0);
    finish_newest(&sim, &mut engine, 0);
    assert_eq!(ended(&sim, &id), as_ended("passed", 0));
    sim.tick(&mut engine, 60 * 60 * 1000);
    let teardown = sim.spawner.spawns().pop().unwrap();
    assert!(
        teardown.command.starts_with("drop "),
        "{}",
        teardown.command
    );
    engine.ledger_mut().fail_next_append("instance_destroyed");
    sim.finish(teardown.pid, 0);
    assert!(engine.tick().is_err());

    let mut engine = restart(&sim, &store, engine, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 3);
    assert_eq!(records(&sim, "instance_destroyed").len(), 1);
    assert_eq!(ended(&sim, &id), as_ended("passed", 0));
}

#[test]
fn a_record_of_an_earlier_setup_does_not_answer_for_a_new_one() {
    let sim = Sim::new(ONE_AT_A_TIME, None);
    let store = Arc::new(Held::default());
    let mut engine = open(&sim, &store);
    let first = submit(&sim, &mut engine, secret_gate(&sim, HOOKED));
    sim.tick(&mut engine, 1);
    let setup = sim.spawner.spawns().pop().unwrap();
    let name = setup.command.strip_prefix("make ").unwrap().to_owned();
    let record = sim.state.join(format!("instances/{name}.setup.json"));
    let left_over = fs::read(&record).unwrap();
    for _ in 0..3 {
        for pid in sim.spawner.running() {
            sim.finish(pid, 0);
        }
        sim.tick(&mut engine, 1);
    }
    assert_eq!(ended(&sim, &first), as_ended("passed", 0));
    for _ in 0..3 {
        sim.tick(&mut engine, 60 * 60 * 1000);
        for pid in sim.spawner.running() {
            sim.finish(pid, 0);
        }
    }
    assert!(!record.exists());
    // What a daemon leaves when it dies after the row that ends an instance.
    fs::write(&record, left_over).unwrap();

    submit(&sim, &mut engine, secret_gate(&sim, HOOKED));
    // Stops right after the name is taken, before the new setup has a record of its own.
    engine.ledger_mut().fail_next_append("instance_created");
    assert!(engine.tick().is_err());
    assert!(!record.exists());
}

/// The row types of commit b2f00cc, frozen: a change here would hide that it cannot read a row.
#[allow(dead_code)]
mod installed {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use jiff::Timestamp;
    use serde::Deserialize;

    type JobId = String;
    type RequestId = String;

    #[derive(Deserialize)]
    pub struct Frame {
        pub v: u32,
        pub rec: LedgerRecord,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum LedgerRecord {
        DaemonStarted {
            ts: Timestamp,
            pid: u32,
        },
        RequestSubmitted {
            ts: Timestamp,
            id: RequestId,
            request: Box<Request>,
            #[serde(default)]
            fingerprint: Option<String>,
        },
        JobQueued {
            ts: Timestamp,
            job: Box<JobSpec>,
        },
        JobStarted {
            ts: Timestamp,
            job: JobId,
            pid: u32,
            start_token: JobStartToken,
            leaf: Option<PathBuf>,
        },
        JobFinished {
            ts: Timestamp,
            #[serde(default)]
            reason: Option<String>,
            job: JobId,
            outcome: Outcome,
            exit_code: i32,
            duration_ms: u64,
            peak_bytes: u64,
        },
        JobRequeued {
            ts: Timestamp,
            job: JobId,
            reason: String,
        },
        RequestFinished {
            ts: Timestamp,
            result: RequestResult,
        },
        ProfileSet {
            ts: Timestamp,
            name: String,
            source: ProfileSource,
            until: Option<Timestamp>,
        },
        HoldSet {
            ts: Timestamp,
            purpose: String,
            threads: u32,
            until: Option<Timestamp>,
        },
        HoldReleased {
            ts: Timestamp,
            purpose: String,
        },
        LimitSet {
            ts: Timestamp,
            id: RequestId,
            threads: Option<u32>,
        },
        ConfigSet {
            ts: Timestamp,
            key: String,
            value: String,
        },
        ProposalPending {
            ts: Timestamp,
            repo: PathBuf,
            proposal: PendingProposal,
        },
        ProposalResolved {
            ts: Timestamp,
            repo: PathBuf,
            step: String,
            unit: String,
        },
        Control {
            ts: Timestamp,
            op: String,
            caller: String,
        },
        InstanceCreated {
            ts: Timestamp,
            repo: PathBuf,
            resource: String,
            name: String,
        },
        InstanceDestroyed {
            ts: Timestamp,
            repo: PathBuf,
            resource: String,
            name: String,
        },
        Attached {
            ts: Timestamp,
            id: RequestId,
        },
        Detached {
            ts: Timestamp,
            id: RequestId,
        },
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    pub enum RequestResult {
        Gate(GateResult),
        Run(RunResult),
    }

    #[derive(Deserialize)]
    pub struct JobStartToken {
        pub boot_id: String,
        pub starttime: u64,
    }

    #[derive(Deserialize)]
    pub struct JobSpec {
        pub id: JobId,
        pub request: RequestId,
        pub kind: JobKind,
        pub argv: Vec<String>,
        pub cwd: PathBuf,
        pub env: BTreeMap<String, String>,
        pub threads: ThreadRange,
        pub mem_bytes: Option<u64>,
        pub preemptible: bool,
        pub rerunnable: bool,
        pub label: Option<String>,
        pub client: Option<String>,
        pub repo: Option<PathBuf>,
        pub repo_name: Option<String>,
        pub gate: Option<String>,
        pub step: Option<String>,
        pub shard: Option<u32>,
        pub seed: u64,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum JobKind {
        Run,
        Shard,
    }

    #[derive(Deserialize)]
    pub struct ThreadRange {
        pub min: u32,
        pub max: u32,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "kebab-case")]
    pub enum ProfileSource {
        Default,
        Set,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
    pub enum Request {
        Hello {
            proto: u32,
            client: String,
            client_version: String,
        },
        SubmitRun {
            #[serde(default)]
            submission_token: Option<String>,
            argv: Vec<String>,
            cwd: String,
            env: BTreeMap<String, String>,
            threads: Threads,
            mem_bytes: Option<u64>,
            label: Option<String>,
            fail_fast: bool,
            preemptible: bool,
            id: Option<String>,
        },
        SubmitGate {
            #[serde(default)]
            submission_token: Option<String>,
            #[serde(default)]
            id: Option<String>,
            repo: String,
            gate: String,
            steps: Vec<String>,
            base: Option<String>,
            env: BTreeMap<String, String>,
            fallback_argv: Option<Vec<String>>,
            fail_fast: bool,
            deadline_ms: Option<u64>,
            guard: Guard,
            label: Option<String>,
            client: Option<String>,
        },
        AttachSubmission {
            submission_token: String,
            #[serde(default)]
            fingerprint: Option<String>,
        },
        CancelSubmission {
            submission_token: String,
            fingerprint: String,
        },
        Attach {
            id: String,
        },
        Cancel {
            id: String,
        },
        Status {},
        Queue {},
        Why {
            id: String,
        },
        Doctor {},
        ProfileList {},
        ProfileUse {
            name: String,
            for_ms: Option<u64>,
            until: Option<String>,
        },
        HoldStarts {
            for_ms: Option<u64>,
            until: Option<String>,
        },
        ReleaseStarts {},
        HoldThreads {
            purpose: String,
            threads: u32,
            for_ms: Option<u64>,
            until: Option<String>,
        },
        ReleaseThreads {
            purpose: String,
        },
        Limit {
            id: String,
            threads: Option<u32>,
        },
        SerialList {
            repo: String,
        },
        SerialAdd {
            repo: String,
            step: String,
            unit: String,
            reason: String,
            evidence: Option<String>,
            note: Option<String>,
        },
        SerialRemove {
            repo: String,
            step: String,
            unit: String,
        },
        SerialDismiss {
            repo: String,
            step: String,
            unit: String,
        },
        SerialProve {
            #[serde(default)]
            submission_token: Option<String>,
            repo: String,
            step: String,
            unit: String,
            runs: u32,
            seed: Option<u64>,
            label: Option<String>,
            client: Option<String>,
        },
        SubmitRepro {
            #[serde(default)]
            submission_token: Option<String>,
            id: String,
            step: Option<String>,
            shard: u32,
            label: Option<String>,
        },
        ConfigSet {
            key: String,
            value: String,
        },
        DashboardToken {
            rotate: bool,
        },
        GateDetail {
            id: String,
        },
        Log {
            id: String,
            step: String,
            shard: u32,
            offset: u64,
            max_bytes: u32,
        },
        History {
            days: u32,
        },
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Guard {
        Write,
        Report,
        Off,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Threads {
        pub min: u32,
        pub max: u32,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Outcome {
        Passed,
        Failed,
        Queued,
        Preempted,
        ResourceInterrupted,
        Cancelled,
        Deadline,
        Skipped,
        Error,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename = "gate_result")]
    pub struct GateResult {
        pub proto: u32,
        pub id: String,
        pub repo: String,
        pub gate: String,
        pub outcome: Outcome,
        pub exit_code: i32,
        pub submitted_at: String,
        pub finished_at: String,
        pub wall_ms: u64,
        pub waited_ms: u64,
        pub steps: Vec<StepResult>,
        pub serial_proposals: Vec<SerialProposal>,
        pub serial_written: bool,
        pub lint: Vec<LintFinding>,
        pub resource_interruptions: Vec<ResourceInterruption>,
    }

    #[derive(Deserialize)]
    pub struct StepResult {
        pub step: String,
        pub outcome: Outcome,
        pub needs: Vec<String>,
        pub wall_ms: u64,
        pub shards: Vec<ShardResult>,
        pub guard: Vec<GuardResult>,
    }

    #[derive(Deserialize)]
    pub struct ShardResult {
        pub shard: u32,
        pub of: u32,
        pub serial: bool,
        pub units: Vec<String>,
        pub threads: u32,
        pub attempts: u32,
        pub outcome: Outcome,
        pub exit_code: Option<i32>,
        pub duration_ms: u64,
        pub log: String,
        pub peak_bytes: u64,
        pub waits: Vec<ShardWait>,
    }

    #[derive(Deserialize)]
    pub struct GuardResult {
        pub unit: String,
        pub failed_in_parallel: bool,
        pub passed_alone: bool,
    }

    #[derive(Deserialize)]
    pub struct ResourceInterruption {
        pub step: String,
        pub shard: u32,
        pub kind: String,
        pub detail: String,
    }

    #[derive(Deserialize)]
    pub struct SerialProposal {
        pub step: String,
        pub unit: String,
        pub reason: String,
        pub evidence: String,
        pub since: String,
        pub note: Option<String>,
    }

    #[derive(Deserialize)]
    pub struct LintFinding {
        pub path: String,
        pub line: u32,
        pub col: u32,
        pub rule: String,
        pub severity: Severity,
        pub message: String,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Severity {
        Error,
        Warning,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename = "run_result")]
    pub struct RunResult {
        #[serde(default)]
        pub reason: Option<String>,
        pub proto: u32,
        pub id: String,
        pub outcome: Outcome,
        pub exit_code: i32,
        pub waited_ms: u64,
        pub wall_ms: u64,
        pub peak_bytes: u64,
    }

    #[derive(Deserialize)]
    pub struct ShardWait {
        pub reason: String,
        pub ms: u64,
    }

    #[derive(Deserialize)]
    pub struct PendingProposal {
        pub step: String,
        pub unit: String,
        pub gate: String,
        pub observed_at: String,
        pub failed_in_parallel: bool,
        pub passed_alone: bool,
    }
}
