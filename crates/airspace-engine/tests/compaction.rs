mod sim_support;

use std::fs;
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc::Receiver;

use airspace_engine::{CallerInfo, CallerKind, Engine, EngineError};
use airspace_host::Clock;
use airspace_model::RequestId;
use airspace_proto::{Finish, Guard, Message, Outcome, Request, Response};
use airspace_store::ledger::CompactionFailure;
use airspace_store::{Ledger, LedgerRecord};
use serde_json::{Value, json};
use sim_support::{KeptInputs, Sim, control, outcome};

const SECOND: u64 = 1_000;
const HOUR: u64 = 3_600 * SECOND;
const DAY: u64 = 24 * HOUR;
/// A daemon that took over running work starts nothing new before this.
const SETTLED: u64 = 31 * SECOND;
const SMALL: &str = "[sampler]\nrotate_bytes = '16KiB'\n";
const TINY: &str = "[sampler]\nrotate_bytes = '1KiB'\n";
const NEVER: &str = "[sampler]\nrotate_bytes = '1GiB'\n";
const POOL: &str = "[resources]\nidle_teardown = '720h'\n";
const STEPS: &str = "version = 1\n[resources.db]\nsetup = 'make {name}'\nteardown = 'drop {name}'\n\
     [steps.unit]\nrun = 'unit'\n[steps.stored]\nrun = 'stored'\nuses = ['db']\n\
     [gates]\ndefault = ['unit']\nwarm = ['stored']\n";

fn with_token(mut request: Request, token: &str) -> Request {
    let (Request::SubmitRun {
        submission_token, ..
    }
    | Request::SubmitGate {
        submission_token, ..
    }) = &mut request
    else {
        unreachable!()
    };
    *submission_token = Some(token.into());
    request
}

fn token_run(sim: &Sim, token: &str) -> Request {
    with_token(sim.run(1, 1, false, true), token)
}

fn submit(sim: &Sim, engine: &mut Engine, request: &Request) -> Result<RequestId, EngineError> {
    match request {
        Request::SubmitRun { .. } => engine.submit_run(request.clone(), sim.stdio()),
        _ => engine.submit_gate(request.clone()),
    }
}

/// Runs a request to its end after its client left and came back a few times, and leaves nobody
/// attached.
fn finished(sim: &Sim, engine: &mut Engine, request: &Request, code: i32) -> RequestId {
    let id = submit(sim, engine, request).unwrap();
    let mut events = engine.attach(id.clone(), None).unwrap();
    sim.tick(engine, 1);
    for _ in 0..6 {
        engine.detach(id.clone()).unwrap();
        events = engine.attach(id.clone(), None).unwrap();
    }
    sim.finish(sim.spawner.spawns().last().unwrap().pid, code);
    sim.tick(engine, 1);
    assert_eq!(outcome(&events).1, code);
    engine.detach(id.clone()).unwrap();
    id
}

fn finished_runs(sim: &Sim, engine: &mut Engine, count: u32) -> Vec<RequestId> {
    (0..count)
        .map(|index| finished(sim, engine, &token_run(sim, &format!("old-{index}")), 0))
        .collect()
}

fn archives(sim: &Sim) -> Vec<String> {
    let mut found: Vec<_> = fs::read_dir(&sim.state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with("ledger.") && name != "ledger.jsonl")
        .collect();
    found.sort();
    found
}

fn ledger_size(sim: &Sim) -> u64 {
    fs::metadata(sim.state.join("ledger.jsonl")).unwrap().len()
}

fn remembered(engine: &Engine, map: &str) -> usize {
    let counts = engine.remembered();
    counts.iter().find(|(name, _)| *name == map).unwrap().1
}

fn why(engine: &mut Engine, id: &RequestId) -> Response {
    control(engine, Request::Why { id: id.to_string() })
}

fn finish(engine: &mut Engine, id: &RequestId) -> Finish {
    let Response::Why { finish, .. } = why(engine, id) else {
        panic!("why")
    };
    *finish.expect("a finished request")
}

fn until_released(purpose: Option<&str>) -> Request {
    match purpose {
        None => Request::HoldStarts {
            for_ms: None,
            until: None,
        },
        Some(purpose) => Request::HoldThreads {
            purpose: purpose.into(),
            threads: 2,
            for_ms: Some(20 * DAY),
            until: None,
        },
    }
}

fn asked_by_aspc(engine: &mut Engine, request: Request) {
    let info = CallerInfo {
        uid: Some(1000),
        pid: Some(4121),
        client: Some("aspc".into()),
        reason: Some("testing".into()),
    };
    engine
        .control_as(Message::Request(request), CallerKind::Local, info)
        .unwrap();
}

