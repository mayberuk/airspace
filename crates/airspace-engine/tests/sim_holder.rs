mod sim_support;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Write as _;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc::Receiver};
use std::time::{Duration, Instant};

use airspace_engine::{Engine, EngineDeps};
use airspace_host::fake::{FakeCgroups, FakeHost, fake_holder_id};
use airspace_host::{
    CgroupLeaf, CgroupSupport, CgroupUsage, Cgroups, Controllers, CpuTimes, ExitRecord,
    GroupLimits, HeldRequest, HeldShim, HolderId, HolderState, HostError, HostProbe, LeafId,
    LeafSettings, LinuxHost, MemInfo, MemoryLimits, NOT_LAUNCHED, Pressure, SessionUsage,
    ShimProgram, Signal, SpawnRequest, Spawned, Spawner, StartToken, SystemClock,
};
use airspace_model::{HostFacts, RequestId};
use airspace_proto::{
    Amount, AskedLimits, EnforcementState, Guard, Message, Outcome, Request, RequestOptions,
    Response,
};
use rustix::process::{Pid, WaitOptions, kill_process, waitpid};
use serde_json::json;
use sim_support::{GIB, Sim, outcome};

const DELEGATED: CgroupSupport = CgroupSupport {
    controllers: Controllers {
        cpu: true,
        memory: true,
        pids: true,
    },
    can_create_child: true,
};
const CONFIG: &str = "[enforcement]\nrecheck = '1s'\nconflicts = []\n";
const RECHECK: u64 = 1000;
const NO_SIGNALS: [(u32, Signal); 0] = [];
const NO_NOTES: [String; 0] = [];
const KEPT: &str = "running jobs keep their limits and new jobs start without them";

fn ready(inode: u64) -> HolderState {
    HolderState::Ready(HolderId {
        inode,
        ..fake_holder_id()
    })
}

fn refused() -> HolderState {
    HolderState::Refused("another daemon already uses it".into())
}

fn sim_in(state: HolderState) -> (Sim, Arc<FakeCgroups>) {
    let sim = Sim::new(CONFIG, Some(DELEGATED));
    let groups = sim.groups.clone().unwrap();
    groups.set_holder(state);
    (sim, groups)
}

fn with_mem(sim: &Sim, mem_bytes: u64) -> Request {
    let mut request = sim.run(1, 1, false, true);
    let Request::SubmitRun {
        mem_bytes: size, ..
    } = &mut request
    else {
        unreachable!()
    };
    *size = Some(mem_bytes);
    request
}

fn submit(sim: &Sim, engine: &mut Engine, request: Request) -> (RequestId, Receiver<Message>) {
    let id = engine.submit_run(request, sim.stdio()).unwrap();
    let events = engine.attach(id.clone(), None).unwrap();
    (id, events)
}

fn records(sim: &Sim, kind: &str) -> Vec<serde_json::Value> {
    let rows = sim.rows("ledger.jsonl").into_iter();
    rows.map(|mut row| row["rec"].take())
        .filter(|record| record["type"] == kind)
        .collect()
}

/// The shim could not move the command of job `pid` into its group.
fn refuse_command(sim: &Sim, pid: u32) {
    let record = ExitRecord {
        exit_code: None,
        signal: None,
        ended_at: sim_support::EPOCH.parse().unwrap(),
        max_rss_kib: 0,
        launch_error: None,
        not_launched: true,
        output_lost: false,
    };
    assert!(sim.spawner.finish(pid, record));
    sim.host.set_start_token(pid, None);
}

#[test]
fn every_change_of_the_holder_decides_only_how_the_next_job_starts() {
    let states = [
        ready(4242),
        HolderState::NotActive,
        refused(),
        HolderState::Unknown,
        HolderState::Absent,
    ];
    let (sim, groups) = sim_in(states[0].clone());
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    submit(&sim, &mut engine, with_mem(&sim, 64 << 20));
    sim.tick(&mut engine, 1);
    let first = groups.leaves();
    assert_eq!(first.len(), 1);

    let mut last = EnforcementState::Cgroup;
    for before in &states {
        for after in &states {
            for state in [before, after] {
                groups.set_holder(state.clone());
                sim.tick(&mut engine, 1);
                let expected = match state {
                    HolderState::Ready(_) => EnforcementState::Cgroup,
                    HolderState::Unknown => last,
                    _ => EnforcementState::Advisory,
                };
                last = expected;
                assert_eq!(engine.status().enforcement.state, expected, "{state:?}");

                let (_, events) = sim.submit_run(&mut engine, 1, 1);
                sim.tick(&mut engine, 1);
                let spawn = sim.spawner.spawns().pop().unwrap();
                let is_ready = matches!(state, HolderState::Ready(_));
                assert_eq!(spawn.cgroup_procs.is_some(), is_ready, "{state:?}");
                assert_eq!(spawn.shim_procs.is_some(), is_ready, "{state:?}");
                assert_eq!(groups.leaves().len(), 1 + usize::from(is_ready));
                assert_eq!(engine.status().running.len(), 2, "{state:?}");
                sim.finish(spawn.pid, 0);
                sim.tick(&mut engine, 1);
                assert_eq!(outcome(&events), (Outcome::Passed, 0));
                assert_eq!(groups.leaves(), first, "{state:?}");
            }
        }
    }
    assert_eq!(groups.kills(), [] as [String; 0]);
    assert_eq!(sim.spawner.signals(), NO_SIGNALS);
}

