mod sim_support;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::sync::{
    Arc, Mutex,
    mpsc::{Receiver, channel},
};
use std::thread;

use airspace_engine::{Engine, InputError, InputStore, LaunchInputs, ServiceStore, slots_needed};
use airspace_host::{FdStore, ProtectedFile};
use airspace_model::RequestId;
use airspace_proto::{
    ExitCode, Guard, Message, Outcome, Request, RequestOptions, Response, StatusDoc,
};
use serde_json::{Value, json};
use sim_support::{Sim, control, outcome};

const VARIABLE: &str = "SERVICE_API_TOKEN";
const SECRET: &str = "private-credential-729";
const FULL: &str = "airspace cannot keep more queued work safe; try again when some has finished";
const HOOKED: &str = "version = 1\n\
    [resources.db]\nsetup = 'make {name}'\nteardown = 'drop {name}'\n\
    [steps.unit]\nrun = 'unit'\nuses = ['db']\nenv = { EXTRA = 'private-template-331' }\n\
    [gates]\ndefault = ['unit']\n";

/// Holds files as the service manager would, and fails a `put` on request.
#[derive(Default)]
struct MemoryStore {
    files: Mutex<BTreeMap<String, Arc<ProtectedFile>>>,
    capacity: Option<usize>,
    failure: Mutex<Option<InputError>>,
    /// The ledger that must not yet name a file while it is being put.
    ledger: Option<std::path::PathBuf>,
    events: Mutex<Vec<String>>,
}

impl MemoryStore {
    fn new(sim: &Sim) -> Arc<Self> {
        Arc::new(Self {
            ledger: Some(sim.state.join("ledger.jsonl")),
            ..Self::default()
        })
    }

    fn fail_next_put(&self, error: InputError) {
        *self.failure.lock().unwrap() = Some(error);
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }

    fn only_name(&self) -> String {
        let names = self.names();
        assert_eq!(names.len(), 1, "{names:?}");
        names[0].clone()
    }

    fn inputs(&self, name: &str) -> LaunchInputs {
        let file = self.get(name).expect("a stored file");
        serde_json::from_slice(&file.payload().unwrap()).unwrap()
    }

    fn replace(&self, name: &str, inputs: &LaunchInputs) {
        let file = ProtectedFile::create(&serde_json::to_vec(inputs).unwrap(), 0).unwrap();
        self.files
            .lock()
            .unwrap()
            .insert(name.into(), Arc::new(file));
    }
}

impl InputStore for MemoryStore {
    fn put(&self, name: &str, file: ProtectedFile) -> Result<(), InputError> {
        let random = name.strip_prefix("aq-").expect("the name's prefix");
        assert!(
            random.len() == 20
                && random
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()),
            "{name}"
        );
        if let Some(ledger) = &self.ledger {
            let written = fs::read_to_string(ledger).unwrap_or_default();
            assert!(!written.contains(name), "the ledger named {name} early");
        }
        if let Some(error) = self.failure.lock().unwrap().take() {
            return Err(error);
        }
        let mut files = self.files.lock().unwrap();
        if self
            .capacity
            .is_some_and(|capacity| files.len() >= capacity)
        {
            return Err(InputError::Full);
        }
        assert!(files.insert(name.into(), Arc::new(file)).is_none());
        self.events.lock().unwrap().push(format!("put {name}"));
        Ok(())
    }

    fn get(&self, name: &str) -> Option<Arc<ProtectedFile>> {
        self.files.lock().unwrap().get(name).cloned()
    }

    fn release(&self, name: &str) {
        assert!(
            self.files.lock().unwrap().remove(name).is_some(),
            "released {name}, which is not held"
        );
        self.events.lock().unwrap().push(format!("release {name}"));
    }

    fn names(&self) -> Vec<String> {
        self.files.lock().unwrap().keys().cloned().collect()
    }
}

fn open(sim: &Sim, store: &Arc<MemoryStore>) -> Engine {
    Engine::open_with_inputs(sim.deps(), store.clone()).unwrap()
}

