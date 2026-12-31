mod sim_support;

use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use airspace_engine::{CallerKind, Engine, EngineDeps, InputError, InputStore};
use airspace_host::ProtectedFile;
use airspace_host::fake::FakeSpawn;
use airspace_model::{IdSource, JobId, JobKind, RequestId, RequestKind};
use airspace_proto::{Guard, Message, Outcome, Request, RequestOptions, Response};
use sim_support::{Sim, outcome, read_listed};

const VARIABLES: [(&str, &str); 2] = [
    ("SERVICE_API_TOKEN", "private-credential-729"),
    ("FAVOURITE_TREE", "sequoia-493"),
];

fn check_files(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            check_files(&path);
        } else {
            let Some(bytes) = read_listed(&path) else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            for needle in VARIABLES
                .into_iter()
                .flat_map(|(k, v)| [k, v])
                .chain(["private-template-331"])
            {
                assert!(!text.contains(needle), "{needle} in {}", path.display());
            }
        }
    }
}

#[test]
fn run_environment_reaches_only_the_child() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let mut request = sim.run(1, 1, false, true);
    let Request::SubmitRun { env, .. } = &mut request else {
        unreachable!()
    };
    for (key, value) in VARIABLES {
        env.insert(key.into(), value.into());
    }
    let id = engine.submit_run(request, sim.stdio()).unwrap();
    let events = engine.attach(id, None).unwrap();
    sim.tick(&mut engine, 1);
    let spawn = &sim.spawner.spawns()[0];
    for (key, value) in VARIABLES {
        assert_eq!(spawn.env[key], value);
    }
    sim.finish(spawn.pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
    check_files(&sim.state);
}

/// Holds launch inputs as the service manager would.
#[derive(Default)]
struct Held(Mutex<BTreeMap<String, Arc<ProtectedFile>>>);

impl InputStore for Held {
    fn put(&self, name: &str, file: ProtectedFile) -> Result<(), InputError> {
        let taken = self.0.lock().unwrap().insert(name.into(), Arc::new(file));
        assert!(taken.is_none(), "{name} put twice");
        Ok(())
    }

    fn get(&self, name: &str) -> Option<Arc<ProtectedFile>> {
        self.0.lock().unwrap().get(name).cloned()
    }

    fn release(&self, name: &str) {
        assert!(self.0.lock().unwrap().remove(name).is_some(), "{name}");
    }

    fn names(&self) -> Vec<String> {
        self.0.lock().unwrap().keys().cloned().collect()
    }
}

#[test]
fn gate_and_repro_keep_inputs_only_in_memory() {
    for protected in [false, true] {
        gate_and_repro(protected);
    }
}

fn gate_and_repro(protected: bool) {
    let sim = Sim::new("", None);
    let store = Arc::new(Held::default());
    let open = || {
        if protected {
            Engine::open_with_inputs(sim.deps(), store.clone()).unwrap()
        } else {
            sim.open()
        }
    };
    sim.declaration("version = 1\n[steps.unit]\nrun = 'true'\nenv = { EXTRA = 'private-template-331' }\n[gates]\ndefault = ['unit']\n");
    let mut engine = open();
    let mut request = sim.gate(Guard::Off);
    let Request::SubmitGate { env, .. } = &mut request else {
        unreachable!()
    };
    for (key, value) in VARIABLES {
        env.insert(key.into(), value.into());
    }
    let id = engine.submit_gate(request).unwrap();
    let repro = Request::SubmitRepro {
        submission_token: None,
        id: id.to_string(),
        step: None,
        shard: 1,
        label: None,
    };
    for original in [true, false] {
        let current = if original {
            id.clone()
        } else {
            engine.submit_repro(repro.clone()).unwrap()
        };
        let events = engine.attach(current, None).unwrap();
        assert_eq!(store.names().len(), usize::from(protected));
        sim.tick(&mut engine, 1);
        let spawn = sim.spawner.spawns().pop().unwrap();
        for (key, value) in VARIABLES {
            assert_eq!(spawn.env[key], value);
        }
        assert_eq!(spawn.env["EXTRA"], "private-template-331");
        sim.finish(spawn.pid, 0);
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events), (Outcome::Passed, 0));
        assert_eq!(store.names(), Vec::<String>::new());
        check_files(&sim.state);
    }
    drop(engine);
    let error = open().submit_repro(repro).unwrap_err().to_string();
    assert!(
        error.contains("environment") && error.contains("resubmit"),
        "{error}"
    );
}

#[test]
fn repro_hooks_get_the_original_environment_or_nothing_runs() {
    for restarted in [None, Some(0), Some(1), Some(2)] {
        repro_hooks(restarted);
    }
}

/// Restarts the daemon in round `restarted`, once its request is queued.
fn repro_hooks(restarted: Option<usize>) {
    let sim = Sim::new("[resources]\nidle_teardown = '1ms'\n", None);
    let store = Arc::new(Held::default());
    let open = || Engine::open_with_inputs(sim.deps(), store.clone()).unwrap();
    sim.declaration("version = 1\n[resources.db]\nsetup = 'make {name}'\nteardown = 'drop {name}'\n[steps.unit]\nrun = 'unit'\nuses = ['db']\n[gates]\ndefault = ['unit']\n");
    let mut engine = open();
    let mut request = sim.gate(Guard::Off);
    let Request::SubmitGate { env, .. } = &mut request else {
        unreachable!()
    };
    for (key, value) in VARIABLES {
        env.insert(key.into(), value.into());
    }
    let repro = |id: &str| Request::SubmitRepro {
        submission_token: None,
        id: id.into(),
        step: None,
        shard: 1,
        label: None,
    };
    let mut ids = vec![engine.submit_gate(request).unwrap()];
    // The original gate, a repro of it, then a repro of that repro.
    for round in 0..=restarted.unwrap_or(2) {
        if round > 0 {
            let source = ids[round - 1].to_string();
            ids.push(engine.submit_repro(repro(&source)).unwrap());
        }
        if restarted == Some(round) {
            drop(engine);
            engine = open();
        }
        let events = engine.attach(ids[round].clone(), None).unwrap();
        sim.tick(&mut engine, 1);
        let setup = sim.spawner.spawns().pop().unwrap();
        assert!(setup.command.starts_with("make "), "{}", setup.command);
        for (key, value) in VARIABLES {
            assert_eq!(
                setup.env.get(key).map(String::as_str),
                Some(value),
                "round {round}"
            );
        }
        sim.finish(setup.pid, 0);
        sim.tick(&mut engine, 1);
        sim.finish(sim.spawner.spawns().pop().unwrap().pid, 0);
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events), (Outcome::Passed, 0));
        sim.tick(&mut engine, 10);
        let teardown = sim.spawner.spawns().pop().unwrap();
        assert!(
            teardown.command.starts_with("drop "),
            "{}",
            teardown.command
        );
        sim.finish(teardown.pid, 0);
        sim.tick(&mut engine, 1);
    }
    check_files(&sim.state);
    drop(engine);
    // A saved environment that startup cannot scrub is still not one the engine holds.
    let run = sim.state.join(format!("runs/{}", ids[0]));
    let path = run.join("manifest.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest["shards"][0]["env"] = serde_json::json!({"STALE": "value"});
    fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    fs::set_permissions(&run, fs::Permissions::from_mode(0o500)).unwrap();
    let mut engine = open();
    fs::set_permissions(&run, fs::Permissions::from_mode(0o700)).unwrap();
    let spawned = sim.spawner.spawns().len();
    for id in &ids {
        let error = engine.submit_repro(repro(&id.to_string())).unwrap_err();
        assert_eq!(error.code(), "bad_request", "{error}");
        assert!(error.to_string().contains("environment"), "{error}");
    }
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), spawned);
}