#[test]
fn a_run_with_a_stated_size_waits_for_a_limit_and_names_what_prevents_it() {
    let folder = tempfile::tempdir().unwrap();
    let (_open, socket) = sim_support::socket_path(&folder.path().join("other.sock"));
    let conflict = format!(
        "[enforcement]\nrecheck = '1s'\nconflicts = [{{name = 'other', socket = '{}'}}]\n",
        socket.display()
    );
    let advisory = "[enforcement]\nmode = 'advisory'\n";
    let without_memory = CgroupSupport {
        controllers: Controllers {
            memory: false,
            ..DELEGATED.controllers
        },
        ..DELEGATED
    };
    let ok = Some(DELEGATED);
    let all = Some(HolderState::Absent);
    for (config, support, holder, cause, clears) in [
        (CONFIG, ok, Some(HolderState::NotActive), "NotActive", true),
        (CONFIG, ok, Some(refused()), "another daemon", true),
        (CONFIG, ok, Some(HolderState::Unknown), "Unknown", true),
        (CONFIG, ok, all, "Absent", true),
        (&conflict, ok, Some(ready(4242)), "other answers", true),
        (
            advisory,
            ok,
            Some(ready(4242)),
            "configured advisory",
            false,
        ),
        (
            CONFIG,
            Some(without_memory),
            Some(ready(4242)),
            "missing cgroup controllers: memory",
            false,
        ),
        (CONFIG, None, None, "no delegated cgroup subtree", false),
    ] {
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let sim = Sim::new(config, support);
        if let Some((groups, holder)) = sim.groups.as_ref().zip(holder) {
            groups.set_holder(holder);
        }
        let mut engine = sim.open();
        sim.tick(&mut engine, 1);
        let (sized, _) = submit(&sim, &mut engine, with_mem(&sim, 64 << 20));
        let (plain, _) = sim.submit_run(&mut engine, 1, 1);
        for _ in 0..3 {
            sim.tick(&mut engine, RECHECK);
        }
        let status = engine.status();
        let ids = |entries: Vec<&String>| entries.into_iter().cloned().collect::<Vec<_>>();
        assert_eq!(
            ids(status.running.iter().map(|job| &job.id).collect()),
            [plain.to_string()],
            "{cause}"
        );
        assert_eq!(status.queued.len(), 1);
        let wait = &status.queued[0];
        assert_eq!(
            (&wait.id, wait.reason.as_str()),
            (&sized.to_string(), "memory")
        );
        assert!(
            wait.detail
                .starts_with("no limit can be set for its --mem: ")
                && wait.detail.contains(cause),
            "{cause}: {}",
            wait.detail
        );

        drop(listener);
        if !clears {
            continue;
        }
        let groups = sim.groups.as_ref().unwrap();
        groups.set_holder(ready(4242));
        sim.tick(&mut engine, RECHECK);
        assert_eq!(engine.status().running.len(), 2, "{cause}");
        let own = format!("req-{sized}/");
        let mut leaves = groups.leaves().into_iter();
        let (_, settings) = leaves.find(|(name, _)| name.starts_with(&own)).unwrap();
        assert_eq!(
            settings.memory,
            Some(MemoryLimits {
                max_bytes: 576 << 20,
                swap_max_bytes: 0
            }),
            "{cause}"
        );
    }
}

#[test]
fn a_job_with_a_processor_limit_waits_while_none_can_be_set() {
    for (state, cause) in [
        (HolderState::NotActive, "NotActive"),
        (refused(), "another daemon already uses it"),
        (HolderState::Unknown, "Unknown"),
    ] {
        for stated_by_step in [true, false] {
            let (sim, groups) = sim_in(state.clone());
            let limit = if stated_by_step {
                "limit = { cpu = 1.5 }"
            } else {
                ""
            };
            sim.declaration(&format!(
                "version = 1\n[steps.unit]\nrun = 'unit'\n{limit}\n[gates]\ndefault = ['unit']\n"
            ));
            let mut engine = sim.open();
            let options = RequestOptions {
                limits: (!stated_by_step).then_some(AskedLimits {
                    cpu: Some(Amount::Exact(1.5)),
                    memory: None,
                }),
                ..RequestOptions::default()
            };
            let id = engine
                .submit_gate_with(sim.gate(Guard::Off), &options)
                .unwrap();
            for _ in 0..3 {
                sim.tick(&mut engine, RECHECK);
            }
            assert_eq!(sim.spawner.spawns(), [], "{cause}");
            let wait = &engine.queue()[0];
            assert_eq!(wait.reason, "cpu");
            assert!(
                wait.detail.starts_with("no CPU limit can be set: ") && wait.detail.contains(cause),
                "{}",
                wait.detail
            );

            groups.set_holder(ready(4242));
            sim.tick(&mut engine, RECHECK);
            assert_eq!(sim.spawner.spawns().len(), 1, "{cause}");
            let limits = if stated_by_step {
                groups.leaf_limits()
            } else {
                assert_eq!(
                    groups.request_limits().into_keys().collect::<Vec<_>>(),
                    [id.to_string()]
                );
                groups.request_limits()
            };
            assert_eq!(
                limits.into_values().collect::<Vec<_>>(),
                [GroupLimits {
                    cpus: Some(1.5),
                    ..GroupLimits::default()
                }],
                "{cause}"
            );
        }
    }
}