fn with_secret(mut request: Request) -> Request {
    let (Request::SubmitRun { env, .. } | Request::SubmitGate { env, .. }) = &mut request else {
        unreachable!()
    };
    env.insert(VARIABLE.into(), SECRET.into());
    request
}

fn secret_run(sim: &Sim) -> Request {
    with_secret(sim.run(1, 1, false, false))
}

fn secret_gate(sim: &Sim, declaration: &str) -> Request {
    sim.declaration(declaration);
    with_secret(sim.gate(Guard::Off))
}

fn records(sim: &Sim, kind: &str) -> Vec<Value> {
    sim.rows("ledger.jsonl")
        .into_iter()
        .map(|row| row["rec"].clone())
        .filter(|record| record["type"] == kind)
        .collect()
}

fn attach(engine: &mut Engine, id: &RequestId) -> Receiver<Message> {
    engine.attach(id.clone(), None).unwrap()
}

/// Finishes the newest process with status 0 and lets the engine see it.
fn pass_newest(sim: &Sim, engine: &mut Engine) {
    sim.finish(sim.spawner.spawns().last().unwrap().pid, 0);
    sim.tick(engine, 1);
}

fn files_hold(dir: &std::path::Path, needle: &str) -> bool {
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

#[test]
fn a_run_is_stored_before_it_is_recorded_and_released_once_it_has_finished() {
    let sim = Sim::new("", None);
    let store = MemoryStore::new(&sim);
    let mut engine = open(&sim, &store);
    let mut request = secret_run(&sim);
    let Request::SubmitRun {
        submission_token, ..
    } = &mut request
    else {
        unreachable!()
    };
    *submission_token = Some("stored-once".into());
    let options = RequestOptions {
        caller_env: BTreeMap::from([("CALLER".into(), "caller-771".into())]),
        ..RequestOptions::default()
    };
    let id = engine
        .submit_run_with(request.clone(), &options, Some(sim.stdio()))
        .unwrap();

    let name = store.only_name();
    let submitted = records(&sim, "request_submitted");
    assert_eq!(submitted.len(), 1);
    assert_eq!(submitted[0]["inputs"], json!(name));
    let inputs = store.inputs(&name);
    assert_eq!(inputs.format, 1);
    assert_eq!(inputs.boot_id, "fake-boot");
    assert_eq!(inputs.state_dir, sim.state);
    assert_eq!(inputs.submission_token.as_deref(), Some("stored-once"));
    assert_eq!(
        Some(inputs.fingerprint.as_str()),
        submitted[0]["fingerprint"].as_str()
    );
    assert_eq!(inputs.request, request);
    assert_eq!(inputs.options, options);
    assert!(inputs.repro_env.is_none() && inputs.prove.is_none());
    assert!(inputs.templates.is_empty() && inputs.hooks.is_empty());

    // Retrying with the same token joins the request without a second file.
    let again = engine
        .submit_run_with(request, &options, Some(sim.stdio()))
        .unwrap();
    assert_eq!(again, id);
    assert_eq!(store.only_name(), name);

    let events = attach(&mut engine, &id);
    sim.tick(&mut engine, 1);
    assert_eq!(store.only_name(), name, "released while the job runs");
    pass_newest(&sim, &mut engine);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
    assert_eq!(store.names(), Vec::<String>::new());
    assert!(!files_hold(&sim.state, SECRET));
    assert!(!files_hold(&sim.state, "caller-771"));
}

#[test]
fn a_store_that_cannot_keep_the_inputs_refuses_the_request_and_records_nothing() {
    let cases = [
        (InputError::Full, "inputs_full", FULL),
        (
            InputError::Failed("no answer".into()),
            "internal",
            "cannot keep the launch inputs safe: no answer",
        ),
    ];
    for (failure, code, message) in cases {
        let sim = Sim::new("", None);
        let store = MemoryStore::new(&sim);
        let mut engine = open(&sim, &store);
        let prove_setup = "version = 1\n[steps.unit]\nrun = 'test {units}'\n\
            units = ['*.case']\n[gates]\ndefault = ['unit']\n";
        sim.declaration(prove_setup);
        fs::write(sim.repo.join("one.case"), "").unwrap();
        add_serial(&sim, &mut engine);
        let submissions = [
            secret_run(&sim),
            secret_gate(&sim, prove_setup),
            prove(&sim),
        ];
        for request in submissions {
            store.fail_next_put(match &failure {
                InputError::Full => InputError::Full,
                InputError::Failed(why) => InputError::Failed(why.clone()),
            });
            let error = match &request {
                Request::SubmitRun { .. } => engine.submit_run(request, sim.stdio()),
                Request::SubmitGate { .. } => engine.submit_gate(request),
                _ => engine.submit_prove(request),
            }
            .unwrap_err();
            assert_eq!((error.code(), error.to_string().as_str()), (code, message));
        }
        assert_eq!(records(&sim, "request_submitted"), Vec::<Value>::new());
        assert_eq!(records(&sim, "job_queued"), Vec::<Value>::new());
        assert_eq!(store.names(), Vec::<String>::new());
        sim.tick(&mut engine, 1);
        assert_eq!(sim.spawner.spawns().len(), 0);
    }
    assert_eq!(ExitCode::for_error_code("inputs_full").code(), 75);
}

#[test]
fn a_full_store_releases_finished_requests_before_it_refuses() {
    let sim = Sim::new("", None);
    let store = Arc::new(MemoryStore {
        capacity: Some(1),
        ..MemoryStore::default()
    });
    let mut engine = open(&sim, &store);
    let first = engine.submit_run(secret_run(&sim), sim.stdio()).unwrap();
    let held = store.only_name();
    let error = engine
        .submit_run(secret_run(&sim), sim.stdio())
        .unwrap_err();
    assert_eq!(error.code(), "inputs_full");
    assert_eq!(store.only_name(), held);

    // Cancelled between two ticks, so only the submit itself can free the place.
    control(
        &mut engine,
        Request::Cancel {
            id: first.to_string(),
        },
    );
    engine.submit_run(secret_run(&sim), sim.stdio()).unwrap();
    assert_ne!(store.only_name(), held);
}

#[test]
fn a_ledger_failure_after_storing_releases_the_inputs() {
    let cases: [(&str, &[&str]); 4] = [
        ("run", &["request_submitted"]),
        ("gate", &["request_submitted"]),
        ("run", &["job_queued"]),
        ("gate", &["job_queued", "request_finished"]),
    ];
    for (kind, failures) in cases {
        let sim = Sim::new("", None);
        let store = MemoryStore::new(&sim);
        let mut engine = open(&sim, &store);
        for &record in failures {
            engine.ledger_mut().fail_next_append(record);
        }
        let error = if kind == "run" {
            engine.submit_run(secret_run(&sim), sim.stdio())
        } else {
            let declaration = "version = 1\n[steps.a]\nrun = 'true'\n[gates]\ndefault = ['a']\n";
            engine.submit_gate(secret_gate(&sim, declaration))
        }
        .unwrap_err();
        assert_eq!(error.code(), "internal", "{kind} {failures:?}");
        assert_eq!(store.names(), Vec::<String>::new(), "{kind} {failures:?}");
        let events = store.events();
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[1], events[0].replace("put ", "release "));
        sim.tick(&mut engine, 1);
        assert_eq!(sim.spawner.spawns().len(), 0);
    }
}