#[test]
fn a_queued_run_with_stored_inputs_runs_after_a_restart_with_its_environment() {
    let sim = Sim::new("", None);
    let store = Arc::new(Held::default());
    let open = || Engine::open_with_inputs(sim.deps(), store.clone()).unwrap();
    let mut engine = open();
    let mut request = sim.run(1, 1, false, true);
    let Request::SubmitRun { env, .. } = &mut request else {
        unreachable!()
    };
    for (key, value) in VARIABLES {
        env.insert(key.into(), value.into());
    }
    let id = engine.submit_run(request, sim.stdio()).unwrap();
    drop(engine);
    for _ in 0..2 {
        drop(open());
        check_files(&sim.state);
    }
    let mut engine = open();
    let events = engine.attach(id, Some(sim.stdio())).unwrap();
    sim.tick(&mut engine, 1);
    let spawn = &sim.spawner.spawns()[0];
    for (key, value) in VARIABLES {
        assert_eq!(spawn.env[key], value);
    }
    sim.finish(spawn.pid, 23);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Failed, 23));
    check_files(&sim.state);
}

#[test]
fn queued_run_cannot_be_revived_by_attach_after_restart() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let (id, _) = sim.submit_run(&mut engine, 1, 1);
    drop(engine);
    for _ in 0..2 {
        let mut engine = sim.open();
        let events = engine.attach(id.clone(), Some(sim.stdio())).unwrap();
        sim.tick(&mut engine, 31_000);
        assert_eq!(sim.spawner.spawns().len(), 0);
        assert_eq!(outcome(&events), (Outcome::Error, 70));
        assert!(sim.rows("ledger.jsonl").iter().any(|row| {
            row["rec"]["result"]["reason"]
                .as_str()
                .is_some_and(|s| s.contains("environment") && s.contains("resubmit"))
        }));
    }
}

#[test]
fn interrupted_prove_does_not_change_serial_evidence() {
    for stored in [false, true] {
        prove_across_a_restart(stored);
    }
}

fn prove_across_a_restart(stored: bool) {
    let sim = Sim::new("", None);
    let store = Arc::new(Held::default());
    let open = || {
        if stored {
            Engine::open_with_inputs(sim.deps(), store.clone()).unwrap()
        } else {
            sim.open()
        }
    };
    sim.declaration("version = 1\n[steps.unit]\nrun = 'true'\nunits = ['*.case']\nenv = { EXTRA = 'private-template-331' }\n[gates]\ndefault = ['unit']\n");
    fs::write(sim.repo.join("one.case"), "").unwrap();
    let repo = sim.repo.display().to_string();
    let mut engine = open();
    sim_support::control(
        &mut engine,
        Request::SerialAdd {
            repo: repo.clone(),
            step: "unit".into(),
            unit: "one.case".into(),
            reason: "interference".into(),
            evidence: None,
            note: None,
        },
    );
    let serial = sim.repo.join("airspace.serial.toml");
    let original = fs::read(&serial).unwrap();
    let id = engine
        .submit_prove(Request::SerialProve {
            submission_token: None,
            repo,
            step: "unit".into(),
            unit: "one.case".into(),
            runs: 2,
            seed: Some(13),
            label: None,
            client: None,
        })
        .unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns()[0].env["EXTRA"], "private-template-331");
    check_files(&sim.state);
    drop(engine);
    let mut engine = open();
    let events = engine.attach(id, None).unwrap();
    sim.finish(1000, 0);
    sim.tick(&mut engine, 1);
    if stored {
        assert_eq!(fs::read(&serial).unwrap(), original, "one run is still due");
        assert_eq!(sim.spawner.spawns()[1].env["EXTRA"], "private-template-331");
        sim.finish(1001, 0);
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events), (Outcome::Passed, 0));
        assert_eq!(sim.spawner.spawns().len(), 2);
        let proved = fs::read_to_string(serial).unwrap();
        assert!(!proved.contains("one.case"), "{proved}");
        return;
    }
    assert_eq!(outcome(&events), (Outcome::ResourceInterrupted, 71));
    assert_eq!(fs::read(serial).unwrap(), original);
    assert_eq!(sim.spawner.spawns().len(), 1);
}

#[test]
fn a_prove_run_that_failed_before_a_restart_still_fails_the_prove() {
    let sim = Sim::new("", None);
    let store = Arc::new(Held::default());
    let open = || Engine::open_with_inputs(sim.deps(), store.clone()).unwrap();
    sim.declaration("version = 1\n[steps.unit]\nrun = 'true'\nunits = ['*.case']\n[gates]\ndefault = ['unit']\n");
    fs::write(sim.repo.join("one.case"), "").unwrap();
    let repo = sim.repo.display().to_string();
    let mut engine = open();
    sim_support::control(
        &mut engine,
        Request::SerialAdd {
            repo: repo.clone(),
            step: "unit".into(),
            unit: "one.case".into(),
            reason: "interference".into(),
            evidence: None,
            note: None,
        },
    );
    let serial = sim.repo.join("airspace.serial.toml");
    let id = engine
        .submit_prove(Request::SerialProve {
            submission_token: None,
            repo,
            step: "unit".into(),
            unit: "one.case".into(),
            runs: 2,
            seed: Some(13),
            label: None,
            client: None,
        })
        .unwrap();
    sim.tick(&mut engine, 1);
    sim.finish(1000, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 2);
    drop(engine);
    let mut engine = open();
    let events = engine.attach(id, None).unwrap();
    sim.finish(1001, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Failed, 1));
    let kept = fs::read_to_string(serial).unwrap();
    assert!(
        kept.contains("one.case") && kept.contains("failed 1/2"),
        "{kept}"
    );
}