#[test]
fn a_job_waiting_for_a_limit_that_cannot_be_set_holds_no_threads() {
    for by_request in [true, false] {
        let (sim, _groups) = sim_in(HolderState::NotActive);
        sim.host.set_snapshot(Sim::snapshot(4, 16 * GIB));
        let mut engine = sim.open();
        let mut wide = sim.run(6, 6, false, true);
        let Request::SubmitRun { mem_bytes, .. } = &mut wide else {
            unreachable!()
        };
        if by_request {
            let options = RequestOptions {
                limits: Some(AskedLimits {
                    cpu: Some(Amount::Exact(6.0)),
                    memory: None,
                }),
                ..RequestOptions::default()
            };
            let id = engine
                .submit_run_with(wide, &options, Some(sim.stdio()))
                .unwrap();
            engine.attach(id, None).unwrap();
        } else {
            *mem_bytes = Some(64 << 20);
            submit(&sim, &mut engine, wide);
        }
        for _ in 0..40 {
            sim.tick(&mut engine, 60_000);
        }
        sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, RECHECK);
        assert_eq!(sim.spawner.spawns().len(), 1, "{:?}", engine.queue());
        assert_eq!(engine.queue().len(), 1);
    }
}

#[test]
fn an_in_process_engine_keeps_a_stated_size_waiting_and_leaves_the_holder_alone() {
    let (sim, groups) = sim_in(HolderState::NotActive);
    let mut engine = Engine::open(EngineDeps {
        in_process: true,
        ..sim.deps()
    })
    .unwrap();
    submit(&sim, &mut engine, with_mem(&sim, 64 << 20));
    sim.tick(&mut engine, RECHECK);
    assert_eq!(
        engine.queue()[0].detail,
        "no limit can be set for its --mem: in-process engine"
    );
    assert_eq!((groups.refreshes(), groups.starts()), (0, 0));
}

#[test]
fn a_step_that_states_its_memory_need_starts_without_a_limit() {
    let (sim, _groups) = sim_in(HolderState::NotActive);
    sim.declaration(
        "version = 1\n[steps.unit]\nrun = 'unit'\nmem = '64MiB'\n[gates]\ndefault = ['unit']\n",
    );
    let mut engine = sim.open();
    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 1);
}

#[test]
fn the_holder_is_started_only_when_it_is_down_and_known_to_be_empty() {
    for (state, populated, starts) in [
        (HolderState::NotActive, Some(false), [1, 1, 2]),
        (HolderState::NotActive, Some(true), [0, 0, 0]),
        (HolderState::NotActive, None, [0, 0, 0]),
        (refused(), Some(false), [0, 0, 0]),
        (HolderState::Unknown, Some(false), [0, 0, 0]),
        (HolderState::Absent, Some(false), [0, 0, 0]),
        (ready(4242), Some(false), [0, 0, 0]),
    ] {
        let (sim, groups) = sim_in(state.clone());
        groups.set_populated(populated);
        let mut engine = sim.open();
        assert_eq!(groups.refreshes(), 1);
        let mut seen = vec![groups.starts()];
        for ms in [RECHECK - 1, 1] {
            sim.tick(&mut engine, ms);
            seen.push(groups.starts());
        }
        assert_eq!(seen, starts, "{state:?} {populated:?}");
        assert_eq!(groups.refreshes(), 2, "{state:?}");
    }
}

#[test]
fn a_holder_that_flaps_is_started_at_most_once_in_each_recheck_interval() {
    let (sim, groups) = sim_in(HolderState::NotActive);
    let mut engine = sim.open();
    for _ in 0..10 {
        groups.set_holder(ready(4242));
        sim.tick(&mut engine, 1);
        groups.set_holder(HolderState::NotActive);
        sim.tick(&mut engine, 1);
    }
    assert_eq!(groups.starts(), 1);
    sim.tick(&mut engine, RECHECK);
    assert_eq!(groups.starts(), 2);
}

#[test]
fn the_holder_comes_back_after_its_last_process_also_across_a_daemon_restart() {
    for restart in [false, true] {
        let (sim, groups) = sim_in(ready(4242));
        let mut engine = sim.open();
        sim.tick(&mut engine, 1);
        let (id, _) = submit(&sim, &mut engine, with_mem(&sim, 64 << 20));
        sim.tick(&mut engine, 1);
        let leaf = groups.leaves();
        groups.set_holder(HolderState::NotActive);
        groups.set_leftovers(vec![(1001, "cargo".into())]);
        sim.tick(&mut engine, RECHECK);
        if restart {
            drop(engine);
            engine = sim.open();
        }
        let events = engine.attach(id.clone(), None).unwrap();
        for _ in 0..3 {
            sim.tick(&mut engine, RECHECK);
        }
        assert_eq!(engine.status().running[0].id, id.as_str());
        assert_eq!(groups.leaves(), leaf);
        assert_eq!(groups.starts(), 0, "{restart}");

        sim.finish(1000, 0);
        groups.set_leftovers(Vec::new());
        sim.tick(&mut engine, RECHECK);
        assert_eq!(outcome(&events), (Outcome::Passed, 0));
        assert_eq!(groups.starts(), 1, "{restart}");

        groups.set_holder(ready(5000));
        sim.tick(&mut engine, 30_000);
        submit(&sim, &mut engine, with_mem(&sim, 64 << 20));
        sim.tick(&mut engine, 1);
        let started = records(&sim, "job_started").pop().unwrap();
        assert_eq!(started["group"]["inode"], 5000);
        assert!(sim.spawner.spawns()[1].cgroup_procs.is_some());
        assert_eq!(groups.kills(), [] as [String; 0]);
        assert_eq!(sim.spawner.signals(), NO_SIGNALS);
    }
}

