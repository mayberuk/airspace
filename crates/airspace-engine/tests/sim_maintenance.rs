mod sim_support;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use airspace_engine::{CallerKind, Engine, EngineError, MaintenanceMark, read_mark, write_mark};
use airspace_host::fake::FakeSpawner;
use airspace_host::{
    ExitRecord, HeldRequest, HeldShim, HostError, Signal, SpawnRequest, Spawned, Spawner,
};
use airspace_proto::{BlockLevel, Guard, MaintenanceAction, Message, Outcome, Request, Response};
use jiff::Timestamp;
use serde_json::json;
use sim_support::{GIB, Sim, control, outcome};

const BOOT: &str = "fake-boot";
const MINUTE: u64 = 60_000;
const CPU: &str = "[cpu]\nwindow = '1ms'\nstart_charge = '0s'\nheadroom_threads = 1\n";
const UPGRADING: &str = "airspace is being upgraded";
const TWO_STEPS: &str = "version = 1\n[steps.first]\nrun = 'one'\n[steps.second]\nrun = 'two'\n\
                         needs = ['first']\n[gates]\ndefault = ['first', 'second']\n";
const TWO_RESOURCES: &str = "version = 1\n[resources.db]\nsetup = 'make-db {name}'\n\
                             teardown = 'drop-db {name}'\n[resources.cache]\n\
                             setup = 'make-cache {name}'\nteardown = 'drop-cache {name}'\n\
                             [steps.unit]\nrun = 'unit'\nuses = ['db', 'cache']\n[gates]\n\
                             default = ['unit']\n";

fn maintenance(action: MaintenanceAction, level: Option<BlockLevel>, owner: &str) -> Request {
    Request::Maintenance {
        action,
        level,
        owner: owner.into(),
        reason: None,
        for_ms: None,
    }
}

fn block(engine: &mut Engine, level: BlockLevel) {
    control(
        engine,
        maintenance(MaintenanceAction::Block, Some(level), "upgrade-1"),
    );
}

fn open(engine: &mut Engine) {
    control(
        engine,
        maintenance(MaintenanceAction::Open, None, "upgrade-1"),
    );
}

fn refused(engine: &mut Engine) -> Option<(&'static str, String)> {
    let error = engine.refuse_during_maintenance().err()?;
    Some((error.code(), error.to_string()))
}

fn refused_until(until: &str) -> (&'static str, String) {
    (
        "maintenance",
        format!("airspace is being upgraded and accepts no new work until {until} at the latest"),
    )
}

fn commands(sim: &Sim) -> Vec<String> {
    sim.spawner
        .spawns()
        .into_iter()
        .map(|spawn| spawn.command.split(' ').next().unwrap().to_owned())
        .collect()
}

fn waits(engine: &Engine) -> Vec<(String, String)> {
    engine
        .queue()
        .into_iter()
        .map(|entry| (entry.reason, entry.detail))
        .collect()
}

fn mark(until: &str) -> MaintenanceMark {
    MaintenanceMark {
        owner: "upgrade-1".into(),
        reason: "aspc upgrade".into(),
        boot_id: BOOT.into(),
        until: until.parse().unwrap(),
        level: BlockLevel::Drain,
    }
}

#[test]
fn a_block_is_written_where_every_reader_expects_it() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let reply = control(
        &mut engine,
        Request::Maintenance {
            action: MaintenanceAction::Block,
            level: Some(BlockLevel::Drain),
            owner: "upgrade-1".into(),
            reason: Some("to 0.9.0".into()),
            for_ms: Some(5 * MINUTE),
        },
    );
    assert_eq!(
        reply,
        Response::Applied {
            op: "maintenance_block".into(),
            detail:
                "no new work is accepted until 2026-12-11T00:05:00Z; set by upgrade-1: to 0.9.0"
                    .into(),
        }
    );
    let text = fs::read(sim.state.join("maintenance.json")).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&text).unwrap(),
        json!({"owner":"upgrade-1","reason":"to 0.9.0","boot_id":"fake-boot",
            "until":"2026-12-11T00:05:00Z","level":"drain"})
    );
    let recorded = sim.rows("ledger.jsonl").pop().unwrap()["rec"].clone();
    assert_eq!(
        (&recorded["op"], &recorded["target"], &recorded["result"]),
        (
            &json!("maintenance_block"),
            &json!("upgrade-1"),
            &json!("applied")
        )
    );
}