#[test]
fn rotated_and_archived_ledgers_omit_nested_environments() {
    let sim = Sim::new("", None);
    let mut request = sim.run(1, 1, false, true);
    let Request::SubmitRun { env, .. } = &mut request else {
        unreachable!()
    };
    for (key, value) in VARIABLES {
        env.insert(key.into(), value.into());
    }
    let row = airspace_store::LedgerRecord::RequestSubmitted {
        ts: jiff::Timestamp::UNIX_EPOCH,
        id: airspace_model::RequestId("r-explicit".into()),
        fingerprint: request.submission_fingerprint(),
        request: Box::new(request),
        rejoin_ms: None,
        inputs: Some("aq-rotatedentry00000000".into()),
        boot: None,
    };
    let (mut ledger, _) = airspace_store::Ledger::open(&sim.state).unwrap();
    ledger.append(&row).unwrap();
    ledger.append(&row).unwrap();
    let mut seen = 0;
    let archive = ledger.compact(|record| {
        seen += 1;
        (seen == 1).then(|| std::borrow::Cow::Owned(record.clone()))
    });
    assert!(archive.unwrap().is_some());
    check_files(&sim.state);
}

#[test]
fn submission_tokens_survive_restart_without_the_environment() {
    let sim = Sim::new("", None);
    sim.declaration("version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n");
    let mut request = sim.gate(Guard::Off);
    let Request::SubmitGate {
        submission_token,
        env,
        ..
    } = &mut request
    else {
        unreachable!()
    };
    *submission_token = Some("durable".into());
    env.insert(VARIABLES[0].0.into(), VARIABLES[0].1.into());
    let mut engine = sim.open();
    let id = engine.submit_gate(request.clone()).unwrap();
    sim.tick(&mut engine, 1);
    sim.finish(sim.spawner.spawns()[0].pid, 0);
    sim.tick(&mut engine, 1);
    drop(engine);
    let mut engine = sim.open();
    assert_eq!(engine.submit_gate(request).unwrap(), id);
    let events = engine.attach(id, None).unwrap();
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 1);
    check_files(&sim.state);
}

#[test]
fn expired_result_does_not_release_the_submission_token() {
    let sim = Sim::new("[queue]\nresult_retention = '1s'\n", None);
    let mut request = sim.run(1, 1, false, true);
    let Request::SubmitRun {
        submission_token,
        env,
        ..
    } = &mut request
    else {
        unreachable!()
    };
    *submission_token = Some("reserved".into());
    env.insert(VARIABLES[0].0.into(), VARIABLES[0].1.into());
    let mut engine = sim.open();
    let id = engine.submit_run(request.clone(), sim.stdio()).unwrap();
    sim.tick(&mut engine, 1);
    sim.finish(sim.spawner.spawns()[0].pid, 0);
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 1000);
    drop(engine);
    let mut engine = sim.open();
    assert_eq!(engine.submit_run(request.clone(), sim.stdio()).unwrap(), id);
    assert_eq!(engine.attach(id, None).unwrap_err().code(), "unknown_id");
    let Request::SubmitRun { env, .. } = &mut request else {
        unreachable!()
    };
    env.clear();
    assert_eq!(
        engine.submit_run(request, sim.stdio()).unwrap_err().code(),
        "submission_conflict"
    );
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 1);
    check_files(&sim.state);
}

#[test]
fn startup_scrubs_legacy_plans_and_manifests_and_quarantines_hook_logs() {
    let sim = Sim::new("", None);
    let declaration = "version = 1\n[steps.unit]\nrun = 'true'\nenv = { EXTRA = 'private-template-331' }\n[gates]\ndefault = ['unit']\n";
    sim.declaration(declaration);
    let mut engine = sim.open();
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    sim.finish(sim.spawner.spawns()[0].pid, 0);
    sim.tick(&mut engine, 1);
    drop(engine);

    let run = sim.state.join("runs").join(id.as_str());
    let plan_path = run.join("plan.json");
    let manifest_path = run.join("manifest.json");
    let mut plan: serde_json::Value =
        serde_json::from_slice(&fs::read(&plan_path).unwrap()).unwrap();
    plan["declaration"] = serde_json::json!(declaration);
    plan["plan"]["steps"][0]["shards"][0]["env"] =
        serde_json::json!({"Recorded": { VARIABLES[0].0: VARIABLES[0].1 }});
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["shards"][0]["env"] = serde_json::json!({ VARIABLES[1].0: VARIABLES[1].1 });
    fs::write(&plan_path, serde_json::to_vec(&plan).unwrap()).unwrap();
    fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let hooks = sim.state.join("hooks");
    fs::create_dir(&hooks).unwrap();
    let log = format!("{}={}\n", VARIABLES[0].0, VARIABLES[0].1);
    fs::write(hooks.join("s-legacy.log"), &log).unwrap();

    for _ in 0..2 {
        let mut engine = sim.open();
        check_files(&run);
        check_files(&hooks);
        let batches = fs::read_dir(sim.state.join("legacy-quarantine"))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(
            fs::read_to_string(batches[0].path().join("hooks/s-legacy.log")).unwrap(),
            log
        );
        assert_eq!(
            outcome(&engine.attach(id.clone(), None).unwrap()),
            (Outcome::Passed, 0)
        );
        assert!(plan_path.is_file() && manifest_path.is_file());
    }
}

const ONE_STEP: &str = "version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n";

fn job_folders(root: &Path) -> Vec<PathBuf> {
    fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("as-")
        })
        .collect()
}

/// Starts the one shard of a new gate and returns the gate's id and the shard's environment.
fn start_shard(sim: &Sim, engine: &mut Engine) -> (RequestId, u32, BTreeMap<String, String>) {
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(engine, 1);
    let spawn = sim.spawner.spawns().pop().unwrap();
    (id, spawn.pid, spawn.env)
}