#[test]
fn an_empty_holder_is_started_by_a_daemon_that_starts_while_it_is_down() {
    let (sim, groups) = sim_in(ready(4242));
    drop(sim.open());
    groups.set_holder(HolderState::NotActive);
    let engine = sim.open();
    assert_eq!(groups.starts(), 1);
    assert_eq!(
        engine.status().facts.notes,
        [format!(
            "fake holder: NotActive; {KEPT}; it is started again at the next check"
        )]
    );
}

/// Runs a job up to the `starts`th start; every start before it could not enter the group.
fn relaunched(sim: &Sim, engine: &mut Engine, starts: u32) {
    let groups = sim.groups.as_ref().unwrap();
    let mut pause = 100;
    for start in 1..starts {
        refuse_command(sim, 999 + start);
        let asked = groups.refreshes();
        sim.tick(engine, 1);
        assert_eq!(records(sim, "job_requeued").len(), start as usize);
        assert!(groups.refreshes() > asked);
        assert_eq!(engine.status().running.len(), 0);
        let queue = engine.queue();
        assert_eq!(queue[0].reason, "reconciling");
        assert_eq!(
            queue[0].detail,
            "it could not enter its group and is tried again: its group refused the command"
        );
        sim.tick(engine, pause - 1);
        assert_eq!(sim.spawner.spawns().len(), start as usize);
        sim.tick(engine, 1);
        assert_eq!(sim.spawner.spawns().len(), start as usize + 1);
        pause *= 2;
    }
}

fn start_one(sim: &Sim, engine: &mut Engine, gate: bool) -> (RequestId, Receiver<Message>) {
    sim.tick(engine, 1);
    let (id, events) = if gate {
        sim.declaration("version = 1\n[steps.unit]\nrun = 'unit'\n[gates]\ndefault = ['unit']\n");
        let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        let events = engine.attach(id.clone(), None).unwrap();
        (id, events)
    } else {
        submit(sim, engine, with_mem(sim, 64 << 20))
    };
    sim.tick(engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 1);
    (id, events)
}

#[test]
fn a_command_that_did_not_enter_its_group_is_queued_again_and_runs_once() {
    for gate in [false, true] {
        let (sim, groups) = sim_in(ready(4242));
        let mut engine = sim.open();
        let (_, events) = start_one(&sim, &mut engine, gate);
        let leaves = groups.leaves();
        relaunched(&sim, &mut engine, 3);
        assert_eq!(groups.leaves(), leaves);
        let spawns = sim.spawner.spawns();
        let started = records(&sim, "job_started");
        assert!(started.iter().all(|row| row["job"] == started[0]["job"]));
        assert!(
            spawns
                .iter()
                .all(|spawn| spawn.command == spawns[0].command)
        );
        let requeued = records(&sim, "job_requeued");
        assert!(requeued.iter().all(|row| row["reason"] == NOT_LAUNCHED));

        sim.finish(1002, 0);
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events), (Outcome::Passed, 0));
        for _ in 0..3 {
            sim.tick(&mut engine, 60_000);
        }
        assert_eq!(sim.spawner.spawns().len(), 3);
        assert_eq!(records(&sim, "job_finished").len(), 1);
        assert_eq!(records(&sim, "job_queued").len(), 1);
    }
}

/// A queued job's environment is not kept, so the job of a restarted daemon ends instead of
/// starting again.
#[test]
fn launches_that_did_not_happen_replay_the_same_after_each_record() {
    for gate in [false, true] {
        for starts in [1, 2, 3] {
            // The last start is refused and no daemon sees it, refused and seen, or good.
            for (refuse, seen) in [(true, false), (true, true), (false, false)] {
                let (sim, groups) = sim_in(ready(4242));
                let mut engine = sim.open();
                let (id, _) = start_one(&sim, &mut engine, gate);
                relaunched(&sim, &mut engine, starts);
                let last = 999 + starts;
                if refuse {
                    refuse_command(&sim, last);
                }
                if seen {
                    sim.tick(&mut engine, 1);
                }
                drop(engine);

                for _ in 0..2 {
                    let mut engine = sim.open();
                    let running = engine.status().running;
                    assert_eq!(running.len(), usize::from(!refuse), "{starts} {refuse}");
                    sim.tick(&mut engine, 31_000);
                }
                let mut engine = sim.open();
                let events = engine.attach(id, None).unwrap();
                if !refuse {
                    sim.finish(last, 0);
                    sim.tick(&mut engine, 1);
                }
                let expected = match (refuse, gate) {
                    (false, _) => (Outcome::Passed, 0),
                    (true, true) => (Outcome::ResourceInterrupted, 71),
                    (true, false) => (Outcome::Error, 70),
                };
                assert_eq!(outcome(&events), expected, "{starts} {refuse} {seen}");
                assert_eq!(sim.spawner.spawns().len(), starts as usize);
                let requeued = records(&sim, "job_requeued").len();
                assert_eq!(requeued, starts as usize - usize::from(!refuse));
                sim.tick(&mut engine, 1);
                assert_eq!(groups.leaves(), BTreeMap::new());
            }
        }
    }
}