#[test]
fn drain_refuses_submissions_and_finishes_what_was_accepted() {
    let sim = Sim::new(CPU, None);
    sim.declaration(TWO_STEPS);
    let mut engine = sim.open();
    let (_, first) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    sim.host.set_snapshot(Sim::snapshot(8, 16 * GIB));
    let (_, queued) = sim.submit_run(&mut engine, 1, 1);
    let gate = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let gate = engine.attach(gate, None).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 1);

    block(&mut engine, BlockLevel::Drain);
    assert_eq!(
        refused(&mut engine),
        Some(refused_until("2026-12-11T00:20:00Z"))
    );
    sim.host.set_snapshot(Sim::snapshot(0, 16 * GIB));
    for _ in 0..8 {
        for pid in sim.spawner.running() {
            sim.finish(pid, 0);
        }
        sim.tick(&mut engine, 1_000);
    }

    assert_eq!(
        [outcome(&first), outcome(&queued), outcome(&gate)],
        [(Outcome::Passed, 0); 3]
    );
    let started = commands(&sim);
    assert_eq!(started.len(), 4);
    assert!(
        started.iter().position(|name| name == "one")
            < started.iter().position(|name| name == "two")
    );
    assert_eq!(
        refused(&mut engine),
        Some(refused_until("2026-12-11T00:20:00Z"))
    );
    assert_eq!(
        engine.status().facts.notes,
        [
            "airspace is being upgraded: no new work is accepted until 2026-12-11T00:20:00Z; set by \
          upgrade-1: aspc upgrade"
        ]
    );
}

#[test]
fn drain_runs_the_setup_hooks_of_accepted_work() {
    let sim = Sim::new("", None);
    sim.declaration(TWO_RESOURCES);
    let mut engine = sim.open();
    let gate = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let events = engine.attach(gate, None).unwrap();
    block(&mut engine, BlockLevel::Drain);
    for _ in 0..4 {
        sim.tick(&mut engine, 1_000);
        for pid in sim.spawner.running() {
            sim.finish(pid, 0);
        }
    }
    assert_eq!(commands(&sim)[..3], ["make-db", "make-cache", "unit"]);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
}

#[test]
fn moving_from_drain_to_stop_lets_running_jobs_finish_and_starts_nothing() {
    let sim = Sim::new(CPU, None);
    let mut engine = sim.open();
    let (_, running) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    sim.host.set_snapshot(Sim::snapshot(8, 16 * GIB));
    let (_, queued) = sim.submit_run(&mut engine, 1, 1);
    block(&mut engine, BlockLevel::Drain);
    sim.tick(&mut engine, 1);
    assert_eq!(waits(&engine)[0].0, "cpu");

    block(&mut engine, BlockLevel::Stop);
    sim.host.set_snapshot(Sim::snapshot(0, 16 * GIB));
    sim.finish(sim.spawner.spawns()[0].pid, 0);
    for _ in 0..3 {
        sim.tick(&mut engine, 1_000);
    }
    assert_eq!(outcome(&running), (Outcome::Passed, 0));
    assert_eq!(sim.spawner.spawns().len(), 1);
    assert_eq!(waits(&engine), [("hold".into(), UPGRADING.into())]);
    assert_eq!(sim.spawner.signals(), []);

    open(&mut engine);
    assert_eq!(refused(&mut engine), None);
    sim.tick(&mut engine, 1);
    let started = sim.spawner.spawns();
    assert_eq!(started.len(), 2);
    sim.finish(started[1].pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&queued), (Outcome::Passed, 0));
}