fn launch_record(sim: &Sim, id: &RequestId, env: &BTreeMap<String, String>) -> PathBuf {
    sim.state
        .join("runs")
        .join(id.as_str())
        .join(format!("{}.launch.json", env["AIRSPACE_JOB_ID"]))
}

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[derive(Default)]
struct LongIds(AtomicU64);

impl LongIds {
    fn next(&self, prefix: &str) -> String {
        let count = self.0.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{}-{count}", "x".repeat(90))
    }
}

impl IdSource for LongIds {
    fn request_id(&self, _: RequestKind) -> RequestId {
        RequestId(self.next("g"))
    }

    fn job_id(&self, _: JobKind) -> JobId {
        JobId(self.next("j"))
    }
}

#[test]
fn a_shard_gets_a_short_passable_unlistable_temp_folder_whatever_the_job_and_state_paths() {
    let mut sim = Sim::new("", None);
    sim.state = sim.dir.path().join(".local/state").join("s".repeat(120));
    sim.declaration(ONE_STEP);
    let mut engine = Engine::open(EngineDeps {
        ids: Arc::new(LongIds::default()),
        ..sim.deps()
    })
    .unwrap();
    let (first, pid, env) = start_shard(&sim, &mut engine);
    let events = engine.attach(first.clone(), None).unwrap();
    assert!(env["AIRSPACE_JOB_ID"].len() > 90);
    let tmpdir = PathBuf::from(&env["TMPDIR"]);
    assert_eq!(env["AIRSPACE_TMPDIR"], env["TMPDIR"]);
    assert_eq!(tmpdir.parent(), Some(sim.temp.as_path()));
    let name = tmpdir.file_name().unwrap().to_str().unwrap();
    assert_eq!(name.len(), 11, "{name}");
    let drawn = name.strip_prefix("as-").expect(name);
    assert!(
        drawn
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit()),
        "{name}"
    );
    let mode = fs::metadata(&tmpdir).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o711, "{}", tmpdir.display());
    assert_eq!(
        read_json(&launch_record(&sim, &first, &env))["tmpdir"],
        env["TMPDIR"]
    );

    fs::write(tmpdir.join("left-behind"), "x").unwrap();
    sim.finish(pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
    assert_removed(&tmpdir);

    let (_, pid, env) = start_shard(&sim, &mut engine);
    assert_ne!(PathBuf::from(&env["TMPDIR"]), tmpdir);
    sim.finish(pid, 0);
    sim.tick(&mut engine, 1);
}

/// A finished job's folder goes on the deletion thread, after the tick that ends the job.
fn assert_removed(dir: &Path) {
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while dir.exists() && std::time::Instant::now() < limit {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(!dir.exists(), "{}", dir.display());
}

#[test]
fn a_shard_temp_folder_stays_passable_under_a_restrictive_umask() {
    const NAME: &str = "a_shard_temp_folder_stays_passable_under_a_restrictive_umask";
    if std::env::var_os(CASE).is_some() {
        let probe = std::env::temp_dir().join("umask-probe");
        fs::create_dir(&probe).unwrap();
        let mode = fs::metadata(&probe).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "the umask is not in force");

        let sim = Sim::new("", None);
        sim.declaration(ONE_STEP);
        let mut engine = sim.open();
        let (_, pid, env) = start_shard(&sim, &mut engine);
        let mode = fs::metadata(&env["TMPDIR"]).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o711, "{}", env["TMPDIR"]);
        sim.finish(pid, 0);
        sim.tick(&mut engine, 1);
        return;
    }
    // The umask belongs to the whole process, so it is set in a shell that execs the child.
    let root = tempfile::tempdir().unwrap();
    let output = Command::new("sh")
        .args(["-c", r#"umask 077 && exec "$@""#, "sh"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
        .env("TMPDIR", root.path())
        .env(CASE, "umask 077")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{stderr}"
    );
}

#[test]
fn a_step_env_tmpdir_gives_way_to_the_job_folder() {
    let sim = Sim::new("", None);
    sim.declaration("version = 1\n[steps.unit]\nrun = 'true'\nenv = { TMPDIR = '/nonexistent/step-tmp' }\n[gates]\ndefault = ['unit']\n");
    let mut engine = sim.open();
    let (_, pid, env) = start_shard(&sim, &mut engine);
    let tmpdir = PathBuf::from(&env["TMPDIR"]);
    assert_eq!(tmpdir.parent(), Some(sim.temp.as_path()));
    assert_eq!(env["AIRSPACE_TMPDIR"], env["TMPDIR"]);
    sim.finish(pid, 0);
    sim.tick(&mut engine, 1);
    assert_removed(&tmpdir);
}

