mod sim_support;

use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, Mutex};

use airspace_engine::{Engine, InputError, InputStore};
use airspace_host::ProtectedFile;
use airspace_model::RequestId;
use airspace_proto::{Guard, Outcome, Request, Response};
use sim_support::{GIB, Sim, control, outcome};

const STEPS: &str = r#"
version = 1
[steps.install]
run = "printf install"
[steps.unit]
needs = ["install"]
run = "printf unit"
[gates]
default = ["unit"]
"#;

#[test]
fn dependencies_unlock_on_success_and_failed_need_skips_dependents() {
    for code in [0, 5] {
        let sim = Sim::new("", None);
        sim.declaration(STEPS);
        let mut engine = sim.open();
        let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        let events = engine.attach(id, None).unwrap();
        sim.tick(&mut engine, 1);
        assert_eq!(sim.spawner.spawns()[0].command, "printf install");
        assert_eq!(sim.spawner.spawns().len(), 1);
        sim.finish(1000, code);
        sim.tick(&mut engine, 1);
        if code == 0 {
            assert_eq!(sim.spawner.spawns()[1].command, "printf unit");
            sim.finish(1001, 0);
            sim.tick(&mut engine, 1);
            assert_eq!(outcome(&events), (Outcome::Passed, 0));
        } else {
            assert_eq!(sim.spawner.spawns().len(), 1);
            assert_eq!(outcome(&events), (Outcome::Failed, 1));
        }
    }
}

#[test]
fn a_deadline_does_not_run_while_its_gate_is_queued() {
    let sim = Sim::new("", None);
    sim.host.set_snapshot(Sim::snapshot(8, 16 * GIB));
    sim.declaration(STEPS);
    let mut engine = sim.open();
    let mut request = sim.gate(Guard::Off);
    let Request::SubmitGate { deadline_ms, .. } = &mut request else {
        unreachable!()
    };
    *deadline_ms = Some(10);
    let id = engine.submit_gate(request).unwrap();
    let _events = engine.attach(id.clone(), None).unwrap();
    sim.tick(&mut engine, 9);
    assert!(engine.status().gates[0].started_at.is_none());
    sim.tick(&mut engine, 1);
    assert_eq!(engine.queue()[0].id, id.as_str());
    sim.tick(&mut engine, 1);
    assert_eq!(
        sim.spawner.spawns(),
        [] as [airspace_host::fake::FakeSpawn; 0]
    );
    assert_eq!(engine.queue()[0].id, id.as_str());
}

