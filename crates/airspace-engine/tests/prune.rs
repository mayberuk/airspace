mod sim_support;

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use airspace_engine::{Engine, EngineDeps, EngineError};
use airspace_host::fake::{FakeClock, FakeSpawner};
use airspace_host::{Channel, Clock};
use airspace_model::RequestId;
use airspace_proto::{Finish, Guard, Message, Outcome, PendingProposal, Request, Response};
use airspace_store::LedgerRecord;
use jiff::Timestamp;
use sim_support::{Sim, control, outcome};

const SECOND: u64 = 1_000;
const HOUR: u64 = 3_600 * SECOND;
const DAY: u64 = 24 * HOUR;
const UNIT: &str = "version = 1\n[steps.unit]\nrun = 'test {units}'\nunits = ['*.case']\nshards = 2\n\
                    [gates]\ndefault = ['unit']\n";

const TWO_STEPS: &str = "version = 1\n[steps.first]\nrun = 'run-first'\n[steps.second]\n\
                         run = 'run-second'\nneeds = ['first']\n[gates]\ndefault = ['second']\n";

/// The fake clock, with a wall time that can go back and readings that can take time.
struct Unsteady {
    clock: Arc<FakeClock>,
    behind_ms: AtomicU64,
    per_reading_ms: AtomicU64,
}

impl Clock for Unsteady {
    fn now_ms(&self) -> u64 {
        self.clock.advance(Duration::from_millis(
            self.per_reading_ms.load(Ordering::SeqCst),
        ));
        self.clock.now_ms()
    }

    fn wall(&self) -> SystemTime {
        self.clock.wall() - Duration::from_millis(self.behind_ms.load(Ordering::SeqCst))
    }
}

fn unsteady(sim: &Sim) -> (Arc<Unsteady>, Engine) {
    let (clock, engine) = open_behind(sim, 0);
    (clock, engine.unwrap())
}

fn open_behind(sim: &Sim, behind_ms: u64) -> (Arc<Unsteady>, Result<Engine, EngineError>) {
    let clock = Arc::new(Unsteady {
        clock: sim.clock.clone(),
        behind_ms: AtomicU64::new(behind_ms),
        per_reading_ms: AtomicU64::new(0),
    });
    let engine = Engine::open(EngineDeps {
        clock: clock.clone(),
        ..sim.deps()
    });
    (clock, engine)
}

/// A run that ended now, with nobody attached.
fn ended_run(sim: &Sim, engine: &mut Engine) -> RequestId {
    let (id, events) = sim.submit_run(engine, 1, 1);
    sim.tick(engine, 1);
    sim.finish(sim.spawner.spawns().last().unwrap().pid, 0);
    sim.tick(engine, 0);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
    engine.detach(id.clone()).unwrap();
    assert!(folder(sim, &id).is_dir());
    id
}

fn folder(sim: &Sim, id: &RequestId) -> PathBuf {
    sim.state.join("runs").join(id.as_str())
}

