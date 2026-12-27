mod sim_support;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use airspace_engine::{Engine, EngineError, FollowFiles, Follower};
use airspace_host::fake::{FakeRelease, FakeSpawner};
use airspace_host::{
    CgroupSupport, Channel, Controllers, ExitRecord, HeldRequest, HeldShim, HostError, LogFollower,
    Signal, SpawnRequest, Spawned, Spawner,
};
use airspace_model::RequestId;
use airspace_proto::{Guard, Message, Outcome, Request, RequestOptions, Response};
use rustix::fs::{OFlags, fcntl_getfl};
use serde_json::{Value, json};
use sim_support::{GIB, Sim, outcome};

const CPU: &str = "[cpu]\nwindow = '1ms'\nstart_charge = '0s'\nheadroom_threads = 1\n";
const ONE_STEP: &str = "version = 1\n[steps.unit]\nrun = 'unit'\n[gates]\ndefault = ['unit']\n";
const TWO_STEPS: &str = "version = 1\n[steps.first]\nrun = 'first'\n[steps.second]\n\
     run = 'second'\n[gates]\ndefault = ['first', 'second']\n";
const DELEGATED: CgroupSupport = CgroupSupport {
    controllers: Controllers {
        cpu: true,
        memory: true,
        pids: true,
    },
    can_create_child: true,
};
const HALF_HOUR_MS: u64 = 1_800_000;

fn following() -> RequestOptions {
    RequestOptions {
        follow: true,
        ..RequestOptions::default()
    }
}

fn rejoining(ms: u64) -> RequestOptions {
    RequestOptions {
        rejoin_ms: Some(ms),
        ..RequestOptions::default()
    }
}

fn records(sim: &Sim, kind: &str) -> Vec<Value> {
    let rows = sim.rows("ledger.jsonl").into_iter();
    rows.map(|mut row| row["rec"].take())
        .filter(|record| record["type"] == kind)
        .collect()
}

fn named(sim: &Sim, name: &str) -> Request {
    let mut request = sim.run(1, 1, false, true);
    let Request::SubmitRun { id, .. } = &mut request else {
        unreachable!()
    };
    *id = Some(name.into());
    request
}

/// Submits a run or a gate of one step, attaches to it and lets it start.
fn start(sim: &Sim, engine: &mut Engine, gate: bool) -> (RequestId, Follower) {
    let options = RequestOptions::default();
    let id = if gate {
        sim.declaration(ONE_STEP);
        engine.submit_gate(sim.gate(Guard::Off)).unwrap()
    } else {
        let request = sim.run(1, 1, false, true);
        engine.submit_run(request, sim.stdio()).unwrap()
    };
    let follower = engine.attach_with(id.clone(), &options, None).unwrap();
    sim.tick(engine, 1);
    (id, follower)
}

/// Submits a run whose client follows its output, and lets it start.
fn start_followed(sim: &Sim, engine: &mut Engine) -> (RequestId, Follower) {
    let request = sim.run(1, 1, false, true);
    let id = engine.submit_run_with(request, &following(), None).unwrap();
    let follower = follow(engine, &id);
    sim.tick(engine, 1);
    (id, follower)
}

fn follow(engine: &mut Engine, id: &RequestId) -> Follower {
    engine.attach_with(id.clone(), &following(), None).unwrap()
}

/// The names of the waiting events, with the fields that tell two of one kind apart.
fn events(follower: &Follower) -> Vec<String> {
    let messages = follower.events.try_iter();
    messages
        .map(|message| {
            let event = serde_json::to_value(message).unwrap();
            let kind = event["type"].as_str().unwrap();
            match kind {
                "output" => format!("output input={}", event["input"]),
                "run_finished" => format!("run_finished {}", event["outcome"].as_str().unwrap()),
                _ => kind.to_owned(),
            }
        })
        .collect()
}

fn read_output(files: &FollowFiles) -> [String; 2] {
    let share = |fd: &OwnedFd| fd.try_clone().unwrap();
    let mut follower = LogFollower::new(share(&files.log), share(&files.index));
    let mut output = [Vec::new(), Vec::new()];
    let mut chunk = Vec::new();
    while let Some(channel) = follower.next_chunk(&mut chunk).unwrap() {
        output[usize::from(channel == Channel::Stderr)].extend_from_slice(&chunk);
    }
    output.map(|bytes| String::from_utf8(bytes).unwrap())
}

