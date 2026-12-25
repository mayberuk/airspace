mod sim_support;

use airspace_engine::{CallerKind, EngineError};
use airspace_model::RequestId;
use airspace_proto::{Message, Outcome, Request, WaitEvent};
use sim_support::{GIB, Sim, control, outcome};

const CPU: &str = "[cpu]\nwindow = '1ms'\nstart_charge = '0s'\nheadroom_threads = 1\n";

#[test]
fn measured_idle_starts_exact_fit_and_refuses_one_past() {
    let sim = Sim::new(CPU, None);
    let mut engine = sim.open();
    sim.host.set_snapshot(Sim::snapshot(4, 16 * GIB));
    sim.tick(&mut engine, 1);
    let (large, _) = sim.submit_run(&mut engine, 4, 4);
    let (fits, _) = sim.submit_run(&mut engine, 3, 3);
    sim.tick(&mut engine, 1);
    let status = engine.status();
    assert_eq!(
        status
            .running
            .iter()
            .map(|job| (job.id.as_str(), job.threads))
            .collect::<Vec<_>>(),
        [(fits.as_str(), 3)]
    );
    assert_eq!(
        (
            status.queued[0].id.as_str(),
            status.queued[0].reason.as_str()
        ),
        (large.as_str(), "cpu")
    );
}

#[test]
fn seeded_idle_invariant_after_profile_holds_and_limits() {
    let sim = Sim::new(
        &format!("{CPU}\n[profiles.work]\nkeep_cpus = '7'\nmax_threads = 6\n"),
        None,
    );
    let mut engine = sim.open();
    control(
        &mut engine,
        Request::ProfileUse {
            name: "work".into(),
            for_ms: None,
            until: None,
        },
    );
    sim.tick(&mut engine, 1);
    let mut seed = 347_u32;
    for _ in 0..100 {
        for pid in sim.spawner.running() {
            sim.finish(pid, 0);
        }
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let busy = (seed >> 16) % 7;
        let held = (seed >> 27) % 3;
        let min = ((seed >> 21) % 6) + 1;
        control(
            &mut engine,
            Request::HoldThreads {
                purpose: "other".into(),
                threads: held + 1,
                for_ms: Some(2),
                until: None,
            },
        );
        sim.host.set_snapshot(Sim::snapshot(busy, 16 * GIB));
        let (id, _) = sim.submit_run(&mut engine, min, min);
        sim.tick(&mut engine, 1);
        let status = engine.status();
        let used: u32 = status.running.iter().map(|job| job.threads).sum();
        let budget = 6_u32.saturating_sub(busy + held + 1);
        assert!(used <= budget);
        if !status.running.iter().any(|job| job.id == id.as_str()) {
            assert!(min > budget - used, "fit without a start for {id}");
        }
        for job in status.queued {
            assert!(job.need.need.unwrap_or_default() > u64::from(budget - used));
            engine.cancel(RequestId(job.id)).unwrap();
        }
    }
}

#[test]
fn wait_leave_admit_and_measurements_survive_reopen() {
    let sim = Sim::new(CPU, None);
    let mut engine = sim.open();
    sim.host.set_snapshot(Sim::snapshot(8, 7 * GIB));
    sim.tick(&mut engine, 1);
    let (id, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 4);
    let waits = engine.why(id.clone()).unwrap();
    assert_eq!(waits.len(), 1);
    let row = &waits[0];
    assert_eq!(
        (
            row.event,
            row.reason.as_str(),
            row.position,
            row.queue_depth,
            row.threads,
            row.mem_available,
            row.waited_ms
        ),
        (WaitEvent::Wait, "cpu", 1, 1, 8, 7 * GIB, None)
    );
    assert!((row.busy_threads - 8.0).abs() < f64::EPSILON);
    control(
        &mut engine,
        Request::HoldStarts {
            for_ms: None,
            until: None,
        },
    );
    sim.tick(&mut engine, 1);
    control(&mut engine, Request::ReleaseStarts {});
    sim.host.set_snapshot(Sim::snapshot(0, 16 * GIB));
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 1);
    drop(engine);
    let rows = sim.open().why(id).unwrap();
    assert_eq!(rows[0], waits[0]);
    assert_eq!(
        rows.iter()
            .map(|r| (r.event, r.reason.as_str(), r.waited_ms))
            .collect::<Vec<_>>(),
        [
            (WaitEvent::Wait, "cpu", None),
            (WaitEvent::Leave, "cpu", Some(5)),
            (WaitEvent::Wait, "hold", None),
            (WaitEvent::Admit, "hold", Some(1))
        ]
    );
}

