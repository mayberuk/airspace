mod sim_support;

use airspace_host::{ExitRecord, SessionUsage, Signal, StartToken};
use airspace_model::PressureLine;
use airspace_proto::{Outcome, PressureState};
use sim_support::{GIB, Sim, outcome};

fn machine(mode: &str) -> String {
    format!(
        "[memory]\nmode = '{mode}'\n[pressure]\nwindow = '100ms'\nstop_windows = 2\nresume_windows = 1\n[stop]\ngrace = '10ms'\n"
    )
}

fn pressure(sim: &Sim, engine: &mut airspace_engine::Engine, total_us: u64, ms: u64) {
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
    sim.tick(engine, ms);
}

#[test]
fn shadow_records_memory_wait_pause_and_stop_but_starts_and_never_signals() {
    let sim = Sim::new(&machine("shadow"), None);
    let mut engine = sim.open();
    pressure(&sim, &mut engine, 0, 1);
    let (a, _) = sim.submit_run(&mut engine, 1, 1);
    pressure(&sim, &mut engine, 50_000, 100);
    let (b, _) = sim.submit_run(&mut engine, 1, 1);
    pressure(&sim, &mut engine, 100_000, 100);
    pressure(&sim, &mut engine, 150_000, 100);
    pressure(&sim, &mut engine, 200_000, 100);
    assert_eq!(
        engine
            .status()
            .running
            .iter()
            .map(|job| job.id.as_str())
            .collect::<Vec<_>>(),
        [a.as_str(), b.as_str()]
    );
    assert_eq!(
        sim.spawner.signals(),
        [] as [(u32, airspace_host::Signal); 0]
    );
    let decisions = sim.rows("decisions.jsonl");
    assert!(decisions.iter().all(|row| row["enforced"] == false));
    for (kind, would) in [("admit", "wait"), ("pause", "pause"), ("stop", "stop")] {
        assert!(
            decisions
                .iter()
                .any(|row| row["kind"] == kind && row["would"] == would),
            "{kind}: {decisions:?}"
        );
    }
}

#[test]
fn enforce_stops_cheapest_owned_job_then_kills_after_grace() {
    let sim = Sim::new(&machine("enforce"), None);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    let (older, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 2_001);
    sim.tick(&mut engine, 1);
    engine
        .submit_run(sim.run(1, 1, false, false), sim.stdio())
        .unwrap();
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 2_001);
    sim.tick(&mut engine, 1);
    let (cheaper, events) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    sync_external_session(&sim);
    pressure(&sim, &mut engine, 0, 100);
    pressure(&sim, &mut engine, 50_000, 100);
    pressure(&sim, &mut engine, 100_000, 100);
    assert_eq!(engine.status().pressure, PressureState::Stopping);
    assert_eq!(sim.spawner.signals(), [(1002, Signal::TERM)]);
    pressure(&sim, &mut engine, 104_500, 9);
    assert_eq!(sim.spawner.signals(), [(1002, Signal::TERM)]);
    pressure(&sim, &mut engine, 105_000, 1);
    assert_eq!(
        sim.spawner.signals(),
        [(1002, Signal::TERM), (1002, Signal::KILL)]
    );
    sim.finish(1002, 137);
    pressure(&sim, &mut engine, 105_500, 1);
    assert_eq!(outcome(&events), (Outcome::Preempted, 76));
    assert_eq!(sim.spawner.spawns().len(), 3);
    assert!(
        engine
            .status()
            .running
            .iter()
            .any(|job| job.id == older.as_str())
    );
    assert!(
        !engine
            .status()
            .running
            .iter()
            .any(|job| job.id == cheaper.as_str())
    );
}

fn sync_external_session(sim: &Sim) {
    sim.host.set_start_token(
        9000,
        Some(StartToken {
            boot_id: "fake-boot".into(),
            starttime: 99,
        }),
    );
    sim.host.set_session_usage(
        9000,
        SessionUsage {
            processes: 1,
            rss_bytes: 8 * GIB,
            cpu_usec: 0,
        },
    );
}