/// Stands in for the shim's end of a run's input.
fn input_socket(sim: &Sim, spawn: usize) -> UnixListener {
    let capture = sim.spawner.spawns()[spawn].capture.clone().unwrap();
    let (_folder, input) = sim_support::socket_path(&capture.input);
    let listener = UnixListener::bind(input).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

fn received(connection: &mut UnixStream, length: usize) -> Vec<u8> {
    connection
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut bytes = vec![0; length];
    connection.read_exact(&mut bytes).unwrap();
    bytes
}

fn busy(sim: &Sim, engine: &mut Engine) {
    sim.host.set_snapshot(Sim::snapshot(8, 16 * GIB));
    sim.tick(engine, 1);
}

#[test]
fn each_launch_writes_its_own_exit_name_before_the_command_is_held() {
    for gate in [false, true] {
        let sim = Sim::new("", None);
        let mut engine = sim.open();
        sim.spawner.set_next_release(FakeRelease::Never);
        let (id, _follower) = start(&sim, &mut engine, gate);
        let mut nonces = Vec::new();
        for launch in 0..2 {
            let spawn = &sim.spawner.spawns()[launch];
            let job = &spawn.env["AIRSPACE_JOB_ID"];
            let dir = sim.state.join("runs").join(id.as_str());
            let intent = fs::read(dir.join(format!("{job}.launch.json"))).unwrap();
            let intent: Value = serde_json::from_slice(&intent).unwrap();
            let nonce = intent["nonce"].as_str().unwrap().to_owned();
            assert!(nonce.len() >= 16, "{nonce}");
            let exit = format!("{job}.{nonce}.exit");
            assert_eq!(intent["exit"], json!(exit));
            assert_eq!(spawn.exit_file, dir.join(exit));
            assert_eq!(spawn.capture.is_some(), !gate, "only runs are captured");
            nonces.push(nonce);
            sim.tick(&mut engine, 1);
            sim.tick(&mut engine, 100);
        }
        assert_ne!(nonces[0], nonces[1]);
    }
}

#[derive(Clone, Copy, Debug)]
enum Fault {
    Intent,
    Hold,
    Record,
    RecordAndFinish,
    ReleaseNotRead,
    ReleaseUnsure,
    None,
}

/// What a restarted daemon reports when the job then ends with code 0, if it can still end.
#[test]
fn a_failure_at_any_step_of_a_launch_never_runs_the_command_twice() {
    let failed = (Outcome::Error, 125);
    let refused = (Outcome::Error, 70);
    let passed = (Outcome::Passed, 0);
    for (fault, held, released, ended) in [
        (Fault::Intent, 0, 0, failed),
        (Fault::Hold, 0, 0, failed),
        (Fault::Record, 1, 0, refused),
        (Fault::RecordAndFinish, 1, 0, refused),
        (Fault::ReleaseNotRead, 1, 0, refused),
        (Fault::ReleaseUnsure, 1, 1, passed),
        (Fault::None, 1, 1, passed),
    ] {
        let sim = Sim::new("", None);
        let mut engine = sim.open();
        let options = RequestOptions::default();
        let id = engine.submit_run(named(&sim, "r-1"), sim.stdio()).unwrap();
        let first = engine.attach_with(id.clone(), &options, None).unwrap();
        match fault {
            Fault::Intent => {
                let job = records(&sim, "job_queued")[0]["job"]["id"].clone();
                let intent = format!("runs/r-1/{}.launch.json", job.as_str().unwrap());
                fs::create_dir_all(sim.state.join(intent)).unwrap();
            }
            Fault::Hold => sim.spawner.fail_next_spawn("no such program"),
            Fault::Record => engine.ledger_mut().fail_next_append("job_started"),
            Fault::RecordAndFinish => {
                engine.ledger_mut().fail_next_append("job_started");
                engine.ledger_mut().fail_next_append("request_finished");
            }
            Fault::ReleaseNotRead => sim.spawner.set_next_release(FakeRelease::Never),
            Fault::ReleaseUnsure => sim.spawner.set_next_release(FakeRelease::Lost),
            Fault::None => {}
        }
        sim.tick(&mut engine, 1);
        assert_eq!(sim.spawner.held(), [] as [u32; 0], "{fault:?}");
        let runs = sim.spawner.running();
        assert_eq!(runs.len(), released, "{fault:?}");
        // A start is on record exactly when its command was, or may have been, let go.
        let started = records(&sim, "job_started");
        let recorded = usize::from(released > 0 || matches!(fault, Fault::ReleaseNotRead));
        assert_eq!(started.len(), recorded, "{fault:?}");
        if matches!(fault, Fault::Record | Fault::RecordAndFinish) {
            let answer = first.events.try_iter().last().unwrap();
            let Message::Response(Response::RunFinished {
                outcome,
                exit_code,
                reason: Some(reason),
                ..
            }) = answer
            else {
                panic!("expected an error with its reason: {answer:?}");
            };
            assert_eq!((outcome, exit_code), refused);
            assert!(reason.contains("start could not be recorded"), "{reason}");
            assert_eq!(engine.status().running, []);
            assert_eq!(engine.queue(), []);
        }
        drop(engine);

        let mut engine = sim.open();
        let events = engine.attach(id.clone(), None).unwrap();
        for pid in runs {
            sim.finish(pid, 0);
        }
        sim.tick(&mut engine, 31_000);
        assert_eq!(outcome(&events), ended, "{fault:?}");
        sim.tick(&mut engine, 31_000);
        assert_eq!(sim.spawner.spawns().len(), held, "{fault:?}");
        assert_eq!(sim.spawner.releases().len(), released, "{fault:?}");
        assert_eq!(records(&sim, "request_finished").len(), 1, "{fault:?}");
    }
}

#[test]
fn the_daemon_goes_on_after_a_start_it_could_not_record() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    engine.ledger_mut().fail_next_append("job_started");
    let (_, follower) = start(&sim, &mut engine, true);
    assert_eq!(outcome(&follower.events), (Outcome::Error, 70));
    let (_, follower) = start(&sim, &mut engine, false);
    assert_eq!(sim.spawner.running(), [1001]);
    assert_eq!(sim.spawner.releases(), [(1001, None)]);
    sim.finish(1001, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&follower.events), (Outcome::Passed, 0));
}

#[test]
fn an_unrecorded_start_ends_a_gate_or_only_its_step_when_another_one_runs() {
    for earlier in [0, 1] {
        let sim = Sim::new("", None);
        sim.declaration(TWO_STEPS);
        let mut engine = sim.open();
        engine
            .ledger_mut()
            .fail_append_after("job_started", earlier);
        let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        let events = engine.attach(id, None).unwrap();
        sim.tick(&mut engine, 1);
        assert_eq!(sim.spawner.spawns().len(), 1 + earlier);
        assert_eq!(sim.spawner.releases().len(), earlier);
        for pid in sim.spawner.running() {
            assert!(!events.try_iter().any(|message| matches!(
                message,
                Message::Response(Response::GateFinished { .. })
            )));
            sim.finish(pid, 0);
            sim.tick(&mut engine, 1);
        }
        let result = events.try_iter().find_map(|message| match message {
            Message::Response(Response::GateFinished { result, .. }) => Some(result),
            _ => None,
        });
        let result = result.expect("a finished gate");
        let expected = if earlier == 0 {
            (Outcome::Error, 70)
        } else {
            (Outcome::ResourceInterrupted, 71)
        };
        assert_eq!((result.outcome, result.exit_code), expected);
        let details: Vec<_> = result.resource_interruptions.iter().collect();
        assert_eq!(details.len(), 1);
        assert!(
            details[0].detail.contains("start could not be recorded"),
            "{details:?}"
        );
        sim.tick(&mut engine, 31_000);
        assert_eq!(sim.spawner.spawns().len(), 1 + earlier);
    }
}

