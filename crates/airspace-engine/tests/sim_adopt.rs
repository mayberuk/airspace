mod sim_support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use airspace_engine::{Engine, InputError, InputStore};
use airspace_host::fake::FakeSpawner;
use airspace_host::{
    CgroupSupport, Controllers, ExitRecord, HostError, ProtectedFile, Signal, SpawnRequest,
    Spawned, Spawner,
};
use airspace_proto::{EnforcementState, Guard, Outcome};
use serde_json::{Value, json};
use sim_support::{Sim, outcome};

#[test]
fn reconcile_keeps_instances_of_readopted_jobs() {
    let sim = Sim::new("", None);
    sim.declaration(
        r#"
version = 1
[resources.db]
setup = "make {name}"
teardown = "drop {name}"
pool = 2
[steps.unit]
run = "use {name}"
uses = ["db"]
[gates]
default = ["unit"]
"#,
    );
    let mut engine = sim.open();
    let live = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let done = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let done_events = engine.attach(done.clone(), None).unwrap();
    sim.tick(&mut engine, 1);

    let setups = sim.spawner.spawns();
    assert_eq!(setups.len(), 2);
    for setup in &setups {
        sim.finish(setup.pid, 0);
    }
    sim.tick(&mut engine, 1);
    let running = engine.status().running;
    let command = |id: &str| {
        let job = &running.iter().find(|job| job.id == id).unwrap().job;
        sim.spawner
            .spawns()
            .into_iter()
            .find(|spawn| spawn.env.get("AIRSPACE_JOB_ID") == Some(job))
            .unwrap()
    };
    let live_shard = command(live.as_str());
    let done_shard = command(done.as_str());
    let held = live_shard.command.strip_prefix("use ").unwrap();
    let idle = done_shard.command.strip_prefix("use ").unwrap();
    assert_ne!(held, idle);
    sim.finish(done_shard.pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&done_events), (Outcome::Passed, 0));
    assert_eq!(sim.spawner.spawns().len(), 4);
    drop(engine);

    let mut engine = sim.open();
    let live_events = engine.attach(live.clone(), None).unwrap();
    assert_eq!(engine.status().running[0].id, live.as_str());
    sim.tick(&mut engine, 1);
    let spawns = sim.spawner.spawns();
    assert_eq!(spawns.len(), 5);
    assert_eq!(spawns[4].command, format!("drop {idle}"));
    sim.finish(spawns[4].pid, 0);

    let next = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let next_events = engine.attach(next, None).unwrap();
    sim.tick(&mut engine, 30_000);
    let spawns = sim.spawner.spawns();
    assert_eq!(
        spawns.len(),
        6,
        "another shard should provision the free slot while the adopted shard holds its lease"
    );
    let fresh = spawns[5].command.strip_prefix("make ").unwrap();
    assert_ne!(fresh, held);
    sim.finish(spawns[5].pid, 0);
    sim.tick(&mut engine, 1);
    let spawns = sim.spawner.spawns();
    assert_eq!(spawns.len(), 7);
    assert_eq!(spawns[6].command, format!("use {fresh}"));

    sim.finish(live_shard.pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&live_events), (Outcome::Passed, 0));
    let spawns = sim.spawner.spawns();
    assert_eq!(spawns.len(), 8);
    assert_eq!(spawns[7].command, format!("drop {held}"));
    sim.finish(spawns[7].pid, 0);
    sim.finish(spawns[6].pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&next_events), (Outcome::Passed, 0));
    assert_eq!(sim.spawner.spawns().len(), 8);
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