#[test]
fn repro_waits_for_exact_original_ports_then_copies_shard_inputs() {
    let sim = Sim::new("[ports]\nrange = '21000-21008'\n", None);
    sim.declaration(
        r#"
version = 1
[resources.web]
ports = 2
[steps.unit]
run = "verify {units} {port_base:web} {seed}"
units = ["*.case"]
uses = ["web"]
env = { EXPANDED = "{port_base}:{seed}", LITERAL = "value" }
[gates]
default = ["unit"]
"#,
    );
    fs::write(sim.repo.join("one.case"), "").unwrap();
    fs::write(sim.repo.join("two.case"), "").unwrap();
    sim.ports.occupy(21000);
    let mut engine = sim.open();
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let first = engine.attach(id.clone(), None).unwrap();
    sim.tick(&mut engine, 1);
    let original = sim.spawner.spawns().pop().unwrap();
    let seed = &original.env["AIRSPACE_SEED"];
    assert_eq!(
        original.command,
        format!("verify 'one.case' 'two.case' 21001 {seed}")
    );
    assert_eq!(original.env["EXPANDED"], format!("21001:{seed}"));
    assert_eq!(original.env["LITERAL"], "value");
    assert_eq!(original.env["AIRSPACE_PORT_BASE_WEB"], "21001");
    assert_eq!(original.env["AIRSPACE_PORT_COUNT"], "2");
    let manifest = sim.state.join(format!("runs/{id}/manifest.json"));
    let json: serde_json::Value = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
    assert_eq!(
        json["shards"][0]["units"],
        serde_json::json!(["one.case", "two.case"])
    );
    assert_eq!(
        json["shards"][0]["port_blocks"],
        serde_json::json!({"web": 21001})
    );
    sim.finish(original.pid, 2);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&first), (Outcome::Failed, 1));

    sim.ports.release(21000);
    sim.ports.occupy(21002);
    let request = |id: &RequestId, shard| Request::SubmitRepro {
        submission_token: None,
        id: id.to_string(),
        step: None,
        shard,
        label: None,
    };
    assert_eq!(
        engine
            .submit_repro(request(&RequestId("missing".into()), 1))
            .unwrap_err()
            .code(),
        "unknown_id"
    );
    for shard in [0, 2] {
        assert_eq!(
            engine.submit_repro(request(&id, shard)).unwrap_err().code(),
            "unknown_id"
        );
    }
    let repro = engine.submit_repro(request(&id, 1)).unwrap();
    let events = engine.attach(repro.clone(), None).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(
        (
            engine.queue()[0].id.as_str(),
            engine.queue()[0].reason.as_str()
        ),
        (repro.as_str(), "resource:web")
    );
    assert_eq!(sim.spawner.spawns().len(), 1);
    sim.ports.release(21002);
    sim.tick(&mut engine, 1);
    let replay = sim.spawner.spawns().pop().unwrap();
    assert_eq!(replay.command, original.command);
    for key in [
        "EXPANDED",
        "LITERAL",
        "AIRSPACE_PORT_BASE",
        "AIRSPACE_PORT_BASE_WEB",
        "AIRSPACE_PORT_COUNT",
        "AIRSPACE_SEED",
    ] {
        assert_eq!(replay.env[key], original.env[key]);
    }
    assert_eq!(replay.env["AIRSPACE_GATE_ID"], repro.as_str());
    assert_eq!(sim.spawner.spawns().len(), 2);
    sim.finish(replay.pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
}

#[test]
fn exit_learns_short_job_memory_and_gate_unit_duration() {
    let sim = Sim::new("", None);
    sim.declaration("version = 1\n[steps.unit]\nrun = 'run {units}'\nunits = ['*.case']\n[gates]\ndefault = ['unit']\n");
    fs::write(sim.repo.join("one.case"), "").unwrap();
    let mut engine = sim.open();
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    sim.clock.advance(std::time::Duration::from_millis(4));
    sim.finish_with_peak(1000, 0, 256);
    sim.tick(&mut engine, 1);
    let Response::GateDetail(detail) =
        control(&mut engine, Request::GateDetail { id: id.to_string() })
    else {
        panic!("gate detail")
    };
    assert_eq!(
        detail.result.unwrap().steps[0].shards[0].peak_bytes,
        262_144
    );
    sim.tick(&mut engine, 5_000);
    drop(engine);
    let estimates = airspace_store::Estimates::load(&sim.state).unwrap();
    assert_eq!(
        estimates.unit_duration(&airspace_decl::repo_key(&sim.repo), "unit", "one.case"),
        Some(4)
    );
}

#[test]
fn age_limit_reserves_idle_threads_for_the_oldest_fittable_request() {
    let sim = Sim::new(
        "[cpu]\nwindow = '1ms'\nstart_charge = '0s'\n[queue]\nbackfill_age_limit = '5ms'\n",
        None,
    );
    let mut engine = sim.open();
    sim.host.set_snapshot(Sim::snapshot(5, 16 * GIB));
    sim.tick(&mut engine, 1);
    let (older, _) = sim.submit_run(&mut engine, 4, 4);
    sim.tick(&mut engine, 3);
    let (early, _) = sim.submit_run(&mut engine, 2, 2);
    sim.tick(&mut engine, 1);
    assert_eq!(engine.status().running[0].id, early.as_str());
    sim.finish(1000, 0);
    let (later, _) = sim.submit_run(&mut engine, 2, 2);
    sim.tick(&mut engine, 2);
    assert_eq!(
        engine.status().running,
        [] as [airspace_proto::RunningEntry; 0]
    );
    assert_eq!(
        engine
            .queue()
            .iter()
            .map(|entry| (entry.id.as_str(), entry.reason.as_str()))
            .collect::<Vec<_>>(),
        [(older.as_str(), "cpu"), (later.as_str(), "age_limit")]
    );
    sim.host.set_snapshot(Sim::snapshot(3, 16 * GIB));
    sim.tick(&mut engine, 1);
    assert_eq!(engine.status().running[0].id, older.as_str());
}