fn left(sim: &Sim) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(sim.state.join("runs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// How much the engine holds of requests, jobs, waits, submissions and forgotten requests.
fn remembered(engine: &Engine) -> [usize; 5] {
    engine.remembered().map(|(_, count)| count)
}

fn unexplained(engine: &Engine) -> Option<String> {
    engine
        .doctor_facts()
        .checks
        .into_iter()
        .find(|check| check.name == "run-folders")
        .map(|check| check.detail)
}

fn repro(id: &RequestId) -> Request {
    Request::SubmitRepro {
        submission_token: None,
        id: id.to_string(),
        step: None,
        shard: 1,
        label: None,
    }
}

#[test]
fn a_folder_goes_when_its_run_ended_seven_days_ago_and_not_a_second_earlier() {
    for (age, kept) in [(7 * DAY - SECOND, true), (7 * DAY, false)] {
        let sim = Sim::new("", None);
        let mut engine = sim.open();
        let id = ended_run(&sim, &mut engine);
        sim.tick(&mut engine, age);
        assert_eq!(folder(&sim, &id).exists(), kept, "{age}");
    }
}

#[test]
fn a_pruned_run_keeps_its_history_and_its_token() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let mut request = sim.run(1, 1, false, true);
    let Request::SubmitRun {
        submission_token, ..
    } = &mut request
    else {
        unreachable!()
    };
    *submission_token = Some("only-once".into());
    let hold = Request::HoldStarts {
        for_ms: None,
        until: None,
    };
    control(&mut engine, hold);
    let id = engine.submit_run(request.clone(), sim.stdio()).unwrap();
    engine.attach(id.clone(), None).unwrap();
    sim.tick(&mut engine, 1);
    control(&mut engine, Request::ReleaseStarts {});
    sim.tick(&mut engine, 1);
    sim.finish(sim.spawner.spawns()[0].pid, 3);
    sim.tick(&mut engine, 1);
    engine.detach(id.clone()).unwrap();
    let ledger = sim.rows("ledger.jsonl").len();
    let active = sim.state.join("waits.jsonl");
    let older = sim.state.join("waits.jsonl.1");
    let log = fs::read_to_string(&active).unwrap();
    let (first, last) = log.split_once('\n').unwrap();
    let first = format!("{first}\n");
    fs::write(&older, &first).unwrap();
    fs::write(&active, last).unwrap();
    sim.tick(&mut engine, 7 * DAY - HOUR);
    assert_eq!(remembered(&engine), [1, 0, 0, 1, 0]);
    sim.tick(&mut engine, HOUR);
    assert_eq!(left(&sim), [""; 0]);
    assert_eq!(remembered(&engine), [0, 0, 0, 1, 1]);
    assert_eq!(sim.rows("ledger.jsonl").len(), ledger);
    assert_eq!(fs::read_to_string(&older).unwrap(), first);
    assert_eq!(fs::read_to_string(&active).unwrap(), last);

    drop(engine);
    let mut engine = sim.open();
    assert_eq!(remembered(&engine), [0, 0, 0, 1, 1]);
    sim.tick(&mut engine, HOUR);
    assert_eq!(left(&sim), [""; 0]);
    assert_eq!(
        engine.existing_submission(&request).unwrap(),
        Some(id.clone())
    );
    let Response::Why { finish, .. } = control(&mut engine, Request::Why { id: id.to_string() })
    else {
        panic!("why")
    };
    let finish = finish.unwrap();
    assert_eq!(
        (finish.outcome, finish.exit_code, finish.run_dir_gone),
        (Outcome::Failed, Some(3), true)
    );
    assert_eq!(finish.run_dir, folder(&sim, &id).display().to_string());
    let error = engine.refuse_pruned_repro(&repro(&id)).unwrap_err();
    assert_eq!(error.code(), "bad_request");
    assert!(
        error
            .to_string()
            .starts_with(&format!("the files of {id} are gone")),
        "{error}"
    );

    drop(engine);
    fs::write(&sim.config, "[sampler]\nrotate_bytes = '1KiB'\n").unwrap();
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 24 * DAY);
    drop(engine);
    assert_eq!(sim.rows("ledger.jsonl"), [] as [serde_json::Value; 0]);
    assert!(
        sim.rows("waits.jsonl")
            .iter()
            .any(|row| row["id"] == id.as_str())
    );
    assert_eq!(remembered(&sim.open()), [0; 5]);
}

/// A gate whose second step failed with code 4, with nobody attached.
fn failed_gate(sim: &Sim, engine: &mut Engine) -> RequestId {
    sim.declaration(TWO_STEPS);
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    for code in [0, 4] {
        sim.tick(engine, 1);
        sim.finish(sim.spawner.spawns().last().unwrap().pid, code);
    }
    sim.tick(engine, 1);
    id
}

fn finish(engine: &mut Engine, id: &RequestId) -> Finish {
    let Response::Why { finish, .. } = control(engine, Request::Why { id: id.to_string() }) else {
        panic!("why")
    };
    *finish.expect("an ended request")
}