/// A daemon with much finished work and some of every kind that still counts, seven days on.
struct World {
    sim: Sim,
    inputs: Arc<KeptInputs>,
    /// Finished more than seven days ago. Someone cancelled the first.
    old: Vec<RequestId>,
    /// Finished two days ago, so its result expired and its folder is still there.
    young: RequestId,
    running: RequestId,
    queued: RequestId,
    limited: RequestId,
    _events: Vec<Receiver<Message>>,
}

impl World {
    /// Lives through seven days in which `failure` ends the one compaction that has work to do.
    fn new(config: &str, failure: Option<CompactionFailure>) -> (Self, Engine) {
        let sim = Sim::new(&format!("{config}{POOL}"), None);
        sim.declaration(STEPS);
        let inputs = Arc::new(KeptInputs::default());
        let mut engine = sim.open_keeping(&inputs);
        control(&mut engine, until_released(None));
        let cancelled = submit(&sim, &mut engine, &token_run(&sim, "cancelled")).unwrap();
        sim.tick(&mut engine, 1);
        asked_by_aspc(
            &mut engine,
            Request::Cancel {
                id: cancelled.to_string(),
            },
        );
        control(&mut engine, Request::ReleaseStarts {});
        let mut old = vec![cancelled];
        old.extend(finished_runs(&sim, &mut engine, 14));
        sim.tick(&mut engine, 5 * DAY);
        assert!(ledger_size(&sim) > 16 * 1024);
        assert_eq!(archives(&sim), [""; 0], "every record still counts");

        let young = finished(&sim, &mut engine, &token_run(&sim, "young"), 3);
        let running = submit(&sim, &mut engine, &token_run(&sim, "running")).unwrap();
        sim.tick(&mut engine, 1);
        let mut warm = sim.gate(Guard::Off);
        let Request::SubmitGate { gate, .. } = &mut warm else {
            unreachable!()
        };
        *gate = "warm".into();
        submit(&sim, &mut engine, &warm).unwrap();
        sim.tick(&mut engine, 1);
        let setup = sim.spawner.spawns().last().unwrap().pid;
        assert!(sim.spawner.print_to_slot(setup, ""));
        sim.finish(setup, 0);
        sim.tick(&mut engine, 1);
        let unit = sim.spawner.spawns().last().unwrap().pid;
        assert_ne!(unit, setup);
        sim.finish(unit, 0);
        sim.tick(&mut engine, 1);

        asked_by_aspc(
            &mut engine,
            Request::ProfileUse {
                name: "desk".into(),
                for_ms: Some(20 * DAY),
                until: None,
            },
        );
        asked_by_aspc(&mut engine, until_released(None));
        asked_by_aspc(&mut engine, until_released(Some("build")));
        let queued = submit(&sim, &mut engine, &token_run(&sim, "queued")).unwrap();
        let limited = submit(&sim, &mut engine, &sim.gate(Guard::Off)).unwrap();
        asked_by_aspc(
            &mut engine,
            Request::Limit {
                id: limited.to_string(),
                threads: Some(3),
            },
        );
        let events = [&running, &queued, &limited]
            .map(|id| engine.attach(id.clone(), None).unwrap())
            .into();
        sim.tick(&mut engine, 1);
        if let Some(failure) = failure {
            engine.ledger_mut().fail_next_compaction(failure);
        }
        sim.tick(&mut engine, 2 * DAY);
        let world = Self {
            sim,
            inputs,
            old,
            young,
            running,
            queued,
            limited,
            _events: events,
        };
        (world, engine)
    }

    fn live(&self) -> [&RequestId; 4] {
        [&self.young, &self.running, &self.queued, &self.limited]
    }

    /// What clients can see of the work and controls that still count.
    fn seen(&self, engine: &mut Engine) -> Vec<Value> {
        let mut replies = vec![
            control(engine, Request::Status {}),
            control(engine, Request::Queue {}),
        ];
        replies.extend(self.live().map(|id| why(engine, id)));
        let id = self.limited.to_string();
        replies.push(control(engine, Request::GateDetail { id }));
        let dir = self.sim.dir.path().to_str().unwrap();
        replies
            .iter()
            .map(|reply| {
                let text = serde_json::to_string(reply).unwrap().replace(dir, "<dir>");
                serde_json::from_str(&text).unwrap()
            })
            .collect()
    }

    /// The commands that ran, of those with an instance only the verb: its name holds a hash of
    /// the repository's temporary path.
    fn commands(&self) -> Vec<String> {
        let spawns = self.sim.spawner.spawns();
        spawns
            .into_iter()
            .map(|spawn| match spawn.command.split_once(" repo_") {
                Some((verb, _)) => verb.to_owned(),
                None => spawn.command,
            })
            .collect()
    }
}

