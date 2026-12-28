mod sim_support;

use std::fs;
use std::sync::Arc;

use airspace_engine::{Engine, EngineDeps};
use airspace_host::fake::FakeHost;
use airspace_host::{CgroupSupport, CgroupUsage, Controllers};
use airspace_model::{HostFacts, HostSnapshot, MachineConfig, RequestId};
use airspace_proto::{EnforcementState, Guard};
use airspace_store::RunManifest;
use sim_support::{GIB, Sim};

fn open(enforced: bool, window: &str) -> (Sim, Engine) {
    let support = enforced.then_some(CgroupSupport {
        controllers: Controllers {
            cpu: true,
            memory: true,
            pids: true,
        },
        can_create_child: true,
    });
    let mut sim = Sim::new("", support);
    let facts = HostFacts {
        threads: 32,
        mem_total: 64 * GIB,
        ..Sim::facts()
    };
    sim.host = Arc::new(FakeHost::new(facts.clone(), snapshot(0)));
    let text = format!(
        "[cpu]\nwindow = '{window}'\nstart_charge = '0s'\nheadroom_threads = 2\n\
         [gate]\nmax_shards = 200\n[profiles.desk]\ncpu = 30\n[sampler]\nhistory_interval = '1s'\n"
    );
    let mut config =
        MachineConfig::resolve_with_state_dir(Some(&text), &facts, &sim.state).unwrap();
    config.queue.starts_per_sample = u32::MAX;
    config.memory.mode = airspace_model::MemoryMode::Shadow;
    config.enforcement.conflicts.clear();
    let engine = Engine::open(EngineDeps {
        config,
        ..sim.deps()
    })
    .unwrap();
    (sim, engine)
}

fn snapshot(busy: u32) -> HostSnapshot {
    let mut snapshot = Sim::snapshot(0, 60 * GIB);
    snapshot.mem_total = 64 * GIB;
    snapshot.cpu_busy = (0..32).map(|cpu| (cpu, f64::from(cpu < busy))).collect();
    snapshot
}

fn submit_gate(sim: &Sim, engine: &mut Engine, batches: usize) -> RequestId {
    sim.declaration(&format!(
        "version = 1\n[steps.unit]\nrun = 'test {{units}}'\nunits = ['unit-{batches}-*.case']\n\
         threads = 1\nshards = {batches}\n[gates]\ndefault = ['unit']\n"
    ));
    for index in 0..batches {
        fs::write(sim.repo.join(format!("unit-{batches}-{index:03}.case")), "").unwrap();
    }
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let manifest = RunManifest::read(&sim.state, &id).unwrap().unwrap();
    assert_eq!(manifest.shards.len(), batches);
    assert!(manifest.shards.iter().all(|batch| batch.units.len() == 1));
    id
}

fn running(engine: &Engine, id: &RequestId) -> Vec<(u32, u32)> {
    let mut jobs: Vec<_> = engine
        .status()
        .running
        .into_iter()
        .filter(|job| job.id == id.as_str())
        .map(|job| (job.shard.unwrap(), job.threads))
        .collect();
    jobs.sort_unstable();
    jobs
}

fn script_saturated_batches(sim: &Sim, from: usize) {
    let groups = sim.groups.as_ref().unwrap();
    for spawn in &sim.spawner.spawns()[from..] {
        let leaf = groups
            .leaf_of(spawn.cgroup_procs.as_ref().unwrap())
            .unwrap();
        groups.script_usage(
            &leaf,
            (1..=40).map(|second| CgroupUsage {
                cpu_usage_usec: second * 1_000_000,
                ..CgroupUsage::default()
            }),
        );
    }
}