#[test]
fn a_restarted_daemon_that_sees_the_launch_fail_does_not_repeat_it_without_its_environment() {
    let (sim, _groups) = sim_in(ready(4242));
    let mut engine = sim.open();
    let (id, _) = start_one(&sim, &mut engine, false);
    drop(engine);
    let mut engine = sim.open();
    let events = engine.attach(id, None).unwrap();
    assert_eq!(engine.status().running.len(), 1);
    refuse_command(&sim, 1000);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Error, 70));
    assert_eq!(sim.spawner.spawns().len(), 1);
}

#[test]
fn a_leaf_or_shim_refused_before_the_start_queues_the_job_again_without_a_start_record() {
    for shim in [false, true] {
        let (sim, groups) = sim_in(ready(4242));
        let mut engine = sim.open();
        sim.tick(&mut engine, 1);
        if shim {
            sim.spawner.refuse_next_shim();
        } else {
            groups.refuse_leaves(1);
        }
        let (_, events) = submit(&sim, &mut engine, with_mem(&sim, 64 << 20));
        sim.tick(&mut engine, 1);
        assert_eq!(engine.queue()[0].reason, "reconciling");
        assert_eq!(sim.spawner.spawns().len(), 0);
        assert_eq!(records(&sim, "job_started").len(), 0);
        assert_eq!(records(&sim, "job_requeued")[0]["reason"], "not_launched");
        assert!(groups.leaves().is_empty(), "{shim}");
        sim.tick(&mut engine, 100);
        assert_eq!(groups.leaves().len(), 1);
        sim.finish(1000, 0);
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events), (Outcome::Passed, 0));
    }
}

#[test]
fn a_spawn_that_fails_for_another_reason_ends_the_job() {
    let (sim, groups) = sim_in(ready(4242));
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    sim.spawner.fail_next_spawn("no such folder");
    let (_, events) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Error, 125));
    assert_eq!(records(&sim, "job_requeued").len(), 0);
    assert!(groups.leaves().is_empty());
}

#[test]
fn a_run_cancelled_before_its_failed_launch_was_seen_is_cancelled() {
    let (sim, _groups) = sim_in(ready(4242));
    let mut engine = sim.open();
    let (id, events) = start_one(&sim, &mut engine, false);
    engine.cancel(id).unwrap();
    refuse_command(&sim, 1000);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Cancelled, 130));
    sim.tick(&mut engine, 60_000);
    assert_eq!(sim.spawner.spawns().len(), 1);
}

#[test]
fn a_hook_refused_by_its_group_runs_without_one() {
    const HOOKS: &str = "version = 1\n[resources.db]\nsetup = 'make {name}'\n\
         teardown = 'drop {name}'\n[steps.unit]\nrun = 'unit'\nuses = ['db']\n[gates]\n\
         default = ['unit']\n";
    for by_shim in [false, true] {
        let (sim, _groups) = sim_in(ready(4242));
        sim.declaration(HOOKS);
        let mut engine = sim.open();
        sim.tick(&mut engine, 1);
        let refuse = |engine: &mut Engine, command: &str| {
            if !by_shim {
                let refused = sim.spawner.spawns().pop().unwrap();
                assert!(refused.command.starts_with(command) && refused.cgroup_procs.is_some());
                refuse_command(&sim, refused.pid);
                sim.tick(engine, 1);
            }
            let spawn = sim.spawner.spawns().pop().unwrap();
            assert!(spawn.command.starts_with(command), "{}", spawn.command);
            assert_eq!((&spawn.cgroup_procs, &spawn.shim_procs), (&None, &None));
            sim.finish(spawn.pid, 0);
            sim.tick(engine, 1);
        };
        if by_shim {
            sim.spawner.refuse_next_shim();
        }
        let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        let events = engine.attach(id, None).unwrap();
        sim.tick(&mut engine, 1);
        refuse(&mut engine, "make ");
        let unit = sim.spawner.spawns().pop().unwrap();
        assert_eq!(unit.command, "unit");
        sim.finish(unit.pid, 0);
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events), (Outcome::Passed, 0));
        if by_shim {
            sim.spawner.refuse_next_shim();
        }
        sim.tick(&mut engine, 600_001);
        refuse(&mut engine, "drop ");
        assert_eq!(records(&sim, "instance_destroyed").len(), 1);
    }
}

#[test]
fn a_teardown_that_cannot_start_does_not_end_the_daemon() {
    let (sim, _groups) = sim_in(ready(4242));
    sim.declaration(
        "version = 1\n[resources.db]\nsetup = 'make {name}'\nteardown = 'drop {name}'\n\
         [steps.unit]\nrun = 'unit'\nuses = ['db']\n[gates]\ndefault = ['unit']\n",
    );
    let mut engine = sim.open();
    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    for pid in [1000, 1001] {
        sim.finish(pid, 0);
        sim.tick(&mut engine, 1);
    }
    sim.spawner.fail_next_spawn("no such folder");
    sim.tick(&mut engine, 600_001);
    assert_eq!(sim.spawner.spawns().len(), 2);
    assert_eq!(records(&sim, "instance_destroyed").len(), 1);
}

