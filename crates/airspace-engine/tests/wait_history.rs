mod sim_support;

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use airspace_engine::{Engine, EngineDeps};
use airspace_host::Clock;
use airspace_host::fake::FakeClock;
use airspace_model::RequestId;
use airspace_proto::{GateDetail, Guard, Outcome, Request, Response, ShardWait, WaitRecord};
use serde_json::{Value, json};
use sim_support::{KeptInputs, Sim, control};

const HOUR: u64 = 3_600 * 1_000;
const DAY: u64 = 24 * HOUR;
const NEVER: &str = "[sampler]\nrotate_bytes = '1GiB'\n";
const TINY: &str = "[sampler]\nrotate_bytes = '1KiB'\n";

/// The fake clock, of which each reading takes a while.
struct SlowReadings {
    clock: Arc<FakeClock>,
    per_reading_ms: AtomicU64,
}

impl Clock for SlowReadings {
    fn now_ms(&self) -> u64 {
        let ms = self.per_reading_ms.load(Ordering::SeqCst);
        self.clock.advance(Duration::from_millis(ms));
        self.clock.now_ms()
    }

    fn wall(&self) -> SystemTime {
        self.clock.wall()
    }
}

fn hold_starts(engine: &mut Engine) {
    let hold = Request::HoldStarts {
        for_ms: None,
        until: None,
    };
    control(engine, hold);
}

/// A run that waits first for the hold on starts and then for held threads.
fn waiting_run(sim: &Sim, engine: &mut Engine, request: Request) -> RequestId {
    hold_starts(engine);
    let id = engine.submit_run(request, sim.stdio()).unwrap();
    engine.attach(id.clone(), None).unwrap();
    sim.tick(engine, 1);
    let hold = Request::HoldThreads {
        purpose: "game".into(),
        threads: 8,
        for_ms: Some(HOUR),
        until: None,
    };
    control(engine, hold);
    control(engine, Request::ReleaseStarts {});
    sim.tick(engine, 1);
    id
}

/// Lets the waiting run go and ends it with code 3.
fn finish_run(sim: &Sim, engine: &mut Engine, id: &RequestId) {
    let purpose = "game".into();
    control(engine, Request::ReleaseThreads { purpose });
    sim.tick(engine, 1);
    sim.finish(sim.spawner.spawns().last().unwrap().pid, 3);
    sim.tick(engine, 1);
    engine.detach(id.clone()).unwrap();
}

fn finished_run(sim: &Sim, engine: &mut Engine) -> RequestId {
    let id = waiting_run(sim, engine, sim.run(1, 1, false, true));
    finish_run(sim, engine, &id);
    id
}

fn steps_of(waits: &[WaitRecord]) -> Vec<(String, &str)> {
    let event = |wait: &WaitRecord| format!("{:?}", wait.event).to_lowercase();
    waits
        .iter()
        .map(|wait| (event(wait), wait.reason.as_str()))
        .collect()
}

fn four_steps() -> Vec<(String, &'static str)> {
    [
        ("wait", "hold"),
        ("leave", "hold"),
        ("wait", "held"),
        ("admit", "held"),
    ]
    .map(|(event, reason)| (event.to_owned(), reason))
    .into()
}

fn why(engine: &mut Engine, id: &RequestId) -> (Vec<WaitRecord>, bool) {
    let Response::Why {
        waits, waits_cut, ..
    } = control(engine, Request::Why { id: id.to_string() })
    else {
        panic!("why")
    };
    (waits, waits_cut)
}

fn page(
    engine: &mut Engine,
    id: &RequestId,
    after: Option<&str>,
    limit: u32,
) -> (Vec<WaitRecord>, Option<String>, bool) {
    let request = Request::WhyPage {
        id: id.to_string(),
        after: after.map(Into::into),
        limit,
    };
    let Response::WhyPage {
        waits,
        next,
        waits_cut,
        ..
    } = control(engine, request)
    else {
        panic!("why page")
    };
    (waits, next, waits_cut)
}

fn write_rows(sim: &Sim, name: &str, rows: &[Value]) {
    let lines: Vec<_> = rows.iter().map(ToString::to_string).collect();
    fs::write(sim.state.join(name), lines.join("\n") + "\n").unwrap();
}

/// Replaces the history of an ended run by `count` rows, half of them in the older file.
fn long_history(sim: &Sim, count: usize) -> Vec<WaitRecord> {
    let first = sim.rows("waits.jsonl")[0].clone();
    let rows: Vec<Value> = (0..count)
        .map(|at| {
            let mut row = first.clone();
            row["detail"] = json!(format!("row {at}"));
            row
        })
        .collect();
    let (older, newer) = rows.split_at(count / 2);
    write_rows(sim, "waits.jsonl.1", older);
    write_rows(sim, "waits.jsonl", newer);
    rows.into_iter()
        .map(|row| serde_json::from_value(row).unwrap())
        .collect()
}