#[test]
fn finished_requests_leave_the_maps_and_the_file_and_nothing_else_does() {
    let (world, mut engine) = World::new(SMALL, None);
    let count = |map| remembered(&engine, map);
    // The four that `live` names, and the gate whose instance is still set up.
    assert_eq!(count("requests"), 5);
    assert_eq!(count("forgotten"), 15);
    assert_eq!(count("jobs"), 3);
    assert!(count("waits") <= 5, "{}", count("waits"));

    let [archive] = &archives(&world.sim)[..] else {
        panic!("one archive, {:?}", archives(&world.sim));
    };
    let archived = fs::read_to_string(world.sim.state.join(archive)).unwrap();
    let kept = fs::read_to_string(world.sim.state.join("ledger.jsonl")).unwrap();
    assert!(kept.len() * 2 <= archived.len());
    let naming = |text: &str, id: &RequestId| -> Vec<String> {
        let own: Vec<_> = text
            .lines()
            .filter(|line| line.contains(id.as_str()))
            .collect();
        let jobs: Vec<String> = own
            .iter()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter_map(|row| Some(row["rec"]["job"]["id"].as_str()?.to_owned()))
            .collect();
        text.lines()
            .filter(|line| own.contains(line) || jobs.iter().any(|job| line.contains(job)))
            .map(str::to_owned)
            .collect()
    };
    for id in world.live() {
        assert!(naming(&archived, id).len() >= 3, "{id}");
        assert_eq!(naming(&kept, id), naming(&archived, id), "{id}");
    }
    for (index, id) in world.old.iter().enumerate() {
        let kinds: Vec<String> = naming(&kept, id)
            .iter()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .map(|row| row["rec"]["type"].as_str().unwrap().to_owned())
            .collect();
        let expected = ["request_submitted", "request_finished", "control"];
        assert_eq!(kinds, expected[..if index == 0 { 3 } else { 2 }], "{id}");
    }

    world.sim.tick(&mut engine, 23 * DAY);
    for id in &world.old {
        let error = engine.why(id.clone()).unwrap_err();
        assert_eq!(error.code(), "unknown_id", "{id}");
    }
    assert_eq!(remembered(&engine, "forgotten"), 1, "the young run");
}

#[test]
fn a_reopened_daemon_goes_on_as_it_would_have_without_a_compaction_and_wherever_one_died() {
    let resume = |config, failure| {
        let (world, mut engine) = World::new(config, failure);
        // An engine that died has nothing to say.
        let survived = matches!(failure, None | Some(CompactionFailure::DiskFull));
        let before = survived.then(|| world.seen(&mut engine));
        drop(engine);
        let mut engine = world.sim.open_keeping(&world.inputs);
        assert!(!world.sim.state.join("ledger.pending").exists());
        let reopened = world.seen(&mut engine);
        for (index, id) in world.old.iter().enumerate() {
            let cancelled = (Outcome::Cancelled, "cancelled by aspc (pid 4121): testing");
            let finish = finish(&mut engine, id);
            if index == 0 {
                assert_eq!((finish.outcome, finish.cause.as_str()), cancelled);
            } else {
                assert_eq!(
                    (finish.outcome, finish.exit_code),
                    (Outcome::Passed, Some(0))
                );
            }
            let token = match index {
                0 => "cancelled".into(),
                _ => format!("old-{}", index - 1),
            };
            assert_eq!(engine.submission_id(&token, None).unwrap(), *id);
        }
        control(&mut engine, Request::ReleaseStarts {});
        for id in [&world.queued, &world.limited] {
            engine.attach(id.clone(), None).unwrap();
        }
        world.sim.tick(&mut engine, SETTLED);
        (
            before,
            [reopened, world.seen(&mut engine)],
            world.commands(),
            archives(&world.sim).len(),
        )
    };
    let (before, seen, commands, archived) = resume(NEVER, None);
    assert_eq!(archived, 0);
    assert!(commands.iter().any(|command| command == "drop"));
    for (failure, archived) in [
        (None, 1),
        (Some(CompactionFailure::DiskFull), 0),
        (Some(CompactionFailure::DeathAfterWrite), 0),
        (Some(CompactionFailure::DeathAfterLink), 0),
        (Some(CompactionFailure::DeathAfterRename), 1),
    ] {
        let compacted = resume(SMALL, failure);
        if compacted.0.is_some() {
            assert_eq!(compacted.0, before, "{failure:?}");
        }
        assert_eq!(compacted.1, seen, "{failure:?}");
        assert_eq!(compacted.2, commands, "{failure:?}");
        assert_eq!(compacted.3, archived, "{failure:?}");
    }
}

#[test]
fn a_token_survives_reopening_in_the_last_millisecond_of_thirty_days() {
    let sim = Sim::new(TINY, None);
    let mut engine = sim.open();
    let request = token_run(&sim, "last-ms");
    let id = finished(&sim, &mut engine, &request, 0);
    sim.tick(&mut engine, 30 * DAY - 1);
    assert_eq!(archives(&sim).len(), 1);
    drop(engine);

    let mut engine = sim.open();
    assert_eq!(engine.submission_id("last-ms", None).unwrap(), id);
    assert_eq!(submit(&sim, &mut engine, &request).unwrap(), id);
    sim.tick(&mut engine, SETTLED);
    assert_eq!(sim.spawner.spawns().len(), 1);
}