#[test]
fn stop_says_why_even_while_starts_are_held_by_someone() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    control(
        &mut engine,
        Request::HoldStarts {
            for_ms: None,
            until: None,
        },
    );
    block(&mut engine, BlockLevel::Stop);
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(waits(&engine), [("hold".into(), UPGRADING.into())]);
}

#[test]
fn stop_keeps_the_next_step_of_a_running_gate_back() {
    let sim = Sim::new("", None);
    sim.declaration(TWO_STEPS);
    let mut engine = sim.open();
    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    block(&mut engine, BlockLevel::Stop);
    sim.finish(sim.spawner.spawns()[0].pid, 0);
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(commands(&sim), ["one"]);
    assert_eq!(waits(&engine), [("hold".into(), UPGRADING.into())]);
    open(&mut engine);
    sim.tick(&mut engine, 1);
    assert_eq!(commands(&sim), ["one", "two"]);
}

#[test]
fn a_setup_that_ends_during_stop_starts_neither_the_next_setup_nor_the_job() {
    let sim = Sim::new("", None);
    sim.declaration(TWO_RESOURCES);
    let mut engine = sim.open();
    let gate = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let events = engine.attach(gate, None).unwrap();
    for expected in [
        &["make-db"][..],
        &["make-db", "make-cache"],
        &["make-db", "make-cache", "unit"],
    ] {
        open(&mut engine);
        sim.tick(&mut engine, 1);
        assert_eq!(commands(&sim), expected);
        block(&mut engine, BlockLevel::Stop);
        sim.finish(sim.spawner.spawns().pop().unwrap().pid, 0);
        // Longer than the time a setup is given, which has run out for none that has ended.
        for _ in 0..3 {
            sim.tick(&mut engine, 6 * MINUTE);
            assert_eq!(commands(&sim)[..expected.len()], *expected);
        }
        if expected.len() < 3 {
            assert_eq!(commands(&sim), expected);
        }
    }
    assert_eq!(outcome(&events), (Outcome::Passed, 0));

    assert_eq!(commands(&sim)[3..], ["drop-cache", "drop-db"]);
    for pid in sim.spawner.running() {
        sim.finish(pid, 0);
    }
    sim.tick(&mut engine, 1);
    let destroyed = sim.rows("ledger.jsonl");
    let destroyed = destroyed
        .iter()
        .filter(|row| row["rec"]["type"] == "instance_destroyed");
    assert_eq!(destroyed.count(), 2);
}

/// Has no exit record at the first look for one of `file`, as when a shim writes it just after.
struct LateRecord {
    spawner: Arc<FakeSpawner>,
    file: Mutex<Option<PathBuf>>,
}

impl Spawner for LateRecord {
    fn spawn(&self, request: SpawnRequest) -> Result<Spawned, HostError> {
        self.spawner.spawn(request)
    }

    fn hold(&self, request: HeldRequest) -> Result<HeldShim, HostError> {
        self.spawner.hold(request)
    }

    fn signal_session(&self, sid: u32, signal: Signal) -> Result<usize, HostError> {
        self.spawner.signal_session(sid, signal)
    }

    fn read_exit(&self, exit_file: &Path) -> Result<Option<ExitRecord>, HostError> {
        if self
            .file
            .lock()
            .unwrap()
            .take_if(|file| file == exit_file)
            .is_some()
        {
            return Ok(None);
        }
        self.spawner.read_exit(exit_file)
    }
}