#[test]
fn the_first_ready_holder_is_swept_of_empty_leaves_that_no_job_owns() {
    for ready_at_start in [true, false] {
        let (sim, groups) = sim_in(ready(4242));
        let mut engine = sim.open();
        sim.tick(&mut engine, 1);
        sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, 1);
        let live = groups.leaves().into_keys().next().unwrap();
        // A command can be on its way into its leaf, so an empty one is kept while its job runs.
        groups.set_leaf_populated(&live, Some(false));
        drop(engine);
        let leaf = |job: &str| {
            let id = LeafId {
                request: "old".into(),
                job: job.into(),
            };
            let settings = LeafSettings {
                threads: 1,
                memory: None,
            };
            groups.create_leaf(&id, &settings).unwrap().name
        };
        let (orphan, busy) = (leaf("orphan"), leaf("busy"));
        groups.set_leaf_populated(&orphan, Some(false));
        groups.set_leaf_populated(&busy, Some(true));

        if !ready_at_start {
            groups.set_holder(HolderState::NotActive);
        }
        let mut engine = sim.open();
        if !ready_at_start {
            sim.tick(&mut engine, RECHECK);
            assert_eq!(groups.removed(), [] as [String; 0]);
            groups.set_holder(ready(4242));
            sim.tick(&mut engine, 1);
        }
        assert_eq!(groups.removed(), [orphan]);
        assert_eq!(
            groups.leaves().into_keys().collect::<BTreeSet<_>>(),
            BTreeSet::from([live, busy])
        );
        assert_eq!(groups.kills(), [] as [String; 0]);
        assert_eq!(sim.spawner.signals(), NO_SIGNALS);

        let later = leaf("later");
        groups.set_leaf_populated(&later, Some(false));
        groups.set_holder(HolderState::NotActive);
        sim.tick(&mut engine, 1);
        groups.set_holder(ready(4242));
        sim.tick(&mut engine, 1);
        assert_eq!(groups.removed().len(), 1);
    }
}

#[test]
fn status_and_doctor_name_the_state_of_the_holder_and_what_ends_it() {
    let left = |count: u32| (1..=count).map(|pid| (pid, format!("p{pid}"))).collect();
    let two = vec![(4121, "cargo".into()), (4177, "sccache".into())];
    for (state, populated, leftovers, fix) in [
        (
            HolderState::NotActive,
            Some(true),
            two,
            "it starts again when these end: 4121 cargo, 4177 sccache",
        ),
        (
            HolderState::NotActive,
            Some(true),
            left(5),
            "it starts again when these end: 1 p1, 2 p2, 3 p3, 4 p4, 5 p5",
        ),
        (
            HolderState::NotActive,
            Some(true),
            left(7),
            "it starts again when these end: 1 p1, 2 p2, 3 p3, 4 p4, 5 p5 and 2 more",
        ),
        (
            HolderState::NotActive,
            Some(true),
            left(0),
            "it starts again when the processes in it end",
        ),
        (
            HolderState::NotActive,
            None,
            left(0),
            "it is not started, because its processes cannot be read",
        ),
        (
            HolderState::NotActive,
            Some(false),
            left(0),
            "it is started again at the next check",
        ),
        (
            refused(),
            Some(false),
            left(0),
            "it is used again once that is put right",
        ),
    ] {
        let (sim, groups) = sim_in(state.clone());
        groups.set_populated(populated);
        groups.set_leftovers(leftovers);
        let engine = sim.open();
        let note = format!("fake holder: {state:?}; {KEPT}; {fix}");
        assert_eq!(engine.status().facts.notes, [note.as_str()]);
        let checks = engine.doctor_facts().checks;
        let check = checks.iter().find(|check| check.name == "job-group");
        let check = check.unwrap();
        assert_eq!((check.ok, &check.detail), (false, &note));
    }
}

#[test]
fn a_holder_that_is_down_is_named_also_where_no_job_has_limits() {
    let sim = Sim::new("[enforcement]\nmode = 'advisory'\n", Some(DELEGATED));
    let groups = sim.groups.clone().unwrap();
    groups.set_holder(HolderState::NotActive);
    groups.set_populated(Some(true));
    groups.set_leftovers(vec![(4177, "sccache".into())]);
    let engine = sim.open();
    assert_eq!(
        engine.status().facts.notes,
        [
            "the job group cannot be used; new jobs start without a group of their own; it starts \
          again when these end: 4177 sccache"
        ]
    );
    assert_eq!(groups.starts(), 0);

    let (sim, _groups) = sim_in(HolderState::Unknown);
    assert_eq!(
        sim.open().status().facts.notes,
        [format!(
            "fake holder: Unknown; {KEPT}; it is asked again shortly"
        )]
    );
}

