mod sim_support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use airspace_engine::EngineDeps;
use airspace_host::fake::FakeHost;
use airspace_host::{
    CpuTimes, ExitRecord, HostError, HostProbe, MemInfo, Pressure, SessionUsage, Signal, StartToken,
};
use airspace_model::{HostFacts, PressureLine};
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
fn memory_admission_in_enforce_uses_host_room_above_the_gaming_total() {
    let sim = Sim::new(
        "memory.mode='enforce'\nmemory.unknown_estimate='5GiB'",
        None,
    );
    let mut engine = sim.open();
    sim_support::control(
        &mut engine,
        airspace_proto::Request::ProfileUse {
            name: "gaming".into(),
            for_ms: None,
            until: None,
        },
    );
    sim.host.set_snapshot(Sim::snapshot(0, 5 * GIB));
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 250);
    assert_eq!(engine.queue()[0].reason, "memory");
    sim.host.set_snapshot(Sim::snapshot(0, 16 * GIB));
    sim.tick(&mut engine, 250);
    assert_eq!(sim.spawner.running(), [1000]);
}

#[test]
fn memory_admission_counts_a_minute_of_waiting_as_one_start() {
    let sim = Sim::new("memory.desktop_cushion='2GiB'", None).with_machine_defaults();
    let mut engine = sim.open();
    sim.host.set_snapshot(Sim::snapshot(0, GIB));
    sim.start_beside(&mut engine);
    sim.submit_run(&mut engine, 1, 1);
    for _ in 0..240 {
        sim.tick(&mut engine, 250);
    }
    assert_eq!(engine.queue()[0].reason, "memory");
    let history = engine.history_source().read(1, None).unwrap();
    assert_eq!(history.memory_rule.as_deref(), Some("hold"));
    assert_eq!(history.memory.waited_starts, 1);
    assert_eq!(
        sim.rows("decisions.jsonl")
            .iter()
            .filter(|row| row["would"] == "wait")
            .count(),
        1
    );
}

#[test]
fn memory_admission_stops_backfill_after_the_age_limit() {
    for max_jobs in [2, 8] {
        let sim = Sim::new(
            &format!(
                "memory.min_runs_for_tail=1\nmemory.unknown_estimate='6GiB'\n\
                 memory.desktop_cushion='2GiB'\nqueue.backfill_age_limit='500ms'\n\
                 cpu.max_jobs={max_jobs}"
            ),
            None,
        )
        .with_machine_defaults();
        let mut engine = sim.open();
        let seed = sim.start_beside(&mut engine);
        sim.finish(seed, 0);
        sim.tick(&mut engine, 250);
        sim.host.set_snapshot(Sim::snapshot(0, 4 * GIB));
        let running = sim.start_beside(&mut engine);
        let mut large = sim.run(1, 1, false, true);
        let airspace_proto::Request::SubmitRun { argv, .. } = &mut large else {
            unreachable!()
        };
        *argv = vec!["true".into()];
        let older = engine.submit_run(large, sim.stdio()).unwrap();
        let _events = engine.attach(older.clone(), None).unwrap();
        sim.tick(&mut engine, 250);
        assert_eq!(engine.queue()[0].reason, "memory");
        let early = sim.start_beside(&mut engine);
        sim.finish(early, 0);
        let (later, _) = sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, 250);
        assert_eq!(sim.spawner.running(), [running]);
        assert_eq!(
            engine
                .queue()
                .iter()
                .map(|entry| (entry.id.as_str(), entry.reason.as_str()))
                .collect::<Vec<_>>(),
            [(older.as_str(), "memory"), (later.as_str(), "age_limit")]
        );
        sim.finish(running, 0);
        sim.tick(&mut engine, 250);
        assert_eq!(engine.status().running[0].id, older.as_str());
    }
}

#[test]
fn default_holds_a_second_start_until_memory_returns() {
    let sim = Sim::new(
        "memory.desktop_cushion='2GiB'\nmemory.unknown_estimate='3GiB'",
        None,
    )
    .with_machine_defaults();
    let mut engine = sim.open();
    sim.host.set_snapshot(Sim::snapshot(0, GIB));
    sim.submit_run(&mut engine, 1, 1);
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 250);
    assert_eq!(sim.spawner.running(), [1000]);
    for _ in 0..9 {
        sim.tick(&mut engine, 250);
    }
    let status = engine.status();
    assert_eq!(status.facts.memory_rule.as_deref(), Some("hold"));
    assert_eq!(
        engine
            .history_source()
            .read(1, None)
            .unwrap()
            .memory_rule
            .as_deref(),
        Some("hold")
    );
    assert_eq!(status.memory_model, airspace_proto::MemoryMode::Shadow);
    assert_eq!(status.queued.len(), 1);
    let wait = &status.queued[0];
    assert_eq!(wait.reason, "memory");
    assert_eq!(
        wait.detail,
        "memory: needs 3 GiB, 0 B free after the 2 GiB kept"
    );
    let rows = sim.rows("decisions.jsonl");
    let row = rows.last().unwrap();
    assert_eq!(row["enforced"], true);
    assert_eq!(row["would"], "wait");
    assert_eq!(row["detail"], wait.detail);
    assert_eq!(sim.spawner.running(), [1000]);
    sim.host.set_snapshot(Sim::snapshot(0, 5 * GIB));
    sim.tick(&mut engine, 250);
    assert_eq!(sim.spawner.running(), [1000, 1001]);
    assert_eq!(sim.spawner.signals(), []);
}