#[test]
fn fail_fast_ready_attach_and_expiry() {
    let sim = Sim::new(&format!("{CPU}\n[queue]\nready_hold = '5ms'\n"), None);
    let mut engine = sim.open();
    sim.host.set_snapshot(Sim::snapshot(8, 16 * GIB));
    sim.tick(&mut engine, 1);
    let id = engine
        .submit_run(sim.run(1, 1, true, true), sim.stdio())
        .unwrap();
    let first = engine.attach(id.clone(), None).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&first), (Outcome::Queued, 75));
    sim.host.set_snapshot(Sim::snapshot(0, 16 * GIB));
    sim.tick(&mut engine, 1);
    assert_eq!(
        sim.spawner.spawns(),
        [] as [airspace_host::fake::FakeSpawn; 0]
    );
    let events = engine.attach(id.clone(), Some(sim.stdio())).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.running().len(), 1);
    sim.finish(sim.spawner.running()[0], 9);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Failed, 9));

    sim.host.set_snapshot(Sim::snapshot(8, 16 * GIB));
    let id = engine
        .submit_run(sim.run(1, 1, true, true), sim.stdio())
        .unwrap();
    sim.tick(&mut engine, 1);
    sim.host.set_snapshot(Sim::snapshot(0, 16 * GIB));
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 5);
    assert_eq!(
        outcome(&engine.attach(id, None).unwrap()),
        (Outcome::Cancelled, 130)
    );
}

