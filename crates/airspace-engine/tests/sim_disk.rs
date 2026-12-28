mod sim_support;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use airspace_engine::Engine;
use airspace_host::fake::FakeHost;
use airspace_host::{
    CpuTimes, HostError, HostProbe, MemInfo, Pressure, PsiLine, SessionUsage, StartToken,
};
use airspace_model::{HostFacts, MachineConfig};
use airspace_proto::Request;
use sim_support::{GIB, Sim};

struct Host {
    host: Arc<FakeHost>,
    disk: Mutex<Pressure>,
}

impl HostProbe for Host {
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
        Ok(*self.disk.lock().unwrap())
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

impl Host {
    fn read(&self, blocked: Option<u32>, full: Option<f64>) {
        let mut disk = self.disk.lock().unwrap();
        disk.blocked_tasks = blocked;
        disk.io.full = full.map(|avg10| PsiLine {
            avg10,
            avg60: 0.0,
            avg300: 0.0,
            total_us: 0,
        });
    }
}

fn open(config: &str) -> (Sim, Arc<Host>, Engine) {
    let (sim, host, deps) = fixture(config);
    (sim, host, Engine::open(deps).unwrap())
}

fn fixture(config: &str) -> (Sim, Arc<Host>, airspace_engine::EngineDeps) {
    let mut sim = Sim::new(config, None);
    let facts = HostFacts {
        threads: 32,
        ..Sim::facts()
    };
    let mut snapshot = Sim::snapshot(0, 16 * GIB);
    snapshot.cpu_busy = (0..32).map(|cpu| (cpu, 0.0)).collect();
    sim.host = Arc::new(FakeHost::new(facts.clone(), snapshot));
    let host = Arc::new(Host {
        host: sim.host.clone(),
        disk: Mutex::default(),
    });
    let mut deps = sim.deps();
    deps.host = host.clone();
    deps.config = MachineConfig::resolve_with_state_dir(Some(config), &facts, &sim.state).unwrap();
    deps.config.enforcement.conflicts.clear();
    (sim, host, deps)
}

#[test]
fn pace_limits_the_whole_sample_and_refills_on_the_next() {
    for (config, after_one, after_two) in [
        ("memory.mode='shadow'", 2, 4),
        ("memory.mode='shadow'\nqueue.starts_per_sample=3", 3, 5),
    ] {
        let (sim, _, mut engine) = open(config);
        for _ in 0..5 {
            sim.submit_run(&mut engine, 1, 1);
        }
        sim.tick(&mut engine, 250);
        assert_eq!(sim.spawner.running().len(), after_one);
        assert_eq!(engine.queue().len(), 5 - after_one);
        sim.tick(&mut engine, 250);
        assert_eq!(sim.spawner.running().len(), after_two);
        assert_eq!(engine.queue().len(), 5 - after_two);
    }
}

#[test]
fn command_ticks_share_the_start_limit_until_the_next_sample() {
    let (sim, _, mut engine) = open("memory.mode='shadow'");
    for _ in 0..5 {
        sim.submit_run(&mut engine, 1, 1);
    }
    sim.tick(&mut engine, 250);
    for ms in [0, 1, 100, 148] {
        sim.tick(&mut engine, ms);
        assert_eq!(sim.spawner.running().len(), 2);
        assert_eq!(engine.queue().len(), 3);
    }
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.running().len(), 4);
    assert_eq!(engine.queue().len(), 1);
}

#[test]
fn command_ticks_cannot_supply_a_second_blocked_sample() {
    let (sim, host, mut engine) = open("memory.mode='shadow'");
    host.read(Some(8), None);
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 250);
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.running().len(), 2);
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 248);
    assert!(
        !sim.rows("decisions.jsonl")
            .iter()
            .any(|row| row["kind"] == "disk")
    );
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.running().len(), 2);
    assert_eq!(
        engine.queue()[0].detail,
        "the disk is stalled: 8 blocked tasks"
    );
}