fn open_slowly(sim: &Sim) -> (Arc<SlowReadings>, Engine) {
    let clock = Arc::new(SlowReadings {
        clock: sim.clock.clone(),
        per_reading_ms: AtomicU64::new(0),
    });
    let engine = Engine::open(EngineDeps {
        clock: clock.clone(),
        ..sim.deps()
    });
    (clock, engine.unwrap())
}

#[test]
fn the_waits_of_an_ended_request_leave_memory_and_are_answered_from_disk() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = waiting_run(&sim, &mut engine, sim.run(1, 1, false, true));
    assert_eq!(engine.held_history().0, 3, "a waiting run keeps its rows");
    finish_run(&sim, &mut engine, &id);
    assert_eq!(engine.held_history().0, 0);

    let (before, cut) = why(&mut engine, &id);
    assert_eq!(steps_of(&before), four_steps());
    assert!(!cut);
    drop(engine);
    assert_eq!(why(&mut sim.open(), &id), (before, false));
}

#[test]
fn a_start_holds_no_waits_of_ended_requests_and_pages_them_oldest_file_first() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = finished_run(&sim, &mut engine);
    drop(engine);
    let all = long_history(&sim, 450);

    let mut engine = sim.open();
    assert_eq!(engine.held_history().0, 0);
    assert_eq!(why(&mut engine, &id), (all.clone(), false));
    for (after, rows, next) in [
        (None, 0..200, Some("200")),
        (Some("200"), 200..400, Some("400")),
        (Some("400"), 400..450, None),
        (Some("450"), 450..450, None),
    ] {
        let expected = (all[rows].to_vec(), next.map(str::to_owned), false);
        assert_eq!(page(&mut engine, &id, after, 200), expected, "{after:?}");
    }
    let exact = page(&mut engine, &id, Some("250"), 200);
    assert_eq!(exact, (all[250..].to_vec(), None, false));
}

#[test]
fn an_unfinished_request_shows_its_earlier_waits_after_a_restart() {
    let sim = Sim::new("", None);
    let inputs = Arc::new(KeptInputs::default());
    let mut engine = sim.open_keeping(&inputs);
    let ended = finished_run(&sim, &mut engine);
    let id = waiting_run(&sim, &mut engine, sim.run(1, 1, false, true));
    let (before, _) = why(&mut engine, &id);
    drop(engine);
    let rows = sim.rows("waits.jsonl");
    write_rows(&sim, "waits.jsonl.1", &rows[..5]);
    write_rows(&sim, "waits.jsonl", &rows[5..]);

    let mut engine = sim.open_keeping(&inputs);
    assert_eq!(engine.held_history().0, 3, "only the unfinished run's rows");
    let (after, cut) = why(&mut engine, &id);
    assert_eq!(steps_of(&after), four_steps()[..3]);
    assert_eq!(after, before);
    assert!(!cut);
    assert_eq!(steps_of(&why(&mut engine, &ended).0), four_steps());
}

#[test]
fn unreadable_lines_and_rows_of_other_requests_are_left_out() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = finished_run(&sim, &mut engine);
    let other = finished_run(&sim, &mut engine);
    let (expected, _) = why(&mut engine, &id);
    drop(engine);

    let rows = sim.rows("waits.jsonl");
    let mut mention = rows[4].clone();
    assert_eq!(mention["id"], other.as_str());
    mention["detail"] = json!(id.as_str());
    let mut longer = rows[0].clone();
    longer["id"] = json!(format!("{id}0"));
    let mut bytes = Vec::new();
    for line in [
        rows[0].to_string().as_bytes(),
        format!("{{\"id\":\"{id}\"").as_bytes(),
        format!("{{\"id\":\"{id}\",\"event\":7}}").as_bytes(),
        &[b"\xff\"", id.as_str().as_bytes(), b"\""].concat(),
        b"",
        mention.to_string().as_bytes(),
        longer.to_string().as_bytes(),
        rows[1].to_string().as_bytes(),
        rows[2].to_string().as_bytes(),
        rows[3].to_string().as_bytes(),
    ] {
        bytes.extend_from_slice(line);
        bytes.push(b'\n');
    }
    fs::write(sim.state.join("waits.jsonl"), bytes).unwrap();

    let mut engine = sim.open();
    assert_eq!(engine.corrupt_wait_lines(), 4);
    assert_eq!(why(&mut engine, &id), (expected, false));
}

