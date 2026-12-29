mod sim_support;

use std::fs;
use std::os::unix::fs::MetadataExt as _;

use airspace_engine::{CallerInfo, CallerKind, Engine};
use airspace_host::fake::{FakeSpawner, fake_holder_id};
use airspace_host::{
    CgroupSupport, CgroupUsage, Cgroups as _, Controllers, ExitRecord, HolderState, SessionUsage,
    Signal,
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
            launch_error: None,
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
            used: None,
            shards: Vec::new(),
            more_shards: 0,
        };
        assert_eq!(finish(&mut engine, &id), expected);
        drop(engine);
        let mut engine = sim.open();
        assert_eq!(finish(&mut engine, &id).cause, cause, "after a restart");

        fs::remove_dir_all(&run_dir).unwrap();
        let gone = finish(&mut engine, &id);
        // Without the exit record a signal cannot be told from a status of 128 or more.
        let told = match signal {
            Some(_) => format!(
                "ended with code {recorded}; its exit record is gone, so what stopped it is unknown"
            ),
            None => cause.into(),
        };
        assert_eq!(
            (
                gone.run_dir_gone,
                gone.outcome,
                gone.exit_code,
                gone.signal,
                gone.cause
            ),
            (true, outcome, Some(recorded), None, told)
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

    let sim = Sim::new("", None);
    sim.declaration(ONE_STEP);
    let mut engine = sim.open();
    let gate = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    cancel(
        &mut engine,
        &gate,
        CallerInfo {
            pid: Some(4121),
            client: Some("aspc".into()),
            ..CallerInfo::default()
        },
    );
    sim.tick(&mut engine, 1);
    // A second cancel changes nothing, so it must not take over the name.
    cancel(
        &mut engine,
        &gate,
        CallerInfo {
            client: Some("dashboard".into()),
            ..CallerInfo::default()
        },
    );
    end(&sim, 1000, None, Some(15));
    sim.tick(&mut engine, 1);
    for reopened in [false, true] {
        if reopened {
            drop(engine);
            engine = sim.open();
        }
        let found = finish(&mut engine, &gate);
        assert_eq!(
            (found.outcome, found.cause.as_str()),
            (Outcome::Cancelled, "cancelled by aspc (pid 4121)")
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
        (
            Outcome::Deadline,
            "past its deadline: ran 1 s of the 1 s allowed; waited 1 ms"
        )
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
fn a_memory_kill_is_never_reported_as_a_plain_signal_whatever_set_the_limit() {
    let estimate_only = "mode = 'enforce'\nunstated_ceiling = 'off'";
    let estimate_under_ceiling =
        "mode = 'enforce'\nunknown_estimate = '1GiB'\nunstated_ceiling = '10GiB'";
    let configured_ceiling = "mode = 'shadow'\nunstated_ceiling = '64MiB'";
    for memory in [estimate_only, estimate_under_ceiling, configured_ceiling] {
        let sim = Sim::new(
            &format!("[memory]\n{memory}\n[enforcement]\nconflicts = []\n"),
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
        sim.tick(&mut engine, 1);
        let (id, _) = sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, 1);
        let groups = sim.groups.as_ref().unwrap();
        let (leaf, state) = groups.leaves().into_iter().next().unwrap();
        assert!(state.memory.is_some(), "no limit: {memory}");
        groups.script_usage(
            &leaf,
            [CgroupUsage {
                events_oom: 1,
                events_oom_kill: 1,
                ..CgroupUsage::default()
            }],
        );
        end(&sim, 1000, None, Some(9));
        sim.tick(&mut engine, 100);

        let found = finish(&mut engine, &id);
        assert_eq!(found.outcome, Outcome::ResourceInterrupted, "{memory}");
        assert!(found.cause.contains("memory"), "{memory}: {}", found.cause);
        drop(engine);
        let found = finish(&mut sim.open(), &id);
        assert!(found.cause.contains("memory"), "{memory}: {}", found.cause);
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

const ONE_STEP: &str = "version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n";

fn gate_of(sim: &Sim, declaration: &str, guard: Guard) -> (Engine, RequestId) {
    sim.declaration(declaration);
    let mut engine = sim.open();
    let id = engine.submit_gate(sim.gate(guard)).unwrap();
    sim.tick(&mut engine, 1);
    (engine, id)
}

const CGROUPS: CgroupSupport = CgroupSupport {
    controllers: Controllers {
        cpu: true,
        memory: true,
        pids: true,
    },
    can_create_child: true,
};

#[test]
fn a_failed_shard_is_explained_by_its_own_job_not_by_its_guard_re_run() {
    for (guard_code, guard_cause) in [(0, None), (3, Some("the command exited with code 3"))] {
        let sim = Sim::new("", None);
        for unit in ["one.case", "two.case"] {
            fs::write(sim.repo.join(unit), "").unwrap();
        }
        let (mut engine, id) = gate_of(
            &sim,
            "version = 1\n[steps.unit]\nrun = 'test {units}'\nunits = ['*.case']\nshards = 2\n\
             [gates]\ndefault = ['unit']\n",
            Guard::Report,
        );
        end(&sim, 1000, Some(7), None);
        sim.tick(&mut engine, 1);
        end(&sim, 1001, Some(0), None);
        sim.tick(&mut engine, 1);
        sim.tick(&mut engine, 1);
        let guard = sim.spawner.spawns().pop().unwrap().pid;
        assert_eq!(guard, 1002);
        end(&sim, guard, Some(guard_code), None);
        sim.tick(&mut engine, 1);

        let found = finish(&mut engine, &id);
        let own = &found.shards[0];
        assert_eq!(
            (own.cause.as_str(), own.signal, own.exit_code),
            ("the command exited with code 7", None, Some(7))
        );
        assert!(own.log.as_ref().unwrap().ends_with("unit-1.log"));
        assert_eq!(
            found.shards.get(1).map(|shard| shard.cause.as_str()),
            guard_cause
        );
    }
}

/// The first part is started twice, the second time after its sibling, so the order of the jobs is
/// not the order of the parts.
#[test]
fn each_part_of_a_split_shard_is_explained_by_its_own_job() {
    let sim = Sim::new("", Some(CGROUPS));
    let groups = sim.groups.clone().unwrap();
    groups.set_holder(HolderState::Ready(fake_holder_id()));
    for unit in ["one.case", "two.case"] {
        fs::write(sim.repo.join(unit), "").unwrap();
    }
    let (mut engine, id) = gate_of(
        &sim,
        "version = 1\n[steps.unit]\nrun = 'test {units}'\nunits = ['*.case']\nshards = 1\n\
         rerunnable = true\n[gates]\ndefault = ['unit']\n",
        Guard::Report,
    );
    end(&sim, 1000, Some(5), None);
    sim.tick(&mut engine, 1);
    let lost = sim.spawner.spawns().remove(1).cgroup_procs.unwrap();
    groups.set_leaf_populated(&groups.leaf_of(&lost).unwrap(), Some(false));
    assert!(sim.spawner.lose_shim(1001));
    sim.host.set_start_token(1001, None);
    sim.tick(&mut engine, 1);
    let commands: Vec<_> = sim
        .spawner
        .spawns()
        .into_iter()
        .map(|spawn| spawn.command)
        .collect();
    assert_eq!(
        commands[1..],
        ["test 'one.case'", "test 'two.case'", "test 'one.case'"]
    );
    end(&sim, 1003, Some(6), None);
    end(&sim, 1002, Some(7), None);
    for alone in [1004, 1005] {
        sim.tick(&mut engine, 1);
        end(&sim, alone, Some(0), None);
    }
    sim.tick(&mut engine, 1);

    let causes: Vec<_> = finish(&mut engine, &id)
        .shards
        .into_iter()
        .map(|shard| (shard.cause, shard.exit_code))
        .collect();
    let exited = |code| (format!("the command exited with code {code}"), Some(code));
    assert_eq!(causes, [exited(5), exited(6), exited(7)]);
}

#[test]
fn a_shard_killed_for_memory_says_whether_its_limit_was_reached() {
    const OVER: &str = "over its memory limit: the kernel killed this step for memory";
    const NOT_OVER: &str = "killed for memory: the kernel killed this step because the machine";
    // A kill under the limit is retried when the config allows it, one at the limit is not.
    for (reached, retries, attempts, cause) in
        [(1, 0, 1, OVER), (0, 0, 1, NOT_OVER), (0, 1, 2, NOT_OVER)]
    {
        let sim = Sim::new(
            &format!(
                "[memory]\nmode = 'shadow'\nunstated_ceiling = '64MiB'\ncap_retries = {retries}\n\
                 [enforcement]\nconflicts = []\n"
            ),
            Some(CGROUPS),
        );
        let (mut engine, id) = gate_of(
            &sim,
            "version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n",
            Guard::Off,
        );
        let groups = sim.groups.clone().unwrap();
        for _ in 0..attempts {
            let pid = sim.spawner.spawns().pop().unwrap().pid;
            for leaf in groups.leaves().into_keys() {
                groups.script_usage(
                    &leaf,
                    [CgroupUsage {
                        events_oom: reached,
                        events_oom_kill: 1,
                        memory_peak: Some(64 << 20),
                        ..CgroupUsage::default()
                    }],
                );
            }
            end(&sim, pid, None, Some(9));
            sim.tick(&mut engine, 1);
            sim.tick(&mut engine, 1);
        }

        let found = finish(&mut engine, &id);
        let shard = &found.shards[0];
        assert_eq!(shard.outcome, Outcome::ResourceInterrupted);
        assert!(shard.cause.starts_with(cause), "{}", shard.cause);
    }
}

#[test]
fn a_shard_refused_after_a_restart_says_why() {
    let sim = Sim::new("[profiles.desk]\nmax_threads = 1\n", None);
    let (mut engine, _) = started(&sim);
    sim.declaration(ONE_STEP);
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    drop(engine);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);

    assert_eq!(
        finish(&mut engine, &id).shards[0].cause,
        "refused before it started: launch environment lost on restart, resubmit the request"
    );
}

#[test]
fn a_shard_stopped_too_often_for_memory_says_airspace_stopped_it() {
    let sim = Sim::new(
        "[memory]\nmode = 'enforce'\n[queue]\nmax_requeues = 0\n\
         [pressure]\nwindow = '100ms'\nstop_windows = 2\nresume_windows = 1\n[stop]\ngrace = '10ms'\n",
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
    sim.declaration(
        "version = 1\n[steps.unit]\nrun = 'true'\nrerunnable = true\n[gates]\ndefault = ['unit']\n",
    );
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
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

    let found = finish(&mut engine, &id);
    assert_eq!(
        (found.shards[0].outcome, found.shards[0].cause.as_str()),
        (
            Outcome::ResourceInterrupted,
            "stopped by airspace for memory"
        )
    );
}

#[test]
fn a_step_stopped_at_its_time_limit_says_so() {
    for (code, signal) in [(None, Some(15)), (Some(0), None)] {
        let sim = Sim::new("", None);
        let (mut engine, id) = gate_of(
            &sim,
            "version = 1\n[steps.unit]\nrun = 'true'\ntimeout = '1s'\n[gates]\ndefault = ['unit']\n",
            Guard::Off,
        );
        sim.tick(&mut engine, 1_000);
        end(&sim, 1000, code, signal);
        sim.tick(&mut engine, 1);

        assert_eq!(
            finish(&mut engine, &id).shards[0].cause,
            "stopped by airspace at its time limit"
        );
    }
}

#[test]
fn a_command_that_could_not_be_launched_was_refused_before_it_started() {
    const CAUSE: &str = "refused before it started: it could not be launched, and the record does \
                         not hold the error";
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    sim.spawner.fail_next_spawn("no such program");
    let (run, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(finish(&mut engine, &run).cause, CAUSE);

    sim.declaration(ONE_STEP);
    sim.spawner.fail_next_spawn("no such program");
    let gate = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(finish(&mut engine, &gate).shards[0].cause, CAUSE);
}

#[test]
fn a_prove_failed_by_an_earlier_run_does_not_say_its_record_is_missing() {
    let sim = Sim::new("", None);
    sim.declaration(
        "version = 1\n[steps.unit]\nrun = 'test {units}'\nunits = ['*.case']\n\
         [gates]\ndefault = ['unit']\n",
    );
    fs::write(sim.repo.join("one.case"), "").unwrap();
    let mut engine = sim.open();
    let added = Request::SerialAdd {
        repo: sim.repo.display().to_string(),
        step: "unit".into(),
        unit: "one.case".into(),
        reason: "interference".into(),
        evidence: None,
        note: None,
    };
    engine
        .control(Message::Request(added), CallerKind::Local)
        .unwrap();
    let id = engine
        .submit_prove(Request::SerialProve {
            submission_token: None,
            repo: sim.repo.display().to_string(),
            step: "unit".into(),
            unit: "one.case".into(),
            runs: 2,
            seed: Some(12),
            label: None,
            client: None,
        })
        .unwrap();
    engine.attach(id.clone(), None).unwrap();
    for code in [7, 0] {
        sim.tick(&mut engine, 1);
        sim.finish(sim.spawner.spawns().pop().unwrap().pid, code);
    }
    sim.tick(&mut engine, 1);

    assert_eq!(
        finish(&mut engine, &id).cause,
        "earlier shard runs that failed: 1"
    );
}

fn enforcing(memory: &str) -> Sim {
    Sim::new(
        &format!("[memory]\n{memory}\n[enforcement]\nconflicts = []\n[stop]\ngrace = '1s'\n"),
        Some(CGROUPS),
    )
}

fn kill_for_memory(sim: &Sim, pid: u32) {
    let spawns = sim.spawner.spawns();
    let spawn = spawns.iter().find(|spawn| spawn.pid == pid).unwrap();
    let groups = sim.groups.as_ref().unwrap();
    let leaf = groups
        .leaf_of(spawn.cgroup_procs.as_ref().unwrap())
        .unwrap();
    groups.script_usage(
        &leaf,
        [CgroupUsage {
            events_oom: 1,
            events_oom_kill: 1,
            ..CgroupUsage::default()
        }],
    );
    end(sim, pid, None, Some(9));
}

/// Rewrites the ledger as a program that recorded no finish reason would have left it.
fn forget_reasons(sim: &Sim) {
    let mut text = String::new();
    for mut row in sim.rows("ledger.jsonl") {
        if row["rec"]["type"] == "job_finished" {
            row["rec"].as_object_mut().unwrap().remove("reason");
        }
        text.push_str(&row.to_string());
        text.push('\n');
    }
    fs::write(sim.state.join("ledger.jsonl"), text).unwrap();
}

/// `other` keeps the gate open after `unit` has ended.
const TWO_STEPS: &str = "version = 1\n[steps.unit]\nrun = 'unit'\n[steps.other]\nrun = 'other'\n\
                         [gates]\ndefault = ['unit', 'other']\n";
/// 1 GiB of estimate and the 512 MiB of room every limit leaves above it.
const BY_ESTIMATE: &str = "mode = 'enforce'\nunstated_ceiling = 'off'\nunknown_estimate = '1GiB'\n\
                           cap_retries = 0";

fn pid_of(sim: &Sim, command: &str) -> u32 {
    let spawns = sim.spawner.spawns();
    let spawn = spawns.iter().find(|spawn| spawn.command == command);
    spawn.unwrap().pid
}

#[test]
fn a_shard_with_no_exit_record_names_no_other_cause() {
    for restart in [false, true] {
        let sim = enforcing(BY_ESTIMATE);
        let (engine, id) = gate_of(&sim, ONE_STEP, Guard::Off);
        let running = (!restart).then_some(engine);
        let groups = sim.groups.as_ref().unwrap();
        let leaf = groups.leaves().into_keys().next().unwrap();
        groups.set_leaf_populated(&leaf, Some(false));
        assert!(sim.spawner.lose_shim(1000));
        sim.host.set_start_token(1000, None);
        let mut engine = running.unwrap_or_else(|| sim.open());
        for _ in 0..3 {
            sim.tick(&mut engine, 60_000);
        }
        for _ in 0..2 {
            let shard = finish(&mut engine, &id).shards.remove(0);
            assert_eq!(
                (shard.outcome, shard.cause.as_str(), shard.signal),
                (Outcome::ResourceInterrupted, NO_EXIT, None)
            );
            drop(engine);
            engine = sim.open();
        }
    }
}

#[test]
fn a_kill_at_an_estimates_limit_names_that_limit() {
    let sim = enforcing(BY_ESTIMATE);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    let (run, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    kill_for_memory(&sim, 1000);
    sim.tick(&mut engine, 100);
    sim.declaration(TWO_STEPS);
    let gate = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    kill_for_memory(&sim, pid_of(&sim, "unit"));
    sim.tick(&mut engine, 100);
    drop(engine);
    // The gate is still open, so what its result says of the step comes from the ledger.
    let mut engine = sim.open();
    sim.finish(pid_of(&sim, "other"), 0);
    sim.tick(&mut engine, 100);

    let over = |what: &str| {
        format!(
            "over its memory limit: the kernel killed this {what} for memory; its limit was \
             1.5GiB, set from its memory estimate"
        )
    };
    assert_eq!(finish(&mut engine, &run).cause, over("run"));
    assert_eq!(finish(&mut engine, &gate).shards[0].cause, over("step"));
}

#[test]
fn a_step_that_ended_with_no_recorded_reason_is_told_only_by_its_exit_record() {
    let sim = enforcing(BY_ESTIMATE);
    let (mut engine, id) = gate_of(&sim, TWO_STEPS, Guard::Off);
    kill_for_memory(&sim, pid_of(&sim, "unit"));
    sim.tick(&mut engine, 100);
    drop(engine);
    forget_reasons(&sim);
    let mut engine = sim.open();
    sim.finish(pid_of(&sim, "other"), 0);
    sim.tick(&mut engine, 100);

    assert_eq!(
        finish(&mut engine, &id).shards[0].cause,
        "killed by SIGKILL"
    );
    fs::remove_dir_all(sim.state.join("runs").join(id.as_str())).unwrap();
    assert_eq!(
        finish(&mut engine, &id).shards[0].cause,
        "its exit record is gone, so what stopped it is unknown"
    );
}

#[test]
fn a_step_stopped_at_its_time_limit_says_so_with_no_exit_record() {
    let sim = enforcing(BY_ESTIMATE);
    let (mut engine, id) = gate_of(
        &sim,
        "version = 1\n[steps.unit]\nrun = 'true'\ntimeout = '1s'\n[gates]\ndefault = ['unit']\n",
        Guard::Off,
    );
    let groups = sim.groups.clone().unwrap();
    let leaf = groups.leaves().into_keys().next().unwrap();
    groups.set_leaf_populated(&leaf, Some(true));
    assert!(sim.spawner.lose_shim(1000));
    sim.host.set_start_token(1000, None);
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 1_000);
    groups.set_leaf_populated(&leaf, Some(false));
    sim.tick(&mut engine, 1);

    assert_eq!(
        finish(&mut engine, &id).shards[0].cause,
        "stopped by airspace at its time limit"
    );
}

#[test]
fn a_failed_setup_is_still_explained_after_a_restart() {
    let sim = Sim::new("", None);
    let (mut engine, id) = gate_of(
        &sim,
        "version = 1\n[resources.db]\nsetup = 'make {name}'\n[steps.unit]\nrun = 'unit'\n\
         uses = ['db']\n[steps.other]\nrun = 'other'\n[gates]\ndefault = ['unit', 'other']\n",
        Guard::Off,
    );
    let spawns = sim.spawner.spawns();
    let setup = spawns
        .iter()
        .find(|spawn| spawn.command.starts_with("make "));
    end(&sim, setup.unwrap().pid, Some(3), None);
    sim.tick(&mut engine, 1);
    drop(engine);
    let mut engine = sim.open();
    sim.finish(pid_of(&sim, "other"), 0);
    sim.tick(&mut engine, 1);

    assert_eq!(
        finish(&mut engine, &id).shards[0].cause,
        "refused before it started: setup hook exited 3"
    );
}

#[test]
fn a_cancel_inside_the_calling_process_names_that_process() {
    let sim = Sim::new("", None);
    sim.declaration(ONE_STEP);
    let mut engine = Engine::open(airspace_engine::EngineDeps {
        in_process: true,
        ..sim.deps()
    })
    .unwrap();
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    engine.cancel(&id).unwrap();
    end(&sim, 1000, None, Some(15));
    sim.tick(&mut engine, 1);

    let pid = std::process::id();
    let rows = sim.rows("ledger.jsonl");
    let row = rows.iter().find(|row| row["rec"]["type"] == "control");
    let mut row = row.unwrap()["rec"].clone();
    row.as_object_mut().unwrap().remove("ts");
    assert_eq!(
        row,
        serde_json::json!({"type": "control", "op": "cancel", "caller": "local",
            "target": id.to_string(), "uid": fs::metadata("/proc/self").unwrap().uid(), "pid": pid,
            "client": "aspc", "result": "applied"})
    );
    assert_eq!(
        finish(&mut engine, &id).cause,
        format!("cancelled by aspc (pid {pid})")
    );
}

type Page = (Vec<WaitRecord>, Option<Finish>, Option<String>);

fn why_page(engine: &mut Engine, id: &str, after: Option<&str>, limit: u32) -> Option<Page> {
    let request = Request::WhyPage {
        id: id.into(),
        after: after.map(Into::into),
        limit,
    };
    let Message::Response(Response::WhyPage {
        waits,
        finish,
        next,
        ..
    }) = engine
        .control(Message::Request(request), CallerKind::Local)
        .ok()?
    else {
        return None;
    };
    Some((waits, finish.map(|finish| *finish), next))
}

#[test]
fn why_pages_follow_one_another_and_carry_the_finish_once() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let hold = Request::HoldStarts {
        for_ms: Some(60_000),
        until: None,
    };
    engine
        .control(Message::Request(hold), CallerKind::Local)
        .unwrap();
    let (id, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    engine
        .control(
            Message::Request(Request::ReleaseStarts {}),
            CallerKind::Local,
        )
        .unwrap();
    sim.tick(&mut engine, 1);
    end(&sim, sim.spawner.running()[0], Some(0), None);
    sim.tick(&mut engine, 1);

    let (all, finish) = why(&mut engine, &id);
    assert!(all.len() >= 2, "{all:?}");
    let finish = finish.expect("a finished request");

    let mut seen = Vec::new();
    let mut finishes = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..all.len() {
        let (waits, finish, next) =
            why_page(&mut engine, &id.to_string(), after.as_deref(), 1).expect("a page");
        assert_eq!(waits.len(), 1);
        seen.extend(waits);
        finishes.push(finish);
        after = next;
    }
    assert_eq!(after, None);
    assert_eq!(seen, all);
    let mut expected = vec![None; all.len()];
    expected[0] = Some(finish.clone());
    assert_eq!(finishes, expected);

    let whole = why_page(&mut engine, &id.to_string(), None, 200).expect("a page");
    assert_eq!(whole, (all.clone(), Some(finish), None));
    assert_eq!(engine.held_history().0, 0, "the rows come from the file");
    drop(engine);
    let mut engine = sim.open();
    let restarted = why_page(&mut engine, &id.to_string(), None, 200).expect("a page");
    assert_eq!(restarted, whole);
    let past = why_page(&mut engine, &id.to_string(), Some("999"), 1).expect("a page");
    assert_eq!(past, (Vec::new(), None, None));
    assert!(why_page(&mut engine, &id.to_string(), Some("x"), 1).is_none());
    assert!(why_page(&mut engine, "r-unknown", None, 1).is_none());
}