#[test]
fn a_job_that_was_never_released_goes_back_to_the_queue_each_time() {
    for gate in [false, true] {
        let sim = Sim::new("", None);
        let mut engine = sim.open();
        sim.spawner.set_next_release(FakeRelease::Never);
        let (id, follower) = start(&sim, &mut engine, gate);
        for (attempt, pause) in [(1, 100), (2, 200)] {
            sim.tick(&mut engine, 1);
            assert_eq!(engine.status().running, []);
            assert_eq!(engine.queue()[0].id, id.as_str());
            assert_eq!(records(&sim, "job_requeued").len(), attempt);
            sim.tick(&mut engine, pause - 1);
            assert_eq!(sim.spawner.spawns().len(), attempt, "before the pause ends");
            let next = [FakeRelease::Never, FakeRelease::Delivered][attempt - 1];
            sim.spawner.set_next_release(next);
            sim.tick(&mut engine, 1);
            assert_eq!(sim.spawner.spawns().len(), attempt + 1);
        }
        // The records of the first two attempts are still there and say that nothing ran.
        assert_eq!(sim.spawner.releases(), [(1002, None)]);
        drop(engine);
        let mut engine = sim.open();
        let events = engine.attach(id, None).unwrap();
        sim.tick(&mut engine, 1);
        assert_eq!(engine.status().running.len(), 1);
        sim.finish(1002, 0);
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events), (Outcome::Passed, 0));
        assert_eq!(sim.spawner.spawns().len(), 3);
        let requeued = records(&sim, "job_requeued");
        assert_eq!(requeued.len(), 2);
        assert!(requeued.iter().all(|row| row["reason"] == "not_launched"));
        assert_eq!(records(&sim, "job_finished").len(), 1);
        drop(follower);
    }
}

/// Answers every question about an exit record with a success.
struct AlwaysPassed(Arc<FakeSpawner>);

impl Spawner for AlwaysPassed {
    fn spawn(&self, request: SpawnRequest) -> Result<Spawned, HostError> {
        panic!("nothing may start: {request:?}")
    }

    fn hold(&self, request: HeldRequest) -> Result<HeldShim, HostError> {
        panic!("nothing may start: {request:?}")
    }

    fn signal_session(&self, sid: u32, signal: Signal) -> Result<usize, HostError> {
        panic!("unexpected signal {signal:?} for {sid}")
    }

    fn read_exit(&self, _exit_file: &Path) -> Result<Option<ExitRecord>, HostError> {
        Ok(Some(exit_record(false)))
    }
}

fn exit_record(output_lost: bool) -> ExitRecord {
    ExitRecord {
        exit_code: Some(0),
        signal: None,
        ended_at: sim_support::EPOCH.parse().unwrap(),
        max_rss_kib: 1,
        launch_error: None,
        not_launched: false,
        output_lost,
    }
}

#[test]
fn an_intent_without_a_start_was_never_released_and_its_files_are_not_read() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    engine.ledger_mut().fail_next_append("job_started");
    engine.ledger_mut().fail_next_append("request_finished");
    let (id, _follower) = start(&sim, &mut engine, false);
    drop(engine);
    let job = records(&sim, "job_queued")[0]["job"]["id"].clone();
    let intent = format!("runs/{id}/{}.launch.json", job.as_str().unwrap());
    assert!(sim.state.join(intent).is_file());

    let spawner = Arc::new(AlwaysPassed(sim.spawner.clone()));
    let mut engine = sim.open_with_spawner(spawner.clone()).unwrap();
    let events = engine.attach(id, None).unwrap();
    engine.tick().unwrap();
    assert_eq!(outcome(&events), (Outcome::Error, 70));
    let reason = records(&sim, "request_finished")[0]["result"]["reason"].clone();
    assert!(reason.as_str().unwrap().contains("resubmit"), "{reason}");
    assert_eq!(spawner.0.releases(), []);
}

#[test]
fn a_released_run_without_an_exit_record_is_lost_once_its_group_is_empty() {
    let sim = Sim::new("[enforcement]\nconflicts = []\n", Some(DELEGATED));
    let groups = sim.groups.clone().unwrap();
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    sim.spawner.set_next_release(FakeRelease::Lost);
    let (id, _follower) = start(&sim, &mut engine, false);
    let leaf = groups.leaves().into_keys().next().unwrap();
    assert!(sim.spawner.lose_shim(1000));
    sim.host.set_start_token(1000, None);
    drop(engine);

    let mut engine = sim.open();
    let follower = follow(&mut engine, &id);
    sim.tick(&mut engine, 31_000);
    assert_eq!(engine.status().running[0].id, id.as_str());
    assert_eq!(events(&follower), ["accepted", "output input=false"]);
    groups.set_leaf_populated(&leaf, Some(false));
    sim.tick(&mut engine, 1);
    assert_eq!(events(&follower), ["run_finished error"]);
    sim.tick(&mut engine, 60_000);
    assert_eq!(sim.spawner.spawns().len(), 1);
    assert_eq!(records(&sim, "job_requeued"), [] as [Value; 0]);
}