#[test]
fn a_gate_keeps_its_inputs_until_its_teardown_has_ended() {
    let sim = Sim::new("[resources]\nidle_teardown = '1s'\n", None);
    let store = MemoryStore::new(&sim);
    let mut engine = open(&sim, &store);
    let request = secret_gate(&sim, HOOKED);
    let id = engine.submit_gate(request.clone()).unwrap();
    let events = attach(&mut engine, &id);
    let name = store.only_name();

    let inputs = store.inputs(&name);
    assert_eq!(inputs.request, request);
    assert_eq!(inputs.templates.len(), 1);
    let template = &inputs.templates[0];
    assert_eq!(template.step, "unit");
    assert_eq!(template.env["EXTRA"], "private-template-331");
    assert!(!template.recorded);
    assert_eq!(inputs.hooks.len(), 1);
    let hook = &inputs.hooks[0];
    assert_eq!(
        (hook.resource.as_str(), hook.setup.as_str(), hook.pool),
        ("db", "make {name}", 1)
    );
    assert_eq!(hook.teardown.as_deref(), Some("drop {name}"));
    let file = store.get(&name).unwrap();
    file.write_slot(0, b"export").unwrap();
    assert!(file.write_slot(1, b"export").is_err());

    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 1, "setup");
    pass_newest(&sim, &mut engine);
    assert_eq!(sim.spawner.spawns().len(), 2, "shard");
    pass_newest(&sim, &mut engine);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
    assert_eq!(store.only_name(), name, "the instance still needs teardown");
    sim.tick(&mut engine, 2000);
    assert_eq!(sim.spawner.spawns().len(), 3, "teardown");
    assert_eq!(store.only_name(), name, "the teardown is running");
    pass_newest(&sim, &mut engine);
    assert_eq!(store.names(), Vec::<String>::new());
}

