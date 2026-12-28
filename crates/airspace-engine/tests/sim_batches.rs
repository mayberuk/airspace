mod sim_support;

use std::fs;
use std::sync::Arc;

use airspace_engine::{Engine, EngineDeps};
use airspace_host::fake::FakeHost;
use airspace_model::{
    CpuList, HostFacts, HostSnapshot, MachineConfig, PressureSample, RequestId, ThreadRange,
};
use airspace_proto::{Guard, Outcome};
use airspace_store::RunManifest;
use sim_support::{EPOCH, GIB, KeptInputs, Sim, outcome};

/// An idle host of this size.
fn open(sim: &mut Sim, threads: u32, config: &str, inputs: &Arc<KeptInputs>) -> Engine {
    let facts = HostFacts {
        name: "sized".into(),
        threads,
        mem_total: 64 * GIB,
        l3_cpu0: CpuList::parse("0").unwrap(),
    };
    sim.host = Arc::new(FakeHost::new(
        facts.clone(),
        HostSnapshot {
            sampled_at: EPOCH.parse().unwrap(),
            cpu_busy: (0..threads).map(|cpu| (cpu, 0.0)).collect(),
            mem_available: 60 * GIB,
            mem_total: 64 * GIB,
            psi_cpu: PressureSample::default(),
            psi_memory: PressureSample::default(),
        },
    ));
    let config = MachineConfig::resolve_with_state_dir(Some(config), &facts, &sim.state).unwrap();
    let mut engine = Engine::open_with_inputs(
        EngineDeps {
            config,
            ..sim.deps()
        },
        inputs.clone(),
    )
    .unwrap();
    sim.tick(&mut engine, 1);
    engine
}

/// Thirty files at the 5 s default for a file never run: 150 s in all.
fn declare(sim: &Sim) -> Vec<String> {
    sim.declaration(
        "version = 1\n[steps.unit]\nrun = 'run {units}'\nunits = ['*.case']\nthreads = '1..8'\n\
         [gates]\ndefault = ['unit']\n",
    );
    let files: Vec<String> = (0..30).map(|index| format!("u{index:02}.case")).collect();
    for file in &files {
        fs::write(sim.repo.join(file), "").unwrap();
    }
    files
}

fn planned_threads(sim: &Sim, id: &RequestId) -> Vec<ThreadRange> {
    let manifest = RunManifest::read(&sim.state, id).unwrap().unwrap();
    manifest.shards.iter().map(|shard| shard.threads).collect()
}

fn up_to(most: &[u32]) -> Vec<ThreadRange> {
    most.iter()
        .map(|&max| ThreadRange { min: 1, max })
        .collect()
}

/// Ticks and passes every started batch until none is left, then checks that the batches started
/// cover each file once.
fn run_to_the_end(
    sim: &Sim,
    engine: &mut Engine,
    id: &RequestId,
    files: &[String],
    batches: usize,
) {
    let events = engine.attach(id.clone(), None).unwrap();
    for _ in 0..=batches {
        sim.tick(engine, 100);
        for pid in sim.spawner.running() {
            sim.finish(pid, 0);
        }
    }
    sim.tick(engine, 100);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
    let spawns = sim.spawner.spawns();
    assert_eq!(spawns.len(), batches);
    let mut ran: Vec<&str> = spawns
        .iter()
        .flat_map(|spawn| spawn.command.split(' ').skip(1))
        .map(|unit| unit.trim_matches('\''))
        .collect();
    ran.sort_unstable();
    assert_eq!(ran, files);
}

#[test]
fn a_gate_is_split_and_given_threads_by_the_size_of_the_machine() {
    // The profile keeps one thread in sixteen back, at least one.
    for (threads, most) in [
        // 3 usable: three batches of 50 s.
        (4, vec![1; 3]),
        // 7 usable: seven batches, the first two of 25 s and the rest of 20 s.
        (8, vec![2, 2, 1, 1, 1, 1, 1]),
        // 30 usable: the 10 s floor, fifteen batches.
        (32, vec![2; 15]),
        // 120 usable: still fifteen, each with a fifteenth of the threads.
        (128, vec![8; 15]),
    ] {
        let mut sim = Sim::new("", None);
        let files = declare(&sim);
        let mut engine = open(&mut sim, threads, "", &Arc::default());

        let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();

        assert_eq!(planned_threads(&sim, &id), up_to(&most), "{threads}");
        run_to_the_end(&sim, &mut engine, &id, &files, most.len());
    }
}

#[test]
fn a_gate_is_split_for_what_the_active_profile_allows() {
    let mut sim = Sim::new("", None);
    declare(&sim);
    let config = "[profile]\ndefault = 'night'\n[profiles.night]\nmax_threads = 2\n";
    let mut engine = open(&mut sim, 32, config, &Arc::default());

    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();

    assert_eq!(planned_threads(&sim, &id), up_to(&[1; 3]));
}

#[test]
fn a_restart_keeps_the_batches_a_gate_was_stored_with() {
    let mut sim = Sim::new("", None);
    let files = declare(&sim);
    let inputs = Arc::default();
    let mut engine = open(&mut sim, 4, "", &inputs);
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    drop(engine);

    // A new plan on this machine would have fifteen batches.
    let mut engine = open(&mut sim, 128, "", &inputs);

    assert_eq!(planned_threads(&sim, &id), up_to(&[1; 3]));
    run_to_the_end(&sim, &mut engine, &id, &files, 3);
}