#[test]
fn a_token_starts_no_second_job_until_thirty_days_after_the_end() {
    for (config, reopen) in [(NEVER, false), (NEVER, true), (TINY, false), (TINY, true)] {
        let case = format!("{config} {reopen}");
        let sim = Sim::new(config, None);
        sim.declaration(STEPS);
        let mut engine = sim.open();
        let run = token_run(&sim, "run");
        let gate = with_token(sim.gate(Guard::Off), "gate");
        let requests = [(&run, "run", 3), (&gate, "gate", 1)];
        let ids = requests.map(|(request, _, code)| finished(&sim, &mut engine, request, code));
        let ended = sim.clock.now_ms();
        let restart = |engine: Engine| {
            if reopen {
                drop(engine);
                sim.open()
            } else {
                engine
            }
        };

        sim.tick(&mut engine, 8 * DAY);
        assert_eq!(remembered(&engine, "requests"), 0, "{case}");
        assert_eq!(archives(&sim).len(), usize::from(config == TINY), "{case}");
        engine = restart(engine);
        // The gate ended last, and the run a few milliseconds before it.
        sim.tick(&mut engine, ended + 30 * DAY - 10 - sim.clock.now_ms());
        for ((request, token, code), id) in requests.iter().zip(&ids) {
            assert_eq!(submit(&sim, &mut engine, request).unwrap(), *id, "{case}");
            assert_eq!(engine.submission_id(token, None).unwrap(), *id, "{case}");
            let own = request.submission_fingerprint();
            let known = engine.submission_id(token, own.as_deref());
            assert_eq!(known.unwrap(), *id, "{case}");
            let mut other = with_token(token_run(&sim, "x"), token);
            if let Request::SubmitRun { argv, .. } = &mut other {
                argv.push("more".into());
            }
            let foreign = other.submission_fingerprint();
            for refused in [
                submit(&sim, &mut engine, &other),
                engine.submission_id(token, foreign.as_deref()),
            ] {
                let refused = refused.unwrap_err();
                assert_eq!(refused.code(), "submission_conflict", "{case}");
            }
            let refused = engine.attach(id.clone(), None).unwrap_err();
            assert_eq!(refused.code(), "unknown_id", "{case}");
            assert!(engine.queued_retry(id).is_none(), "{case}");
            assert!(!engine.is_run(id), "{case}");
            let cancel = Request::CancelSubmission {
                submission_token: (*token).into(),
                fingerprint: own.unwrap(),
            };
            let refused = engine.cancel_and_wait(cancel, CallerKind::Local);
            assert_eq!(refused.unwrap_err().code(), "unknown_id", "{case}");
            let finish = finish(&mut engine, id);
            let told = (finish.outcome, finish.exit_code, finish.run_dir_gone);
            assert_eq!(told, (Outcome::Failed, Some(*code), true), "{case}");
        }
        sim.tick(&mut engine, 1);
        assert_eq!(sim.spawner.spawns().len(), 2, "{case}");

        sim.tick(&mut engine, HOUR);
        engine = restart(engine);
        assert_eq!(remembered(&engine, "submissions"), 0, "{case}");
        assert_eq!(remembered(&engine, "forgotten"), 0, "{case}");
        for (index, ((request, token, _), id)) in requests.iter().zip(&ids).enumerate() {
            assert_eq!(why_code(&engine, id), "unknown_id", "{case}");
            let again = submit(&sim, &mut engine, request).unwrap();
            assert_ne!(again, *id, "{case}");
            sim.tick(&mut engine, SETTLED);
            assert_eq!(sim.spawner.spawns().len(), 3 + index, "{case}");
            engine = restart(engine);
            assert_eq!(engine.submission_id(token, None).unwrap(), again, "{case}");
        }
    }
}

fn why_code(engine: &Engine, id: &RequestId) -> &'static str {
    engine.why(id.clone()).unwrap_err().code()
}

