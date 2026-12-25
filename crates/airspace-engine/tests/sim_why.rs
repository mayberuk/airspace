mod sim_support;

use std::fs;

use airspace_engine::{CallerInfo, CallerKind, Engine};
use airspace_host::fake::FakeSpawner;
use airspace_host::{
    CgroupSupport, CgroupUsage, Cgroups as _, Controllers, ExitRecord, SessionUsage, Signal,
};
use airspace_model::{PressureLine, RequestId};
use airspace_proto::{Finish, Guard, Message, Outcome, Request, Response, WaitRecord};
use sim_support::{GIB, Sim};

const NO_EXIT: &str = "ended without an exit record";

fn why(engine: &mut Engine, id: &RequestId) -> (Vec<WaitRecord>, Option<Finish>) {
    let request = Request::Why { id: id.to_string() };
    let Message::Response(Response::Why { waits, finish, .. }) = engine
        .control(Message::Request(request), CallerKind::Local)
        .unwrap()
    else {
        panic!("why");
    };
    (waits, finish.map(|finish| *finish))
}

fn finish(engine: &mut Engine, id: &RequestId) -> Finish {
    why(engine, id).1.expect("a finished request")
}

fn end(sim: &Sim, pid: u32, exit_code: Option<i32>, signal: Option<i32>) {
    assert!(sim.spawner.finish(
        pid,
        ExitRecord {
            exit_code,
            signal,
            ended_at: sim_support::EPOCH.parse().unwrap(),
            max_rss_kib: 128,
            not_launched: false,
            output_lost: false,
        }
    ));
    sim.host.set_start_token(pid, None);
}

fn started(sim: &Sim) -> (Engine, RequestId) {
    let mut engine = sim.open();
    let (id, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    (engine, id)
}

fn cancel(engine: &mut Engine, id: &RequestId, info: CallerInfo) {
    let request = Request::Cancel { id: id.to_string() };
    engine
        .control_as(Message::Request(request), CallerKind::Local, info)
        .unwrap();
}

#[test]
fn an_exit_is_explained_with_its_code_or_signal_and_log_and_survives_a_restart() {
    for (code, signal, cause, outcome, recorded) in [
        (
            Some(3),
            None,
            "the command exited with code 3",
            Outcome::Failed,
            3,
        ),
        (
            Some(0),
            None,
            "the command exited with code 0",
            Outcome::Passed,
            0,
        ),
        (None, Some(9), "killed by SIGKILL", Outcome::Failed, 137),
        (None, Some(15), "killed by SIGTERM", Outcome::Failed, 143),
        (None, Some(40), "killed by signal 40", Outcome::Failed, 168),
    ] {
        let sim = Sim::new("", None);
        let (mut engine, id) = started(&sim);
        assert_eq!(why(&mut engine, &id).1, None, "still running");
        sim.clock.advance(std::time::Duration::from_secs(2));
        end(&sim, 1000, code, signal);
        sim.tick(&mut engine, 1);

        let run_dir = sim.state.join("runs").join(id.as_str());
        let expected = Finish {
            step: None,
            shard: None,
            outcome,
            cause: cause.into(),
            exit_code: Some(recorded),
            signal,
            log: Some(run_dir.join("j-0002.log").display().to_string()),
            run_dir: run_dir.display().to_string(),
            run_dir_gone: false,
            started_at: Some("2026-12-11T00:00:00.001Z".into()),
            ended_at: Some("2026-12-11T00:00:02.002Z".into()),
            shards: Vec::new(),
            more_shards: 0,
        };
        assert_eq!(finish(&mut engine, &id), expected);
        drop(engine);
        let mut engine = sim.open();
        assert_eq!(finish(&mut engine, &id).cause, cause, "after a restart");

        fs::remove_dir_all(&run_dir).unwrap();
        let gone = finish(&mut engine, &id);
        assert_eq!(
            (gone.run_dir_gone, gone.outcome, gone.exit_code),
            (true, outcome, Some(recorded))
        );
    }
}

#[test]
fn a_cancel_names_who_asked_when_the_ledger_says() {
    let by_aspc = CallerInfo {
        uid: Some(1000),
        pid: Some(4121),
        client: Some("aspc".into()),
        reason: Some("testing".into()),
    };
    let by_dashboard = CallerInfo {
        client: Some("dashboard".into()),
        ..CallerInfo::default()
    };
    for (info, cause) in [
        (by_aspc, "cancelled by aspc (pid 4121): testing"),
        (by_dashboard, "cancelled by dashboard"),
    ] {
        let sim = Sim::new("", None);
        let (mut engine, id) = started(&sim);
        cancel(&mut engine, &id, info);
        sim.tick(&mut engine, 1);
        end(&sim, 1000, None, Some(15));
        sim.tick(&mut engine, 1);
        drop(engine);
        let mut engine = sim.open();
        let found = finish(&mut engine, &id);
        assert_eq!(
            (found.outcome, found.cause.as_str(), found.signal),
            (Outcome::Cancelled, cause, Some(15))
        );
    }

    // A run whose client never comes back is cancelled with no control record.
    let sim = Sim::new("[profiles.desk]\nmax_threads = 1\n", None);
    let (mut engine, _) = started(&sim);
    let (queued, _) = sim.submit_run(&mut engine, 1, 1);
    engine.detach(queued.clone()).unwrap();
    end(&sim, 1000, Some(0), None);
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 3_600_000);
    assert_eq!(
        finish(&mut engine, &queued).cause,
        "cancelled; the record does not say by whom"
    );
}

