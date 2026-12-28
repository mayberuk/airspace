mod sim_support;

use std::sync::Arc;

use airspace_engine::{Engine, EngineDeps};
use airspace_host::fake::FakeHost;
use airspace_host::{CgroupSupport, Controllers, MemoryLimits};
use airspace_model::{CpuList, HostFacts, HostSnapshot, MachineConfig, PressureSample};
use airspace_proto::{Guard, Outcome};
use sim_support::{EPOCH, GIB, Sim, outcome};

const ONE_STEP: &str = "version = 1\n[steps.unit]\nrun = 'unit'\n[gates]\ndefault = ['unit']\n";

/// An idle host of this size, with `available` memory left.
fn open(sim: &mut Sim, threads: u32, mem_total: u64, available: u64, config: &str) -> Engine {
    let facts = HostFacts {
        name: "small".into(),
        threads,
        mem_total,
        l3_cpu0: CpuList::parse("0").unwrap(),
    };
    sim.host = Arc::new(FakeHost::new(
        facts.clone(),
        HostSnapshot {
            sampled_at: EPOCH.parse().unwrap(),
            cpu_busy: (0..threads).map(|cpu| (cpu, 0.0)).collect(),
            mem_available: available,
            mem_total,
            psi_cpu: PressureSample::default(),
            psi_memory: PressureSample::default(),
        },
    ));
    let config = MachineConfig::resolve_with_state_dir(Some(config), &facts, &sim.state).unwrap();
    let mut engine = Engine::open(EngineDeps {
        config,
        ..sim.deps()
    })
    .unwrap();
    sim.tick(&mut engine, 1);
    engine
}

/// Runs an `aspc run` with its default thread range, then a one-step gate, each to the end.
fn run_then_gate(sim: &Sim, engine: &mut Engine, threads: u32) {
    let (_, events) = sim.submit_run(engine, 1, threads.min(8));
    sim.tick(engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 1, "the run starts");
    sim.finish(1000, 0);
    sim.tick(engine, 100);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));

    sim.declaration(ONE_STEP);
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let events = engine.attach(id, None).unwrap();
    sim.tick(engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 2, "the gate's step starts");
    sim.finish(1001, 0);
    sim.tick(engine, 100);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
}

#[test]
fn one_and_two_cpu_hosts_run_a_job_and_a_gate() {
    for threads in [1, 2] {
        let mut sim = Sim::new("", None);
        let mut engine = open(&mut sim, threads, 16 * GIB, 12 * GIB, "");
        run_then_gate(&sim, &mut engine, threads);
    }
}

#[test]
fn a_one_cpu_host_runs_at_most_four_idle_jobs_at_once() {
    let mut sim = Sim::new("", None);
    let mut engine = open(&mut sim, 1, 16 * GIB, 12 * GIB, "");
    let _events: Vec<_> = (0..5)
        .map(|_| sim.submit_run(&mut engine, 1, 1).1)
        .collect();
    // Each job's charge has to fade before the next one fits, which takes 6 s.
    for _ in 0..40 {
        sim.tick(&mut engine, 1_000);
        assert!(sim.spawner.running().len() <= 4);
    }
    assert_eq!(sim.spawner.running().len(), 4);
    let queue = engine.queue();
    assert_eq!(queue.len(), 1);
    assert_eq!(
        (queue[0].reason.as_str(), queue[0].detail.as_str()),
        ("cpu", "4 jobs is the most at once here")
    );
}

#[test]
fn a_4_gib_host_admits_jobs_of_unknown_size() {
    let mut sim = Sim::new("", None);
    // Room for a 512 MiB estimate above a 512 MiB cushion, and not for 1 GiB above 2 GiB.
    let mut engine = open(
        &mut sim,
        4,
        4 * GIB,
        GIB + GIB / 4,
        "[memory]\nmode = 'enforce'\n",
    );
    run_then_gate(&sim, &mut engine, 4);
}

#[test]
fn an_unsized_job_on_a_4_gib_host_is_capped_at_60_percent_of_ram() {
    let mut sim = Sim::new(
        "",
        Some(CgroupSupport {
            controllers: Controllers {
                cpu: true,
                memory: true,
                pids: true,
            },
            can_create_child: true,
        }),
    );
    let mut engine = open(&mut sim, 4, 4 * GIB, 3 * GIB, "");
    sim.submit_run(&mut engine, 1, 4);
    sim.tick(&mut engine, 1);
    let limits: Vec<_> = sim
        .groups
        .as_ref()
        .unwrap()
        .leaves()
        .into_values()
        .map(|leaf| leaf.memory)
        .collect();
    assert_eq!(
        limits,
        [Some(MemoryLimits {
            max_bytes: 2_576_980_377,
            swap_max_bytes: 8 * GIB,
        })]
    );
}