#[test]
fn two_followers_get_all_the_output_and_one_can_leave() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let (id, first) = start_followed(&sim, &mut engine);
    let write = |channel, text: &str| {
        assert!(sim.spawner.push_output(1000, channel, text.as_bytes()));
    };
    write(Channel::Stdout, "one\n");
    write(Channel::Stderr, "two\n");
    let second = follow(&mut engine, &id);
    let third = follow(&mut engine, &id);
    sim.tick(&mut engine, 1);
    engine.leave(&id, second.client).unwrap();
    // Leaving twice changes nothing.
    engine.leave(&id, second.client).unwrap();
    assert_eq!(records(&sim, "detached"), [] as [Value; 0]);

    write(Channel::Stdout, "three\n");
    sim.tick(&mut engine, 1);
    let started = ["accepted", "started", "output input=false"];
    assert_eq!(events(&first), started);
    assert_eq!(events(&third), ["accepted", "output input=false"]);
    write(Channel::Stdout, "last");
    sim.finish(1000, 0);
    sim.tick(&mut engine, 1);
    for follower in [&first, &third] {
        assert_eq!(events(follower), ["run_finished passed"]);
        let files: Vec<_> = follower.files.try_iter().collect();
        assert_eq!(files.len(), 1);
        assert_eq!(read_output(&files[0]), ["one\nthree\nlast", "two\n"]);
        for fd in [&files[0].log, &files[0].index] {
            assert_eq!(fcntl_getfl(fd).unwrap() & OFlags::RWMODE, OFlags::RDONLY);
        }
    }
    assert_eq!(events(&second), ["accepted", "output input=false"]);
}

#[test]
fn an_old_and_a_new_client_share_a_run_and_input_goes_to_the_next_owner() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let (reader, writer) = rustix::pipe::pipe().unwrap();
    let [_, stdout, stderr] = sim.stdio();
    let request = sim.run(1, 1, false, true);
    let id = engine
        .submit_run(request, [reader, stdout, stderr])
        .unwrap();
    let old = engine
        .attach_with(id.clone(), &RequestOptions::default(), None)
        .unwrap();
    sim.tick(&mut engine, 1);
    let listener = input_socket(&sim, 0);
    let new = follow(&mut engine, &id);
    let last = follow(&mut engine, &id);
    File::from(writer).write_all(b"old").unwrap();
    sim.tick(&mut engine, 1);
    let (mut from_old, _) = listener.accept().unwrap();
    assert_eq!(received(&mut from_old, 11), b"\x03\0\0\0old\0\0\0\0");
    assert!(listener.accept().is_err(), "one owner at a time");
    assert_eq!(events(&new), ["accepted", "output input=false"]);

    engine.leave(&id, old.client).unwrap();
    assert_eq!(from_old.read(&mut [0]).unwrap(), 0);
    sim.tick(&mut engine, 1);
    assert_eq!(events(&new), ["output input=true"]);
    assert_eq!(events(&last), ["accepted", "output input=false"]);
    let mut files: Vec<_> = new.files.try_iter().collect();
    assert_eq!(files.len(), 2);
    assert!(files[0].input.is_none());
    let (mut from_new, _) = listener.accept().unwrap();
    let mut input = UnixStream::from(files[1].input.take().unwrap());
    input.write_all(b"\x03\0\0\0new").unwrap();
    assert_eq!(received(&mut from_new, 7), b"\x03\0\0\0new");

    assert!(sim.spawner.push_output(1000, Channel::Stdout, b"out"));
    assert!(sim.spawner.push_output(1000, Channel::Stderr, b"err"));
    engine.leave(&id, new.client).unwrap();
    sim.finish(1000, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(events(&last), ["run_finished passed"]);
    assert_eq!(read_output(&files[1]), ["out", "err"]);
}

#[test]
fn an_old_client_gets_the_whole_output_beside_a_follower() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let (id, new) = start_followed(&sim, &mut engine);
    assert!(sim.spawner.push_output(1000, Channel::Stdout, b"early "));
    let old = engine.attach(id, Some(sim.stdio())).unwrap();
    assert!(sim.spawner.push_output(1000, Channel::Stdout, b"late"));
    assert!(sim.spawner.push_output(1000, Channel::Stderr, b"err"));
    sim.finish(1000, 3);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&old), (Outcome::Failed, 3));
    let written = |name: &str| fs::read_to_string(sim.dir.path().join(name)).unwrap();
    assert_eq!(
        [written("stdout"), written("stderr")],
        ["early late", "err"]
    );
    let files: Vec<_> = new.files.try_iter().collect();
    assert_eq!(read_output(&files[0]), ["early late", "err"]);
    assert_eq!(events(&new).last().unwrap(), "run_finished failed");
}

#[test]
fn input_is_offered_only_once_the_command_has_entered_its_group() {
    let sim = Sim::new("[enforcement]\nconflicts = []\n", Some(DELEGATED));
    let groups = sim.groups.clone().unwrap();
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    let (_, follower) = start_followed(&sim, &mut engine);
    let leaf = groups.leaves().into_keys().next().unwrap();
    let _shim = input_socket(&sim, 0);
    groups.set_leaf_populated(&leaf, Some(false));
    sim.tick(&mut engine, 1);
    let started = ["accepted", "started", "output input=false"];
    assert_eq!(events(&follower), started);
    groups.set_leaf_populated(&leaf, Some(true));
    sim.tick(&mut engine, 1);
    assert_eq!(events(&follower), ["output input=true"]);
}

#[test]
fn a_run_that_is_launched_again_offers_its_new_input_and_no_second_log() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    sim.spawner.set_next_release(FakeRelease::Lost);
    let (_, follower) = start_followed(&sim, &mut engine);
    let first = input_socket(&sim, 0);
    sim.tick(&mut engine, 1);
    assert!(first.accept().is_ok());
    let started = ["accepted", "started", "output input=false"];
    assert_eq!(
        events(&follower),
        [&started[..], &["output input=true"]].concat()
    );

    let not_launched = ExitRecord {
        exit_code: None,
        not_launched: true,
        ..exit_record(false)
    };
    assert!(sim.spawner.finish(1000, not_launched));
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 100);
    let second = input_socket(&sim, 1);
    sim.tick(&mut engine, 1);
    assert!(second.accept().is_ok());
    let seen = events(&follower);
    let outputs = seen.iter().filter(|event| event.starts_with("output"));
    assert_eq!(outputs.collect::<Vec<_>>(), ["output input=true"]);
}

