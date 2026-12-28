mod sim_support;

use airspace_engine::Engine;
use airspace_model::{PressureLine, PressureSample, RequestId};
use airspace_proto::{Guard, Request};
use sim_support::{GIB, Sim, control};

const CONFIG: &str = "[cpu]\nwindow = '1ms'\nstart_charge = '0s'\nheadroom_threads = 1\n";
const EVERY_SAMPLE: &str = "[sampler]\nhistory_interval = '1ms'\n";

fn open(extra: &str, busy: u32, mem_available: u64) -> (Sim, Engine) {
    let sim = Sim::new(&format!("{CONFIG}{extra}"), None);
    let mut engine = sim.open();
    sim.host.set_snapshot(Sim::snapshot(busy, mem_available));
    sim.tick(&mut engine, 1);
    (sim, engine)
}

/// `(idle_waiting_ms, idle_waiting_thread_ms)` of each utilisation row from `from` onwards.
fn idle_waiting(sim: &Sim, from: usize) -> Vec<(u64, u64)> {
    sim.rows("utilisation.jsonl")[from..]
        .iter()
        .map(|row| {
            (
                row["idle_waiting_ms"].as_u64().unwrap(),
                row["idle_waiting_thread_ms"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn total(rows: &[(u64, u64)]) -> (u64, u64) {
    rows.iter().fold((0, 0), |(ms, thread_ms), row| {
        (ms + row.0, thread_ms + row.1)
    })
}

fn wait_of(engine: &Engine, id: &RequestId) -> String {
    let queued = engine.status().queued;
    let entry = queued.iter().find(|entry| entry.id == id.as_str());
    entry.expect("the request is waiting").reason.clone()
}

#[test]
fn idle_time_counts_only_while_a_request_waits_for_a_thread() {
    let hold_threads = |threads| Request::HoldThreads {
        purpose: "editor".into(),
        threads,
        for_ms: Some(60_000),
        until: None,
    };
    let hold_starts = Request::HoldStarts {
        for_ms: Some(60_000),
        until: None,
    };
    // 8 threads with 1 of headroom: idle and allowed is 7 less the busy and held threads.
    for (extra, busy, mem, hold, min, reason, idle) in [
        ("", 4, 16 * GIB, None, 4, "cpu", 3),
        ("", 7, 16 * GIB, None, 4, "cpu", 0),
        ("", 4, 16 * GIB, Some(hold_threads(1)), 4, "cpu", 2),
        ("", 4, 16 * GIB, Some(hold_threads(2)), 3, "held", 1),
        ("", 4, 16 * GIB, Some(hold_starts), 1, "hold", 3),
        (
            "[memory]\nmode = 'enforce'\n",
            4,
            1 << 20,
            None,
            1,
            "memory",
            3,
        ),
    ] {
        let (sim, mut engine) = open(&format!("{EVERY_SAMPLE}{extra}"), busy, mem);
        if let Some(hold) = hold {
            control(&mut engine, hold);
        }
        let (id, _events) = sim.submit_run(&mut engine, min, min);
        sim.tick(&mut engine, 1_000);
        sim.tick(&mut engine, 2_000);

        assert_eq!(wait_of(&engine, &id), reason);
        assert_eq!(engine.status().free_threads, idle, "{reason}");
        let missed = if matches!(reason, "cpu" | "memory") && idle > 0 {
            serde_json::json!({(reason):1000})
        } else {
            serde_json::json!({})
        };
        assert_eq!(sim.rows("utilisation.jsonl")[1]["missed_starts"], missed);
        let ms = if reason == "cpu" && idle > 0 {
            3_000
        } else {
            0
        };
        assert_eq!(
            total(&idle_waiting(&sim, 0)),
            (ms, ms * u64::from(idle)),
            "{reason} with {idle} idle"
        );
    }
}

#[test]
fn a_request_waiting_for_the_start_pace_is_counted_once() {
    let (sim, mut engine) = open(
        &format!("{EVERY_SAMPLE}[queue]\nstarts_per_sample = 1\n"),
        0,
        16 * GIB,
    );
    let (_first, _events) = sim.submit_run(&mut engine, 1, 1);
    let (second, _more_events) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1_000);
    assert_eq!(wait_of(&engine, &second), "start_burst");
    assert_eq!(
        sim.rows("utilisation.jsonl")[1]["missed_starts"],
        serde_json::json!({"start_burst":1000})
    );
    assert_eq!(total(&idle_waiting(&sim, 0)), (0, 0));
    sim.tick(&mut engine, 1_000);
    assert_eq!(
        sim.rows("utilisation.jsonl")[2]["missed_starts"],
        serde_json::json!({})
    );
}

#[test]
fn a_request_waiting_on_memory_pressure_is_a_missed_start() {
    let (sim, mut engine) = open(
        &format!("{EVERY_SAMPLE}[memory]\nmode = 'enforce'\n"),
        4,
        16 * GIB,
    );
    // 200 ms of stall in each 2 s is 10%: over the 5% that pauses starts.
    let stalled_tick = |engine: &mut Engine, total_us| {
        let line = |total_us| {
            Some(PressureLine {
                avg10: 0.0,
                total_us,
            })
        };
        let mut snapshot = Sim::snapshot(4, 16 * GIB);
        snapshot.psi_memory = PressureSample {
            some: line(total_us),
            full: line(0),
        };
        sim.host.set_snapshot(snapshot);
        sim.tick(engine, 2_000);
    };
    stalled_tick(&mut engine, 200_000);
    let (id, _events) = sim.submit_run(&mut engine, 1, 1);
    stalled_tick(&mut engine, 400_000);
    stalled_tick(&mut engine, 600_000);

    assert_eq!(wait_of(&engine, &id), "pressure");
    assert_eq!(engine.status().free_threads, 3);
    assert_eq!(total(&idle_waiting(&sim, 0)), (0, 0));
    assert_eq!(
        sim.rows("utilisation.jsonl").last().unwrap()["missed_starts"],
        serde_json::json!({"pressure":2000})
    );
}

#[test]
fn a_request_waiting_for_a_lock_adds_nothing() {
    let (sim, mut engine) = open(EVERY_SAMPLE, 0, 16 * GIB);
    sim.declaration(
        "version = 1\n[resources.db]\ncapacity = 1\n[steps.one]\nrun = 'true'\nuses = ['db']\n\
         [steps.two]\nrun = 'true'\nuses = ['db']\n[gates]\ndefault = ['one', 'two']\n",
    );
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let _events = engine.attach(id, None).unwrap();
    sim.tick(&mut engine, 1_000);
    sim.tick(&mut engine, 2_000);

    let status = engine.status();
    assert_eq!(status.running.len(), 1);
    assert_eq!(status.queued.len(), 1);
    assert_eq!(status.queued[0].reason, "resource:db");
    assert!(status.free_threads > 0);
    assert_eq!(total(&idle_waiting(&sim, 0)), (0, 0));
}

#[test]
fn a_request_with_no_client_adds_nothing() {
    let (sim, mut engine) = open(EVERY_SAMPLE, 7, 16 * GIB);
    let (id, _events) = sim.submit_run(&mut engine, 4, 4);
    sim.tick(&mut engine, 1_000);
    engine.detach(id.clone()).unwrap();
    sim.host.set_snapshot(Sim::snapshot(0, 16 * GIB));
    let before = sim.rows("utilisation.jsonl").len();
    sim.tick(&mut engine, 1_000);
    sim.tick(&mut engine, 2_000);

    assert_eq!(wait_of(&engine, &id), "not_attached");
    assert!(engine.status().free_threads > 0);
    assert_eq!(total(&idle_waiting(&sim, before)), (0, 0));
}

#[test]
fn one_sample_adds_at_most_five_seconds_and_a_restart_adds_nothing() {
    let (sim, mut engine) = open(EVERY_SAMPLE, 4, 16 * GIB);
    let (_id, _events) = sim.submit_run(&mut engine, 4, 4);
    let before = sim.rows("utilisation.jsonl").len();
    for step in [1_000, 4_999, 5_000, 5_001, 3_600_000] {
        sim.tick(&mut engine, step);
    }
    assert_eq!(
        idle_waiting(&sim, before),
        [1_000, 4_999, 5_000, 5_000, 5_000].map(|ms| (ms, 3 * ms))
    );

    drop(engine);
    let mut engine = sim.open();
    let (id, _events) = sim.submit_run(&mut engine, 4, 4);
    let before = sim.rows("utilisation.jsonl").len();
    sim.tick(&mut engine, 2_000);
    assert_eq!(wait_of(&engine, &id), "cpu");
    let idle = u64::from(engine.status().free_threads);
    assert!(idle > 0);
    sim.tick(&mut engine, 2_000);
    assert_eq!(idle_waiting(&sim, before), [(0, 0), (2_000, 2_000 * idle)]);
}

#[test]
fn a_row_sums_its_samples_and_the_next_starts_from_zero() {
    let (sim, mut engine) = open("[sampler]\nhistory_interval = '10s'\n", 4, 16 * GIB);
    let (_id, _events) = sim.submit_run(&mut engine, 4, 4);
    for _ in 0..6 {
        sim.tick(&mut engine, 4_000);
    }
    assert_eq!(idle_waiting(&sim, 0), [(12_000, 36_000); 2]);
}

#[test]
fn finished_and_cancelled_jobs_are_not_queued() {
    let (sim, mut engine) = open(EVERY_SAMPLE, 4, 16 * GIB);
    let queued = |sim: &Sim, engine: &Engine| {
        let row = sim.rows("utilisation.jsonl").pop().unwrap();
        let queued = row["queued"].as_u64().unwrap();
        assert_eq!(queued, u64::try_from(engine.status().queued.len()).unwrap());
        queued
    };
    let (_done, _done_events) = sim.submit_run(&mut engine, 1, 1);
    let (waiting, _waiting_events) = sim.submit_run(&mut engine, 4, 4);
    sim.tick(&mut engine, 1_000);
    assert_eq!(queued(&sim, &engine), 1);

    let pid = sim.spawner.running()[0];
    sim.finish(pid, 0);
    sim.tick(&mut engine, 1_000);
    assert_eq!(queued(&sim, &engine), 1);

    control(
        &mut engine,
        Request::Cancel {
            id: waiting.to_string(),
        },
    );
    let before = sim.rows("utilisation.jsonl").len();
    sim.tick(&mut engine, 1_000);
    assert_eq!(queued(&sim, &engine), 0);
    assert_eq!(total(&idle_waiting(&sim, before)), (0, 0));
}