#[test]
fn a_run_past_its_deadline_says_so() {
    let sim = Sim::new("", None);
    sim.declaration("version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n");
    let mut engine = sim.open();
    let mut request = sim.gate(Guard::Off);
    let Request::SubmitGate { deadline_ms, .. } = &mut request else {
        unreachable!()
    };
    *deadline_ms = Some(1_000);
    let id = engine.submit_gate(request).unwrap();
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 1_000);
    end(&sim, 1000, None, Some(15));
    sim.tick(&mut engine, 1);

    let found = finish(&mut engine, &id);
    assert_eq!(
        (found.outcome, found.cause.as_str()),
        (Outcome::Deadline, "past its deadline")
    );
}

#[test]
fn a_run_stopped_for_memory_pressure_says_airspace_stopped_it() {
    let sim = Sim::new(
        "[memory]\nmode = 'enforce'\n[pressure]\nwindow = '100ms'\nstop_windows = 2\nresume_windows = 1\n[stop]\ngrace = '10ms'\n",
        None,
    );
    let pressure = |engine: &mut Engine, total_us: u64, ms: u64| {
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
    };
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 2_001);
    sim.tick(&mut engine, 1);
    let (cheaper, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    for pid in sim.spawner.running() {
        sim.host
            .set_start_token(pid, Some(FakeSpawner::start_token_for(pid)));
        sim.host.set_session_usage(
            pid,
            SessionUsage {
                processes: 1,
                rss_bytes: 32 * 1024,
                cpu_usec: 0,
            },
        );
    }
    pressure(&mut engine, 0, 100);
    pressure(&mut engine, 50_000, 100);
    pressure(&mut engine, 100_000, 100);
    assert_eq!(sim.spawner.signals(), [(1001, Signal::TERM)]);
    end(&sim, 1001, Some(137), None);
    pressure(&mut engine, 105_500, 1);

    let found = finish(&mut engine, &cheaper);
    assert_eq!(
        (found.outcome, found.cause.as_str()),
        (Outcome::Preempted, "stopped by airspace for memory")
    );
}