#[test]
fn blocked_tasks_hold_heavy_and_unknown_but_one_recorded_small_peak_is_light() {
    let (sim, host, mut engine) = open("memory.mode='shadow'\nsampler.history_interval='3001ms'");
    let seed = sim.start_beside(&mut engine);
    sim.finish(seed, 0);
    host.read(Some(8), None);
    sim.submit_run(&mut engine, 8, 8);
    sim.tick(&mut engine, 250);
    assert_eq!(sim.spawner.running(), [1001]);
    let mut unknown = sim.run(1, 1, false, true);
    let Request::SubmitRun { argv, .. } = &mut unknown else {
        unreachable!()
    };
    *argv = vec!["true".into()];
    engine.submit_run(unknown, sim.stdio()).unwrap();
    sim.submit_run(&mut engine, 8, 8);
    let (light, _events) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 250);
    assert_eq!(sim.spawner.running(), [1001, 1002]);
    assert!(
        engine
            .status()
            .running
            .iter()
            .any(|job| job.id == light.as_str())
    );
    let waits = engine.queue();
    assert_eq!(waits.len(), 2);
    for wait in waits {
        assert_eq!(wait.reason, "pressure");
        assert_eq!(wait.detail, "the disk is stalled: 8 blocked tasks");
    }
    host.read(Some(9), Some(14.0));
    sim.tick(&mut engine, 250);
    assert_eq!(
        engine.queue()[0].detail,
        "the disk is stalled: 9 blocked tasks, 14% of the time full"
    );
    host.read(Some(3), Some(7.99));
    for ms in [250, 1000, 999] {
        sim.tick(&mut engine, ms);
        assert_eq!(sim.spawner.running(), [1001, 1002]);
    }
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.running(), [1001, 1002, 1003, 1004]);
    assert_eq!(sim.spawner.signals(), []);
    let transitions: Vec<_> = sim
        .rows("decisions.jsonl")
        .into_iter()
        .filter(|row| row["kind"] == "disk")
        .map(|row| (row["would"].clone(), row["enforced"].clone()))
        .collect();
    assert_eq!(
        transitions,
        [
            (serde_json::json!("pause"), serde_json::json!(true)),
            (serde_json::json!("resume"), serde_json::json!(true))
        ]
    );
    let rows = sim.rows("utilisation.jsonl");
    assert_eq!(rows[0]["disk_trips"], 1);
    assert_eq!(rows[0]["disk_clears"], 1);
}

#[test]
fn memory_admission_does_not_count_disk_holds_as_memory_waits() {
    let (sim, host, mut engine) = open("memory.mode='shadow'");
    host.read(None, Some(10.0));
    sim.start_beside(&mut engine);
    let (waiting, _) = sim.submit_run(&mut engine, 1, 1);
    for _ in 0..10 {
        sim.tick(&mut engine, 250);
    }
    assert_eq!(
        engine.queue()[0].detail,
        "the disk is stalled: 10% of the time full"
    );
    let waits = sim.rows("waits.jsonl");
    assert_eq!(
        waits
            .iter()
            .filter(|row| row["id"] == waiting.as_str())
            .count(),
        1
    );
    let history = engine.history_source().read(1, None).unwrap();
    assert_eq!(history.memory.waited_starts, 0);
    assert_eq!(history.memory.shadow_waited_starts, Some(0));
    let rows = sim.rows("decisions.jsonl");
    assert_eq!(rows.iter().filter(|row| row["would"] == "wait").count(), 0);
    let trip = rows.iter().find(|row| row["kind"] == "disk").unwrap();
    assert_eq!(trip["memory_rule"], "shadow");
}