#[test]
fn a_chosen_id_is_free_again_only_when_no_record_names_it() {
    for (config, free) in [(NEVER, false), (TINY, true)] {
        let sim = Sim::new(config, None);
        let mut engine = sim.open();
        let mut request = sim.run(1, 1, false, true);
        let Request::SubmitRun { id, .. } = &mut request else {
            unreachable!()
        };
        *id = Some("r-mine".into());
        let id = finished(&sim, &mut engine, &request, 0);
        finished_runs(&sim, &mut engine, 5);
        sim.tick(&mut engine, 8 * DAY);
        let refused = submit(&sim, &mut engine, &request).unwrap_err();
        assert_eq!(refused.to_string(), "request id already used");
        sim.tick(&mut engine, 23 * DAY);
        assert_eq!(remembered(&engine, "forgotten"), 0);

        for _ in 0..2 {
            let again = submit(&sim, &mut engine, &request);
            if free {
                assert_eq!(again.unwrap(), id);
            } else {
                assert_eq!(again.unwrap_err().to_string(), "request id already used");
            }
            sim.tick(&mut engine, 1);
            assert_eq!(sim.spawner.running().len(), usize::from(free));
            drop(engine);
            engine = sim.open();
            let Response::Status(status) = control(&mut engine, Request::Status {}) else {
                panic!("status")
            };
            assert_eq!(status.running.len(), usize::from(free));
            if free {
                break;
            }
        }
    }
}

#[test]
fn a_daemon_that_keeps_crashing_at_its_start_rewrites_nothing() {
    let sim = Sim::new(NEVER, None);
    let mut engine = sim.open();
    finished_runs(&sim, &mut engine, 5);
    sim.tick(&mut engine, 8 * DAY);
    drop(engine);
    fs::write(&sim.config, TINY).unwrap();
    for _ in 0..3 {
        let mut engine = sim.open();
        sim.tick(&mut engine, 1);
        assert_eq!(archives(&sim), [""; 0]);
    }
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, HOUR - 1);
    assert_eq!(archives(&sim), [""; 0]);
    sim.tick(&mut engine, 1);
    assert_eq!(archives(&sim).len(), 1);
}

#[test]
fn a_ledger_at_its_size_limit_is_not_compacted_and_one_byte_more_is() {
    for (spare, archived) in [(0, 0), (1, 1)] {
        let sim = Sim::new(NEVER, None);
        let mut engine = sim.open();
        finished_runs(&sim, &mut engine, 5);
        sim.tick(&mut engine, 8 * DAY);
        drop(engine);
        // The next start appends a record of its own.
        drop(sim.open());
        let size = ledger_size(&sim);
        let start = fs::read_to_string(sim.state.join("ledger.jsonl")).unwrap();
        let own = start.lines().last().unwrap().len() as u64 + 1;
        let limit = size + own - spare;
        fs::write(&sim.config, format!("[sampler]\nrotate_bytes = {limit}\n")).unwrap();
        let mut engine = sim.open();
        assert_eq!(ledger_size(&sim), size + own);
        sim.tick(&mut engine, 1);
        sim.tick(&mut engine, HOUR);
        assert_eq!(archives(&sim).len(), archived, "{spare}");
    }
}

#[test]
fn a_full_disk_is_reported_once_until_a_compaction_works_and_work_goes_on() {
    const CHILD: &str = "AIRSPACE_TEST_COMPACTION_LOG";
    if std::env::var_os(CHILD).is_some() {
        let sim = Sim::new(SMALL, None);
        let mut engine = sim.open();
        let full = |engine: &mut Engine| {
            let ledger = engine.ledger_mut();
            ledger.fail_next_compaction(CompactionFailure::DiskFull);
        };
        let old = finished_runs(&sim, &mut engine, 12);
        full(&mut engine);
        sim.tick(&mut engine, 8 * DAY);
        let before = fs::read_to_string(sim.state.join("ledger.jsonl")).unwrap();
        let next = finished(&sim, &mut engine, &token_run(&sim, "next"), 0);
        full(&mut engine);
        sim.tick(&mut engine, HOUR);
        assert_eq!(archives(&sim), [""; 0]);
        let after = fs::read_to_string(sim.state.join("ledger.jsonl")).unwrap();
        assert!(after.starts_with(&before) && after.contains(next.as_str()));
        assert_eq!(engine.submission_id("old-0", None).unwrap(), old[0]);
        for index in 0..15 {
            let request = token_run(&sim, &format!("recent-{index}"));
            finished(&sim, &mut engine, &request, 0);
        }
        let live = fs::read(sim.state.join("ledger.jsonl")).unwrap();
        assert!(live.len() > 2 * before.len());
        sim.tick(&mut engine, HOUR);
        assert_eq!(archives(&sim), [""; 0], "cleanup without publishing");
        assert_eq!(fs::read(sim.state.join("ledger.jsonl")).unwrap(), live);
        full(&mut engine);
        sim.tick(&mut engine, 8 * DAY);
        assert_eq!(archives(&sim), [""; 0]);

        sim.tick(&mut engine, HOUR);
        assert_eq!(archives(&sim).len(), 1);
        eprintln!("PUBLISHED");
        for index in 0..20 {
            let request = token_run(&sim, &format!("later-{index}"));
            finished(&sim, &mut engine, &request, 0);
        }
        full(&mut engine);
        sim.tick(&mut engine, 8 * DAY);
        assert_eq!(archives(&sim).len(), 1);
        println!("FAILED AGAIN");
        return;
    }
    // The warnings go to stderr, which only another process can collect.
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "a_full_disk_is_reported_once_until_a_compaction_works_and_work_goes_on",
            "--exact",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("AIRSPACE_STATE_DIR", dir.path().join("state"))
        .env("AIRSPACE_SOCKET", dir.path().join("socket"))
        .env("AIRSPACE_CONFIG", dir.path().join("machine.toml"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}{stderr}");
    assert!(stdout.contains("FAILED AGAIN"), "{stdout}");
    let (before, after) = stderr.split_once("PUBLISHED").unwrap();
    for period in [before, after] {
        let warnings: Vec<_> = period
            .lines()
            .filter(|line| line.contains("could not be compacted"))
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("No space left on device"), "{stderr}");
    }
}