#[test]
fn a_gate_stores_every_shard_environment_and_every_hooked_resource() {
    let sim = Sim::new("", None);
    let store = MemoryStore::new(&sim);
    let mut engine = open(&sim, &store);
    let declaration = "version = 1\n\
        [resources.cache]\nsetup = 'warm {name}'\npool = 2\n\
        [resources.db]\nsetup = 'make {name}'\nteardown = 'drop {name}'\npool = 3\n\
        [steps.a]\nrun = 'true'\nuses = ['db']\nenv = { EXTRA = 'first-template' }\n\
        [steps.b]\nrun = 'true'\nuses = ['cache']\nenv = { EXTRA = 'second-template' }\n\
        [gates]\ndefault = ['a', 'b']\n";
    engine.submit_gate(secret_gate(&sim, declaration)).unwrap();

    let inputs = store.inputs(&store.only_name());
    let templates: Vec<(&str, &str)> = inputs
        .templates
        .iter()
        .map(|template| (template.step.as_str(), template.env["EXTRA"].as_str()))
        .collect();
    assert_eq!(
        templates,
        [("a", "first-template"), ("b", "second-template")]
    );
    let hooks: Vec<(&str, &str, Option<&str>, u32)> = inputs
        .hooks
        .iter()
        .map(|hook| {
            (
                hook.resource.as_str(),
                hook.setup.as_str(),
                hook.teardown.as_deref(),
                hook.pool,
            )
        })
        .collect();
    assert_eq!(
        hooks,
        [
            ("cache", "warm {name}", None, 2),
            ("db", "make {name}", Some("drop {name}"), 3),
        ]
    );
}

#[test]
fn a_cancelled_gate_keeps_its_inputs_while_its_setup_runs() {
    let sim = Sim::new("", None);
    let store = MemoryStore::new(&sim);
    let mut engine = open(&sim, &store);
    let declaration = HOOKED.replace("teardown = 'drop {name}'\n", "");
    let id = engine.submit_gate(secret_gate(&sim, &declaration)).unwrap();
    sim.tick(&mut engine, 1);
    let setup = sim.spawner.spawns()[0].pid;
    control(&mut engine, Request::Cancel { id: id.to_string() });
    sim.tick(&mut engine, 1);
    assert!(sim.spawner.running().contains(&setup));
    assert_eq!(store.names().len(), 1, "released while the setup runs");
    sim.finish(setup, 0);
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(store.names(), Vec::<String>::new());
}