fn failed_shard(finish: &Finish) -> (Option<&str>, Option<u32>, &str) {
    let [shard] = &finish.shards[..] else {
        panic!("one failed shard, {finish:?}");
    };
    (shard.step.as_deref(), shard.shard, &shard.cause)
}

#[test]
fn an_expired_result_leaves_its_steps_to_the_ledger_and_is_told_as_before() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = failed_gate(&sim, &mut engine);
    let before = finish(&mut engine, &id);
    let failed = (Some("second"), Some(1), "the command exited with code 4");
    assert_eq!(failed_shard(&before), failed);
    let ledger = sim.rows("ledger.jsonl");

    sim.tick(&mut engine, DAY - 1);
    assert_eq!(engine.held_history().1, 2, "the result is still promised");
    sim.tick(&mut engine, 1);
    assert_eq!(
        engine.held_history().1,
        0,
        "retention ended between pruning passes"
    );
    let held = engine.held_gate_result(&id).unwrap();
    assert_eq!((held.outcome, held.exit_code), (Outcome::Failed, 1));
    assert_eq!(held.finished_at, "2026-12-11T00:00:00.003Z");
    sim.tick(&mut engine, HOUR);
    assert_eq!(remembered(&engine)[0], 1);
    assert_eq!(engine.held_history().1, 0);
    assert_eq!(finish(&mut engine, &id), before);
    assert_eq!(
        (before.outcome, before.exit_code),
        (Outcome::Failed, Some(1))
    );
    assert_eq!(sim.rows("ledger.jsonl"), ledger);
}

#[test]
fn a_result_whose_end_the_ledger_lacks_stays_whole() {
    let sim = Sim::new("", None);
    sim.declaration(TWO_STEPS);
    let mut engine = sim.open();
    engine.ledger_mut().fail_next_append("job_queued");
    engine.ledger_mut().fail_next_append("request_finished");
    let mut request = sim.gate(Guard::Off);
    let Request::SubmitGate {
        submission_token, ..
    } = &mut request
    else {
        unreachable!()
    };
    *submission_token = Some("cut-short".into());
    engine.submit_gate(request).unwrap_err();
    let id = engine.submission_id("cut-short", None).unwrap();
    let before = finish(&mut engine, &id);
    let steps = engine.held_history().1;
    assert_eq!(steps, 2);

    sim.tick(&mut engine, 2 * DAY);
    sim.tick(&mut engine, HOUR);
    assert_eq!(engine.held_history().1, steps);
    assert_eq!(finish(&mut engine, &id), before);
}

#[test]
fn an_expired_gate_whose_folder_is_there_can_be_repeated() {
    for reopen in [false, true] {
        let sim = Sim::new("", None);
        let mut engine = sim.open();
        let id = failed_gate(&sim, &mut engine);
        sim.tick(&mut engine, 2 * DAY);
        if reopen {
            drop(engine);
            engine = sim.open();
        }
        assert_eq!(engine.held_history().1, 0, "{reopen}");
        let mut request = repro(&id);
        let Request::SubmitRepro { step, .. } = &mut request else {
            unreachable!()
        };
        *step = Some("second".into());
        engine.refuse_pruned_repro(&request).unwrap();
        engine.submit_repro(request).unwrap();
        sim.tick(&mut engine, 1);
        let spawns = sim.spawner.spawns();
        assert_eq!(spawns.len(), 3, "{reopen}");
        assert_eq!(spawns[2].command, "run-second", "{reopen}");
    }
}

#[test]
fn proposals_no_client_took_are_stored_by_a_start_after_the_result_expired() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = gate_with_a_proposal(&sim, &mut engine, Guard::Write);
    assert_eq!(pending(&sim, &mut engine), []);
    drop(engine);
    sim.clock.advance(Duration::from_millis(2 * DAY));

    let mut engine = sim.open();
    let listed = pending(&sim, &mut engine);
    assert_eq!(listed.len(), 1);
    assert_eq!(
        (listed[0].gate.as_str(), listed[0].unit.as_str()),
        (id.as_str(), "one.case")
    );
    assert_eq!(engine.held_history().1, 0);
}