#[test]
fn an_old_client_is_answered_when_a_relaunch_cannot_be_recorded() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    sim.spawner.set_next_release(FakeRelease::Lost);
    let (_, follower) = start(&sim, &mut engine, false);
    let not_launched = ExitRecord {
        exit_code: None,
        not_launched: true,
        ..exit_record(false)
    };
    assert!(sim.spawner.finish(1000, not_launched));
    sim.tick(&mut engine, 1);
    engine.ledger_mut().fail_next_append("job_started");
    sim.tick(&mut engine, 100);
    assert_eq!(sim.spawner.spawns().len(), 2);
    assert_eq!(outcome(&follower.events), (Outcome::Error, 70));
}

#[test]
fn a_result_waits_for_the_exit_record_and_lost_output_is_told_to_followers_only() {
    for lost in [false, true] {
        let sim = Sim::new("", None);
        let mut engine = sim.open();
        let (id, new) = start_followed(&sim, &mut engine);
        let old = engine
            .attach_with(id.clone(), &RequestOptions::default(), Some(sim.stdio()))
            .unwrap();
        assert!(sim.spawner.push_output(1000, Channel::Stdout, b"all"));
        sim.tick(&mut engine, 1);
        let started = ["accepted", "started", "output input=false"];
        assert_eq!(events(&new), started);
        assert_eq!(events(&old), ["accepted"]);

        assert!(sim.spawner.finish(1000, exit_record(lost)));
        sim.tick(&mut engine, 1);
        let told: &[&str] = if lost {
            &["output_lost", "run_finished passed"]
        } else {
            &["run_finished passed"]
        };
        assert_eq!(events(&new), told);
        assert_eq!(events(&old), ["run_finished passed"]);
        for restarted in [false, true] {
            if restarted {
                drop(engine);
                engine = sim.open();
            }
            let late = follow(&mut engine, &id);
            let expected = [&["accepted", "output input=false"][..], told].concat();
            assert_eq!(events(&late), expected, "{restarted}");
        }
    }
}

#[test]
fn a_log_without_an_index_is_followed_as_stdout() {
    for text in ["", "from an older daemon\n"] {
        let sim = Sim::new("", None);
        let mut engine = sim.open();
        let (id, _first) = start_followed(&sim, &mut engine);
        let capture = sim.spawner.spawns()[0].capture.clone().unwrap();
        fs::remove_file(capture.index).unwrap();
        fs::write(capture.log, text).unwrap();
        let follower = follow(&mut engine, &id);
        let files = follower.files.try_recv().unwrap();
        assert_eq!(read_output(&files), [text, ""]);
        assert_eq!(
            fcntl_getfl(&files.index).unwrap() & OFlags::RWMODE,
            OFlags::RDONLY
        );
        sim.finish(1000, 0);
        sim.tick(&mut engine, 1);
        let old = engine.attach(id, Some(sim.stdio())).unwrap();
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&old), (Outcome::Passed, 0));
        let stdout = fs::read_to_string(sim.dir.path().join("stdout")).unwrap();
        assert_eq!(stdout, text);
    }
}

#[test]
fn following_with_descriptors_is_refused_and_a_gate_has_no_output_to_follow() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let (id, _follower) = start_followed(&sim, &mut engine);
    let error = engine
        .attach_with(id, &following(), Some(sim.stdio()))
        .unwrap_err();
    assert!(matches!(error, EngineError::BadRequest(_)), "{error}");

    sim.declaration(ONE_STEP);
    let gate = engine
        .submit_gate_with(sim.gate(Guard::Off), &following())
        .unwrap();
    let follower = follow(&mut engine, &gate);
    sim.tick(&mut engine, 1);
    sim.finish(1001, 0);
    sim.tick(&mut engine, 1);
    let seen = events(&follower);
    assert_eq!(seen.last().unwrap(), "gate_finished");
    assert!(!seen.iter().any(|event| event.starts_with("output")));
}

#[test]
fn a_request_waits_its_own_rejoin_time_for_a_client() {
    for (submitted, attached, limit) in [
        (None, None, 5),
        (Some(7), None, 7),
        (Some(0), None, 0),
        (Some(7), Some(9), 9),
        (None, Some(3), 3),
    ] {
        let sim = Sim::new(&format!("{CPU}\n[queue]\nclient_grace = '5ms'\n"), None);
        let mut engine = sim.open();
        busy(&sim, &mut engine);
        let options = |ms: Option<u64>| RequestOptions {
            rejoin_ms: ms,
            ..RequestOptions::default()
        };
        let id = engine
            .submit_run_with(
                sim.run(1, 1, false, true),
                &options(submitted),
                Some(sim.stdio()),
            )
            .unwrap();
        let first = engine
            .attach_with(id.clone(), &options(submitted), None)
            .unwrap();
        let second = engine
            .attach_with(id.clone(), &options(attached), None)
            .unwrap();
        engine.leave(&id, first.client).unwrap();
        sim.tick(&mut engine, 20);
        assert_eq!(engine.queue().len(), 1, "one client is still there");
        engine.leave(&id, second.client).unwrap();
        assert_eq!(records(&sim, "detached").len(), 1);
        if limit > 0 {
            sim.tick(&mut engine, limit - 1);
            assert_eq!(engine.queue().len(), 1, "{submitted:?} {attached:?}");
            sim.tick(&mut engine, 1);
        } else {
            sim.tick(&mut engine, 0);
        }
        assert_eq!(engine.queue(), [], "{submitted:?} {attached:?}");
        let finished = &records(&sim, "request_finished")[0]["result"];
        assert_eq!(finished["outcome"], "cancelled");
        let stored = &records(&sim, "request_submitted")[0];
        assert_eq!(stored.get("rejoin_ms"), submitted.map(Value::from).as_ref());
        assert_eq!(stored["request"].get("rejoin_ms"), None);
        let rows = records(&sim, "attached");
        assert_eq!(rows.len(), 2);
        for (row, sent) in rows.iter().zip([submitted, attached]) {
            assert_eq!(row.get("rejoin_ms"), sent.map(Value::from).as_ref());
            let fields = 3 + usize::from(sent.is_some());
            assert_eq!(row.as_object().unwrap().len(), fields, "{row}");
        }
    }
}