#[test]
fn a_repro_stores_the_environments_it_took_from_the_original() {
    let sim = Sim::new("", None);
    let store = MemoryStore::new(&sim);
    let mut engine = open(&sim, &store);
    let declaration = "version = 1\n\
        [steps.a]\nrun = 'true'\nenv = { EXTRA = 'first-template' }\n\
        [steps.b]\nrun = 'true'\nenv = { EXTRA = 'private-template-331' }\n\
        [gates]\ndefault = ['a', 'b']\n";
    let options = RequestOptions {
        caller_env: BTreeMap::from([("CALLER".into(), "caller-771".into())]),
        ..RequestOptions::default()
    };
    let id = engine
        .submit_gate_with(secret_gate(&sim, declaration), &options)
        .unwrap();
    sim.tick(&mut engine, 1);
    while let Some(pid) = sim.spawner.running().pop() {
        sim.finish(pid, 0);
        sim.tick(&mut engine, 1);
    }
    assert_eq!(store.names(), Vec::<String>::new());

    engine
        .submit_repro(Request::SubmitRepro {
            submission_token: None,
            id: id.to_string(),
            step: Some("b".into()),
            shard: 1,
            label: None,
        })
        .unwrap();
    let inputs = store.inputs(&store.only_name());
    let repro = inputs.repro_env.expect("a repro's environments");
    assert_eq!(
        repro.gate,
        BTreeMap::from([(VARIABLE.into(), SECRET.into())])
    );
    assert_eq!(inputs.options.caller_env, options.caller_env);
    assert_eq!(inputs.templates.len(), 1);
    assert!(inputs.templates[0].recorded);
    assert_eq!(inputs.templates[0].env["EXTRA"], "private-template-331");
}

#[test]
fn a_repro_of_a_shard_with_a_large_environment_keeps_one_copy_of_it() {
    let sim = Sim::new("", None);
    let store = MemoryStore::new(&sim);
    let mut engine = open(&sim, &store);
    // Over half of the 2 MiB that a request may need.
    let large = "x".repeat(1_200_000);
    let declaration = format!(
        "version = 1\n[steps.unit]\nrun = 'true'\nenv = {{ LARGE = '{large}' }}\n\
         [gates]\ndefault = ['unit']\n"
    );
    let id = engine.submit_gate(secret_gate(&sim, &declaration)).unwrap();
    sim.tick(&mut engine, 1);
    sim.finish(sim.spawner.running()[0], 0);
    sim.tick(&mut engine, 1);
    engine
        .submit_repro(Request::SubmitRepro {
            submission_token: None,
            id: id.to_string(),
            step: Some("unit".into()),
            shard: 1,
            label: None,
        })
        .unwrap();
}

fn add_serial(sim: &Sim, engine: &mut Engine) {
    control(
        engine,
        Request::SerialAdd {
            repo: sim.repo.display().to_string(),
            step: "unit".into(),
            unit: "one.case".into(),
            reason: "interference".into(),
            evidence: None,
            note: None,
        },
    );
}

fn prove(sim: &Sim) -> Request {
    Request::SerialProve {
        submission_token: None,
        repo: sim.repo.display().to_string(),
        step: "unit".into(),
        unit: "one.case".into(),
        runs: 3,
        seed: Some(12),
        label: None,
        client: None,
    }
}

#[test]
fn a_prove_stores_the_plan_of_every_run() {
    let sim = Sim::new("", None);
    sim.declaration(
        "version = 1\n[steps.unit]\nrun = 'test {units}'\nunits = ['*.case']\n\
         env = { EXTRA = 'private-template-331' }\n[gates]\ndefault = ['unit']\n",
    );
    fs::write(sim.repo.join("one.case"), "").unwrap();
    let store = MemoryStore::new(&sim);
    let mut engine = open(&sim, &store);
    add_serial(&sim, &mut engine);
    engine.submit_prove(prove(&sim)).unwrap();
    let inputs = store.inputs(&store.only_name());
    let plans = inputs.prove.expect("prove plans");
    assert_eq!(
        (plans.step.as_str(), plans.unit.as_str()),
        ("unit", "one.case")
    );
    assert_eq!(plans.plans.len(), 3);
    for plan in plans.plans {
        assert!(!plan.is_empty());
        for template in plan {
            assert_eq!(template.env["EXTRA"], "private-template-331");
        }
    }
}