#[derive(Default)]
struct Held(Mutex<BTreeMap<String, Arc<ProtectedFile>>>);

impl InputStore for Held {
    fn put(&self, name: &str, file: ProtectedFile) -> Result<(), InputError> {
        self.0.lock().unwrap().insert(name.into(), Arc::new(file));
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

/// With `slots`, a setup prints into a slot in secret memory, else into a pipe to the daemon.
fn open(sim: &Sim, slots: bool) -> Engine {
    if slots {
        Engine::open_with_inputs(sim.deps(), Arc::new(Held::default())).unwrap()
    } else {
        sim.open()
    }
}

#[test]
fn provisioning_runs_before_the_shard_and_reuses_hook_environment() {
    for slots in [false, true] {
        provisioning(slots);
    }
}

fn provisioning(slots: bool) {
    let sim = Sim::new("", None);
    sim.declaration(
        r#"
version = 1
[resources.db]
setup = "make-db {name}"
teardown = "drop-db {name}"
[steps.unit]
run = "verify {name}"
uses = ["db"]
env = { CONFIG = "{name}" }
[gates]
default = ["unit"]
"#,
    );
    let mut engine = open(&sim, slots);
    let first = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let first_events = engine.attach(first.clone(), None).unwrap();
    let second = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let second_events = engine.attach(second.clone(), None).unwrap();
    sim.spawner.set_next_stdout("RESOURCE_DSN=lease\n");
    sim.tick(&mut engine, 1);
    let setup = &sim.spawner.spawns()[0];
    let name = setup.command.strip_prefix("make-db ").unwrap();
    assert!(name.starts_with("repo_") && name.ends_with("_db_0"));
    assert_eq!(
        engine.status().gates[0].steps[0].shards[0].state,
        airspace_proto::ShardState::Provisioning
    );
    assert_eq!(
        (
            engine.queue()[0].id.as_str(),
            engine.queue()[0].reason.as_str()
        ),
        (second.as_str(), "resource:db")
    );
    sim.finish(setup.pid, 0);
    sim.tick(&mut engine, 1);
    let shard = &sim.spawner.spawns()[1];
    assert_eq!(shard.command, format!("verify {name}"));
    assert_eq!(shard.env["RESOURCE_DSN"], "lease");
    assert_eq!(shard.env["CONFIG"], name);
    assert_eq!(shard.env["AIRSPACE_NAME"], name);
    sim.finish(shard.pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&first_events), (Outcome::Passed, 0));
    let second_shard = &sim.spawner.spawns()[2];
    assert_eq!(second_shard.command, format!("verify {name}"));
    assert_eq!(second_shard.env["RESOURCE_DSN"], "lease");
    sim.finish(second_shard.pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&second_events), (Outcome::Passed, 0));
    assert_eq!(sim.spawner.spawns().len(), 3);
}

#[test]
fn a_gate_with_another_environment_gets_its_own_instance_not_the_idle_one() {
    for slots in [false, true] {
        another_environment(slots);
    }
}