#[test]
fn a_request_whose_end_is_not_in_the_ledger_is_neither_forgotten_nor_started() {
    let sim = Sim::new(TINY, None);
    let mut engine = sim.open();
    engine.ledger_mut().fail_next_append("job_queued");
    engine.ledger_mut().fail_next_append("request_finished");
    let request = token_run(&sim, "cut-short");
    submit(&sim, &mut engine, &request).unwrap_err();
    let id = engine.submission_id("cut-short", None).unwrap();
    finished_runs(&sim, &mut engine, 10);
    sim.tick(&mut engine, 8 * DAY);
    assert_eq!(archives(&sim).len(), 1);
    assert_eq!(remembered(&engine, "requests"), 1);
    let rows: Vec<_> = sim
        .rows("ledger.jsonl")
        .into_iter()
        .filter(|row| row.to_string().contains(id.as_str()))
        .collect();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["rec"]["type"], "request_submitted");

    drop(engine);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 10);
    assert_eq!(finish(&mut engine, &id).outcome, Outcome::Error);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Fate {
    Kept,
    Dropped,
    WithoutSteps,
}

/// Without a wildcard, so that this file does not compile until a new kind is added here, and to the
/// rows of the test below.
fn kind(record: &LedgerRecord) -> usize {
    match record {
        LedgerRecord::DaemonStarted { .. } => 0,
        LedgerRecord::RequestSubmitted { .. } => 1,
        LedgerRecord::JobQueued { .. } => 2,
        LedgerRecord::JobStarted { .. } => 3,
        LedgerRecord::JobFinished { .. } => 4,
        LedgerRecord::JobRequeued { .. } => 5,
        LedgerRecord::RequestFinished { .. } => 6,
        LedgerRecord::ProfileSet { .. } => 7,
        LedgerRecord::HoldSet { .. } => 8,
        LedgerRecord::HoldReleased { .. } => 9,
        LedgerRecord::LimitSet { .. } => 10,
        LedgerRecord::ConfigSet { .. } => 11,
        LedgerRecord::ProposalPending { .. } => 12,
        LedgerRecord::ProposalResolved { .. } => 13,
        LedgerRecord::Control { .. } => 14,
        LedgerRecord::InstanceCreated { .. } => 15,
        LedgerRecord::InstanceDestroyed { .. } => 16,
        LedgerRecord::Attached { .. } => 17,
        LedgerRecord::Detached { .. } => 18,
    }
}
const KINDS: usize = 19;

/// Every record that names a request, for one that ended at `ts`.
fn request_rows(id: &str, ts: &str) -> Vec<Value> {
    let job = format!("j-{id}");
    vec![
        json!({"type": "request_submitted", "ts": ts, "id": id, "request": {
            "type": "submit_gate", "submission_token": format!("t-{id}"), "repo": "/repo",
            "gate": "default", "steps": [], "base": null, "env": {}, "fallback_argv": null,
            "fail_fast": false, "deadline_ms": null, "guard": "report", "label": null,
            "client": null}}),
        json!({"type": "attached", "ts": ts, "id": id}),
        json!({"type": "job_queued", "ts": ts, "job": {"id": job, "request": id, "kind": "shard",
            "argv": [], "cwd": "/repo", "env": {}, "threads": {"min": 1, "max": 1},
            "mem_bytes": null, "preemptible": false, "rerunnable": false, "label": null,
            "client": null, "repo": "/repo", "repo_name": "repo", "gate": "default",
            "step": "unit", "shard": 1, "seed": 0}}),
        json!({"type": "limit_set", "ts": ts, "id": id, "threads": 2}),
        json!({"type": "job_started", "ts": ts, "job": job, "pid": 7,
            "start_token": {"boot_id": "earlier", "starttime": 1}, "leaf": null}),
        json!({"type": "job_requeued", "ts": ts, "job": job, "reason": "memory_cap"}),
        json!({"type": "detached", "ts": ts, "id": id}),
        json!({"type": "job_finished", "ts": ts, "job": job, "outcome": "failed", "exit_code": 1,
            "duration_ms": 5, "peak_bytes": 1}),
        json!({"type": "request_finished", "ts": ts, "result": gate_result(id, ts, true)}),
    ]
}