#[test]
fn a_setup_that_ends_while_stop_looks_at_it_starts_nothing() {
    let sim = Sim::new("", None);
    sim.declaration(TWO_RESOURCES);
    let late = Arc::new(LateRecord {
        spawner: sim.spawner.clone(),
        file: Mutex::new(None),
    });
    let mut engine = sim.open_with_spawner(late.clone()).unwrap();
    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    block(&mut engine, BlockLevel::Stop);
    let setup = sim.spawner.spawns().pop().unwrap();
    sim.finish(setup.pid, 0);
    sim.host
        .set_start_token(setup.pid, Some(FakeSpawner::start_token_for(setup.pid)));
    *late.file.lock().unwrap() = Some(setup.exit_file);

    for _ in 0..2 {
        sim.tick(&mut engine, 1);
        sim.host.set_start_token(setup.pid, None);
        assert_eq!(commands(&sim), ["make-db"]);
    }
    open(&mut engine);
    sim.tick(&mut engine, 1);
    assert_eq!(commands(&sim), ["make-db", "make-cache"]);
}

#[test]
fn a_setup_that_never_launched_is_started_again_only_after_the_stop() {
    let sim = Sim::new("", None);
    sim.declaration(TWO_RESOURCES);
    let mut engine = sim.open();
    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    block(&mut engine, BlockLevel::Stop);
    let pid = sim.spawner.spawns()[0].pid;
    assert!(sim.spawner.finish(
        pid,
        ExitRecord {
            exit_code: None,
            signal: None,
            ended_at: Timestamp::UNIX_EPOCH,
            max_rss_kib: 0,
            launch_error: None,
            not_launched: true,
            output_lost: false,
        }
    ));
    sim.host.set_start_token(pid, None);
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(commands(&sim), ["make-db"]);
    open(&mut engine);
    sim.tick(&mut engine, 1);
    assert_eq!(commands(&sim), ["make-db", "make-db"]);
}

#[test]
fn a_setup_that_fails_during_stop_ends_its_gate_and_is_torn_down() {
    let sim = Sim::new("", None);
    sim.declaration(TWO_RESOURCES);
    let mut engine = sim.open();
    let gate = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let events = engine.attach(gate, None).unwrap();
    sim.tick(&mut engine, 1);
    block(&mut engine, BlockLevel::Stop);
    sim.finish(sim.spawner.spawns()[0].pid, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::ResourceInterrupted, 71));
    assert_eq!(commands(&sim), ["make-db", "drop-db"]);
}

#[test]
fn work_can_be_followed_cancelled_and_limited_during_the_block() {
    let sim = Sim::new("", None);
    sim.declaration(TWO_STEPS);
    let mut engine = sim.open();
    let (running, _) = sim.submit_run(&mut engine, 1, 1);
    let gate = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    block(&mut engine, BlockLevel::Stop);
    let follower = engine.attach(running.clone(), None).unwrap();
    for request in [
        Request::Limit {
            id: gate.to_string(),
            threads: Some(1),
        },
        Request::HoldStarts {
            for_ms: Some(1),
            until: None,
        },
        Request::Cancel {
            id: running.to_string(),
        },
    ] {
        control(&mut engine, request);
    }
    sim.finish(sim.spawner.spawns()[0].pid, 143);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&follower), (Outcome::Cancelled, 130));
}

#[test]
fn a_restart_keeps_the_block_until_its_owner_opens_it() {
    for level in [BlockLevel::Drain, BlockLevel::Stop] {
        let sim = Sim::new("", None);
        let mut engine = sim.open();
        block(&mut engine, level);
        drop(engine);
        sim.clock.advance(Duration::from_secs(60));
        let mut engine = sim.open();
        assert_eq!(
            refused(&mut engine),
            Some(refused_until("2026-12-11T00:20:00Z"))
        );
        sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, 1);
        let started = usize::from(level == BlockLevel::Drain);
        assert_eq!(sim.spawner.spawns().len(), started, "{level:?}");
        open(&mut engine);
        assert_eq!(refused(&mut engine), None);
        assert!(!sim.state.join("maintenance.json").exists());
        sim.tick(&mut engine, 1);
        assert_eq!(sim.spawner.spawns().len(), 1);
    }
}