#[test]
fn a_run_is_forgotten_only_when_nobody_can_ask_for_its_details() {
    for (case, missing) in [
        ("folder retained", false),
        ("folder missing before expiration", true),
    ] {
        let sim = Sim::new("[queue]\nresult_retention = '240h'\n", None);
        let mut engine = sim.open();
        let id = ended_run(&sim, &mut engine);
        if missing {
            fs::remove_dir_all(folder(&sim, &id)).unwrap();
        }
        sim.tick(&mut engine, 8 * DAY);
        assert_eq!(remembered(&engine)[0], 1, "{case}");
        sim.tick(&mut engine, 2 * DAY);
        assert_eq!(remembered(&engine)[0], 0, "{case}");
    }

    // Something is in the place of its folder.
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = ended_run(&sim, &mut engine);
    fs::remove_dir_all(folder(&sim, &id)).unwrap();
    symlink(sim.dir.path(), folder(&sim, &id)).unwrap();
    sim.tick(&mut engine, 8 * DAY);
    assert_eq!(remembered(&engine)[0], 1);
    fs::remove_file(folder(&sim, &id)).unwrap();
    sim.tick(&mut engine, HOUR);
    assert_eq!(remembered(&engine)[0], 0);
}

#[test]
fn a_repro_is_refused_only_when_the_files_are_gone() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = ended_run(&sim, &mut engine);
    engine.refuse_pruned_repro(&repro(&id)).unwrap();
    engine
        .refuse_pruned_repro(&repro(&RequestId("r-missing".into())))
        .unwrap();
}

#[test]
fn work_that_has_not_ended_keeps_its_folder_whatever_its_age() {
    const SETUP: &str = "version = 1\n[resources.db]\nsetup = 'make {name}'\n\
                         teardown = 'drop {name}'\n[steps.unit]\nrun = 'unit'\nuses = ['db']\n\
                         [gates]\ndefault = ['unit']\n";
    let sim = Sim::new("[resources]\nsetup_timeout = '720h'\n", None);
    sim.declaration(SETUP);
    let mut engine = sim.open();
    let (running, _running) = sim.submit_run(&mut engine, 1, 1);
    let in_setup = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let _in_setup = engine.attach(in_setup.clone(), None).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 2);
    control(
        &mut engine,
        Request::HoldStarts {
            for_ms: None,
            until: None,
        },
    );
    let queued = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let _queued = engine.attach(queued.clone(), None).unwrap();
    sim.tick(&mut engine, 10 * DAY);
    for id in [running, in_setup, queued] {
        assert!(folder(&sim, &id).is_dir(), "{id}");
    }
    assert_eq!(unexplained(&engine), None);
}

#[test]
fn a_retained_result_keeps_the_folder() {
    let sim = Sim::new("[queue]\nresult_retention = '216h'\n", None);
    let mut engine = sim.open();
    let id = ended_run(&sim, &mut engine);
    sim.tick(&mut engine, 9 * DAY - SECOND);
    assert!(folder(&sim, &id).is_dir());
    sim.tick(&mut engine, HOUR);
    assert!(!folder(&sim, &id).exists());
}

#[test]
fn a_client_that_still_reads_the_output_keeps_the_folder() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let (_unread, stdout) = std::io::pipe().unwrap();
    let [stdin, _, stderr] = sim.stdio();
    let id = engine
        .submit_run(sim.run(1, 1, false, true), [stdin, stdout.into(), stderr])
        .unwrap();
    sim.tick(&mut engine, 1);
    let pid = sim.spawner.spawns()[0].pid;
    assert!(
        sim.spawner
            .push_output(pid, Channel::Stdout, &vec![b'x'; 1 << 20])
    );
    sim.finish(pid, 0);
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 8 * DAY);
    assert!(folder(&sim, &id).is_dir());
    assert_eq!(remembered(&engine)[0], 1);
    engine.detach(id.clone()).unwrap();
    sim.tick(&mut engine, HOUR);
    assert!(!folder(&sim, &id).exists());
    assert_eq!(remembered(&engine)[0], 0);
}