#[test]
fn slots_are_the_smaller_of_each_hooked_pool_and_the_shards_that_use_it() {
    let sim = Sim::new("", None);
    let declaration = "version = 1\n\
        [resources.db]\nsetup = 'true'\npool = 2\n\
        [resources.cache]\nsetup = 'true'\npool = 5\n\
        [resources.web]\nports = 2\n\
        [resources.spare]\nsetup = 'true'\npool = 4\n\
        [steps.a]\nrun = 'true'\nuses = ['db', 'web']\n\
        [steps.b]\nrun = 'true'\nuses = ['db']\n\
        [steps.c]\nrun = 'true'\nuses = ['db', 'cache']\n\
        [gates]\ndefault = ['a', 'b', 'c']\n";
    let store = MemoryStore::new(&sim);
    let mut engine = open(&sim, &store);
    engine.submit_gate(secret_gate(&sim, declaration)).unwrap();
    // db: min(2, 3 shards); cache: min(5, 1); ports and unused pools need none.
    let file = store.get(&store.only_name()).unwrap();
    file.write_slot(2, b"export").unwrap();
    assert!(file.write_slot(3, b"export").is_err());

    let parsed = airspace_decl::load_repo(&sim.repo).unwrap().unwrap();
    let plan = airspace_gate::GatePlan {
        gate: "default".into(),
        seed: 1,
        guard: airspace_model::Guard::Off,
        guard_rule: airspace_gate::GuardRule::Halves,
        guard_max_units: 0,
        steps: Vec::new(),
    };
    assert_eq!(slots_needed(&plan, &parsed.resources), 0);
}

#[test]
fn a_request_over_512_slots_or_2_mib_is_a_bad_request() {
    let hooked_steps = |count: usize| {
        let mut text = String::from("version = 1\n[resources.db]\nsetup = 'true'\npool = 600\n");
        let mut names = Vec::new();
        for step in 0..count {
            writeln!(text, "[steps.s{step}]\nrun = 'true'\nuses = ['db']").unwrap();
            names.push(format!("'s{step}'"));
        }
        writeln!(text, "[gates]\ndefault = [{}]", names.join(", ")).unwrap();
        text
    };
    for (steps, accepted) in [(512, true), (513, false)] {
        let sim = Sim::new("", None);
        let store = MemoryStore::new(&sim);
        let mut engine = open(&sim, &store);
        let submitted = engine.submit_gate(secret_gate(&sim, &hooked_steps(steps)));
        if accepted {
            submitted.unwrap();
            assert_eq!(store.names().len(), 1);
        } else {
            assert_eq!(submitted.unwrap_err().code(), "bad_request");
            assert_eq!(store.names(), Vec::<String>::new());
            assert_eq!(records(&sim, "request_submitted"), Vec::<Value>::new());
        }
    }

    let sim = Sim::new("", None);
    let store = MemoryStore::new(&sim);
    let mut engine = open(&sim, &store);
    let mut request = secret_run(&sim);
    let Request::SubmitRun { env, .. } = &mut request else {
        unreachable!()
    };
    env.insert("LARGE".into(), "x".repeat(2 << 20));
    let error = engine.submit_run(request, sim.stdio()).unwrap_err();
    assert_eq!(error.code(), "bad_request");
    assert_eq!(store.names(), Vec::<String>::new());
    assert_eq!(records(&sim, "request_submitted"), Vec::<Value>::new());
}

