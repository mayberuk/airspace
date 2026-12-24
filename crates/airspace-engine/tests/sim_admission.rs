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
#[expect(
    clippy::too_many_lines,
    reason = "the descriptor handoff and both clients are checked together"
)]
fn reattach_replays_the_log_then_relays_live_output_and_new_stdin() {
    use std::fs::{self, File};
    use std::io::{Read as _, Write as _};
    use std::sync::{Arc, Mutex};

    use airspace_engine::Stdio;
    use airspace_host::fake::FakeSpawner;
    use airspace_host::{ExitRecord, HostError, JobStdio, Signal, SpawnRequest, Spawned, Spawner};
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

    struct Capture {
        inner: Arc<FakeSpawner>,
        cwd: std::path::PathBuf,
        descriptors: Mutex<Option<Stdio>>,
    }

    impl Spawner for Capture {
        fn spawn(&self, request: SpawnRequest) -> Result<Spawned, HostError> {
            assert_eq!(request.command, "exec 'printf' '%s' 'two words' ''");
            assert_eq!(request.cwd, self.cwd);
            assert_eq!(
                request.env,
                std::collections::BTreeMap::from([
                    ("AIRSPACE_JOB_ID".into(), "j-0002".into()),
                    ("AIRSPACE_THREADS".into(), "1".into()),
                ])
            );
            assert!(request.affinity.is_none());
            assert!(request.cgroup_procs.is_none());
            let JobStdio::Handed {
                stdin,
                stdout,
                stderr,
            } = &request.stdio
            else {
                panic!("run must have job pipes");
            };
            self.descriptors.lock().unwrap().replace([
                stdin.try_clone().unwrap(),
                stdout.try_clone().unwrap(),
                stderr.try_clone().unwrap(),
            ]);
            self.inner.spawn(request)
        }

        fn signal_session(&self, sid: u32, signal: Signal) -> Result<usize, HostError> {
            panic!("unexpected signal {signal:?} for {sid}")
        }

        fn read_exit(&self, exit_file: &std::path::Path) -> Result<Option<ExitRecord>, HostError> {
            self.inner.read_exit(exit_file)
        }
    }

    let sim = Sim::new(CPU, None);
    let spawner = Arc::new(Capture {
        inner: sim.spawner.clone(),
        cwd: sim.repo.clone(),
        descriptors: Mutex::new(None),
    });
    let mut engine = sim.open_with_spawner(spawner.clone()).unwrap();
    let (first_input, _first_writer) = rustix::pipe::pipe().unwrap();
    let first_out = sim.dir.path().join("first-out");
    let first_err = sim.dir.path().join("first-err");
    let id = engine
        .submit_run(
            sim.run(1, 1, false, true),
            [
                first_input,
                File::create(&first_out).unwrap().into(),
                File::create(&first_err).unwrap().into(),
            ],
        )
        .unwrap();
    engine.attach(id.clone(), None).unwrap();
    sim.tick(&mut engine, 1);

    let [read, write_out, write_err] = spawner.descriptors.lock().unwrap().take().unwrap();
    let (mut job_in, mut job_out, mut job_err) = (
        File::from(read),
        File::from(write_out),
        File::from(write_err),
    );
    job_out.write_all(b"before\n").unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(fs::read(&first_out).unwrap(), b"before\n");
    engine.detach(id.clone()).unwrap();
    job_err.write_all(b"detached\n").unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(fs::read(first_err).unwrap(), [] as [u8; 0]);

    let second_out = sim.dir.path().join("second-out");
    let second_err = sim.dir.path().join("second-err");
    let (second_input, second_writer) = rustix::pipe::pipe().unwrap();
    File::from(second_writer).write_all(b"new stdin\n").unwrap();
    let events = engine
        .attach(
            id,
            Some([
                second_input,
                File::create(&second_out).unwrap().into(),
                File::create(&second_err).unwrap().into(),
            ]),
        )
        .unwrap();
    sim.tick(&mut engine, 1);
    let mut input = [0; 10];
    fcntl_setfl(&job_in, fcntl_getfl(&job_in).unwrap() | OFlags::NONBLOCK).unwrap();
    job_in.read_exact(&mut input).unwrap();
    assert_eq!(&input, b"new stdin\n");
    assert_eq!(fs::read(&second_out).unwrap(), b"before\ndetached\n");

    job_out.write_all(b"live output\n").unwrap();
    job_err.write_all(b"live error\n").unwrap();
    drop((job_out, job_err));
    sim.finish(1000, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(
        fs::read(second_out).unwrap(),
        b"before\ndetached\nlive output\n"
    );
    assert_eq!(fs::read(second_err).unwrap(), b"live error\n");
    assert_eq!(fs::read(first_out).unwrap(), b"before\n");
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
}