#[test]
fn waiting_disconnect_expires_at_grace_boundary() {
    let sim = Sim::new(&format!("{CPU}\n[queue]\nclient_grace = '5ms'\n"), None);
    let mut engine = sim.open();
    sim.host.set_snapshot(Sim::snapshot(8, 16 * GIB));
    sim.tick(&mut engine, 1);
    let (id, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    engine.detach(id.clone()).unwrap();
    sim.tick(&mut engine, 4);
    assert_eq!(engine.queue()[0].id, id.as_str());
    sim.tick(&mut engine, 1);
    assert_eq!(
        outcome(&engine.attach(id, None).unwrap()),
        (Outcome::Cancelled, 130)
    );
    assert_eq!(
        sim.spawner.spawns(),
        [] as [airspace_host::fake::FakeSpawn; 0]
    );
}

#[test]
fn lock_is_per_state_directory_and_released_on_drop() {
    let first = Sim::new(CPU, None);
    let other = Sim::new(CPU, None);
    let engine = first.open();
    assert!(matches!(first.try_open(), Err(EngineError::EngineBusy)));
    let _other_engine = other.open();
    drop(engine);
    assert!(first.try_open().is_ok());
}

#[test]
fn malformed_run_ranges_commands_and_ids_are_refused() {
    let sim = Sim::new(CPU, None);
    let mut engine = sim.open();
    for request in [sim.run(0, 1, false, true), sim.run(2, 1, false, true)] {
        assert_eq!(
            engine.submit_run(request, sim.stdio()).unwrap_err().code(),
            "bad_request"
        );
    }
    let mut request = sim.run(1, 1, false, true);
    let Request::SubmitRun { argv, .. } = &mut request else {
        unreachable!()
    };
    argv.clear();
    assert_eq!(
        engine.submit_run(request, sim.stdio()).unwrap_err().code(),
        "bad_request"
    );
    let mut request = sim.run(1, 1, false, true);
    let Request::SubmitRun { id, .. } = &mut request else {
        unreachable!()
    };
    *id = Some("../escape".into());
    assert_eq!(
        engine.submit_run(request, sim.stdio()).unwrap_err().code(),
        "bad_request"
    );
    assert_eq!(
        engine
            .control(
                Message::Request(Request::Log {
                    id: "unknown".into(),
                    step: "unit".into(),
                    shard: 1,
                    offset: 0,
                    max_bytes: 524_289
                }),
                CallerKind::Local
            )
            .unwrap_err()
            .code(),
        "bad_request"
    );
    assert_eq!(
        sim.spawner.spawns(),
        [] as [airspace_host::fake::FakeSpawn; 0]
    );
}

#[test]
fn reattach_replays_the_log_then_relays_live_output_and_new_stdin() {
    use std::fs::{self, File};
    use std::io::{Read as _, Write as _};
    use std::os::unix::net::UnixListener;

    use airspace_host::Channel;

    let sim = Sim::new(CPU, None);
    let mut engine = sim.open();
    let (first_input, _first_writer) = rustix::pipe::pipe().unwrap();
    let [first_out, first_err, second_out, second_err] =
        ["first-out", "first-err", "second-out", "second-err"]
            .map(|name| sim.dir.path().join(name));
    let create = |path: &std::path::Path| File::create(path).unwrap().into();
    let id = engine
        .submit_run(
            sim.run(1, 1, false, true),
            [first_input, create(&first_out), create(&first_err)],
        )
        .unwrap();
    engine.attach(id.clone(), None).unwrap();
    sim.tick(&mut engine, 1);

    let spawn = sim.spawner.spawns().remove(0);
    assert_eq!(spawn.command, "exec 'printf' '%s' 'two words' ''");
    assert_eq!(spawn.cwd, sim.repo);
    assert_eq!(
        spawn.env,
        std::collections::BTreeMap::from([
            ("AIRSPACE_JOB_ID".into(), "j-0002".into()),
            ("AIRSPACE_THREADS".into(), "1".into()),
        ])
    );
    assert_eq!((spawn.affinity, spawn.cgroup_procs), (None, None));
    let (_folder, input) = sim_support::socket_path(&spawn.capture.unwrap().input);
    let listener = UnixListener::bind(input).unwrap();
    let write = |channel, bytes: &[u8]| assert!(sim.spawner.push_output(1000, channel, bytes));

    write(Channel::Stdout, b"before\n");
    sim.tick(&mut engine, 1);
    assert_eq!(fs::read(&first_out).unwrap(), b"before\n");
    engine.detach(id.clone()).unwrap();
    write(Channel::Stderr, b"detached\n");
    sim.tick(&mut engine, 1);
    assert_eq!(fs::read(first_err).unwrap(), [] as [u8; 0]);
    // The connection of the client that left holds nothing and ends without ending the input.
    let (mut left, _) = listener.accept().unwrap();
    assert_eq!(left.read(&mut [0]).unwrap(), 0);

    let (second_input, second_writer) = rustix::pipe::pipe().unwrap();
    File::from(second_writer).write_all(b"new stdin\n").unwrap();
    let events = engine
        .attach(
            id,
            Some([second_input, create(&second_out), create(&second_err)]),
        )
        .unwrap();
    sim.tick(&mut engine, 1);
    let (mut input, _) = listener.accept().unwrap();
    let mut frames = [0; 18];
    input.read_exact(&mut frames).unwrap();
    assert_eq!(&frames, b"\x0a\0\0\0new stdin\n\0\0\0\0");
    assert_eq!(fs::read(&second_out).unwrap(), b"before\n");
    assert_eq!(fs::read(&second_err).unwrap(), b"detached\n");

    write(Channel::Stdout, b"live output\n");
    write(Channel::Stderr, b"live error\n");
    sim.finish(1000, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(fs::read(second_out).unwrap(), b"before\nlive output\n");
    assert_eq!(fs::read(second_err).unwrap(), b"detached\nlive error\n");
    assert_eq!(fs::read(first_out).unwrap(), b"before\n");
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
}