#[test]
fn a_client_back_within_the_rejoin_time_keeps_the_request() {
    let sim = Sim::new(CPU, None);
    let mut engine = sim.open();
    busy(&sim, &mut engine);
    let request = sim.run(1, 1, false, true);
    let options = RequestOptions {
        follow: true,
        rejoin_ms: Some(10),
        ..RequestOptions::default()
    };
    let id = engine.submit_run_with(request, &options, None).unwrap();
    let first = engine.attach_with(id.clone(), &options, None).unwrap();
    for _ in 0..2 {
        engine.leave(&id, first.client).unwrap();
        sim.tick(&mut engine, 9);
        let back = follow(&mut engine, &id);
        sim.tick(&mut engine, 50);
        assert_eq!(engine.queue().len(), 1);
        engine.leave(&id, back.client).unwrap();
        follow(&mut engine, &id);
    }
}

#[test]
fn a_rejoin_time_above_thirty_minutes_is_refused_and_nothing_is_stored() {
    let sim = Sim::new("", None);
    sim.declaration(ONE_STEP);
    let mut engine = sim.open();
    let most = rejoining(HALF_HOUR_MS);
    let more = rejoining(HALF_HOUR_MS + 1);
    let run = sim.run(1, 1, false, true);
    let gate = sim.gate(Guard::Off);
    for error in [
        engine
            .submit_run_with(run.clone(), &more, Some(sim.stdio()))
            .unwrap_err(),
        engine.submit_gate_with(gate.clone(), &more).unwrap_err(),
    ] {
        assert_eq!(error.code(), "bad_request");
        assert!(error.to_string().contains("1800000"), "{error}");
    }
    assert!(
        !fs::read_to_string(sim.state.join("ledger.jsonl"))
            .unwrap()
            .contains("request_submitted")
    );

    let id = engine
        .submit_run_with(run, &most, Some(sim.stdio()))
        .unwrap();
    engine.submit_gate_with(gate, &most).unwrap();
    let error = engine.attach_with(id.clone(), &more, None).unwrap_err();
    assert_eq!(error.code(), "bad_request");
    engine.attach_with(id, &most, None).unwrap();
    let stored: Vec<_> = records(&sim, "request_submitted")
        .iter()
        .map(|row| row["rejoin_ms"].clone())
        .collect();
    assert_eq!(stored, [json!(1_800_000), json!(1_800_000)]);
}

#[test]
fn a_client_that_is_not_counted_does_not_keep_a_request_attached() {
    let sim = Sim::new(CPU, None);
    let mut engine = sim.open();
    busy(&sim, &mut engine);
    let (id, counted) = start_followed(&sim, &mut engine);
    let watching = follow(&mut engine, &id);
    engine.stop_counting(&id, watching.client);
    engine.leave(&id, watching.client).unwrap();
    assert_eq!(records(&sim, "detached"), [] as [Value; 0]);
    let watching = follow(&mut engine, &id);
    engine.stop_counting(&id, watching.client);
    engine.leave(&id, counted.client).unwrap();
    assert_eq!(records(&sim, "detached").len(), 1);
}

#[test]
fn a_repeated_submission_joins_the_first_whatever_its_rejoin_time_or_output_mode() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let mut request = sim.run(1, 1, false, true);
    let Request::SubmitRun {
        submission_token, ..
    } = &mut request
    else {
        unreachable!()
    };
    *submission_token = Some("t-1".into());
    let first = RequestOptions {
        follow: true,
        rejoin_ms: Some(1000),
        ..RequestOptions::default()
    };
    let id = engine
        .submit_run_with(request.clone(), &first, None)
        .unwrap();
    let mut followers = vec![engine.attach_with(id.clone(), &first, None).unwrap()];
    sim.tick(&mut engine, 1);
    for options in [following(), rejoining(5)] {
        let known = engine.existing_submission_with(&request, &options);
        assert_eq!(known.unwrap(), Some(id.clone()));
        let again = engine
            .submit_run_with(request.clone(), &options, None)
            .unwrap();
        assert_eq!(again, id);
        let stdio = (!options.follow).then(|| sim.stdio());
        followers.push(engine.attach_with(id.clone(), &options, stdio).unwrap());
    }
    assert!(sim.spawner.push_output(1000, Channel::Stdout, b"once"));
    sim.finish(1000, 0);
    sim.tick(&mut engine, 1);
    for follower in &followers {
        assert_eq!(events(follower).last().unwrap(), "run_finished passed");
    }
    assert_eq!(sim.spawner.spawns().len(), 1);
    assert_eq!(records(&sim, "request_submitted").len(), 1);
    let stdout = fs::read_to_string(sim.dir.path().join("stdout")).unwrap();
    assert_eq!(stdout, "once");
}

