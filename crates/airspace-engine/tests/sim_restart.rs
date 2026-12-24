mod sim_support;

use airspace_host::{CgroupSupport, Controllers, StartToken};
use airspace_proto::{EnforcementState, Outcome};
use sim_support::{Sim, outcome};

#[test]
fn live_job_is_adopted_and_real_exit_is_delivered_once() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    let (id, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    drop(engine);

    let mut engine = sim.open();
    let events = engine.attach(id.clone(), Some(sim.stdio())).unwrap();
    assert_eq!(engine.status().running[0].id, id.as_str());
    let (waiting, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(
        (
            engine.queue()[0].id.as_str(),
            engine.queue()[0].reason.as_str()
        ),
        (waiting.as_str(), "reconciling")
    );
    sim.finish(1000, 17);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Failed, 17));
    assert!(events.try_iter().next().is_none());
    assert_eq!(sim.spawner.spawns().len(), 2);
    drop(engine);

    let mut engine = sim.open();
    assert_eq!(
        outcome(&engine.attach(id, None).unwrap()),
        (Outcome::Failed, 17)
    );
}

#[test]
fn exit_present_at_open_wins_over_missing_token() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    let (id, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    sim.finish(1000, 23);
    drop(engine);
    let mut engine = sim.open();
    assert_eq!(
        outcome(&engine.attach(id, None).unwrap()),
        (Outcome::Failed, 23)
    );
    assert_eq!(sim.spawner.spawns().len(), 1);
}

#[test]
fn foreign_boot_or_recycled_token_reports_lost_and_never_signals() {
    for token in [
        None,
        Some(StartToken {
            boot_id: "other-boot".into(),
            starttime: 1000,
        }),
        Some(StartToken {
            boot_id: "fake-boot".into(),
            starttime: 999,
        }),
    ] {
        let sim = Sim::new("", None);
        let mut engine = sim.open();
        sim.tick(&mut engine, 1);
        let (id, _) = sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, 1);
        sim.host.set_start_token(1000, token);
        drop(engine);
        let mut engine = sim.open();
        assert_eq!(
            outcome(&engine.attach(id, None).unwrap()),
            (Outcome::Error, 70)
        );
        assert_eq!(
            sim.spawner.signals(),
            [] as [(u32, airspace_host::Signal); 0]
        );
        assert_eq!(sim.spawner.spawns().len(), 1);
    }
}

#[test]
fn reconcile_releases_admission_after_thirty_seconds() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    drop(engine);
    let mut engine = sim.open();
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 29_999);
    assert_eq!(engine.queue()[0].reason, "reconciling");
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 2);
}

#[test]
fn absent_controller_and_disabled_child_creation_each_prevent_prepare() {
    for (controllers, can_create_child, reason) in [
        (
            Controllers {
                cpu: false,
                memory: true,
                pids: true,
            },
            true,
            "cpu",
        ),
        (
            Controllers {
                cpu: true,
                memory: false,
                pids: true,
            },
            true,
            "memory",
        ),
        (
            Controllers {
                cpu: true,
                memory: true,
                pids: false,
            },
            true,
            "pids",
        ),
        (
            Controllers {
                cpu: true,
                memory: true,
                pids: true,
            },
            false,
            "child",
        ),
    ] {
        let sim = Sim::new(
            "[enforcement]\nconflicts = []\n",
            Some(CgroupSupport {
                controllers,
                can_create_child,
            }),
        );
        let engine = sim.open();
        assert_eq!(
            engine.status().enforcement.state,
            EnforcementState::Advisory
        );
        assert!(engine.status().enforcement.reason.contains(reason));
        assert!(!sim.groups.as_ref().unwrap().prepared());
    }
}

#[test]
fn delegated_controllers_create_leaf_without_memory_limits_in_shadow() {
    let sim = Sim::new(
        "[memory]\nunstated_ceiling = 'off'\n[enforcement]\nconflicts = []\n",
        Some(CgroupSupport {
            controllers: Controllers {
                cpu: true,
                memory: true,
                pids: true,
            },
            can_create_child: true,
        }),
    );
    let mut engine = sim.open();
    assert_eq!(engine.status().enforcement.state, EnforcementState::Cgroup);
    sim.tick(&mut engine, 1);
    sim.submit_run(&mut engine, 2, 2);
    sim.tick(&mut engine, 1);
    let groups = sim.groups.as_ref().unwrap();
    assert_eq!(
        groups.leaves().into_values().collect::<Vec<_>>(),
        [airspace_host::LeafSettings {
            threads: 2,
            memory: None
        }]
    );
    sim.finish(1000, 0);
    sim.tick(&mut engine, 1);
    assert!(groups.leaves().is_empty());
    assert_eq!(groups.removed().len(), 1);
}