#[test]
fn reused_session_is_never_signalled() {
    let sim = Sim::new(&machine("enforce"), None);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    let (id, events) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    sim.host.set_start_token(
        1000,
        Some(StartToken {
            boot_id: "fake-boot".into(),
            starttime: 999,
        }),
    );
    engine.cancel(id).unwrap();
    assert_eq!(
        sim.spawner.signals(),
        [] as [(u32, airspace_host::Signal); 0]
    );
    sim.host.set_start_token(
        1000,
        Some(StartToken {
            boot_id: "different-boot".into(),
            starttime: 1000,
        }),
    );
    engine.tick().unwrap();
    assert_eq!(
        sim.spawner.signals(),
        [] as [(u32, airspace_host::Signal); 0]
    );
    assert_eq!(outcome(&events), (Outcome::Cancelled, 130));
}

#[test]
fn a_job_whose_group_is_missing_is_still_sampled_and_stopped_under_pressure() {
    use airspace_host::{CgroupSupport, CgroupUsage, Controllers};

    let sim = Sim::new(
        &format!("{}\n[enforcement]\nconflicts = []\n", machine("enforce")),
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
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    let groups = sim.groups.as_ref().unwrap();
    let leaf = groups.leaves().into_keys().next().unwrap();
    let reading = CgroupUsage {
        memory_current: 32_768,
        anon: 32_768,
        ..Default::default()
    };
    groups.script_usage(&leaf, [reading]);
    pressure(&sim, &mut engine, 0, 100);
    groups.lose_leaf(&leaf);
    pressure(&sim, &mut engine, 50_000, 100);
    assert_eq!(engine.status().running[0].mem_current, 32_768);
    pressure(&sim, &mut engine, 100_000, 100);
    assert_eq!(groups.kills(), [] as [String; 0]);
    assert_eq!(sim.spawner.signals(), [(1000, Signal::TERM)]);
}

#[test]
fn cgroup_pressure_kills_one_rerunnable_shard_and_requeues_it() {
    use airspace_host::{CgroupSupport, CgroupUsage, Controllers};
    use airspace_proto::Guard;

    let sim = Sim::new(
        &format!("{}\n[enforcement]\nconflicts = []\n", machine("enforce")),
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
        "version = 1\n[steps.unit]\nrun = 'unit'\nrerunnable = true\n[gates]\ndefault = ['unit']\n",
    );
    let mut engine = sim.open();
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let events = engine.attach(id, None).unwrap();
    sim.tick(&mut engine, 1);
    let groups = sim.groups.as_ref().unwrap();
    let leaf = groups.leaves().into_keys().next().unwrap();
    groups.script_usage(
        &leaf,
        [CgroupUsage {
            memory_current: 32_768,
            anon: 32_768,
            ..Default::default()
        }],
    );
    pressure(&sim, &mut engine, 0, 100);
    pressure(&sim, &mut engine, 50_000, 100);
    pressure(&sim, &mut engine, 100_000, 100);
    assert_eq!(groups.kills().as_slice(), std::slice::from_ref(&leaf));
    assert_eq!(
        sim.spawner.signals(),
        [] as [(u32, airspace_host::Signal); 0]
    );
    // The shim outlives its command's group and records the signal that ended the command.
    assert!(sim.spawner.finish(
        1000,
        ExitRecord {
            exit_code: None,
            signal: Some(Signal::KILL.as_raw()),
            ended_at: sim_support::EPOCH.parse().unwrap(),
            max_rss_kib: 128,
            not_launched: false,
            output_lost: false,
        }
    ));
    sim.host.set_start_token(1000, None);
    sim.host.set_snapshot(Sim::snapshot(0, 16 * GIB));
    sim.tick(&mut engine, 100);
    sim.tick(&mut engine, 100);
    assert_eq!(groups.kills(), [leaf]);
    assert_eq!(
        sim.spawner
            .spawns()
            .iter()
            .map(|spawn| spawn.command.as_str())
            .collect::<Vec<_>>(),
        ["unit", "unit"]
    );
    // A restart replays a stopped step from its outcome alone, so only the ledger shows this record.
    let requeued: Vec<_> = sim
        .rows("ledger.jsonl")
        .into_iter()
        .filter(|row| row["rec"]["type"] == "job_requeued")
        .map(|row| row["rec"]["reason"].clone())
        .collect();
    assert_eq!(requeued, ["pressure"]);
    sim.finish(1001, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
}