#[test]
fn a_live_process_of_the_run_keeps_the_folder() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = ended_run(&sim, &mut engine);
    let pid = sim.spawner.spawns()[0].pid;
    sim.host
        .set_start_token(pid, Some(FakeSpawner::start_token_for(pid)));
    sim.tick(&mut engine, 8 * DAY);
    assert!(folder(&sim, &id).is_dir());
    let mut reused = FakeSpawner::start_token_for(pid);
    reused.starttime += 1;
    sim.host.set_start_token(pid, Some(reused));
    sim.tick(&mut engine, HOUR);
    assert!(!folder(&sim, &id).exists());
}

#[test]
fn a_repro_in_progress_keeps_the_runs_it_repeats() {
    let sim = Sim::new("[queue]\nresult_retention = '720h'\n", None);
    sim.declaration(UNIT);
    fs::write(sim.repo.join("one.case"), "").unwrap();
    let mut engine = sim.open();
    let finish_last = |engine: &mut Engine| {
        sim.tick(engine, 1);
        sim.finish(sim.spawner.spawns().last().unwrap().pid, 0);
        sim.tick(engine, 1);
    };
    let gate = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    finish_last(&mut engine);
    let first = engine.submit_repro(repro(&gate)).unwrap();
    finish_last(&mut engine);
    let second = engine.submit_repro(repro(&first)).unwrap();
    let _second = engine.attach(second.clone(), None).unwrap();
    sim.tick(&mut engine, 1);
    let ids = [&gate, &first, &second].map(|id| folder(&sim, id));
    drop(engine);
    fs::write(&sim.config, "").unwrap();

    let mut engine = sim.open();
    sim.tick(&mut engine, 8 * DAY);
    assert_eq!(ids.each_ref().map(|path| path.is_dir()), [true; 3]);
    sim.finish(sim.spawner.spawns().last().unwrap().pid, 0);
    sim.tick(&mut engine, HOUR);
    assert_eq!(
        ids.each_ref().map(|path| path.is_dir()),
        [false, false, true]
    );
    assert_eq!(remembered(&engine)[0], 3, "the repro can be repeated");
    for (later, held) in [(8 * DAY, 2), (HOUR, 1), (HOUR, 0)] {
        sim.tick(&mut engine, later);
        assert_eq!(remembered(&engine)[0], held);
    }
}

fn pending(sim: &Sim, engine: &mut Engine) -> Vec<PendingProposal> {
    let repo = sim.repo.display().to_string();
    let Response::Serial(serial) = control(engine, Request::SerialList { repo }) else {
        panic!("serial")
    };
    serial.proposals
}

/// A gate with one unit that failed beside another and passed alone.
fn gate_with_a_proposal(sim: &Sim, engine: &mut Engine, guard: Guard) -> RequestId {
    sim.declaration(UNIT);
    for unit in ["one.case", "two.case"] {
        fs::write(sim.repo.join(unit), "").unwrap();
    }
    let id = engine.submit_gate(sim.gate(guard)).unwrap();
    let before = sim.spawner.spawns().len();
    sim.tick(engine, 1);
    let spawns = sim.spawner.spawns();
    let [first, second] = &spawns[before..] else {
        panic!("expected two parallel shards");
    };
    let (failed, passed) = if first.command.contains("one.case") {
        (first, second)
    } else {
        (second, first)
    };
    sim.finish(failed.pid, 1);
    sim.tick(engine, 1);
    sim.finish(passed.pid, 0);
    sim.tick(engine, 1);
    sim.finish(sim.spawner.spawns().last().unwrap().pid, 0);
    sim.tick(engine, 1);
    id
}