#[test]
fn a_scan_past_two_seconds_answers_with_what_it_has_and_says_so() {
    const PER_READING: u64 = 10;
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = finished_run(&sim, &mut engine);
    drop(engine);
    let all = long_history(&sim, 6_000);
    let (clock, mut engine) = open_slowly(&sim);
    clock.per_reading_ms.store(PER_READING, Ordering::SeqCst);

    let start = sim.clock.now_ms();
    let (waits, cut) = why(&mut engine, &id);
    let took = sim.clock.now_ms() - start;
    assert!(cut);
    assert!((2_000..2_100).contains(&took), "{took}");
    assert!(!waits.is_empty() && waits.len() < all.len());
    assert_eq!(waits, all[..waits.len()]);
    let Response::Why { finish, .. } = control(&mut engine, Request::Why { id: id.to_string() })
    else {
        panic!("why")
    };
    assert_eq!(finish.unwrap().exit_code, Some(3));

    let start = sim.clock.now_ms();
    let first = page(&mut engine, &id, None, 1);
    let took = sim.clock.now_ms() - start;
    assert_eq!(first, (all[..1].to_vec(), Some("1".into()), false));
    assert!(took < 200, "a full page ends the scan, not after {took} ms");
    let last = page(&mut engine, &id, Some("5999"), 1);
    assert_eq!(last, (vec![], None, true));

    clock.per_reading_ms.store(0, Ordering::SeqCst);
    assert_eq!(why(&mut engine, &id), (all, false));
}

#[test]
fn cancelling_a_waiting_run_releases_its_rows_before_the_next_tick() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = waiting_run(&sim, &mut engine, sim.run(1, 1, false, true));
    engine.cancel(&id).unwrap();
    let rows = sim.rows("waits.jsonl");
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[3]["event"], "leave");
    assert_eq!(engine.held_history().0, 0);
    let (waits, cut) = why(&mut engine, &id);
    assert_eq!((json!(waits), cut), (json!(rows), false));
}

#[test]
fn a_page_full_in_bytes_stops_before_a_slow_tail() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = finished_run(&sim, &mut engine);
    drop(engine);
    let mut rows = sim.rows("waits.jsonl");
    for row in &mut rows[..2] {
        row["detail"] = json!("x".repeat(400 * 1024));
    }
    rows[2]["detail"] = json!("y".repeat(1024 * 1024));
    write_rows(&sim, "waits.jsonl", &rows);
    let (clock, mut engine) = open_slowly(&sim);
    clock.per_reading_ms.store(6, Ordering::SeqCst);
    let (waits, next, cut) = page(&mut engine, &id, None, 200);
    assert_eq!((next.as_deref(), cut), (Some("1"), false));
    assert_eq!(json!(waits), json!(&rows[..1]));
}

#[test]
fn the_scan_checks_its_deadline_even_between_buffered_rows() {
    use std::cell::Cell;
    use std::ops::ControlFlow;

    use airspace_store::StoreError;
    use airspace_store::history::{Scan, visit_logs};

    let sim = Sim::new("", None);
    fs::create_dir(&sim.state).unwrap();
    fs::write(sim.state.join("waits.jsonl"), "1\n2\n3\n").unwrap();
    let expired = Cell::new(false);
    let mut rows = Vec::new();
    let result = visit_logs(
        Scan::new(&|| expired.get()),
        &sim.state,
        "waits.jsonl",
        |line| line != b"1\n",
        |row: u32| {
            rows.push(row);
            expired.set(true);
            ControlFlow::Continue(())
        },
    );
    assert_eq!(rows, [2]);
    let Err(StoreError::Io(error)) = result else {
        panic!("expected a scan timeout, got {result:?}");
    };
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
}

fn detail(engine: &mut Engine, id: &RequestId) -> GateDetail {
    let id = id.to_string();
    let Response::GateDetail(detail) = control(engine, Request::GateDetail { id }) else {
        panic!("gate detail")
    };
    *detail
}

#[test]
fn the_shards_of_a_recent_gate_show_their_waits_after_a_restart() {
    let sim = Sim::new("", None);
    sim.declaration("version = 1\n[steps.unit]\nrun = 'unit'\n[gates]\ndefault = ['unit']\n");
    let mut engine = sim.open();
    hold_starts(&mut engine);
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    engine.attach(id.clone(), None).unwrap();
    sim.tick(&mut engine, 1);
    control(&mut engine, Request::ReleaseStarts {});
    sim.tick(&mut engine, 500);
    sim.finish(sim.spawner.spawns()[0].pid, 0);
    sim.tick(&mut engine, 1);

    let before = detail(&mut engine, &id);
    let waited = ShardWait {
        reason: "hold".into(),
        ms: 500,
    };
    assert_eq!(before.shards[0].waits, [waited]);
    drop(engine);
    let mut engine = sim.open();
    assert_eq!(engine.held_history().0, 0);
    assert_eq!(detail(&mut engine, &id).shards, before.shards);
}