#[test]
fn a_start_releases_entries_that_no_unfinished_request_of_this_boot_and_folder_owns() {
    type Change = fn(&mut LaunchInputs);
    let cases: [(&str, Change, bool); 3] = [
        ("unchanged", |_| {}, true),
        (
            "other boot",
            |inputs| inputs.boot_id = "another".into(),
            false,
        ),
        (
            "other state folder",
            |inputs| inputs.state_dir = "/elsewhere".into(),
            false,
        ),
    ];
    for (case, change, kept) in cases {
        let sim = Sim::new("", None);
        let store = MemoryStore::new(&sim);
        let mut engine = open(&sim, &store);
        engine.submit_run(secret_run(&sim), sim.stdio()).unwrap();
        let running = store.only_name();
        sim.tick(&mut engine, 1);
        let pid = sim.spawner.spawns()[0].pid;
        let cancelled = engine
            .submit_run(with_secret(sim.run(7, 7, false, false)), sim.stdio())
            .unwrap();
        // Cancelled between two ticks, so only the next start can release its file.
        control(
            &mut engine,
            Request::Cancel {
                id: cancelled.to_string(),
            },
        );
        assert_eq!(store.names().len(), 2);
        drop(engine);
        let mut inputs = store.inputs(&running);
        change(&mut inputs);
        store.replace(&running, &inputs);
        store.replace("aq-strayentry0000000000", &inputs);

        let mut engine = open(&sim, &store);
        let expected: Vec<String> = kept.then(|| running.clone()).into_iter().collect();
        assert_eq!(store.names(), expected, "{case}");
        sim.finish(pid, 0);
        sim.tick(&mut engine, 1);
        sim.tick(&mut engine, 1);
        assert_eq!(store.names(), Vec::<String>::new(), "{case}");
    }
}

/// A file store whose manager is whatever listens at the abstract socket `address`.
fn notify_store(address: &str) -> FdStore {
    FdStore::from_env(|key| match key {
        "NOTIFY_SOCKET" => Some(format!("@{address}").into()),
        "FDSTORE" => Some("8".into()),
        _ => None,
    })
    .unwrap()
}

fn listen(address: &str) -> UnixDatagram {
    UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(address).unwrap()).unwrap()
}

#[test]
fn a_start_leaves_files_under_other_names_alone() {
    let address = format!("airspace-other-names-{}", std::process::id());
    let manager = listen(&address);
    let file = ProtectedFile::create(b"held", 0).unwrap();
    let copy = || file.as_fd().try_clone_to_owned().unwrap();
    let passed = vec![
        ("other-file".into(), copy()),
        (
            "other-plain".into(),
            OwnedFd::from(fs::File::open("/dev/null").unwrap()),
        ),
        ("aq-ours0000000000000000".into(), copy()),
    ];

    let store = ServiceStore::new(notify_store(&address), passed);

    assert_eq!(store.names(), ["aq-ours0000000000000000"]);
    manager.set_nonblocking(true).unwrap();
    let sent = manager.recv(&mut [0; 256]).map_err(|error| error.kind());
    assert_eq!(sent, Err(ErrorKind::WouldBlock));
}

#[test]
fn a_removal_the_manager_missed_is_sent_again_once_it_answers() {
    let address = format!("airspace-missed-removal-{}", std::process::id());
    let store = ServiceStore::new(notify_store(&address), Vec::new());
    // Nothing listens yet, so this one cannot be sent.
    store.release("aq-missed");
    let manager = listen(&address);
    let (sent, received) = channel();
    thread::spawn(move || {
        let mut buffer = [0; 256];
        // Receiving without room for descriptors closes the barrier's pipe, which answers it.
        while let Ok(length) = manager.recv(&mut buffer) {
            let message = String::from_utf8_lossy(&buffer[..length]).into_owned();
            if message != "BARRIER=1" && sent.send(message).is_err() {
                break;
            }
        }
    });
    let removal = |name: &str| format!("FDSTOREREMOVE=1\nFDNAME={name}");

    store.release("aq-next");
    let messages: Vec<String> = received.try_iter().collect();
    assert_eq!(messages, [removal("aq-next"), removal("aq-missed")]);

    store.release("aq-last");
    let messages: Vec<String> = received.try_iter().collect();
    assert_eq!(messages, [removal("aq-last")]);
}