#[test]
fn shard_tmpdir_holding_read_only_directories_is_removed_without_following_links() {
    let sim = Sim::new("", None);
    sim.declaration(ONE_STEP);
    let mut engine = sim.open();
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let events = engine.attach(id, None).unwrap();
    sim.tick(&mut engine, 1);
    let spawn = sim.spawner.spawns().pop().unwrap();
    let tmpdir = Path::new(&spawn.env["TMPDIR"]).to_path_buf();

    let outside = tempfile::tempdir().unwrap();
    fs::set_permissions(outside.path(), fs::Permissions::from_mode(0o500)).unwrap();
    let module = tmpdir.join("go/pkg/mod/example");
    fs::create_dir_all(&module).unwrap();
    fs::write(module.join("go.mod"), "x").unwrap();
    std::os::unix::fs::symlink(outside.path(), tmpdir.join("go/outside")).unwrap();
    fs::set_permissions(&module, fs::Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(module.parent().unwrap(), fs::Permissions::from_mode(0o000)).unwrap();

    sim.finish(spawn.pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
    assert_removed(&tmpdir);
    let mode = fs::metadata(outside.path()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o500, "a linked directory is not changed");
}

#[test]
fn a_job_folder_is_removed_after_the_engine_restarts() {
    let sim = Sim::new("", None);
    sim.declaration(ONE_STEP);
    let mut engine = sim.open();
    let (_, pid, env) = start_shard(&sim, &mut engine);
    drop(engine);
    let tmpdir = PathBuf::from(&env["TMPDIR"]);
    fs::write(tmpdir.join("left-behind"), "x").unwrap();
    let mut engine = sim.open();
    sim.finish(pid, 0);
    sim.tick(&mut engine, 1);
    assert_removed(&tmpdir);
}

#[test]
fn a_folder_left_when_the_daemon_died_after_the_job_ended_is_removed_at_the_next_start() {
    for steps in [1, 2] {
        let sim = Sim::new("", None);
        sim.declaration(match steps {
            1 => ONE_STEP,
            _ => {
                "version = 1\n[steps.unit]\nrun = 'true'\n\
                 [steps.next]\nrun = 'true'\nneeds = ['unit']\n[gates]\ndefault = ['next']\n"
            }
        });
        let mut engine = sim.open();
        let (_, pid, env) = start_shard(&sim, &mut engine);
        sim.finish(pid, 0);
        sim.tick(&mut engine, 1);
        assert_eq!(sim.spawner.spawns().len(), steps);
        drop(engine);
        let tmpdir = PathBuf::from(&env["TMPDIR"]);
        assert!(!tmpdir.exists(), "the first daemon removes it");
        fs::create_dir(&tmpdir).unwrap();
        fs::write(tmpdir.join("left-behind"), "x").unwrap();

        let mut engine = sim.open();
        assert_removed(&tmpdir);
        if let [_, next] = sim.spawner.spawns().as_slice() {
            assert!(Path::new(&next.env["TMPDIR"]).exists());
            sim.finish(next.pid, 0);
            sim.tick(&mut engine, 1);
        }
    }
}

#[test]
fn a_job_whose_record_names_no_folder_has_its_old_layout_folder_removed() {
    let sim = Sim::new("", None);
    sim.declaration(ONE_STEP);
    let mut engine = sim.open();
    let (id, pid, env) = start_shard(&sim, &mut engine);
    drop(engine);

    let record_path = launch_record(&sim, &id, &env);
    let mut record = read_json(&record_path);
    record.as_object_mut().unwrap().remove("tmpdir");
    fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();
    // The layout of the previous version: a private root per state folder, one folder per job.
    let hash = sim
        .state
        .as_os_str()
        .as_bytes()
        .iter()
        .fold(0x811c_9dc5_u32, |hash, byte| {
            (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
        });
    let uid = fs::metadata(sim.dir.path()).unwrap().uid();
    let old_root = sim.temp.join(format!("airspace-{uid}-{hash:08x}"));
    let old = old_root.join(&env["AIRSPACE_JOB_ID"]);
    for dir in [&old_root, &old] {
        fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    }

    let mut engine = sim.open();
    sim.finish(pid, 0);
    sim.tick(&mut engine, 1);
    assert!(!old.exists() && !old_root.exists());
    fs::remove_dir(&env["TMPDIR"]).unwrap();
}

const CASE: &str = "AIRSPACE_TEST_CASE";

/// Runs `test` again in its own process, whose TMPDIR is `root`: a threaded test process cannot
/// change its own.
fn under_temp_root(test: &str, case: &str, root: &Path) -> String {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env("TMPDIR", root)
        .env(CASE, case)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{case}: {stdout}{stderr}"
    );
    stderr
}

#[test]
fn a_job_is_not_started_in_a_temp_root_others_can_write_without_the_sticky_bit() {
    const NAME: &str =
        "a_job_is_not_started_in_a_temp_root_others_can_write_without_the_sticky_bit";
    if let Ok(case) = std::env::var(CASE) {
        return start_in_the_temp_root(case == "refused");
    }
    for (mode, case) in [
        (0o777, "refused"),
        (0o775, "refused"),
        (0o757, "refused"),
        (0o755, "started"),
        (0o1777, "started"),
    ] {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), Permissions::from_mode(mode)).unwrap();
        under_temp_root(NAME, case, root.path());
    }
}

fn start_in_the_temp_root(refused: bool) {
    let root = std::env::temp_dir();
    let mut sim = Sim::new("", None);
    sim.temp.clone_from(&root);
    sim.declaration(ONE_STEP);
    let mut engine = sim.open();
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let events = engine.attach(id, None).unwrap();
    sim.tick(&mut engine, 1);
    if !refused {
        let spawn = sim.spawner.spawns().pop().unwrap();
        let tmpdir = PathBuf::from(&spawn.env["TMPDIR"]);
        assert_eq!(tmpdir.parent(), Some(root.as_path()));
        return;
    }
    assert_eq!(sim.spawner.spawns().len(), 0);
    let messages: Vec<Message> = events.try_iter().collect();
    let named = format!("{} can be written by others", root.display());
    assert!(
        messages.iter().any(|message| matches!(message,
            Message::Response(Response::Shard { reason: Some(reason), .. })
                if reason.contains(&named))),
        "{messages:?}"
    );
    assert!(messages.iter().any(|message| matches!(message,
        Message::Response(Response::GateFinished { result, .. })
            if result.outcome != Outcome::Passed)));
    assert_eq!(job_folders(&root), Vec::<PathBuf>::new());
}