#[test]
fn another_group_of_the_same_name_is_neither_read_nor_killed_nor_removed_for_a_job() {
    for restart in [false, true] {
        for cancel in [false, true] {
            let (sim, groups) = sim_in(ready(4242));
            let mut engine = sim.open();
            let (id, _) = start_one(&sim, &mut engine, false);
            let leaf = groups.leaves().into_keys().next().unwrap();
            groups.set_holder(ready(5000));
            groups.replace_leaf(&leaf);
            let theirs = CgroupUsage {
                anon: 7 << 30,
                memory_peak: Some(7 << 30),
                events_oom: 1,
                events_oom_kill: 1,
                ..Default::default()
            };
            groups.script_usage(&leaf, [theirs]);
            if restart {
                drop(engine);
                engine = sim.open();
            }
            let events = engine.attach(id.clone(), None).unwrap();
            sim.tick(&mut engine, 1);
            assert!(engine.status().running[0].mem_current < 7 << 30);
            if cancel {
                engine.cancel(id).unwrap();
                assert_eq!(sim.spawner.signals(), [(1000, Signal::TERM)]);
            }
            sim.finish(1000, 0);
            sim.tick(&mut engine, 1);
            let expected = if cancel {
                (Outcome::Cancelled, 130)
            } else {
                (Outcome::Passed, 0)
            };
            assert_eq!(outcome(&events), expected, "{restart}");
            let finished = &records(&sim, "job_finished")[0];
            assert!(finished["peak_bytes"].as_u64().unwrap() < 7 << 30);
            assert_eq!(groups.kills(), [] as [String; 0]);
            assert_eq!(groups.leaves().into_keys().collect::<Vec<_>>(), [leaf]);
        }
    }
}

#[test]
fn a_ready_or_absent_holder_needs_no_note() {
    for state in [ready(4242), HolderState::Absent] {
        let (sim, _groups) = sim_in(state);
        let engine = sim.open();
        assert_eq!(engine.status().facts.notes, NO_NOTES);
        let checks = engine.doctor_facts().checks;
        assert!(checks.iter().all(|check| check.name != "job-group"));
        assert!(checks.iter().all(|check| check.name != "unit-limits"));
    }
}

#[test]
fn doctor_says_what_a_limit_on_either_unit_affects() {
    let (sim, groups) = sim_in(ready(4242));
    groups.set_unit_limits(vec![
        ("airspace.service".into(), "MemoryMax=1G".into()),
        ("airspace-jobs.service".into(), "TasksMax=100".into()),
    ]);
    let engine = sim.open();
    let checks = engine.doctor_facts().checks;
    let limits: Vec<_> = checks
        .iter()
        .filter(|check| check.name == "unit-limits")
        .map(|check| (check.ok, check.detail.as_str()))
        .collect();
    assert_eq!(
        limits,
        [
            (
                false,
                "airspace.service has MemoryMax=1G; it no longer reaches jobs, only the daemon"
            ),
            (
                false,
                "airspace-jobs.service has TasksMax=100; it binds all jobs together"
            ),
        ]
    );
}

/// Hands out a `cgroup.procs` whose first writes fail, as in a group that is being removed.
struct RefusesFirst {
    groups: FakeCgroups,
    refusals: Mutex<usize>,
}

impl Cgroups for RefusesFirst {
    fn support(&self) -> Result<CgroupSupport, HostError> {
        self.groups.support()
    }

    fn prepare(&self) -> Result<(), HostError> {
        self.groups.prepare()
    }

    fn create_leaf(&self, leaf: &LeafId, settings: &LeafSettings) -> Result<CgroupLeaf, HostError> {
        let mut made = self.groups.create_leaf(leaf, settings)?;
        let mut refusals = self.refusals.lock().unwrap();
        if *refusals > 0 {
            *refusals -= 1;
            let full = File::options().write(true).open("/dev/full").unwrap();
            made.procs = Arc::new(full.into());
        }
        Ok(made)
    }

    fn usage(&self, name: &str) -> Result<CgroupUsage, HostError> {
        self.groups.usage(name)
    }

    fn kill(&self, name: &str) -> Result<(), HostError> {
        self.groups.kill(name)
    }

    fn remove(&self, name: &str) -> Result<(), HostError> {
        self.groups.remove(name)
    }

    fn holder(&self) -> HolderState {
        self.groups.holder()
    }

    fn refresh(&self) {
        self.groups.refresh();
    }

    fn start_holder(&self) {
        self.groups.start_holder();
    }

    fn populated(&self) -> Option<bool> {
        self.groups.populated()
    }

    fn leaf_populated(&self, name: &str) -> Option<bool> {
        self.groups.leaf_populated(name)
    }

    fn adopt(&self, name: &str, group: &HolderId) -> bool {
        self.groups.adopt(name, group)
    }

    fn sweep(&self, keep: &BTreeSet<String>) -> Result<Vec<String>, HostError> {
        self.groups.sweep(keep)
    }

    fn shim_procs(&self) -> Option<Arc<OwnedFd>> {
        self.groups.shim_procs()
    }

    fn leftovers(&self) -> Vec<(u32, String)> {
        self.groups.leftovers()
    }

    fn unit_limits(&self) -> Vec<(String, String)> {
        self.groups.unit_limits()
    }
}

#[test]
fn shim_entry() {
    let args: Vec<OsString> = std::env::args_os().collect();
    if let Some(marker) = args.iter().position(|arg| arg == "__shim") {
        std::process::exit(airspace_host::shim_main(args.into_iter().skip(marker + 1)));
    }
}

struct RealRun {
    resources: Arc<FakeHost>,
    linux: LinuxHost,
    shims: Mutex<Vec<Spawned>>,
}

impl HostProbe for RealRun {
    fn facts(&self) -> Result<HostFacts, HostError> {
        self.resources.facts()
    }

    fn cpu_times(&self) -> Result<BTreeMap<u32, CpuTimes>, HostError> {
        self.resources.cpu_times()
    }