#[test]
fn every_row_of_a_request_with_new_options_is_read_by_the_installed_version() {
    let sim = Sim::new("", None);
    sim.declaration(
        "version = 1\n[steps.unit]\nrun = 'unit'\nunits = ['*.case']\n[gates]\ndefault = ['unit']\n",
    );
    fs::write(sim.repo.join("one.case"), "").unwrap();
    let options = RequestOptions {
        caller_env: BTreeMap::from([("HOME".into(), "/home/caller".into())]),
        reason: Some("release".into()),
        follow: true,
        rejoin_ms: Some(250),
        ..RequestOptions::default()
    };
    let mut engine = sim.open();
    sim_support::control(
        &mut engine,
        Request::SerialAdd {
            repo: sim.repo.display().to_string(),
            step: "unit".into(),
            unit: "one.case".into(),
            reason: "shared port".into(),
            evidence: None,
            note: None,
        },
    );
    let mut original = None;
    for kind in ["run", "gate", "repro", "prove"] {
        let id = match kind {
            "run" => engine.submit_run_with(sim.run(1, 1, false, true), &options, None),
            "gate" => engine.submit_gate_with(sim.gate(Guard::Off), &options),
            "repro" => engine.submit_repro_with(
                Request::SubmitRepro {
                    submission_token: None,
                    id: original.clone().unwrap(),
                    step: Some("unit".into()),
                    shard: 1,
                    label: None,
                },
                &options,
            ),
            _ => engine.submit_prove_as_with(
                Request::SerialProve {
                    submission_token: None,
                    repo: sim.repo.display().to_string(),
                    step: "unit".into(),
                    unit: "one.case".into(),
                    runs: 1,
                    seed: Some(7),
                    label: None,
                    client: None,
                },
                &options,
                airspace_engine::CallerKind::Local,
            ),
        }
        .unwrap();
        if kind == "gate" {
            original = Some(id.to_string());
        }
        let follower = engine.attach_with(id.clone(), &options, None).unwrap();
        // The first launch of each is held and then dropped, which adds a requeue row.
        sim.spawner.set_next_release(FakeRelease::Never);
        sim.tick(&mut engine, 1);
        sim.tick(&mut engine, 1);
        sim.tick(&mut engine, 100);
        engine.leave(&id, follower.client).unwrap();
        let follower = engine.attach_with(id.clone(), &options, None).unwrap();
        while let Some(pid) = sim.spawner.running().pop() {
            sim.finish(pid, 0);
            sim.tick(&mut engine, 1);
        }
        assert_eq!(outcome(&follower.events), (Outcome::Passed, 0), "{kind}");
    }
    let ledger = fs::read_to_string(sim.state.join("ledger.jsonl")).unwrap();
    let mut kinds = BTreeMap::new();
    for line in ledger.lines() {
        let row: installed::Frame = serde_json::from_str(line)
            .unwrap_or_else(|error| panic!("the installed version cannot read {line}: {error}"));
        assert_eq!(row.v, 1);
        let kind = serde_json::from_str::<Value>(line).unwrap()["rec"]["type"].clone();
        *kinds.entry(kind.as_str().unwrap().to_owned()).or_insert(0) += 1;
    }
    for kind in [
        "request_submitted",
        "job_requeued",
        "job_finished",
        "request_finished",
        "detached",
    ] {
        assert_eq!(kinds[kind], 4, "{kind}");
    }
    let submitted = records(&sim, "request_submitted");
    assert!(submitted.iter().all(|row| row["rejoin_ms"] == 250));

    // The copy is as strict as that version: a new field inside the request stops it.
    let mut row = json!({"v": 1, "rec": submitted[0]});
    row["rec"]["request"]["follow"] = json!(true);
    assert!(serde_json::from_value::<installed::Frame>(row).is_err());
}

/// The ledger types of commit b2f00cc, copied as they were. Never change them to make a test pass:
/// a row they cannot read stops a daemon that is rolled back to that version.
#[allow(dead_code)]
mod installed {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use jiff::Timestamp;
    use serde::Deserialize;

    type JobId = String;
    type RequestId = String;