#[test]
fn the_block_ends_at_its_time_and_not_before_even_while_the_daemon_is_down() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    block(&mut engine, BlockLevel::Stop);
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 20 * MINUTE - 1);
    assert_eq!(
        refused(&mut engine),
        Some(refused_until("2026-12-11T00:20:00Z"))
    );
    assert_eq!(sim.spawner.spawns().len(), 0);
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 1);
    assert_eq!(refused(&mut engine), None);
    assert!(!sim.state.join("maintenance.json").exists());

    block(&mut engine, BlockLevel::Drain);
    drop(engine);
    sim.clock.advance(Duration::from_secs(20 * 60));
    let mut engine = sim.open();
    assert_eq!(refused(&mut engine), None);
    assert!(!sim.state.join("maintenance.json").exists());
}

#[test]
fn a_mark_of_another_boot_is_removed() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let old = MaintenanceMark {
        boot_id: "boot-before".into(),
        ..mark("2026-12-11T00:10:00Z")
    };
    write_mark(&sim.state, Some(&old)).unwrap();
    assert_eq!(refused(&mut engine), None);
    assert_eq!(read_mark(&sim.state).unwrap(), None);
}

#[test]
fn a_mark_that_ends_too_far_ahead_is_cut_to_twenty_minutes() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    write_mark(&sim.state, Some(&mark("2026-12-12T00:00:00Z"))).unwrap();
    assert_eq!(
        refused(&mut engine),
        Some(refused_until("2026-12-11T00:20:00Z"))
    );
    sim.tick(&mut engine, 10 * MINUTE);
    assert_eq!(
        read_mark(&sim.state).unwrap(),
        Some(mark("2026-12-11T00:20:00Z"))
    );
    sim.tick(&mut engine, 10 * MINUTE);
    assert_eq!(refused(&mut engine), None);
}

#[test]
fn only_the_owner_renews_moves_or_opens_the_block() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    control(
        &mut engine,
        Request::Maintenance {
            action: MaintenanceAction::Block,
            level: Some(BlockLevel::Stop),
            owner: "upgrade-1".into(),
            reason: Some("to 0.9.0".into()),
            for_ms: Some(MINUTE),
        },
    );
    let before = read_mark(&sim.state).unwrap().unwrap();
    for action in [MaintenanceAction::Block, MaintenanceAction::Open] {
        let error = engine
            .control(
                Message::Request(maintenance(action, Some(BlockLevel::Drain), "upgrade-2")),
                CallerKind::Local,
            )
            .unwrap_err();
        assert_eq!(
            (error.code(), error.to_string().as_str()),
            (
                "forbidden",
                "the maintenance block belongs to upgrade-1; it ends at 2026-12-11T00:01:00Z"
            )
        );
        assert_eq!(read_mark(&sim.state).unwrap().unwrap(), before);
    }

    sim.clock.advance(Duration::from_secs(30));
    control(
        &mut engine,
        maintenance(MaintenanceAction::Block, None, "upgrade-1"),
    );
    let renewed = MaintenanceMark {
        until: "2026-12-11T00:20:30Z".parse().unwrap(),
        ..before
    };
    assert_eq!(read_mark(&sim.state).unwrap().unwrap(), renewed);
    block(&mut engine, BlockLevel::Drain);
    assert_eq!(
        read_mark(&sim.state).unwrap().unwrap(),
        MaintenanceMark {
            level: BlockLevel::Drain,
            ..renewed
        }
    );
    open(&mut engine);
    control(
        &mut engine,
        maintenance(
            MaintenanceAction::Block,
            Some(BlockLevel::Drain),
            "upgrade-2",
        ),
    );
    assert_eq!(read_mark(&sim.state).unwrap().unwrap().owner, "upgrade-2");
}