fn dismiss(sim: &Sim, engine: &mut Engine) {
    control(
        engine,
        Request::SerialDismiss {
            repo: sim.repo.display().to_string(),
            step: "unit".into(),
            unit: "one.case".into(),
        },
    );
}

#[test]
fn a_proposal_that_cites_the_gate_keeps_its_folder() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = gate_with_a_proposal(&sim, &mut engine, Guard::Report);
    sim.tick(&mut engine, 8 * DAY);
    assert_eq!(pending(&sim, &mut engine).len(), 1);
    assert!(folder(&sim, &id).is_dir());
    dismiss(&sim, &mut engine);
    sim.tick(&mut engine, HOUR);
    assert!(!folder(&sim, &id).exists());
}

#[test]
fn a_dismissed_proposal_stays_dismissed_after_its_gate_is_pruned() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = gate_with_a_proposal(&sim, &mut engine, Guard::Write);
    sim.tick(&mut engine, DAY);
    assert_eq!(pending(&sim, &mut engine).len(), 1);
    dismiss(&sim, &mut engine);
    sim.tick(&mut engine, 7 * DAY);
    assert!(!folder(&sim, &id).exists());
    for _ in 0..2 {
        drop(engine);
        engine = sim.open();
        assert_eq!(pending(&sim, &mut engine), []);
        assert!(!folder(&sim, &id).exists());
    }
}

#[test]
fn dismissing_a_proposal_clears_retained_unclaimed_write_results() {
    let sim = Sim::new("[sampler]\nrotate_bytes = '1KiB'\n", None);
    let mut engine = sim.open();
    let report = gate_with_a_proposal(&sim, &mut engine, Guard::Report);
    sim.tick(&mut engine, 7 * DAY);
    let to_attach = gate_with_a_proposal(&sim, &mut engine, Guard::Write);
    gate_with_a_proposal(&sim, &mut engine, Guard::Write);
    let listed = pending(&sim, &mut engine);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].gate, report.as_str());
    dismiss(&sim, &mut engine);
    for _ in 0..160 {
        engine
            .ledger_mut()
            .append(&LedgerRecord::DaemonStarted {
                ts: Timestamp::try_from(sim.clock.wall()).unwrap(),
                pid: std::process::id(),
            })
            .unwrap();
    }
    sim.tick(&mut engine, HOUR);
    assert!(!folder(&sim, &report).exists());
    assert!(
        !sim.rows("ledger.jsonl")
            .iter()
            .any(|row| row["rec"]["type"] == "proposal_pending")
    );

    drop(engine);
    let mut engine = sim.open();
    let events = engine.attach(to_attach, None).unwrap();
    let proposals = events.try_iter().find_map(|event| match event {
        Message::Response(Response::GateFinished { result, .. }) => Some(result.serial_proposals),
        _ => None,
    });
    assert_eq!(proposals, Some(vec![]));
    sim.tick(&mut engine, DAY);
    assert_eq!(pending(&sim, &mut engine), []);
    let fresh = gate_with_a_proposal(&sim, &mut engine, Guard::Report);
    let listed = pending(&sim, &mut engine);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].gate, fresh.as_str());
}

#[test]
fn a_start_that_retains_a_pruned_run_and_gate_again_still_opens() {
    for (retention, behind) in [("720h", 0), ("24h", 9 * DAY), ("24h", 3 * DAY)] {
        let sim = Sim::new("", None);
        let mut engine = sim.open();
        ended_run(&sim, &mut engine);
        gate_with_a_proposal(&sim, &mut engine, Guard::Write);
        sim.tick(&mut engine, DAY);
        dismiss(&sim, &mut engine);
        sim.tick(&mut engine, 7 * DAY);
        assert_eq!(left(&sim), [""; 0]);
        drop(engine);
        let config = format!("[queue]\nresult_retention = '{retention}'\n");
        fs::write(&sim.config, config).unwrap();

        let (_, engine) = open_behind(&sim, behind);
        let mut engine = engine.unwrap_or_else(|error| panic!("{retention} {behind}: {error}"));
        sim.tick(&mut engine, HOUR);
        assert_eq!(pending(&sim, &mut engine), [], "{retention} {behind}");
        assert_eq!(left(&sim), [""; 0]);
    }
}