    #[derive(Deserialize)]
    pub struct Frame {
        pub v: u32,
        pub rec: LedgerRecord,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum LedgerRecord {
        DaemonStarted {
            ts: Timestamp,
            pid: u32,
        },
        RequestSubmitted {
            ts: Timestamp,
            id: RequestId,
            request: Box<Request>,
            #[serde(default)]
            fingerprint: Option<String>,
        },
        JobQueued {
            ts: Timestamp,
            job: Box<JobSpec>,
        },
        JobStarted {
            ts: Timestamp,
            job: JobId,
            pid: u32,
            start_token: JobStartToken,
            leaf: Option<PathBuf>,
        },
        JobFinished {
            ts: Timestamp,
            #[serde(default)]
            reason: Option<String>,
            job: JobId,
            outcome: Outcome,
            exit_code: i32,
            duration_ms: u64,
            peak_bytes: u64,
        },
        JobRequeued {
            ts: Timestamp,
            job: JobId,
            reason: String,
        },
        RequestFinished {
            ts: Timestamp,
            result: RequestResult,
        },
        ProfileSet {
            ts: Timestamp,
            name: String,
            source: ProfileSource,
            until: Option<Timestamp>,
        },
        HoldSet {
            ts: Timestamp,
            purpose: String,
            threads: u32,
            until: Option<Timestamp>,
        },
        HoldReleased {
            ts: Timestamp,
            purpose: String,
        },
        LimitSet {
            ts: Timestamp,
            id: RequestId,
            threads: Option<u32>,
        },
        ConfigSet {
            ts: Timestamp,
            key: String,
            value: String,
        },
        ProposalPending {
            ts: Timestamp,
            repo: PathBuf,
            proposal: PendingProposal,
        },
        ProposalResolved {
            ts: Timestamp,
            repo: PathBuf,
            step: String,
            unit: String,
        },
        Control {
            ts: Timestamp,
            op: String,
            caller: String,
        },
        InstanceCreated {
            ts: Timestamp,
            repo: PathBuf,
            resource: String,
            name: String,
        },
        InstanceDestroyed {
            ts: Timestamp,
            repo: PathBuf,
            resource: String,
            name: String,
        },
        Attached {
            ts: Timestamp,
            id: RequestId,
        },
        Detached {
            ts: Timestamp,
            id: RequestId,
        },
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    pub enum RequestResult {
        Gate(GateResult),
        Run(RunResult),
    }

    #[derive(Deserialize)]
    pub struct JobStartToken {
        pub boot_id: String,
        pub starttime: u64,
    }

    #[derive(Deserialize)]
    pub struct JobSpec {
        pub id: JobId,
        pub request: RequestId,
        pub kind: JobKind,
        pub argv: Vec<String>,
        pub cwd: PathBuf,
        pub env: BTreeMap<String, String>,
        pub threads: ThreadRange,
        pub mem_bytes: Option<u64>,
        pub preemptible: bool,
        pub rerunnable: bool,
        pub label: Option<String>,
        pub client: Option<String>,
        pub repo: Option<PathBuf>,
        pub repo_name: Option<String>,
        pub gate: Option<String>,
        pub step: Option<String>,
        pub shard: Option<u32>,
        pub seed: u64,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum JobKind {
        Run,
        Shard,
    }

    #[derive(Deserialize)]
    pub struct ThreadRange {
        pub min: u32,
        pub max: u32,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "kebab-case")]
    pub enum ProfileSource {
        Default,
        Set,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
    pub enum Request {
        Hello {
            proto: u32,
            client: String,
            client_version: String,
        },
        SubmitRun {
            #[serde(default)]
            submission_token: Option<String>,
            argv: Vec<String>,
            cwd: String,
            env: BTreeMap<String, String>,
            threads: Threads,
            mem_bytes: Option<u64>,
            label: Option<String>,
            fail_fast: bool,
            preemptible: bool,
            id: Option<String>,
        },
        SubmitGate {
            #[serde(default)]
            submission_token: Option<String>,
            #[serde(default)]
            id: Option<String>,
            repo: String,
            gate: String,
            steps: Vec<String>,
            base: Option<String>,
            env: BTreeMap<String, String>,
            fallback_argv: Option<Vec<String>>,
            fail_fast: bool,
            deadline_ms: Option<u64>,
            guard: Guard,
            label: Option<String>,
            client: Option<String>,
        },
        AttachSubmission {
            submission_token: String,
            #[serde(default)]
            fingerprint: Option<String>,
        },
        CancelSubmission {
            submission_token: String,
            fingerprint: String,
        },
        Attach {
            id: String,
        },
        Cancel {
            id: String,
        },
        Status {},
        Queue {},
        Why {
            id: String,
        },
        Doctor {},
        ProfileList {},
        ProfileUse {
            name: String,
            for_ms: Option<u64>,
            until: Option<String>,
        },
        HoldStarts {
            for_ms: Option<u64>,
            until: Option<String>,
        },
        ReleaseStarts {},
        HoldThreads {
            purpose: String,
            threads: u32,
            for_ms: Option<u64>,
            until: Option<String>,
        },
        ReleaseThreads {
            purpose: String,
        },
        Limit {
            id: String,
            threads: Option<u32>,
        },
        SerialList {
            repo: String,
        },
        SerialAdd {
            repo: String,
            step: String,
            unit: String,
            reason: String,
            evidence: Option<String>,
            note: Option<String>,
        },
        SerialRemove {
            repo: String,
            step: String,
            unit: String,
        },
        SerialDismiss {
            repo: String,
            step: String,
            unit: String,
        },
        SerialProve {
            #[serde(default)]
            submission_token: Option<String>,
            repo: String,
            step: String,
            unit: String,
            runs: u32,
            seed: Option<u64>,
            label: Option<String>,
            client: Option<String>,
        },
        SubmitRepro {
            #[serde(default)]
            submission_token: Option<String>,
            id: String,
            step: Option<String>,
            shard: u32,
            label: Option<String>,
        },
        ConfigSet {
            key: String,
            value: String,
        },
        DashboardToken {
            rotate: bool,
        },
        GateDetail {
            id: String,
        },
        Log {
            id: String,
            step: String,
            shard: u32,
            offset: u64,
            max_bytes: u32,
        },
        History {
            days: u32,
        },
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Guard {
        Write,
        Report,
        Off,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Threads {
        pub min: u32,
        pub max: u32,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Outcome {
        Passed,
        Failed,
        Queued,
        Preempted,
        ResourceInterrupted,
        Cancelled,
        Deadline,
        Skipped,
        Error,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename = "gate_result")]
    pub struct GateResult {
        pub proto: u32,
        pub id: String,
        pub repo: String,
        pub gate: String,
        pub outcome: Outcome,
        pub exit_code: i32,
        pub submitted_at: String,
        pub finished_at: String,
        pub wall_ms: u64,
        pub waited_ms: u64,
        pub steps: Vec<StepResult>,
        pub serial_proposals: Vec<SerialProposal>,
        pub serial_written: bool,
        pub lint: Vec<LintFinding>,
        pub resource_interruptions: Vec<ResourceInterruption>,
    }

    #[derive(Deserialize)]
    pub struct StepResult {
        pub step: String,
        pub outcome: Outcome,
        pub needs: Vec<String>,
        pub wall_ms: u64,
        pub shards: Vec<ShardResult>,
        pub guard: Vec<GuardResult>,
    }

    #[derive(Deserialize)]
    pub struct ShardResult {
        pub shard: u32,
        pub of: u32,
        pub serial: bool,
        pub units: Vec<String>,
        pub threads: u32,
        pub attempts: u32,
        pub outcome: Outcome,
        pub exit_code: Option<i32>,
        pub duration_ms: u64,
        pub log: String,
        pub peak_bytes: u64,
        pub waits: Vec<ShardWait>,
    }

    #[derive(Deserialize)]
    pub struct GuardResult {
        pub unit: String,
        pub failed_in_parallel: bool,
        pub passed_alone: bool,
    }

    #[derive(Deserialize)]
    pub struct ResourceInterruption {
        pub step: String,
        pub shard: u32,
        pub kind: String,
        pub detail: String,
    }

    #[derive(Deserialize)]
    pub struct SerialProposal {
        pub step: String,
        pub unit: String,
        pub reason: String,
        pub evidence: String,
        pub since: String,
        pub note: Option<String>,
    }

    #[derive(Deserialize)]
    pub struct LintFinding {
        pub path: String,
        pub line: u32,
        pub col: u32,
        pub rule: String,
        pub severity: Severity,
        pub message: String,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Severity {
        Error,
        Warning,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename = "run_result")]
    pub struct RunResult {
        #[serde(default)]
        pub reason: Option<String>,
        pub proto: u32,
        pub id: String,
        pub outcome: Outcome,
        pub exit_code: i32,
        pub waited_ms: u64,
        pub wall_ms: u64,
        pub peak_bytes: u64,
    }

    #[derive(Deserialize)]
    pub struct ShardWait {
        pub reason: String,
        pub ms: u64,
    }

    #[derive(Deserialize)]
    pub struct PendingProposal {
        pub step: String,
        pub unit: String,
        pub gate: String,
        pub observed_at: String,
        pub failed_in_parallel: bool,
        pub passed_alone: bool,
    }
}