fn another_environment(slots: bool) {
    let sim = Sim::new("", None);
    sim.declaration(
        r#"
version = 1
[resources.db]
setup = "make-db {name}"
teardown = "drop-db {name}"
[steps.unit]
run = "verify {name}"
uses = ["db"]
[gates]
default = ["unit"]
"#,
    );
    let mut engine = open(&sim, slots);
    let gate = |token: &str| {
        let mut request = sim.gate(Guard::Off);
        let Request::SubmitGate { env, .. } = &mut request else {
            unreachable!()
        };
        env.insert("GATE_TOKEN".into(), token.into());
        request
    };

    let first = engine.submit_gate(gate("one")).unwrap();
    let first_events = engine.attach(first, None).unwrap();
    sim.spawner.set_next_stdout("RESOURCE_DSN=from-first\n");
    sim.tick(&mut engine, 1);
    let first_setup = sim.spawner.spawns()[0].clone();
    let first_name = first_setup.command.strip_prefix("make-db ").unwrap();
    assert_eq!(first_setup.env["GATE_TOKEN"], "one");
    sim.finish(first_setup.pid, 0);
    sim.tick(&mut engine, 1);
    let first_shard = sim.spawner.spawns()[1].clone();
    assert_eq!(first_shard.env["RESOURCE_DSN"], "from-first");
    sim.finish(first_shard.pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&first_events), (Outcome::Passed, 0));

    let second = engine.submit_gate(gate("two")).unwrap();
    let second_events = engine.attach(second, None).unwrap();
    sim.tick(&mut engine, 1);
    let spawns = sim.spawner.spawns();
    let setups: Vec<_> = spawns
        .iter()
        .filter(|spawn| spawn.command.starts_with("make-db "))
        .collect();
    assert_eq!(setups.len(), 2, "{spawns:?}");
    let second_setup = setups[1].clone();
    let second_name = second_setup.command.strip_prefix("make-db ").unwrap();
    assert_ne!(second_name, first_name);
    assert_eq!(second_setup.env["GATE_TOKEN"], "two");
    let teardown = spawns
        .iter()
        .find(|spawn| spawn.command.starts_with("drop-db "))
        .expect("the stale instance is torn down");
    assert_eq!(teardown.command, format!("drop-db {first_name}"));

    sim.finish(teardown.pid, 0);
    sim.finish(second_setup.pid, 0);
    sim.tick(&mut engine, 1);
    let second_shard = sim
        .spawner
        .spawns()
        .into_iter()
        .find(|spawn| spawn.command == format!("verify {second_name}"))
        .expect("the second gate's shard runs on its own instance");
    assert!(!second_shard.env.contains_key("RESOURCE_DSN"));
    assert_eq!(second_shard.env["GATE_TOKEN"], "two");
    sim.finish(second_shard.pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&second_events), (Outcome::Passed, 0));
}

#[test]
fn refused_setup_interrupts_only_its_shard_and_waits_for_teardown() {
    for slots in [false, true] {
        refused_setup(slots);
    }
}

fn refused_setup(slots: bool) {
    let sim = Sim::new("", None);
    sim.declaration("version = 1\n[resources.db]\nsetup = 'make {name}'\nteardown = 'drop {name}'\n[steps.unit]\nrun = 'unit'\nuses = ['db']\n[gates]\ndefault = ['unit']\n");
    let mut engine = open(&sim, slots);
    let first = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let first_events = engine.attach(first, None).unwrap();
    let next = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let next_events = engine.attach(next.clone(), None).unwrap();
    sim.spawner.set_next_stdout("AIRSPACE_RESERVED=bad\n");
    sim.tick(&mut engine, 1);
    let setup = &sim.spawner.spawns()[0];
    let name = setup.command.strip_prefix("make ").unwrap();
    sim.finish(setup.pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&first_events), (Outcome::ResourceInterrupted, 71));
    let spawns = sim.spawner.spawns();
    assert_eq!(spawns.len(), 2);
    assert_eq!(spawns[1].command, format!("drop {name}"));
    assert_eq!(
        (
            engine.queue()[0].id.as_str(),
            engine.queue()[0].reason.as_str()
        ),
        (next.as_str(), "resource:db")
    );
    sim.finish(spawns[1].pid, 0);
    sim.tick(&mut engine, 1);
    let setup = &sim.spawner.spawns()[2];
    assert_eq!(setup.command, format!("make {name}"));
    sim.finish(setup.pid, 0);
    sim.tick(&mut engine, 1);
    let unit = &sim.spawner.spawns()[3];
    assert_eq!(unit.command, "unit");
    sim.finish(unit.pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&next_events), (Outcome::Passed, 0));
}