#[test]
fn cleanup_leaves_anything_but_a_job_folder_in_place_and_says_it_skipped_it() {
    const NAME: &str = "cleanup_leaves_anything_but_a_job_folder_in_place_and_says_it_skipped_it";
    if let Ok(case) = std::env::var(CASE) {
        let (kind, path) = case.split_once(' ').unwrap();
        return finish_with_a_forged_record(kind, path);
    }
    for (kind, path) in [
        ("folder", "planted"),
        ("folder", "as-aaaaaaa"),
        ("folder", "as-AAAAAAAA"),
        ("folder", "deeper/as-aaaaaaaa"),
        ("link", "as-bbbbbbbb"),
        ("file", "as-cccccccc"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let forged = root.path().join(path);
        let stderr = under_temp_root(NAME, &format!("{kind} {path}"), root.path());
        let skipped = format!("skipped {}", forged.display());
        assert!(stderr.contains(&skipped), "{kind} {path}: {stderr}");
    }
}

fn finish_with_a_forged_record(kind: &str, path: &str) {
    let root = std::env::temp_dir();
    let forged = root.join(path);
    let kept = match kind {
        "folder" => {
            fs::create_dir_all(&forged).unwrap();
            forged.join("keep")
        }
        "link" => {
            fs::create_dir(root.join("target")).unwrap();
            std::os::unix::fs::symlink(root.join("target"), &forged).unwrap();
            root.join("target/keep")
        }
        _ => forged.clone(),
    };
    fs::write(&kept, "x").unwrap();
    let mut sim = Sim::new("", None);
    sim.temp.clone_from(&root);
    sim.declaration(ONE_STEP);
    let mut engine = sim.open();
    let (id, pid, env) = start_shard(&sim, &mut engine);
    let events = engine.attach(id.clone(), None).unwrap();
    let record_path = launch_record(&sim, &id, &env);
    let mut record = read_json(&record_path);
    record["tmpdir"] = serde_json::json!(forged);
    fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();
    sim.finish(pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
    assert!(fs::symlink_metadata(&forged).is_ok(), "{kind}");
    assert_eq!(fs::read_to_string(kept).unwrap(), "x");
    assert!(
        Path::new(&env["TMPDIR"]).exists(),
        "only the record is followed"
    );
}

#[test]
fn a_launch_that_fails_before_its_record_is_written_leaves_no_temp_folder() {
    const NAME: &str = "a_launch_that_fails_before_its_record_is_written_leaves_no_temp_folder";
    if std::env::var_os(CASE).is_some() {
        let sim = Sim::new("", None);
        sim.declaration(ONE_STEP);
        let mut engine = sim.open();
        let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        let job = sim
            .rows("ledger.jsonl")
            .iter()
            .find(|row| row["rec"]["type"] == "job_queued")
            .unwrap()["rec"]["job"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let record = sim
            .state
            .join("runs")
            .join(id.as_str())
            .join(format!("{job}.launch.json"));
        fs::create_dir_all(record).unwrap();
        sim.tick(&mut engine, 1);
        assert_eq!(sim.spawner.spawns().len(), 0);
        assert_eq!(job_folders(&sim.temp), Vec::<PathBuf>::new());
        return;
    }
    let root = tempfile::tempdir().unwrap();
    under_temp_root(NAME, "blocked record", root.path());
}

#[test]
fn an_engine_dropped_with_an_open_job_leaves_nothing_in_the_real_temp_folder() {
    const NAME: &str = "an_engine_dropped_with_an_open_job_leaves_nothing_in_the_real_temp_folder";
    if std::env::var_os(CASE).is_some() {
        let sim = Sim::new("", None);
        sim.declaration(ONE_STEP);
        let mut engine = sim.open();
        let (_, _, env) = start_shard(&sim, &mut engine);
        drop(engine);
        assert!(Path::new(&env["TMPDIR"]).exists(), "the job is still open");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    under_temp_root(NAME, "open job", root.path());
    let left: Vec<_> = fs::read_dir(root.path()).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
}

const CALLER_HOME: &str = "/nonexistent/caller-home-318";
const CALLER_PATH: &str = "/nonexistent/caller-path-318";
const OTHER_HOME: &str = "/nonexistent/other-home-902";
const OTHER_PATH: &str = "/nonexistent/other-path-902";

fn variables(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

fn caller(home: &str, path: &str) -> RequestOptions {
    RequestOptions {
        caller_env: variables(&[("HOME", home), ("PATH", path)]),
        ..RequestOptions::default()
    }
}

/// A name the machine's `client.pass_env` would add beside HOME and PATH.
const PASSED: &str = "GOPRIVATE";
const PASSED_VALUE: &str = "git.example.test/private-882";

fn gate_with_env(sim: &Sim, pairs: &[(&str, &str)]) -> Request {
    let mut request = sim.gate(Guard::Off);
    let Request::SubmitGate { env, .. } = &mut request else {
        unreachable!()
    };
    *env = variables(pairs);
    request
}

fn home_and_path(env: &BTreeMap<String, String>) -> (Option<&str>, Option<&str>) {
    (
        env.get("HOME").map(String::as_str),
        env.get("PATH").map(String::as_str),
    )
}

fn assert_not_stored(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            assert_not_stored(&path);
        } else {
            let Some(bytes) = read_listed(&path) else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            for needle in [
                CALLER_HOME,
                CALLER_PATH,
                OTHER_HOME,
                OTHER_PATH,
                PASSED_VALUE,
            ] {
                assert!(!text.contains(needle), "{needle} in {}", path.display());
            }
        }
    }
}

#[test]
fn gate_steps_get_the_callers_home_and_path_beneath_the_request_env_and_the_step_env() {
    for (step, request, home, path) in [
        ("", &[][..], CALLER_HOME, CALLER_PATH),
        (
            "",
            &[("PATH", "/request/bin")][..],
            CALLER_HOME,
            "/request/bin",
        ),
        (
            "env = { PATH = '/step/bin' }\n",
            &[("PATH", "/request/bin"), ("HOME", "/request/home")][..],
            "/request/home",
            "/step/bin",
        ),
        (
            "env = { HOME = '/step/home' }\n",
            &[][..],
            "/step/home",
            CALLER_PATH,
        ),
    ] {
        let sim = Sim::new("", None);
        sim.declaration(&format!(
            "version = 1\n[steps.unit]\nrun = 'true'\n{step}[gates]\ndefault = ['unit']\n"
        ));
        let mut engine = sim.open();
        let mut options = caller(CALLER_HOME, CALLER_PATH);
        options
            .caller_env
            .insert(PASSED.into(), PASSED_VALUE.into());
        engine
            .submit_gate_with(gate_with_env(&sim, request), &options)
            .unwrap();
        sim.tick(&mut engine, 1);
        let spawned = sim.spawner.spawns().pop().unwrap();
        assert_eq!(
            home_and_path(&spawned.env),
            (Some(home), Some(path)),
            "{step:?} {request:?}"
        );
        assert_eq!(spawned.env[PASSED], PASSED_VALUE);
        assert_not_stored(&sim.state);
    }

    let sim = Sim::new("", None);
    sim.declaration(ONE_STEP);
    let mut engine = sim.open();
    let (_, _, env) = start_shard(&sim, &mut engine);
    assert_eq!(home_and_path(&env), (None, None), "no options were sent");
}

#[test]
fn a_setup_hook_gets_the_callers_home_and_path_beneath_the_request_env() {
    let sim = Sim::new("", None);
    sim.declaration("version = 1\n[resources.db]\nsetup = 'make {name}'\n[steps.unit]\nrun = 'true'\nuses = ['db']\n[gates]\ndefault = ['unit']\n");
    let mut engine = sim.open();
    engine
        .submit_gate_with(
            gate_with_env(&sim, &[("PATH", "/request/bin")]),
            &caller(CALLER_HOME, CALLER_PATH),
        )
        .unwrap();
    sim.tick(&mut engine, 1);
    let setup = sim.spawner.spawns().pop().unwrap();
    assert!(setup.command.starts_with("make "), "{}", setup.command);
    assert_eq!(
        setup.env,
        variables(&[("HOME", CALLER_HOME), ("PATH", "/request/bin")])
    );
    assert_not_stored(&sim.state);
}

const POOLED: &str = "version = 1\n[resources.db]\nsetup = 'make {name}'\nteardown = 'drop {name}'\n[steps.unit]\nrun = 'unit'\nuses = ['db']\n[gates]\ndefault = ['unit']\n";

fn run_pooled_gate(sim: &Sim, engine: &mut Engine, home: &str, path: &str) -> Vec<FakeSpawn> {
    run_pooled_request(sim, engine, sim.gate(Guard::Off), &caller(home, path))
}

fn run_pooled_request(
    sim: &Sim,
    engine: &mut Engine,
    request: Request,
    options: &RequestOptions,
) -> Vec<FakeSpawn> {
    let before = sim.spawner.spawns().len();
    let id = engine.submit_gate_with(request, options).unwrap();
    let events = engine.attach(id, None).unwrap();
    for _ in 0..4 {
        sim.tick(engine, 1);
        for pid in sim.spawner.running() {
            sim.finish(pid, 0);
        }
    }
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
    sim.spawner.spawns().split_off(before)
}

fn spawned<'a>(spawns: &'a [FakeSpawn], verb: &str) -> &'a FakeSpawn {
    spawns
        .iter()
        .find(|spawn| spawn.command.starts_with(verb))
        .unwrap_or_else(|| panic!("nothing ran {verb}"))
}

#[test]
fn a_teardown_hook_gets_the_home_and_path_its_instance_was_set_up_under() {
    let sim = Sim::new("[resources]\nidle_teardown = '1ms'\n", None);
    sim.declaration(POOLED);
    let mut engine = sim.open();
    let request = gate_with_env(&sim, &[("API_TOKEN", "s3cret")]);
    let options = caller(CALLER_HOME, CALLER_PATH);
    let mut spawns = run_pooled_request(&sim, &mut engine, request, &options);
    let before = sim.spawner.spawns().len();
    sim.tick(&mut engine, 10);
    spawns.extend(sim.spawner.spawns().split_off(before));
    assert_eq!(
        spawned(&spawns, "drop ").env,
        variables(&[("HOME", CALLER_HOME), ("PATH", CALLER_PATH)])
    );
    assert_not_stored(&sim.state);
}

#[test]
fn a_pooled_instance_is_not_handed_to_a_caller_with_another_home_or_path() {
    for (home, path) in [(OTHER_HOME, CALLER_PATH), (CALLER_HOME, OTHER_PATH)] {
        let sim = Sim::new("", None);
        sim.declaration(POOLED);
        let mut engine = sim.open();
        run_pooled_gate(&sim, &mut engine, CALLER_HOME, CALLER_PATH);

        let same = run_pooled_gate(&sim, &mut engine, CALLER_HOME, CALLER_PATH);
        assert!(!same.iter().any(|spawn| spawn.command.starts_with("make ")));

        let other = run_pooled_gate(&sim, &mut engine, home, path);
        assert_eq!(
            home_and_path(&spawned(&other, "make ").env),
            (Some(home), Some(path))
        );
        assert_eq!(
            home_and_path(&spawned(&other, "drop ").env),
            (Some(CALLER_HOME), Some(CALLER_PATH))
        );
        assert_not_stored(&sim.state);
    }
}

#[test]
fn a_repro_uses_the_original_callers_home_and_path_while_held_and_its_own_after_a_restart() {
    let sim = Sim::new("", None);
    sim.declaration(ONE_STEP);
    let mut engine = sim.open();
    let original = engine
        .submit_gate_with(sim.gate(Guard::Off), &caller(CALLER_HOME, CALLER_PATH))
        .unwrap();
    sim.tick(&mut engine, 1);
    sim.finish(sim.spawner.spawns()[0].pid, 0);
    sim.tick(&mut engine, 1);
    let repro = Request::SubmitRepro {
        submission_token: None,
        id: original.to_string(),
        step: Some("unit".into()),
        shard: 1,
        label: None,
    };
    for (restart, expected) in [
        (false, (Some(CALLER_HOME), Some(CALLER_PATH))),
        (true, (Some(OTHER_HOME), Some(OTHER_PATH))),
    ] {
        if restart {
            drop(engine);
            engine = sim.open();
        }
        let started = sim.spawner.spawns().len();
        engine
            .submit_repro_with(repro.clone(), &caller(OTHER_HOME, OTHER_PATH))
            .unwrap();
        sim.tick(&mut engine, 1);
        let spawned = sim.spawner.spawns()[started].clone();
        assert_eq!(home_and_path(&spawned.env), expected, "restart: {restart}");
        sim.finish(spawned.pid, 0);
        sim.tick(&mut engine, 1);
    }
    assert_not_stored(&sim.state);
}

#[test]
fn a_serial_prove_gets_the_callers_home_and_path() {
    let sim = Sim::new("", None);
    sim.declaration("version = 1\n[steps.unit]\nrun = 'true'\nunits = ['*.case']\n[gates]\ndefault = ['unit']\n");
    fs::write(sim.repo.join("one.case"), "").unwrap();
    let repo = sim.repo.display().to_string();
    let mut engine = sim.open();
    sim_support::control(
        &mut engine,
        Request::SerialAdd {
            repo: repo.clone(),
            step: "unit".into(),
            unit: "one.case".into(),
            reason: "interference".into(),
            evidence: None,
            note: None,
        },
    );
    let prove = Request::SerialProve {
        submission_token: None,
        repo,
        step: "unit".into(),
        unit: "one.case".into(),
        runs: 1,
        seed: Some(13),
        label: None,
        client: None,
    };
    engine
        .submit_prove_as_with(prove, &caller(CALLER_HOME, CALLER_PATH), CallerKind::Local)
        .unwrap();
    sim.tick(&mut engine, 1);
    let spawned = sim.spawner.spawns().pop().unwrap();
    assert_eq!(
        home_and_path(&spawned.env),
        (Some(CALLER_HOME), Some(CALLER_PATH))
    );
    assert_not_stored(&sim.state);
}

#[test]
fn a_forgotten_gate_keeps_the_callers_accepted_fingerprint() {
    let sent = caller(CALLER_HOME, CALLER_PATH);
    for (case, recorded) in [
        ("joined before forgetting", RequestOptions::default()),
        (
            "only the recorded caller PATH changes",
            caller(CALLER_HOME, CALLER_PATH),
        ),
    ] {
        let sim = Sim::new("", None);
        sim.declaration(ONE_STEP);
        let mut request = sim.gate(Guard::Off);
        if let Request::SubmitGate {
            submission_token, ..
        } = &mut request
        {
            *submission_token = Some("one-gate".into());
        }
        let mut engine = sim.open();
        let id = engine.submit_gate_with(request.clone(), &recorded).unwrap();
        let fingerprint = request.fingerprint_with(&sent).unwrap();
        assert_eq!(
            engine.submit_gate_with(request.clone(), &sent).unwrap(),
            id,
            "{case}"
        );
        let lookup = |engine: &Engine| engine.submission_id("one-gate", Some(&fingerprint));
        assert_eq!(lookup(&engine).unwrap(), id, "{case}");
        sim.tick(&mut engine, 1);
        sim.finish(sim.spawner.spawns()[0].pid, 0);
        sim.tick(&mut engine, 1);
        sim.tick(&mut engine, 8 * 24 * 60 * 60 * 1000);
        assert!(engine.remembered().contains(&("forgotten", 1)), "{case}");
        assert_eq!(lookup(&engine).unwrap(), id, "{case}");
        assert_eq!(
            engine.submit_gate_with(request.clone(), &sent).unwrap(),
            id,
            "{case}"
        );
        if !recorded.caller_env.is_empty() {
            let changed = caller(CALLER_HOME, OTHER_PATH);
            let other = request.fingerprint_with(&changed).unwrap();
            for refused in [
                engine.submission_id("one-gate", Some(&other)),
                engine.submit_gate_with(request, &changed),
            ] {
                assert_eq!(refused.unwrap_err().code(), "submission_conflict", "{case}");
            }
        }
        sim.tick(&mut engine, 1);
        assert_eq!(sim.spawner.spawns().len(), 1, "{case}");
    }
}

#[test]
fn a_retry_with_another_caller_path_is_a_different_submission() {
    let sim = Sim::new("", None);
    sim.declaration(ONE_STEP);
    let mut request = sim.gate(Guard::Off);
    let Request::SubmitGate {
        submission_token, ..
    } = &mut request
    else {
        unreachable!()
    };
    *submission_token = Some("one-gate".into());
    let first = caller(CALLER_HOME, CALLER_PATH);
    let other_path = caller(CALLER_HOME, OTHER_PATH);
    let mut engine = sim.open();
    let id = engine.submit_gate_with(request.clone(), &first).unwrap();
    for restart in [false, true] {
        if restart {
            drop(engine);
            engine = sim.open();
        }
        assert_eq!(
            engine
                .existing_submission_with(&request, &first)
                .unwrap()
                .as_ref(),
            Some(&id)
        );
        assert_eq!(
            engine.submit_gate_with(request.clone(), &first).unwrap(),
            id
        );
        for options in [&other_path, &RequestOptions::default()] {
            assert_eq!(
                engine
                    .submit_gate_with(request.clone(), options)
                    .unwrap_err()
                    .code(),
                "submission_conflict"
            );
        }
    }
}

#[test]
fn a_submission_recorded_without_a_caller_environment_is_found_by_a_client_that_sends_one() {
    let sim = Sim::new("", None);
    sim.declaration(ONE_STEP);
    let request = |token: &str| {
        let mut request = sim.gate(Guard::Off);
        if let Request::SubmitGate {
            submission_token, ..
        } = &mut request
        {
            *submission_token = Some(token.into());
        }
        request
    };
    let sent = caller(CALLER_HOME, CALLER_PATH);
    let mut engine = sim.open();
    let id = engine.submit_gate(request("one-gate")).unwrap();
    sim.tick(&mut engine, 1);
    for restart in [false, true] {
        if restart {
            drop(engine);
            engine = sim.open();
        }
        let found = engine.submit_gate_with(request("one-gate"), &sent);
        assert_eq!(found.unwrap(), id, "restart: {restart}");

        let mut other = request("one-gate");
        if let Request::SubmitGate { gate, .. } = &mut other {
            *gate = "another".into();
        }
        let refused = engine.submit_gate_with(other, &sent).unwrap_err();
        assert_eq!(refused.code(), "submission_conflict", "restart: {restart}");
    }

    // The client goes on to name the submission by the fingerprint of what it sent.
    let cancel = |options: &RequestOptions| Request::CancelSubmission {
        submission_token: "one-gate".into(),
        fingerprint: request("one-gate").fingerprint_with(options).unwrap(),
    };
    let stranger = cancel(&caller(OTHER_HOME, OTHER_PATH));
    let refused = engine.cancel_and_wait(stranger, CallerKind::Local);
    assert_eq!(refused.unwrap_err().code(), "submission_conflict");
    assert!(!engine.cancelling(&id));
    engine
        .cancel_and_wait(cancel(&sent), CallerKind::Local)
        .unwrap();
    assert!(engine.cancelling(&id));
}

#[test]
fn a_run_gets_its_granted_thread_count_unless_its_environment_states_one() {
    for (name, (min, max), busy_cpus, stated, expected) in [
        ("fixed request", (3, 3), 0, None, "3"),
        // 8 CPUs, less 3 busy and 1 headroom, leaves 4.
        ("range cut to free capacity", (2, 6), 3, None, "4"),
        ("stated by the environment", (3, 3), 0, Some("9"), "9"),
    ] {
        let sim = Sim::new("", None);
        sim.host
            .set_snapshot(Sim::snapshot(busy_cpus, Sim::facts().mem_total));
        let mut request = sim.run(min, max, false, true);
        let Request::SubmitRun { env, .. } = &mut request else {
            unreachable!()
        };
        env.extend(stated.map(|value| ("AIRSPACE_THREADS".to_owned(), value.to_owned())));
        let mut engine = sim.open();
        engine.submit_run(request, sim.stdio()).unwrap();
        sim.tick(&mut engine, 1);
        let spawned = sim.spawner.spawns().pop().unwrap();
        assert_eq!(
            spawned.env,
            variables(&[
                ("AIRSPACE_JOB_ID", &spawned.env["AIRSPACE_JOB_ID"]),
                ("AIRSPACE_THREADS", expected),
            ]),
            "{name}"
        );
    }
}