#[test]
fn a_memory_limit_and_a_run_lost_in_a_restart_say_what_the_record_holds() {
    let limit = "its limit was 576MiB";
    for (group_gone, cause) in [
        (false, "over its memory limit: the kernel killed this run"),
        (
            true,
            "lost in a restart: the daemon was down when this run ended and its cgroup cannot be read",
        ),
    ] {
        let sim = Sim::new(
            "[memory]\nmode = 'shadow'\n[enforcement]\nconflicts = []\n",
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
        let mut request = sim.run(1, 1, false, true);
        let Request::SubmitRun { mem_bytes, .. } = &mut request else {
            unreachable!()
        };
        *mem_bytes = Some(64 << 20);
        sim.tick(&mut engine, 1);
        let id = engine.submit_run(request, sim.stdio()).unwrap();
        sim.tick(&mut engine, 1);
        drop(engine);
        let groups = sim.groups.as_ref().unwrap();
        let leaf = groups.leaves().into_keys().next().unwrap();
        if group_gone {
            groups.remove(&leaf).unwrap();
            sim.host.set_start_token(1000, None);
        } else {
            groups.script_usage(
                &leaf,
                [CgroupUsage {
                    events_oom: 1,
                    events_oom_kill: 1,
                    ..CgroupUsage::default()
                }],
            );
            end(&sim, 1000, None, Some(9));
        }
        let mut engine = sim.open();

        let found = finish(&mut engine, &id);
        assert!(found.cause.starts_with(cause), "{}", found.cause);
        assert!(found.cause.contains("576MiB"), "{limit}: {}", found.cause);
    }
}

#[test]
fn a_job_with_no_exit_record_names_no_other_cause() {
    let sim = Sim::new("", None);
    let (engine, id) = started(&sim);
    drop(engine);
    sim.host.set_start_token(1000, None);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);

    let found = finish(&mut engine, &id);
    assert_eq!(
        (found.cause.as_str(), found.signal, found.exit_code),
        (NO_EXIT, None, Some(70))
    );
}

#[test]
fn a_run_refused_before_it_started_says_why() {
    let sim = Sim::new("[profiles.desk]\nmax_threads = 1\n", None);
    let (mut engine, _) = started(&sim);
    let (queued, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    drop(engine);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);

    let found = finish(&mut engine, &queued);
    assert_eq!(
        (found.cause.as_str(), found.started_at),
        (
            "refused before it started: launch environment lost on restart, resubmit the request",
            None
        )
    );
}

#[test]
fn a_gate_lists_at_most_twenty_failed_shards_and_counts_the_rest() {
    let sim = Sim::new("", None);
    sim.declaration(
        "version = 1\n[steps.one]\nrun = 'test {units}'\nunits = ['*.one']\nshards = 11\n\
         [steps.two]\nrun = 'test {units}'\nunits = ['*.two']\nshards = 11\n\
         [gates]\ndefault = ['one', 'two']\n",
    );
    for case in 0..11 {
        fs::write(sim.repo.join(format!("{case:02}.one")), "").unwrap();
        fs::write(sim.repo.join(format!("{case:02}.two")), "").unwrap();
    }
    let mut engine = sim.open();
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    for _ in 0..22 {
        sim.tick(&mut engine, 1);
        for pid in sim.spawner.running() {
            end(&sim, pid, Some(1), None);
        }
    }
    sim.tick(&mut engine, 1);
    drop(engine);
    let mut engine = sim.open();

    let found = finish(&mut engine, &id);
    assert_eq!(
        (
            found.cause.as_str(),
            found.exit_code,
            found.shards.len(),
            found.more_shards,
            found.log.as_deref(),
        ),
        ("22 of 22 shards failed", Some(1), 20, 2, None)
    );
    let run_dir = sim.state.join("runs").join(id.as_str());
    for (index, shard) in found.shards.iter().enumerate() {
        // Eleven of the first step, then the first nine of the second.
        let (step, number) = if index < 11 {
            ("one", index + 1)
        } else {
            ("two", index - 10)
        };
        let number = u32::try_from(number).unwrap();
        assert_eq!(
            (
                shard.step.as_deref(),
                shard.shard,
                shard.cause.as_str(),
                shard.exit_code,
                shard.log.clone(),
                shard.started_at.is_some() && shard.ended_at.is_some(),
            ),
            (
                Some(step),
                Some(number),
                "the command exited with code 1",
                Some(1),
                Some(
                    run_dir
                        .join(format!("{step}-{number}.log"))
                        .display()
                        .to_string()
                ),
                true,
            )
        );
    }
}