#[test]
fn a_lower_profile_reports_the_excess_and_only_holds_starts() {
    let sim = Sim::new("", None).with_machine_defaults();
    let mut engine = sim.open();
    let pid = sim.start_beside(&mut engine);
    sim.host.set_session_usage(
        pid,
        SessionUsage {
            processes: 1,
            rss_bytes: 5 * GIB,
            cpu_usec: 0,
        },
    );
    sim_support::control(
        &mut engine,
        airspace_proto::Request::ProfileUse {
            name: "gaming".into(),
            for_ms: None,
            until: None,
        },
    );
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 250);
    assert_eq!(sim.spawner.running(), [pid]);
    let status = engine.status();
    assert_eq!(status.queued.len(), 1);
    assert_eq!(status.queued[0].reason, "memory");
    assert_eq!(
        status.queued[0].detail,
        "the gaming profile allows 4 GiB, 5 GiB in use, 1 GiB over"
    );
    for _ in 0..8 {
        sim.tick(&mut engine, 250);
    }
    assert_eq!(sim.spawner.running(), [pid, 1001]);
    assert_eq!(sim.spawner.signals(), []);
}

#[test]
fn default_pauses_starts_under_urgent_pressure_without_stopping_the_victim() {
    let sim = Sim::new("pressure.window='100ms'\npressure.resume_windows=1", None)
        .with_machine_defaults();
    let mut engine = sim.open();
    let pid = sim.start_beside(&mut engine);
    for _ in 0..23 {
        stalled(&sim, &mut engine, 0, 0);
    }
    sim.submit_run(&mut engine, 1, 1);
    stalled(&sim, &mut engine, 3000, 3000);
    assert_eq!(engine.status().pressure, PressureState::Paused);
    assert_eq!(engine.queue()[0].reason, "pressure");
    assert_eq!(sim.spawner.running(), [pid]);
    stalled(&sim, &mut engine, 3000, 3000);
    assert_eq!(sim.spawner.running(), [pid, 1001]);
    assert_eq!(sim.spawner.signals(), []);
    assert!(
        sim.rows("decisions.jsonl")
            .iter()
            .all(|row| row["kind"] != "stop")
    );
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
            launch_error: None,
            not_launched: false,
            output_lost: false,
        }
    ));
    sim.host.set_start_token(1000, None);
    stalled(&sim, &mut engine, 100_000, 0);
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

fn stalled(sim: &Sim, engine: &mut airspace_engine::Engine, some_us: u64, full_us: u64) {
    let mut snapshot = Sim::snapshot(0, 8 * GIB);
    snapshot.psi_memory.some = Some(PressureLine {
        avg10: 0.0,
        total_us: some_us,
    });
    snapshot.psi_memory.full = Some(PressureLine {
        avg10: 0.0,
        total_us: full_us,
    });
    sim.host.set_snapshot(snapshot);
    sim.tick(engine, 100);
}

#[test]
fn a_full_stall_under_one_percent_reopens_admission_with_one_probe_start() {
    let sim = Sim::new(&machine("enforce"), None);
    let mut engine = sim.open();
    stalled(&sim, &mut engine, 0, 0);
    stalled(&sim, &mut engine, 7_000, 0);
    assert_eq!(engine.status().pressure, PressureState::Paused);
    sim.submit_run(&mut engine, 1, 1);
    sim.submit_run(&mut engine, 1, 1);
    assert_eq!(sim.spawner.spawns().len(), 0);
    stalled(&sim, &mut engine, 8_000, 500);
    assert_eq!(engine.status().pressure, PressureState::Open);
    assert_eq!(sim.spawner.spawns().len(), 1);
}

/// The fake host with a memory pressure file that can be made unreadable.
struct Unreadable {
    host: Arc<FakeHost>,
    broken: AtomicBool,
}

impl HostProbe for Unreadable {
    fn facts(&self) -> Result<HostFacts, HostError> {
        self.host.facts()
    }
    fn cpu_times(&self) -> Result<BTreeMap<u32, CpuTimes>, HostError> {
        self.host.cpu_times()
    }
    fn meminfo(&self) -> Result<MemInfo, HostError> {
        self.host.meminfo()
    }
    fn pressure(&self) -> Result<Pressure, HostError> {
        if self.broken.load(Ordering::SeqCst) {
            return Err(HostError::InvalidRequest("pressure is unreadable".into()));
        }
        self.host.pressure()
    }
    fn start_token(&self, pid: u32) -> Result<Option<StartToken>, HostError> {
        self.host.start_token(pid)
    }
    fn boot_id(&self) -> Result<String, HostError> {
        self.host.boot_id()
    }
    fn session_usage(&self, sid: u32) -> Result<SessionUsage, HostError> {
        self.host.session_usage(sid)
    }
}

#[test]
fn an_unreadable_pressure_file_keeps_ticking_and_restarts_the_calm_count() {
    let sim = Sim::new(&machine("enforce"), None);
    let host = Arc::new(Unreadable {
        host: sim.host.clone(),
        broken: AtomicBool::new(false),
    });
    let mut engine = airspace_engine::Engine::open(EngineDeps {
        host: host.clone(),
        ..sim.deps()
    })
    .unwrap();
    stalled(&sim, &mut engine, 0, 0);
    stalled(&sim, &mut engine, 7_000, 0);
    assert_eq!(engine.status().pressure, PressureState::Paused);
    host.broken.store(true, Ordering::SeqCst);
    stalled(&sim, &mut engine, 7_000, 0);
    assert_eq!(engine.status().pressure, PressureState::Paused);
    host.broken.store(false, Ordering::SeqCst);
    stalled(&sim, &mut engine, 7_000, 0);
    assert_eq!(engine.status().pressure, PressureState::Paused);
    stalled(&sim, &mut engine, 7_000, 0);
    assert_eq!(engine.status().pressure, PressureState::Open);
}