#[test]
fn the_instance_of_a_readopted_job_stays_leased_until_the_next_step_can_have_one() {
    let sim = Sim::new("", None);
    sim.declaration(
        "version = 1\n[resources.db]\nsetup = 'make {name}'\nteardown = 'drop {name}'\n\
         [steps.first]\nrun = 'first {name}'\nuses = ['db']\n\
         [steps.second]\nrun = 'second {name}'\nuses = ['db']\nneeds = ['first']\n\
         [gates]\ndefault = ['second']\n",
    );
    let store = Arc::new(Held::default());
    let open = || Engine::open_with_inputs(sim.deps(), store.clone()).unwrap();
    let commands = || -> Vec<String> {
        let spawns = sim.spawner.spawns().into_iter();
        spawns.map(|spawn| spawn.command).collect()
    };
    let mut engine = open();
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    sim.finish(1000, 0);
    sim.tick(&mut engine, 1);
    let name = commands()[0].strip_prefix("make ").unwrap().to_owned();
    let mut expected = vec![format!("make {name}"), format!("first {name}")];
    assert_eq!(commands(), expected);
    drop(engine);

    let mut engine = open();
    let events = engine.attach(id, None).unwrap();
    sim.tick(&mut engine, 30_000);
    assert_eq!(commands(), expected, "the running step still has it");
    // The teardown is started and looked at in one tick, before `Sim::tick` gives out tokens.
    sim.host
        .set_start_token(1002, Some(FakeSpawner::start_token_for(1002)));
    sim.finish(1001, 0);
    sim.tick(&mut engine, 1);
    expected.push(format!("drop {name}"));
    sim.tick(&mut engine, 1);
    assert_eq!(commands(), expected, "the pool of one is still in use");
    for made in ["make", "second"] {
        sim.finish(sim.spawner.running()[0], 0);
        sim.tick(&mut engine, 1);
        let last = commands().pop().unwrap();
        assert!(last.starts_with(made), "{last}");
        expected.push(last);
    }
    sim.finish(sim.spawner.running()[0], 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
    assert_eq!(commands(), expected);
}

#[test]
fn a_readopted_advisory_setup_does_not_delay_enforcement() {
    let sim = Sim::new(
        "[enforcement]\nmode = 'advisory'\nconflicts = []\n",
        Some(CgroupSupport {
            controllers: Controllers {
                cpu: true,
                memory: true,
                pids: true,
            },
            can_create_child: true,
        }),
    );
    sim.declaration(
        r#"
version = 1
[resources.db]
setup = "make {name}"
[steps.unit]
run = "unit"
uses = ["db"]
[gates]
default = ["unit"]
"#,
    );
    let mut engine = sim.open();
    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    let setup = &sim.spawner.spawns()[0];
    assert!(setup.command.starts_with("make "));
    assert!(setup.cgroup_procs.is_none());
    drop(engine);

    fs::write(&sim.config, "[enforcement]\nconflicts = []\n").unwrap();
    let mut engine = sim.open();
    assert_eq!(engine.status().enforcement.state, EnforcementState::Cgroup);
    assert!(sim.groups.as_ref().unwrap().prepared());
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.running(), [setup.pid]);
    assert_eq!(sim.spawner.signals(), []);
}

/// Has one exit record and starts nothing.
struct OneExit(PathBuf);

impl Spawner for OneExit {
    fn spawn(&self, request: SpawnRequest) -> Result<Spawned, HostError> {
        panic!("nothing may start: {request:?}")
    }

    fn signal_session(&self, sid: u32, signal: Signal) -> Result<usize, HostError> {
        panic!("unexpected signal {signal:?} for {sid}")
    }

    fn read_exit(&self, exit_file: &Path) -> Result<Option<ExitRecord>, HostError> {
        Ok((exit_file == self.0).then(|| ExitRecord {
            exit_code: Some(17),
            signal: None,
            ended_at: sim_support::EPOCH.parse().unwrap(),
            max_rss_kib: 1,
            not_launched: false,
            output_lost: false,
        }))
    }
}

#[test]
fn an_adopted_job_ends_by_the_exit_file_its_launch_record_names() {
    let failed = (Outcome::Failed, 17);
    let lost = (Outcome::Error, 70);
    for (recorded, written, expected) in [
        (Some("{job}.0a1b.exit"), "{job}.0a1b.exit", failed),
        (Some("{job}.0a1b.exit"), "{job}.ffff.exit", lost),
        (Some("{job}.0a1b.exit"), "{job}.exit.json", lost),
        // A daemon that recorded no name used the fixed one.
        (None, "{job}.exit.json", failed),
        // A name never leads out of the run's folder.
        (Some("../{job}.exit"), "../{job}.exit", lost),
    ] {
        let sim = Sim::new("", None);
        let mut engine = sim.open();
        let (id, _) = sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, 1);
        drop(engine);
        let job = sim.spawner.spawns()[0].env["AIRSPACE_JOB_ID"].clone();
        let dir = sim.state.join("runs").join(id.as_str());
        let path = dir.join(format!("{job}.launch.json"));
        let mut launch: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let fields = launch.as_object_mut().unwrap();
        assert!(fields.remove("nonce").is_some());
        assert!(fields.remove("exit").is_some());
        if let Some(name) = recorded {
            fields.insert("nonce".into(), json!("0a1b"));
            fields.insert("exit".into(), json!(name.replace("{job}", &job)));
        }
        fs::write(&path, launch.to_string()).unwrap();

        let exit = dir.join(written.replace("{job}", &job));
        let mut engine = sim.open_with_spawner(Arc::new(OneExit(exit))).unwrap();
        sim.host.set_start_token(1000, None);
        let events = engine.attach(id, None).unwrap();
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events), expected, "{recorded:?} {written}");
    }
}