    fn meminfo(&self) -> Result<MemInfo, HostError> {
        self.resources.meminfo()
    }

    fn pressure(&self) -> Result<Pressure, HostError> {
        self.resources.pressure()
    }

    fn start_token(&self, pid: u32) -> Result<Option<StartToken>, HostError> {
        self.linux.start_token(pid)
    }

    fn boot_id(&self) -> Result<String, HostError> {
        self.linux.boot_id()
    }

    fn session_usage(&self, sid: u32) -> Result<SessionUsage, HostError> {
        self.linux.session_usage(sid)
    }
}

impl Spawner for RealRun {
    fn spawn(&self, _: SpawnRequest) -> Result<Spawned, HostError> {
        panic!("a run must be held before launch")
    }

    fn hold_run(&self, request: HeldRequest, argv: &[String]) -> Result<HeldShim, HostError> {
        let held = self.linux.hold_run(request, argv)?;
        self.shims.lock().unwrap().push(held.spawned.clone());
        Ok(held)
    }

    fn signal_session(&self, sid: u32, signal: Signal) -> Result<usize, HostError> {
        self.linux.signal_session(sid, signal)
    }

    fn read_exit(&self, path: &Path) -> Result<Option<ExitRecord>, HostError> {
        self.linux.read_exit(path)
    }
}

impl Drop for RealRun {
    fn drop(&mut self) {
        let shims = self
            .shims
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for shim in shims {
            let Some(pid) = i32::try_from(shim.pid).ok().and_then(Pid::from_raw) else {
                continue;
            };
            let deadline = Instant::now() + Duration::from_secs(2);
            while self.linux.start_token(shim.pid).ok().flatten().as_ref()
                == Some(&shim.start_token)
                && matches!(waitpid(Some(pid), WaitOptions::NOHANG), Ok(None))
            {
                // The command may still be starting. Its session leader stays to reap it.
                let _ = self.linux.signal_session(shim.pid, Signal::KILL);
                if Instant::now() >= deadline {
                    let _ = kill_process(pid, Signal::KILL);
                    let _ = waitpid(Some(pid), WaitOptions::empty());
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

#[test]
fn a_real_command_refused_twice_runs_once_and_reads_all_of_its_input() {
    let sim = Sim::new(CONFIG, None);
    let groups = Arc::new(RefusesFirst {
        groups: FakeCgroups::new(DELEGATED),
        refusals: Mutex::new(2),
    });
    groups.groups.set_holder(ready(4242));
    let entry = [
        "shim_entry",
        "--exact",
        "--quiet",
        "--nocapture",
        "--test-threads=1",
        "--",
        "__shim",
    ];
    let host = Arc::new(RealRun {
        resources: sim.host.clone(),
        linux: LinuxHost::with_roots(
            "/proc",
            "/sys",
            ShimProgram {
                program: std::env::current_exe().unwrap(),
                args: entry.map(OsString::from).to_vec(),
            },
        ),
        shims: Mutex::default(),
    });
    let mut engine = Engine::open(EngineDeps {
        cgroups: Some(groups),
        spawner: host.clone(),
        host,
        clock: Arc::new(SystemClock::new()),
        ..sim.deps()
    })
    .unwrap();
    let mut request = sim.run(1, 1, false, true);
    let Request::SubmitRun { argv, env, .. } = &mut request else {
        unreachable!()
    };
    let ran = sim.dir.path().join("ran");
    let script = format!("echo ran >> '{}'; exec cat", ran.display());
    *argv = vec!["/bin/sh".into(), "-c".into(), script];
    env.insert("PATH".into(), "/usr/bin:/bin".into());
    for (key, path) in [
        ("AIRSPACE_STATE_DIR", sim.state.clone()),
        ("AIRSPACE_SOCKET", sim.dir.path().join("aspc.sock")),
        ("AIRSPACE_CONFIG", sim.config.clone()),
    ] {
        env.insert(key.into(), path.display().to_string());
    }
    let input = "first line\nsecond line\n";
    let (stdin, mut writer) = std::io::pipe().unwrap();
    writer.write_all(input.as_bytes()).unwrap();
    drop(writer);
    let [_, out, err] = sim.stdio();
    let id = engine
        .submit_run(request, [stdin.into(), out, err])
        .unwrap();
    let events = engine.attach(id, None).unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    let result = loop {
        engine.tick().unwrap();
        let result = events.try_iter().find_map(|message| match message {
            Message::Response(Response::RunFinished {
                outcome, exit_code, ..
            }) => Some((outcome, exit_code)),
            _ => None,
        });
        if let Some(result) = result {
            break result;
        }
        assert!(
            Instant::now() < deadline,
            "the run did not finish, queue = {:?}, running = {:?}",
            engine.queue(),
            engine.status().running
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(result, (Outcome::Passed, 0));
    assert_eq!(fs::read_to_string(ran).unwrap(), "ran\n");
    let stdout = fs::read_to_string(sim.dir.path().join("stdout")).unwrap();
    // Each start of the shim prints the line of the test program that stands in for it.
    assert_eq!(stdout.replace("\nrunning 1 test\n", ""), input);
    let reasons: Vec<_> = records(&sim, "job_requeued")
        .iter()
        .map(|row| row["reason"].clone())
        .collect();
    assert_eq!(reasons, [json!("not_launched"), json!("not_launched")]);
    assert_eq!(records(&sim, "job_started").len(), 3);
}