fn gate_result(id: &str, ts: &str, full: bool) -> Value {
    let steps = json!([{"step": "unit", "outcome": "failed", "needs": [], "wall_ms": 5,
        "shards": [], "guard": []}]);
    let proposals = json!([{"step": "unit", "unit": "a", "reason": "", "evidence": "",
        "since": "2026-12-01", "note": null}]);
    json!({"type": "gate_result", "proto": 1, "id": id, "repo": "/repo", "gate": "default",
        "outcome": "failed", "exit_code": 1, "submitted_at": ts, "finished_at": ts, "wall_ms": 5,
        "waited_ms": 0, "steps": if full { steps } else { json!([]) },
        "serial_proposals": if full { proposals } else { json!([]) }, "serial_written": false,
        "lint": [], "resource_interruptions": []})
}

fn control_row(op: &str, target: &str, pid: u32, result: &str) -> Value {
    json!({"type": "control", "ts": RECORDED, "op": op, "caller": "local",
        "target": target, "pid": pid, "result": result})
}

const RECORDED: &str = "2026-12-10T00:00:00Z";
/// They ended 2 days ago with the folder still there, 8 days ago, and 31 days ago.
const GATES: [(&str, &str); 3] = [
    ("g-held", "2026-12-09T00:00:00Z"),
    ("g-old", "2026-12-03T00:00:00Z"),
    ("g-gone", "2026-11-10T00:00:00Z"),
];

fn rows_of_settings() -> Vec<(Value, Fate)> {
    use Fate::{Dropped, Kept};
    let hold = |purpose: &str, threads: u32| {
        json!({"type": "hold_set", "ts": RECORDED, "purpose": purpose, "threads": threads,
            "until": (!purpose.is_empty()).then_some("2027-01-01T00:00:00Z")})
    };
    let profile = |until: Option<&str>| json!({"type": "profile_set", "ts": RECORDED, "name": "desk", "source": "set", "until": until});
    vec![
        (
            json!({"type": "daemon_started", "ts": RECORDED, "pid": 1}),
            Dropped,
        ),
        (
            json!({"type": "config_set", "ts": RECORDED, "key": "k", "value": "v".repeat(20_000)}),
            Dropped,
        ),
        (profile(Some("2027-01-01T00:00:00Z")), Dropped),
        (profile(None), Kept),
        (hold("", 0), Kept),
        (hold("build", 1), Dropped),
        (hold("build", 2), Kept),
        (hold("done", 1), Dropped),
        (
            json!({"type": "hold_released", "ts": RECORDED, "purpose": "done"}),
            Dropped,
        ),
        (hold("again", 1), Dropped),
        (
            json!({"type": "hold_released", "ts": RECORDED, "purpose": "again"}),
            Dropped,
        ),
        (hold("again", 1), Kept),
    ]
}