#[test]
fn a_second_gate_starts_at_capacity_then_the_two_share_the_threads() {
    let (sim, mut engine) = open(true, "1s");
    sim.tick(&mut engine, 1_000);
    assert_eq!(engine.status().enforcement.state, EnforcementState::Cgroup);
    let first = submit_gate(&sim, &mut engine, 200);
    let _first_events = engine.attach(first.clone(), None).unwrap();

    sim.tick(&mut engine, 1_000);
    let first_wave: Vec<_> = (1..=30).map(|n| (n, 1)).collect();
    assert_eq!(running(&engine, &first), first_wave);
    assert_eq!(engine.queue().len(), 170);
    script_saturated_batches(&sim, 0);

    sim.host.set_snapshot(snapshot(30));
    sim.tick(&mut engine, 1_000);
    let second = submit_gate(&sim, &mut engine, 20);
    let _second_events = engine.attach(second.clone(), None).unwrap();
    sim.tick(&mut engine, 1_000);
    assert_eq!(running(&engine, &second), [(1, 1)]);
    assert_eq!(running(&engine, &first), first_wave);
    assert_eq!(sim.spawner.spawns().len(), 31);
    script_saturated_batches(&sim, 30);

    for spawn in &sim.spawner.spawns()[..16] {
        sim.finish(spawn.pid, 0);
    }
    sim.host.set_snapshot(snapshot(15));
    sim.tick(&mut engine, 1_000);
    script_saturated_batches(&sim, 31);
    sim.host.set_snapshot(snapshot(30));
    for _ in 0..29 {
        sim.tick(&mut engine, 1_000);
    }

    let rows = sim.rows("utilisation.jsonl");
    let last = rows.last().unwrap();
    assert_eq!(last["jobs_used_avg"].as_f64(), Some(30.0));
    assert_eq!(last["jobs_unseen_avg"].as_f64(), Some(0.0));
    let (first_used, second_used) = (
        running(&engine, &first).len(),
        running(&engine, &second).len(),
    );
    assert!(
        first_used.abs_diff(second_used) <= 2,
        "{first_used} vs {second_used}"
    );
    let queue = engine.queue();
    let waiting = |id: &RequestId| queue.iter().filter(|job| job.id == id.as_str()).count();
    assert_eq!((waiting(&first), waiting(&second)), (169, 5));
    assert_eq!(sim.groups.as_ref().unwrap().kills(), Vec::<String>::new());
}

#[test]
fn after_the_age_limit_an_eight_thread_job_has_first_claim_on_released_threads() {
    let (sim, mut engine) = open(false, "1ms");
    sim.tick(&mut engine, 1);
    let first = submit_gate(&sim, &mut engine, 30);
    let _first_events = engine.attach(first.clone(), None).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(running(&engine, &first).len(), 30);

    sim.host.set_snapshot(snapshot(30));
    let (wide, _wide_events) = sim.submit_run(&mut engine, 8, 8);
    sim.tick(&mut engine, 600_000);
    let (small, _small_events) = sim.submit_run(&mut engine, 1, 1);
    for spawn in &sim.spawner.spawns()[..7] {
        sim.finish(spawn.pid, 0);
    }
    sim.host.set_snapshot(snapshot(23));
    sim.tick(&mut engine, 1);
    let queued = engine.queue();
    assert_eq!(
        queued
            .iter()
            .map(|job| (job.id.as_str(), job.reason.as_str()))
            .collect::<Vec<_>>(),
        [(wide.as_str(), "cpu"), (small.as_str(), "age_limit")]
    );
    assert_eq!(queued[1].need.holder.as_deref(), Some(wide.as_str()));
    assert_eq!(sim.spawner.spawns().len(), 30);

    sim.finish(sim.spawner.spawns()[7].pid, 0);
    sim.host.set_snapshot(snapshot(22));
    sim.tick(&mut engine, 1);
    let status = engine.status();
    assert_eq!(
        status
            .running
            .iter()
            .filter(|job| job.id != first.as_str())
            .map(|job| (job.id.as_str(), job.threads))
            .collect::<Vec<_>>(),
        [(wide.as_str(), 8)]
    );
    assert_eq!(
        status
            .queued
            .iter()
            .map(|job| (job.id.as_str(), job.reason.as_str()))
            .collect::<Vec<_>>(),
        [(small.as_str(), "cpu")]
    );
}
