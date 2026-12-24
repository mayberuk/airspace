mod sim_support;

use std::fs;

use airspace_host::{CgroupSupport, Controllers};
use airspace_proto::{EnforcementState, Guard, Outcome};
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