#[test]
fn only_the_last_of_two_successive_limits_on_a_live_gate_is_kept() {
    let sim = Sim::new(TINY, None);
    sim.declaration(STEPS);
    let mut engine = sim.open();
    finished_runs(&sim, &mut engine, 5);
    control(&mut engine, until_released(None));
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let _events = engine.attach(id.clone(), None).unwrap();
    for threads in [1, 3] {
        asked_by_aspc(
            &mut engine,
            Request::Limit {
                id: id.to_string(),
                threads: Some(threads),
            },
        );
    }
    let limits = |name| {
        sim.rows(name)
            .iter()
            .map(|row| &row["rec"])
            .filter(|row| row["type"] == "limit_set" && row["id"] == id.as_str())
            .map(|row| row["threads"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    sim.tick(&mut engine, 8 * DAY);
    let files = archives(&sim);
    assert_eq!(files.len(), 1);
    assert_eq!(limits(&files[0]), [1, 3]);
    assert_eq!(limits("ledger.jsonl"), [3]);
}

fn rows_of_gates() -> Vec<(Value, Fate)> {
    use Fate::{Dropped, Kept, WithoutSteps};
    let mut rows = Vec::new();
    for (id, ts) in GATES {
        for row in request_rows(id, ts) {
            let fate = match (id, row["type"].as_str().unwrap()) {
                ("g-held", _) | ("g-old", "request_submitted") => Kept,
                ("g-old", "request_finished") => WithoutSteps,
                _ => Dropped,
            };
            rows.push((row, fate));
        }
    }
    rows
}

fn rows_of_proposals() -> Vec<(Value, Fate)> {
    use Fate::{Dropped, Kept};
    let pending = |gate: &str, unit: &str, at: &str| {
        json!({"type": "proposal_pending", "ts": RECORDED, "repo": "/repo", "proposal": {
            "step": "unit", "unit": unit, "gate": gate, "observed_at": at,
            "failed_in_parallel": true, "passed_alone": true}})
    };
    let resolved = |unit: &str| {
        json!({"type": "proposal_resolved", "ts": RECORDED, "repo": "/repo", "step": "unit",
            "unit": unit})
    };

    vec![
        (pending("g-old", "a", "1"), Dropped),
        (resolved("a"), Dropped),
        (pending("g-old", "b", "1"), Dropped),
        (pending("g-gone", "b", "2"), Kept),
        (pending("g-held", "c", "1"), Kept),
        (resolved("c"), Kept),
    ]
}

fn rows_of_controls() -> Vec<(Value, Fate)> {
    use Fate::{Dropped, Kept};
    vec![
        (control_row("cancel", "g-held", 1, "applied"), Kept),
        (control_row("cancel", "g-held", 2, "applied"), Kept),
        (control_row("limit", "g-held", 3, "no such gate"), Kept),
        (control_row("cancel", "g-old", 1, "too late"), Dropped),
        (control_row("cancel", "g-old", 2, "applied"), Kept),
        (control_row("cancel", "g-old", 3, "applied"), Dropped),
        (control_row("limit", "g-old", 4, "applied"), Dropped),
        (control_row("cancel", "g-gone", 1, "applied"), Dropped),
        (control_row("cancel", "g-never", 1, "unknown"), Dropped),
        (control_row("profile_use", "desk", 1, "applied"), Dropped),
        (control_row("profile_use", "desk", 2, "applied"), Kept),
        (control_row("profile_use", "desk", 3, "refused"), Dropped),
        (control_row("profile_use", "night", 4, "applied"), Dropped),
        (control_row("hold_starts", "starts", 1, "applied"), Kept),
        (control_row("hold_threads", "build", 1, "applied"), Dropped),
        (control_row("hold_threads", "build", 2, "applied"), Kept),
        (control_row("hold_threads", "done", 1, "applied"), Dropped),
        (
            control_row("release_threads", "done", 1, "applied"),
            Dropped,
        ),
        (control_row("config_set", "k", 1, "applied"), Dropped),
    ]
}

fn rows_of_instances() -> Vec<(Value, Fate)> {
    use Fate::{Dropped, Kept};
    let instance = |kind: &str, name: &str| json!({"type": kind, "ts": RECORDED, "repo": "/repo", "resource": "db", "name": name});
    vec![
        (instance("instance_created", "gone_db_0"), Dropped),
        (instance("instance_created", "live_db_0"), Kept),
        (instance("instance_destroyed", "gone_db_0"), Dropped),
    ]
}

#[test]
fn every_kind_of_record_has_its_place_in_a_compaction() {
    use Fate::{Dropped, WithoutSteps};
    let sim = Sim::new(TINY, None);
    fs::create_dir_all(sim.state.join("runs/g-held")).unwrap();
    let read = |rows: Vec<(Value, Fate)>| -> Vec<(LedgerRecord, Value, Fate)> {
        rows.into_iter()
            .map(|(row, fate)| (serde_json::from_value(row.clone()).unwrap(), row, fate))
            .collect()
    };
    let rows = [
        rows_of_settings(),
        rows_of_gates(),
        rows_of_proposals(),
        rows_of_controls(),
    ];
    let rows = read(rows.concat());
    // Recorded once the daemon runs, since its start destroys every instance that no job holds.
    let instances = read(rows_of_instances());
    let (mut ledger, _) = Ledger::open(&sim.state).unwrap();
    for (record, _, _) in &rows {
        ledger.append(record).unwrap();
    }
    drop(ledger);
    let mut engine = sim.open();
    for (record, _, _) in &instances {
        engine.ledger_mut().append(record).unwrap();
    }
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, HOUR);
    assert_eq!(archives(&sim).len(), 1);
    drop(engine);

    let mut named = [false; KINDS];
    let mut expected = Vec::new();
    let mut frames_020d5f7 = Vec::new();
    for (mut record, mut row, fate) in rows.into_iter().chain(instances) {
        named[kind(&record)] = true;
        if fate == WithoutSteps {
            let (id, ts) = GATES[1];
            row["result"] = gate_result(id, ts, false);
            record = serde_json::from_value(row.clone()).unwrap();
        }
        if fate != Dropped {
            expected.push(record);
            frames_020d5f7.push(json!({"v": 1, "rec": row}));
        }
    }
    assert_eq!(named, [true; KINDS], "a kind has no record in this test");
    let frames = sim.rows("ledger.jsonl");
    assert_eq!(frames.len(), frames_020d5f7.len());
    for (frame, expected) in frames.iter().zip(frames_020d5f7) {
        assert_eq!(frame, &expected, "ledger wire format at 020d5f7");
    }
    let (_, written) = Ledger::open(&sim.state).unwrap();
    assert_eq!(written, expected);
}