fn survival(status: &StatusDoc) -> (bool, Option<String>) {
    let survives = status
        .facts
        .queued_survives_restart
        .clone()
        .expect("queued_survives_restart");
    (survives.ok, survives.reason)
}

fn doctor(engine: &mut Engine) -> (bool, String) {
    let Response::Doctor(doc) = control(engine, Request::Doctor {}) else {
        panic!("expected doctor");
    };
    let check = doc
        .checks
        .into_iter()
        .find(|check| check.name == "queued_survives_restart")
        .expect("the check");
    (check.ok, check.detail)
}

#[test]
fn status_and_doctor_say_whether_queued_work_survives_a_restart() {
    let sim = Sim::new("", None);
    let store = MemoryStore::new(&sim);
    let mut engine = open(&sim, &store);
    assert_eq!(survival(&engine.status()), (true, None));
    assert_eq!(doctor(&mut engine), (true, "yes".into()));
    drop(engine);

    // Without a store, work is taken as before and nothing names an entry.
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    engine.submit_run(secret_run(&sim), sim.stdio()).unwrap();
    assert!(
        records(&sim, "request_submitted")[0]
            .get("inputs")
            .is_none()
    );
    let (ok, reason) = survival(&engine.status());
    let reason = reason.expect("a reason");
    assert!(!ok && !reason.is_empty());
    assert_eq!(doctor(&mut engine), (true, format!("no: {reason}")));
    engine.queued_work_is_not_kept("secret memory is switched off".into());
    assert_eq!(
        survival(&engine.status()),
        (false, Some("secret memory is switched off".into()))
    );
    drop(engine);

    let sim = Sim::new("", None);
    let mut deps = sim.deps();
    deps.in_process = true;
    let engine = Engine::open(deps).unwrap();
    let (ok, reason) = survival(&engine.status());
    assert!(!ok);
    assert!(reason.unwrap().contains("no daemon"));
}

#[test]
fn rows_naming_stored_inputs_are_still_read_by_the_installed_version() {
    let sim = Sim::new("", None);
    let store = MemoryStore::new(&sim);
    let mut engine = open(&sim, &store);
    let declaration = "version = 1\n[resources.db]\nsetup = 'true'\n\
        [steps.unit]\nrun = 'true'\nuses = ['db']\n[gates]\ndefault = ['unit']\n";
    let finish_all = |engine: &mut Engine| {
        while let Some(pid) = sim.spawner.running().pop() {
            sim.finish(pid, 0);
            sim.tick(engine, 1);
        }
    };
    engine.submit_run(secret_run(&sim), sim.stdio()).unwrap();
    let gate = engine.submit_gate(secret_gate(&sim, declaration)).unwrap();
    sim.tick(&mut engine, 1);
    finish_all(&mut engine);
    engine
        .submit_repro(Request::SubmitRepro {
            submission_token: None,
            id: gate.to_string(),
            step: None,
            shard: 1,
            label: None,
        })
        .unwrap();
    sim.tick(&mut engine, 1);
    finish_all(&mut engine);

    let ledger = fs::read_to_string(sim.state.join("ledger.jsonl")).unwrap();
    let mut named = 0;
    for line in ledger.lines() {
        let row: installed::Frame = serde_json::from_str(line)
            .unwrap_or_else(|error| panic!("the installed version cannot read {line}: {error}"));
        assert_eq!(row.v, 1);
        let row: Value = serde_json::from_str(line).unwrap();
        named += usize::from(row["rec"]["inputs"].is_string());
    }
    assert_eq!(named, 3, "the run, the gate and the repro");
}

/// The ledger as commit b2f00cc reads it. Editing this copy to pass would hide a broken rollback.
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