#[test]
fn adopted_shard_finishes_but_next_step_requires_resubmission() {
    let sim = Sim::new("", None);
    sim.declaration("version = 1\n[steps.first]\nrun = 'first'\n[steps.next]\nrun = 'original-next'\nneeds = ['first']\n[gates]\ndefault = ['next']\n");
    let mut engine = sim.open();
    let id = engine
        .submit_gate(sim.gate(airspace_proto::Guard::Off))
        .unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns()[0].command, "first");
    drop(engine);

    sim.declaration(
        "version = 1\n[steps.current]\nrun = 'changed'\n[gates]\ndefault = ['current']\n",
    );
    let mut engine = sim.open();
    let events = engine.attach(id, None).unwrap();
    sim.finish(1000, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 1);
    assert_eq!(outcome(&events), (Outcome::ResourceInterrupted, 71));
    assert!(
        sim.rows("ledger.jsonl")
            .iter()
            .any(|row| row["rec"]["result"].to_string().contains("resubmit"))
    );
}

#[test]
fn lost_shard_is_never_relaunched_from_disk() {
    for rerunnable in [false, true] {
        let sim = Sim::new("", None);
        sim.declaration(&format!("version = 1\n[steps.unit]\nrun = 'unit'\nrerunnable = {rerunnable}\n[gates]\ndefault = ['unit']\n"));
        let mut engine = sim.open();
        let id = engine
            .submit_gate(sim.gate(airspace_proto::Guard::Off))
            .unwrap();
        sim.tick(&mut engine, 1);
        drop(engine);
        sim.host.set_start_token(1000, None);
        let mut engine = sim.open();
        let events = engine.attach(id, None).unwrap();
        sim.tick(&mut engine, 1);
        assert_eq!(
            sim.spawner.signals(),
            [] as [(u32, airspace_host::Signal); 0]
        );
        assert_eq!(sim.spawner.spawns().len(), 1);
        assert_eq!(outcome(&events), (Outcome::ResourceInterrupted, 71));
    }
}

#[test]
fn the_rerun_of_a_lost_shard_survives_a_restart() {
    let sim = Sim::new("", None);
    sim.declaration(
        "version = 1\n[steps.unit]\nrun = 'unit'\nrerunnable = true\n[gates]\ndefault = ['unit']\n",
    );
    let mut engine = sim.open();
    let id = engine
        .submit_gate(sim.gate(airspace_proto::Guard::Off))
        .unwrap();
    sim.tick(&mut engine, 1);
    sim.host.set_start_token(1000, None);
    sim.tick(&mut engine, 100);
    sim.tick(&mut engine, 100);
    assert_eq!(sim.spawner.spawns().len(), 2);
    drop(engine);

    let mut engine = sim.open();
    let events = engine.attach(id, None).unwrap();
    sim.finish(sim.spawner.spawns()[1].pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
}

#[test]
fn restart_waits_for_running_setup_before_tearing_down_its_instance() {
    let sim = Sim::new("", None);
    sim.declaration("version = 1\n[resources.db]\nsetup = 'make {name}'\nteardown = 'drop {name}'\n[steps.unit]\nrun = 'unit'\nuses = ['db']\n[gates]\ndefault = ['unit']\n");
    let mut engine = sim.open();
    let id = engine
        .submit_gate(sim.gate(airspace_proto::Guard::Off))
        .unwrap();
    sim.tick(&mut engine, 1);
    let setup = &sim.spawner.spawns()[0];
    let name = setup.command.strip_prefix("make ").unwrap();
    drop(engine);

    let mut engine = sim.open();
    let events = engine.attach(id, None).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 1);
    assert_eq!(engine.queue().len(), 0);
    assert_eq!(outcome(&events), (Outcome::ResourceInterrupted, 71));
    sim.finish(setup.pid, 0);
    sim.tick(&mut engine, 1);
    let spawns = sim.spawner.spawns();
    assert_eq!(spawns.len(), 2);
    assert_eq!(spawns[1].command, format!("drop {name}"));
    sim.finish(spawns[1].pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 2);
}