#[test]
fn a_malformed_wait_cannot_add_a_wait_to_a_replayed_shard() {
    let sim = Sim::new("", None);
    sim.declaration("version = 1\n[steps.unit]\nrun = 'unit'\n[gates]\ndefault = ['unit']\n");
    let mut engine = sim.open();
    hold_starts(&mut engine);
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    control(&mut engine, Request::ReleaseStarts {});
    sim.tick(&mut engine, 25);
    sim.finish(sim.spawner.spawns()[0].pid, 0);
    sim.tick(&mut engine, 1);
    drop(engine);
    let mut bad = sim.rows("waits.jsonl")[1].clone();
    bad["position"] = json!("bad");
    bad["waited_ms"] = json!(100);
    write_rows(&sim, "waits.jsonl.1", &[bad]);
    let mut engine = sim.open();
    assert_eq!(engine.corrupt_wait_lines(), 1);
    let expected = ShardWait {
        reason: "hold".into(),
        ms: 25,
    };
    assert_eq!(detail(&mut engine, &id).shards[0].waits, [expected]);
}

#[test]
fn a_forgotten_run_still_names_the_profile_it_last_waited_under() {
    for reopen in [false, true] {
        let sim = Sim::new("[sampler]\nrotate_bytes = '4KiB'\n[profiles.night]\n", None);
        let mut engine = sim.open();
        for _ in 0..6 {
            finished_run(&sim, &mut engine);
        }
        let profile = Request::ProfileUse {
            name: "night".into(),
            for_ms: Some(HOUR),
            until: None,
        };
        let id = waiting_run(&sim, &mut engine, sim.run(1, 1, false, true));
        control(&mut engine, profile);
        finish_run(&sim, &mut engine, &id);
        let (waits, _) = why(&mut engine, &id);
        let modes = [&waits[0], &waits[3]].map(|wait| wait.mode.as_str());
        assert_eq!(modes, ["desk", "night"]);
        if reopen {
            drop(engine);
            engine = sim.open();
            sim.tick(&mut engine, 1);
        }
        sim.tick(&mut engine, 8 * DAY);
        sim.tick(&mut engine, HOUR);
        let (waits, _) = why(&mut engine, &id);
        assert_eq!(waits, [], "{reopen}");
        let Response::Why { finish, .. } =
            control(&mut engine, Request::Why { id: id.to_string() })
        else {
            panic!("why")
        };
        let finish = finish.unwrap();
        assert_eq!(finish.outcome, Outcome::Failed);
        assert_eq!(
            finish.cause,
            "ended with code 3 after a wait under profile night; the ledger and its archives hold \
             what else is known"
        );
    }
}

#[test]
fn a_run_that_takes_an_old_id_again_does_not_show_the_waits_of_the_earlier_one() {
    let sim = Sim::new(NEVER, None);
    let mut request = sim.run(1, 1, false, true);
    let Request::SubmitRun { id, .. } = &mut request else {
        unreachable!()
    };
    *id = Some("r-nightly".into());
    let mut engine = sim.open();
    let id = waiting_run(&sim, &mut engine, request.clone());
    finish_run(&sim, &mut engine, &id);
    for _ in 0..5 {
        finished_run(&sim, &mut engine);
    }
    sim.tick(&mut engine, 8 * DAY);
    let kept = sim.rows("waits.jsonl");
    drop(engine);
    fs::write(&sim.config, TINY).unwrap();
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 23 * DAY);
    write_rows(&sim, "waits.jsonl.1", &kept);

    fs::write(&sim.config, NEVER).unwrap();
    drop(engine);
    let mut engine = sim.open();
    let again = waiting_run(&sim, &mut engine, request);
    assert_eq!(again, id);
    finish_run(&sim, &mut engine, &again);
    let old = kept.iter().filter(|row| row["id"] == id.as_str()).count();
    assert_eq!(old, 4, "the log still holds the earlier waits");
    let (waits, _) = why(&mut engine, &again);
    assert_eq!(steps_of(&waits), four_steps());
    assert_ne!(json!(waits[0].job), kept[0]["job"]);
}