#[test]
fn a_block_needs_a_level_and_a_local_caller() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let mut code = |request, caller| {
        engine
            .control(Message::Request(request), caller)
            .unwrap_err()
            .code()
    };
    let block = |level| maintenance(MaintenanceAction::Block, level, "upgrade-1");
    assert_eq!(code(block(None), CallerKind::Local), "bad_request");
    for request in [
        block(Some(BlockLevel::Drain)),
        maintenance(MaintenanceAction::Open, None, "upgrade-1"),
        maintenance(MaintenanceAction::Show, None, ""),
    ] {
        assert_eq!(code(request, CallerKind::Remote), "forbidden");
    }
    assert_eq!(read_mark(&sim.state).unwrap(), None);
}

#[test]
fn show_tells_the_present_block_to_anyone_local() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let show = |engine: &mut Engine| {
        let Response::Applied { op, detail } =
            control(engine, maintenance(MaintenanceAction::Show, None, ""))
        else {
            panic!("applied")
        };
        assert_eq!(op, "maintenance_show");
        detail
    };
    assert_eq!(show(&mut engine), "open");
    block(&mut engine, BlockLevel::Stop);
    assert_eq!(
        show(&mut engine),
        "nothing new is accepted or started until 2026-12-11T00:20:00Z; set by upgrade-1: aspc \
         upgrade"
    );
}

#[test]
fn an_unreadable_mark_blocks_for_twenty_minutes_from_its_own_change() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let path = sim.state.join("maintenance.json");
    let epoch = SystemTime::try_from(sim_support::EPOCH.parse::<Timestamp>().unwrap()).unwrap();
    fs::write(&path, "{\"owner\":").unwrap();
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(epoch)
        .unwrap();
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 20 * MINUTE - 1);
    assert_eq!(
        refused(&mut engine),
        Some(refused_until("2026-12-11T00:20:00Z"))
    );
    assert_eq!(sim.spawner.spawns().len(), 0);
    for action in [MaintenanceAction::Block, MaintenanceAction::Open] {
        let error = engine
            .control(
                Message::Request(maintenance(action, Some(BlockLevel::Drain), "upgrade-1")),
                CallerKind::Local,
            )
            .unwrap_err();
        assert!(matches!(&error, EngineError::BlockedBy { owner: None, .. }));
        assert_eq!(error.code(), "forbidden");
    }
    assert!(path.exists());
    sim.tick(&mut engine, 1);
    assert_eq!(refused(&mut engine), None);
    assert!(!path.exists());
    assert_eq!(sim.spawner.spawns().len(), 1);
}

#[test]
fn a_mark_that_cannot_be_removed_neither_blocks_nor_stops_the_engine() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let path = sim.state.join("maintenance.json");
    fs::create_dir(&path).unwrap();
    File::open(&path)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH)
        .unwrap();
    let (_, events) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(refused(&mut engine), None);
    sim.finish(sim.spawner.spawns()[0].pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
}

#[test]
fn an_unreadable_mark_from_ahead_of_the_clock_blocks_no_longer_than_twenty_minutes() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let path = sim.state.join("maintenance.json");
    let epoch = SystemTime::try_from(sim_support::EPOCH.parse::<Timestamp>().unwrap()).unwrap();
    fs::write(&path, "{\"owner\":").unwrap();
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(epoch + Duration::from_millis(19 * MINUTE))
        .unwrap();
    assert_eq!(
        refused(&mut engine),
        Some(refused_until("2026-12-11T00:20:00Z"))
    );
    sim.tick(&mut engine, 20 * MINUTE - 1);
    assert!(refused(&mut engine).is_some());
    sim.tick(&mut engine, 1);
    assert_eq!(refused(&mut engine), None);
    assert!(!path.exists());
}

#[test]
fn a_fail_fast_run_that_waits_is_told_during_stop() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = engine
        .submit_run(sim.run(1, 1, true, true), sim.stdio())
        .unwrap();
    let events = engine.attach(id, None).unwrap();
    block(&mut engine, BlockLevel::Stop);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Queued, 75));
    assert_eq!(waits(&engine), [("hold".into(), UPGRADING.into())]);
}