#[test]
fn a_folder_that_cannot_be_removed_is_logged_with_its_path() {
    const CHILD: &str = "AIRSPACE_TEST_PRUNE_LOG";
    if std::env::var_os(CHILD).is_some() {
        let sim = Sim::new("", None);
        let mut engine = sim.open();
        let id = ended_run(&sim, &mut engine);
        let outside = sim.dir.path().join("outside");
        fs::rename(folder(&sim, &id), &outside).unwrap();
        symlink(&outside, folder(&sim, &id)).unwrap();
        sim.tick(&mut engine, 8 * DAY);
        println!("FOLDER={}", folder(&sim, &id).display());
        return;
    }
    // Run again in its own process, because the engine logs to stderr.
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "a_folder_that_cannot_be_removed_is_logged_with_its_path",
            "--exact",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}{stderr}");
    let folder = stdout.split_once("FOLDER=").unwrap().1.lines().next();
    let warning = format!("airspace: warning: could not remove {}: ", folder.unwrap());
    assert!(stderr.contains(&warning), "{stderr}");
}

#[test]
fn a_folder_the_ledger_does_not_name_is_kept_and_counted() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = ended_run(&sim, &mut engine);
    for name in ["notes", "r-20200101T000000-0001", ".pruned-r-unknown"] {
        fs::create_dir(sim.state.join("runs").join(name)).unwrap();
    }
    fs::write(sim.state.join("runs/a-file"), "").unwrap();
    sim.tick(&mut engine, 8 * DAY);
    assert_eq!(
        left(&sim),
        [
            ".pruned-r-unknown",
            "a-file",
            "notes",
            "r-20200101T000000-0001"
        ]
    );
    assert!(!folder(&sim, &id).exists());
    let counted = Some(format!(
        "3 folders in {} are kept, because the ledger does not name their run",
        sim.state.join("runs").display()
    ));
    assert_eq!(unexplained(&engine), counted);
    sim.tick(&mut engine, HOUR);
    assert_eq!(unexplained(&engine), counted);
}

#[test]
fn a_link_in_place_of_a_folder_is_left_alone_and_tried_again() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = ended_run(&sim, &mut engine);
    let next = ended_run(&sim, &mut engine);
    let outside = sim.dir.path().join("outside");
    fs::rename(folder(&sim, &id), &outside).unwrap();
    fs::write(outside.join("precious"), "kept").unwrap();
    symlink(&outside, folder(&sim, &id)).unwrap();
    sim.tick(&mut engine, 8 * DAY);
    assert_eq!(
        fs::read_to_string(outside.join("precious")).unwrap(),
        "kept"
    );
    assert_eq!(left(&sim), [id.as_str()]);
    assert!(!folder(&sim, &next).exists());

    fs::remove_file(folder(&sim, &id)).unwrap();
    fs::rename(&outside, folder(&sim, &id)).unwrap();
    sim.tick(&mut engine, HOUR - 1);
    assert_eq!(left(&sim), [id.as_str()]);
    sim.tick(&mut engine, 1);
    assert_eq!(left(&sim), [""; 0]);
}

#[test]
fn links_inside_a_folder_go_without_what_they_point_to() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = ended_run(&sim, &mut engine);
    let outside = sim.dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("precious"), "kept").unwrap();
    let inside = folder(&sim, &id).join("sub");
    fs::create_dir(&inside).unwrap();
    symlink(&outside, inside.join("folder")).unwrap();
    symlink(outside.join("precious"), folder(&sim, &id).join("file")).unwrap();
    sim.tick(&mut engine, 8 * DAY);
    assert_eq!(left(&sim), [""; 0]);
    assert_eq!(
        fs::read_to_string(outside.join("precious")).unwrap(),
        "kept"
    );
}