#[test]
fn full_pressure_paces_unknown_starts_even_after_exit_and_never_overlaps_them() {
    let (sim, host, mut engine) = open("");
    host.read(None, Some(10.0));
    for _ in 0..3 {
        sim.submit_run(&mut engine, 1, 1);
    }
    sim.tick(&mut engine, 250);
    assert_eq!(sim.spawner.running(), [1000]);
    assert_eq!(
        engine.queue()[0].detail,
        "the disk is stalled: 10% of the time full"
    );
    sim.finish_with_peak(1000, 0, 0);
    for _ in 0..9 {
        sim.tick(&mut engine, 1000);
    }
    sim.tick(&mut engine, 999);
    assert_eq!(sim.spawner.running(), [] as [u32; 0]);
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.running(), [1001]);
    for _ in 0..10 {
        sim.tick(&mut engine, 1000);
    }
    assert_eq!(sim.spawner.running(), [1001]);
    sim.finish(1001, 0);
    sim.tick(&mut engine, 250);
    assert_eq!(sim.spawner.running(), [1002]);
    assert_eq!(sim.spawner.signals(), []);
}

#[test]
fn stored_time_is_enough_for_light_work_but_a_large_peak_still_holds() {
    for (peak, starts) in [
        (None, 2),
        (Some(256 * 1024 * 1024 - 1), 2),
        (Some(256 * 1024 * 1024), 1),
    ] {
        let (sim, host, deps) = fixture("");
        sim.declaration("version=1\n[steps.unit]\nrun='test {units}'\nunits=['a.case']\n[gates]\ndefault=['unit']\n");
        std::fs::write(sim.repo.join("a.case"), "").unwrap();
        let key = airspace_decl::repo_key(&sim.repo);
        let mut estimates = airspace_store::Estimates::load(&sim.state).unwrap();
        estimates.record_exact(&key, "unit", "a.case", 1000);
        if let Some(bytes) = peak {
            estimates.record_peak(
                &airspace_model::ClassKey {
                    repo: key,
                    tool: "test".into(),
                },
                1,
                bytes,
            );
        }
        estimates.save().unwrap();
        let mut engine = Engine::open(deps).unwrap();
        host.read(None, Some(10.0));
        sim.start_beside(&mut engine);
        for _ in 0..9 {
            sim.tick(&mut engine, 250);
        }
        engine
            .submit_gate(sim.gate(airspace_proto::Guard::Off))
            .unwrap();
        sim.tick(&mut engine, 250);
        assert_eq!(sim.spawner.running().len(), starts, "peak {peak:?}");
        if starts == 1 {
            assert_eq!(engine.queue()[0].reason, "pressure");
        }
        assert_eq!(sim.spawner.signals(), []);
    }
}

#[test]
fn custom_pressure_and_gap_apply_without_a_blocked_count() {
    let (sim, host, mut engine) = open("disk.full='15%'\ndisk.heavy_gap='500ms'");
    host.read(None, Some(14.99));
    let first = sim.start_beside(&mut engine);
    sim.finish_with_peak(first, 0, 0);
    sim_support::control(
        &mut engine,
        Request::ConfigSet {
            key: "memory.mode".into(),
            value: "shadow".into(),
        },
    );
    host.read(None, Some(15.0));
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 499);
    assert_eq!(sim.spawner.running(), [] as [u32; 0]);
    assert_eq!(
        engine.queue()[0].detail,
        "the disk is stalled: 15% of the time full"
    );
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.running(), [1001]);
    let rows = sim.rows("decisions.jsonl");
    assert_eq!(
        rows.iter().find(|row| row["kind"] == "disk").unwrap()["io_full_avg10"],
        15.0
    );
}

#[test]
fn late_means_more_than_a_second_beyond_the_sampling_interval() {
    let (sim, host, mut engine) = open("memory.mode='shadow'");
    host.read(Some(0), None);
    sim.start_beside(&mut engine);
    sim.tick(&mut engine, 1250);
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1251);
    assert_eq!(sim.spawner.running(), [1000]);
    assert_eq!(
        engine.queue()[0].detail,
        "the disk is stalled: sample 1001 ms late"
    );
    assert_eq!(
        sim.rows("decisions.jsonl")
            .iter()
            .find(|row| row["kind"] == "disk")
            .unwrap()["detail"],
        "the disk is stalled: sample 1001 ms late"
    );
}