#[test]
fn a_link_in_place_of_the_runs_folder_is_not_followed() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = ended_run(&sim, &mut engine);
    let outside = sim.dir.path().join("outside");
    fs::rename(sim.state.join("runs"), &outside).unwrap();
    symlink(&outside, sim.state.join("runs")).unwrap();
    sim.tick(&mut engine, 8 * DAY);
    assert!(outside.join(id.as_str()).is_dir());
}

#[test]
fn a_read_only_subfolder_does_not_stop_the_removal() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = ended_run(&sim, &mut engine);
    let locked = folder(&sim, &id).join("locked");
    fs::create_dir(&locked).unwrap();
    fs::write(locked.join("log"), "x").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    sim.tick(&mut engine, 8 * DAY);
    assert_eq!(left(&sim), [""; 0]);
}

#[test]
fn a_half_removed_run_is_finished_after_a_restart() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let id = ended_run(&sim, &mut engine);
    sim.tick(&mut engine, 2 * DAY);
    fs::rename(
        folder(&sim, &id),
        sim.state.join("runs").join(format!(".pruned-{id}")),
    )
    .unwrap();
    drop(engine);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    assert_eq!(left(&sim), [""; 0]);
}

#[test]
fn a_clock_that_goes_back_keeps_the_folder_until_it_is_right_again() {
    let sim = Sim::new("", None);
    let (clock, mut engine) = unsteady(&sim);
    let id = ended_run(&sim, &mut engine);
    clock.behind_ms.store(9 * DAY, Ordering::SeqCst);
    sim.tick(&mut engine, 8 * DAY);
    assert!(folder(&sim, &id).is_dir());
    clock.behind_ms.store(0, Ordering::SeqCst);
    sim.tick(&mut engine, HOUR);
    assert!(!folder(&sim, &id).exists());
}

#[test]
fn a_pass_removes_fifty_folders_and_the_next_comes_an_hour_later() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let ids: Vec<_> = (0..120).map(|_| ended_run(&sim, &mut engine)).collect();
    let mut wait = 7 * DAY;
    for gone in [50, 100, 120] {
        sim.tick(&mut engine, wait);
        for (index, id) in ids.iter().enumerate() {
            assert_eq!(
                folder(&sim, id).exists(),
                index >= gone,
                "{index} of {gone}"
            );
        }
        sim.tick(&mut engine, HOUR - 1);
        assert_eq!(left(&sim).len(), 120 - gone);
        wait = 1;
    }
}

#[test]
fn a_pass_stops_after_fifty_milliseconds_and_goes_on_at_the_next_tick() {
    let sim = Sim::new("", None);
    let (clock, mut engine) = unsteady(&sim);
    let id = ended_run(&sim, &mut engine);
    let next = ended_run(&sim, &mut engine);
    for index in 0..30 {
        fs::write(folder(&sim, &id).join(format!("log-{index}")), "x").unwrap();
    }
    let files = fs::read_dir(folder(&sim, &id)).unwrap().count();
    let aside = sim.state.join("runs").join(format!(".pruned-{id}"));
    sim.clock.advance(Duration::from_millis(8 * DAY));
    clock.per_reading_ms.store(10, Ordering::SeqCst);
    sim.tick(&mut engine, 0);
    assert!(!folder(&sim, &id).exists());
    assert!(folder(&sim, &next).is_dir());
    assert_eq!(fs::read_dir(&aside).unwrap().count(), files - 5);
    let mut ticks = 1;
    while !left(&sim).is_empty() {
        sim.tick(&mut engine, 0);
        ticks += 1;
        assert!(ticks < 60, "{:?}", left(&sim));
    }
    assert!(ticks >= files / 5, "{ticks} for {files}");
}
