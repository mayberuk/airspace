mod sim_support;

use std::fs;
use std::sync::{Arc, mpsc::Receiver};

use airspace_engine::Engine;
use airspace_host::fake::{FakeCgroups, fake_holder_id};
use airspace_host::{CgroupSupport, CgroupUsage, Controllers, HolderState, Signal};
use airspace_model::PressureLine;
use airspace_model::RequestId;
use airspace_proto::{Guard, Message, Outcome, Request, Response};
use sim_support::{GIB, Sim, outcome};

const DELEGATED: CgroupSupport = CgroupSupport {
    controllers: Controllers {
        cpu: true,
        memory: true,
        pids: true,
    },
    can_create_child: true,
};
const CONFIG: &str = "[enforcement]\nconflicts = []\n[stop]\ngrace = '1s'\n";
const ADVISORY: &str = "[enforcement]\nmode = 'advisory'\n[stop]\ngrace = '1s'\n";
const NO_SIGNALS: [(u32, Signal); 0] = [];
/// `other` keeps the gate open after `unit` is lost.
const TWO_STEPS: &str = "version = 1\n[steps.unit]\nrun = 'unit'\nrerunnable = true\nthreads = 4\n\
     [steps.other]\nrun = 'other'\n[gates]\ndefault = ['unit', 'other']\n";
const ONE_STEP: &str = "version = 1\n[steps.unit]\nrun = 'unit'\nrerunnable = true\nthreads = 4\n\
     timeout = '1m'\n[gates]\ndefault = ['unit']\n";

fn sim(config: &str) -> (Sim, Arc<FakeCgroups>) {
    let sim = Sim::new(config, Some(DELEGATED));
    let groups = sim.groups.clone().unwrap();
    groups.set_holder(HolderState::Ready(fake_holder_id()));
    (sim, groups)
}

fn lose_shim(sim: &Sim, pid: u32) {
    assert!(sim.spawner.lose_shim(pid));
    sim.host.set_start_token(pid, None);
}

fn start_gate(sim: &Sim, engine: &mut Engine, text: &str) -> (RequestId, Receiver<Message>) {
    sim.declaration(text);
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let events = engine.attach(id.clone(), None).unwrap();
    sim.tick(engine, 1);
    (id, events)
}

fn pid_of(sim: &Sim, command: &str) -> u32 {
    let spawns = sim.spawner.spawns();
    let spawn = spawns.iter().rfind(|spawn| spawn.command == command);
    spawn.unwrap().pid
}

fn leaf_of(sim: &Sim, pid: u32) -> String {
    let spawns = sim.spawner.spawns();
    let spawn = spawns.iter().find(|spawn| spawn.pid == pid).unwrap();
    let groups = sim.groups.as_ref().unwrap();
    groups
        .leaf_of(spawn.cgroup_procs.as_ref().unwrap())
        .unwrap()
}

fn commands(sim: &Sim) -> Vec<String> {
    let spawns = sim.spawner.spawns().into_iter();
    spawns.map(|spawn| spawn.command).collect()
}

/// The reasons in the ledger's rows of one kind.
fn reasons(sim: &Sim, kind: &str) -> Vec<String> {
    let rows = sim.rows("ledger.jsonl").into_iter();
    rows.filter(|row| row["rec"]["type"] == kind)
        .filter_map(|row| row["rec"]["reason"].as_str().map(str::to_owned))
        .collect()
}

fn queued_units(sim: &Sim) -> usize {
    let rows = sim.rows("ledger.jsonl").into_iter();
    rows.filter(|row| {
        let record = &row["rec"];
        record["type"] == "job_queued" && record["job"]["step"] == "unit"
    })
    .count()
}

fn lost_kinds(events: &Receiver<Message>) -> (Outcome, Vec<String>) {
    let result = events.try_iter().find_map(|message| match message {
        Message::Response(Response::GateFinished { result, .. }) => Some(result),
        _ => None,
    });
    let result = result.expect("a finished gate");
    let kinds = result.resource_interruptions.into_iter();
    (result.outcome, kinds.map(|item| item.kind).collect())
}

#[test]
fn a_shard_whose_shim_is_gone_runs_on_until_its_group_is_empty_and_is_then_started_again() {
    for unknown in [Some(true), None] {
        let (sim, groups) = sim(CONFIG);
        let mut engine = sim.open();
        let (_, events) = start_gate(&sim, &mut engine, ONE_STEP);
        let pid = pid_of(&sim, "unit");
        let leaf = leaf_of(&sim, pid);
        let reading = CgroupUsage {
            anon: 3 * GIB,
            memory_current: 3 * GIB,
            ..Default::default()
        };
        groups.script_usage(&leaf, [reading]);
        groups.set_leaf_populated(&leaf, unknown);
        lose_shim(&sim, pid);
        for _ in 0..3 {
            sim.tick(&mut engine, 1000);
            let status = engine.status();
            let running = &status.running;
            assert_eq!(running.len(), 1);
            assert_eq!((running[0].threads, running[0].mem_current), (4, 3 * GIB));
            assert_eq!(
                status.facts.notes,
                [format!(
                    "{}: shim lost; it counts as running until its command ends, and its exit code \
                     will be unknown",
                    running[0].job
                )]
            );
            assert_eq!(commands(&sim), ["unit"]);
        }
        assert_eq!(reasons(&sim, "job_finished"), [] as [String; 0]);

        groups.set_leaf_populated(&leaf, Some(false));
        sim.tick(&mut engine, 1);
        assert_eq!(commands(&sim), ["unit", "unit"]);
        assert_eq!(reasons(&sim, "job_finished"), ["lost"]);
        assert_eq!(reasons(&sim, "job_requeued"), ["lost"]);
        assert_eq!(engine.status().facts.notes, [] as [String; 0]);
        sim.finish(pid_of(&sim, "unit"), 0);
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events), (Outcome::Passed, 0));
        assert_eq!(groups.kills(), [] as [String; 0]);
        assert_eq!(sim.spawner.signals(), NO_SIGNALS);
    }
}

#[test]
fn a_job_whose_shim_is_gone_keeps_its_threads_and_memory_from_others() {
    for by_memory in [false, true] {
        let (sim, groups) = sim("[memory]\nmode = 'enforce'\n[enforcement]\nconflicts = []\n");
        let mut engine = sim.open();
        sim.tick(&mut engine, 1);
        let request = || {
            let mut request = sim.run(1, 1, false, false);
            let Request::SubmitRun {
                mem_bytes, threads, ..
            } = &mut request
            else {
                unreachable!()
            };
            if by_memory {
                *mem_bytes = Some(8 * GIB);
            } else {
                threads.min = 6;
                threads.max = 6;
            }
            request
        };
        for _ in 0..2 {
            engine.submit_run(request(), sim.stdio()).unwrap();
        }
        sim.tick(&mut engine, 1);
        assert_eq!(sim.spawner.spawns().len(), 1);
        let leaf = leaf_of(&sim, 1000);
        groups.set_leaf_populated(&leaf, Some(true));
        // Without a reading, all of the stated memory stays reserved for the job.
        groups.lose_leaf(&leaf);
        lose_shim(&sim, 1000);
        for _ in 0..5 {
            sim.tick(&mut engine, 10_000);
        }
        assert_eq!(sim.spawner.spawns().len(), 1);
        // The simulated processors are idle, so only the threads the first run holds are missing.
        let reason = if by_memory { "start_burst" } else { "profile" };
        assert_eq!(engine.queue()[0].reason, reason);

        groups.set_leaf_populated(&leaf, Some(false));
        sim.tick(&mut engine, 1);
        sim.tick(&mut engine, 1);
        assert_eq!(sim.spawner.spawns().len(), 2);
    }
}

#[test]
fn an_exit_record_ends_a_job_whose_shim_was_taken_for_lost() {
    let (sim, groups) = sim(CONFIG);
    let mut engine = sim.open();
    let (_, events) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    groups.set_leaf_populated(&leaf_of(&sim, 1000), Some(true));
    sim.host.set_start_token(1000, None);
    engine.tick().unwrap();
    assert_eq!(engine.status().facts.notes.len(), 1);
    sim.finish(1000, 3);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Failed, 3));
}

#[test]
fn a_lost_run_ends_with_an_unknown_exit_code_and_is_not_repeated() {
    for grouped in [true, false] {
        let (sim, groups) = sim(CONFIG);
        if !grouped {
            groups.set_holder(HolderState::Absent);
        }
        let mut engine = sim.open();
        let (_, events) = sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, 1);
        if grouped {
            groups.set_leaf_populated(&leaf_of(&sim, 1000), Some(false));
        }
        lose_shim(&sim, 1000);
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events), (Outcome::Error, 70));
        sim.tick(&mut engine, 60_000);
        assert_eq!(sim.spawner.spawns().len(), 1);
    }
}

#[test]
fn a_rerunnable_shard_without_a_group_is_not_started_again_after_its_shim_is_lost() {
    let (sim, groups) = sim(CONFIG);
    groups.set_holder(HolderState::Absent);
    let mut engine = sim.open();
    let (_, events) = start_gate(&sim, &mut engine, ONE_STEP);
    lose_shim(&sim, 1000);
    for _ in 0..3 {
        sim.tick(&mut engine, 60_000);
    }
    assert_eq!(commands(&sim), ["unit"]);
    assert_eq!(reasons(&sim, "job_finished"), ["lost_unproven"]);
    let expected = (Outcome::ResourceInterrupted, vec!["lost".to_owned()]);
    assert_eq!(lost_kinds(&events), expected);
}

/// After a restart nothing can start again, so what tells the two apart is whether the replay
/// queues the shard a second time.
#[test]
fn a_replay_agrees_with_the_running_daemon_on_which_lost_shard_may_run_again() {
    for (proven, while_down) in [(true, false), (true, true), (false, false), (false, true)] {
        let (sim, groups) = sim(CONFIG);
        if !proven {
            groups.set_holder(HolderState::Absent);
        }
        let mut engine = sim.open();
        let (id, _) = start_gate(&sim, &mut engine, TWO_STEPS);
        let pid = pid_of(&sim, "unit");
        if proven {
            groups.set_leaf_populated(&leaf_of(&sim, pid), Some(false));
        }
        if while_down {
            drop(engine);
            lose_shim(&sim, pid);
        } else {
            lose_shim(&sim, pid);
            sim.tick(&mut engine, 1);
            drop(engine);
        }
        let units = 1 + usize::from(proven);
        for _ in 0..2 {
            let mut engine = sim.open();
            sim.tick(&mut engine, 1);
            assert_eq!(queued_units(&sim), units, "{proven} {while_down}");
        }
        let mark = if proven { "lost" } else { "lost_unproven" };
        assert_eq!(reasons(&sim, "job_finished")[0], mark);
        assert_eq!(reasons(&sim, "job_requeued"), ["lost"]);
        let ran = commands(&sim);
        let units = ran.iter().filter(|command| *command == "unit").count();
        assert_eq!(units, if proven && !while_down { 2 } else { 1 });

        let mut engine = sim.open();
        let events = engine.attach(id, None).unwrap();
        sim.finish(pid_of(&sim, "other"), 0);
        if units == 2 {
            sim.finish(pid_of(&sim, "unit"), 0);
        }
        sim.tick(&mut engine, 1);
        let (outcome, _) = lost_kinds(&events);
        let expected = if units == 2 {
            Outcome::Passed
        } else {
            Outcome::ResourceInterrupted
        };
        assert_eq!(outcome, expected, "{proven} {while_down}");
    }
}

#[test]
fn a_replay_marks_an_unproven_loss_by_its_finish_reason_when_the_daemon_ended_before_the_requeue() {
    for (reason, units) in [(Some("lost"), 2), (Some("lost_unproven"), 1), (None, 2)] {
        let (sim, groups) = sim(CONFIG);
        let mut engine = sim.open();
        start_gate(&sim, &mut engine, TWO_STEPS);
        let pid = pid_of(&sim, "unit");
        groups.set_leaf_populated(&leaf_of(&sim, pid), Some(false));
        drop(engine);
        lose_shim(&sim, pid);
        drop(sim.open());

        let path = sim.state.join("ledger.jsonl");
        let mut rows = Vec::new();
        for mut row in sim.rows("ledger.jsonl") {
            let kind = row["rec"]["type"].as_str().unwrap().to_owned();
            if kind == "job_finished" {
                row["rec"]["reason"] = reason.into();
                rows.push(row.to_string());
                break;
            }
            rows.push(row.to_string());
        }
        // An installed version from before the mark wrote only the requeue row.
        if reason.is_none() {
            let all = sim.rows("ledger.jsonl").into_iter();
            let requeued = all.filter(|row| row["rec"]["type"] == "job_requeued");
            rows.extend(requeued.map(|row| row.to_string()));
        }
        fs::write(path, rows.join("\n") + "\n").unwrap();
        drop(sim.open());
        assert_eq!(queued_units(&sim), units, "{reason:?}");
    }
}

#[test]
fn a_shard_found_without_its_shim_at_start_runs_on_until_its_group_is_empty() {
    for state in [HolderState::Ready(fake_holder_id()), HolderState::NotActive] {
        let (sim, groups) = sim(CONFIG);
        let mut engine = sim.open();
        // Its time limit must not end it within the 80 s that pass here.
        let step = ONE_STEP.replace("'1m'", "'5m'");
        let (id, _) = start_gate(&sim, &mut engine, &step);
        let leaf = leaf_of(&sim, 1000);
        drop(engine);
        groups.set_leaf_populated(&leaf, Some(true));
        groups.set_holder(state);
        lose_shim(&sim, 1000);
        for _ in 0..2 {
            let mut engine = sim.open();
            sim.tick(&mut engine, 40_000);
            let running = engine.status().running;
            assert_eq!((running.len(), running[0].threads), (1, 4));
        }
        let mut engine = sim.open();
        let events = engine.attach(id, None).unwrap();
        let notes = engine.status().facts.notes;
        assert!(notes.iter().any(|note| note.contains("shim lost")));
        groups.set_leaf_populated(&leaf, Some(false));
        sim.tick(&mut engine, 1);
        assert_eq!(engine.status().running.len(), 0);
        assert_eq!(outcome(&events), (Outcome::ResourceInterrupted, 71));
        assert_eq!(commands(&sim), ["unit"]);
        assert_eq!(reasons(&sim, "job_finished")[0], "lost");
    }
}

#[test]
fn a_shard_from_before_a_reboot_left_nothing_behind() {
    let (sim, groups) = sim(CONFIG);
    groups.set_holder(HolderState::Absent);
    let mut engine = sim.open();
    start_gate(&sim, &mut engine, ONE_STEP);
    drop(engine);
    let path = sim.state.join("ledger.jsonl");
    let boot = airspace_host::fake::FAKE_BOOT_ID;
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains(boot));
    fs::write(&path, text.replace(boot, "an-earlier-boot")).unwrap();
    drop(sim.open());
    assert_eq!(reasons(&sim, "job_finished")[0], "lost");
    assert_eq!(queued_units(&sim), 2);
}

#[test]
fn stopping_a_job_whose_shim_is_gone_kills_its_group() {
    for config in [CONFIG, ADVISORY] {
        for timeout in [false, true] {
            let (sim, groups) = sim(config);
            let mut engine = sim.open();
            let (id, events) = start_gate(&sim, &mut engine, ONE_STEP);
            let leaf = leaf_of(&sim, 1000);
            groups.set_leaf_populated(&leaf, Some(true));
            lose_shim(&sim, 1000);
            sim.tick(&mut engine, 1);
            if timeout {
                for _ in 0..11 {
                    sim.tick(&mut engine, 5_000);
                }
                sim.tick(&mut engine, 4_998);
                assert_eq!(groups.kills(), [] as [String; 0]);
                sim.tick(&mut engine, 1);
            } else {
                engine.cancel(id).unwrap();
            }
            assert_eq!(groups.kills(), [leaf.as_str()]);
            sim.tick(&mut engine, 5000);
            assert_eq!(groups.kills(), [leaf.as_str()]);
            assert_eq!(engine.status().running.len(), 1);
            assert_eq!(sim.spawner.signals(), NO_SIGNALS);

            groups.set_leaf_populated(&leaf, Some(false));
            sim.tick(&mut engine, 1);
            let expected = if timeout {
                (Outcome::Failed, 1)
            } else {
                (Outcome::Cancelled, 130)
            };
            assert_eq!(outcome(&events), expected);
            assert_eq!(commands(&sim), ["unit"]);
        }
    }
}

#[test]
fn a_command_that_enters_its_group_after_a_cancel_is_killed() {
    let (sim, groups) = sim(CONFIG);
    let mut engine = sim.open();
    let (id, events) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    let leaf = leaf_of(&sim, 1000);
    groups.set_leaf_populated(&leaf, Some(false));
    engine.cancel(id).unwrap();
    assert_eq!(groups.kills(), [leaf.as_str()]);
    sim.tick(&mut engine, 1);
    assert_eq!(groups.kills(), [leaf.as_str()]);

    groups.set_leaf_populated(&leaf, Some(true));
    sim.tick(&mut engine, 1);
    assert_eq!(groups.kills(), [leaf.as_str(), leaf.as_str()]);
    sim.finish(1000, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Cancelled, 130));
    assert_eq!(sim.spawner.signals(), NO_SIGNALS);
}

#[test]
fn a_command_that_enters_its_group_after_its_timeout_is_killed() {
    let (sim, groups) = sim(CONFIG);
    let mut engine = sim.open();
    let (_, events) = start_gate(&sim, &mut engine, ONE_STEP);
    let leaf = leaf_of(&sim, 1000);
    groups.set_leaf_populated(&leaf, Some(false));
    for _ in 0..12 {
        sim.tick(&mut engine, 5_000);
    }
    assert_eq!(groups.kills(), [leaf.as_str()]);

    groups.set_leaf_populated(&leaf, Some(true));
    sim.tick(&mut engine, 1);
    assert_eq!(groups.kills(), [leaf.as_str(), leaf.as_str()]);
    sim.finish(1000, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Failed, 1));
    assert_eq!(commands(&sim), ["unit"]);
}

#[test]
fn a_stop_sent_before_the_shim_was_lost_is_repeated_through_the_group() {
    let (sim, groups) = sim(ADVISORY);
    let mut engine = sim.open();
    let (id, events) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    let leaf = leaf_of(&sim, 1000);
    groups.set_leaf_populated(&leaf, Some(true));
    engine.cancel(id).unwrap();
    assert_eq!(sim.spawner.signals(), [(1000, Signal::TERM)]);
    assert_eq!(groups.kills(), [] as [String; 0]);
    lose_shim(&sim, 1000);
    sim.tick(&mut engine, 1);
    assert_eq!(groups.kills(), [leaf.as_str()]);
    groups.set_leaf_populated(&leaf, Some(false));
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Cancelled, 130));
    assert_eq!(sim.spawner.signals(), [(1000, Signal::TERM)]);
}

/// Without a group, a stopped shard may run again only when its whole session was killed.
#[test]
fn a_shard_lost_between_term_and_kill_is_not_started_again() {
    for killed in [false, true] {
        let (sim, groups) = sim(
            "[memory]\nmode = 'enforce'\n[pressure]\nwindow = '100ms'\nstop_windows = 2\n\
             resume_windows = 1\n[enforcement]\nconflicts = []\n[stop]\ngrace = '100ms'\n",
        );
        groups.set_holder(HolderState::Absent);
        let mut engine = sim.open();
        start_gate(&sim, &mut engine, ONE_STEP);
        for total_us in [0, 50_000, 100_000] {
            let mut snapshot = Sim::snapshot(0, GIB);
            let line = |avg10, total_us| Some(PressureLine { avg10, total_us });
            snapshot.psi_memory.some = line(50.0, total_us);
            snapshot.psi_memory.full = line(0.0, 0);
            sim.host.set_snapshot(snapshot);
            sim.tick(&mut engine, 100);
        }
        assert_eq!(sim.spawner.signals(), [(1000, Signal::TERM)]);
        let mut calm = Sim::snapshot(0, 16 * GIB);
        let line = |total_us| {
            Some(PressureLine {
                avg10: 0.0,
                total_us,
            })
        };
        calm.psi_memory.some = line(100_000);
        calm.psi_memory.full = line(0);
        sim.host.set_snapshot(calm);
        if killed {
            sim.tick(&mut engine, 100);
            assert_eq!(sim.spawner.signals()[1], (1000, Signal::KILL));
        }
        lose_shim(&sim, 1000);
        for _ in 0..3 {
            sim.tick(&mut engine, 60_000);
        }
        assert_eq!(sim.spawner.spawns().len(), 1 + usize::from(killed));
    }
}

#[test]
fn a_setup_whose_shim_is_gone_is_waited_for_and_then_fails() {
    for restart in [false, true] {
        let (sim, groups) = sim(CONFIG);
        let mut engine = sim.open();
        let (id, _) = start_gate(
            &sim,
            &mut engine,
            "version = 1\n[resources.db]\nsetup = 'make {name}'\nteardown = 'drop {name}'\n\
             [steps.unit]\nrun = 'unit'\nuses = ['db']\n[gates]\ndefault = ['unit']\n",
        );
        let name = commands(&sim)[0].strip_prefix("make ").unwrap().to_owned();
        let leaf = leaf_of(&sim, 1000);
        groups.set_leaf_populated(&leaf, Some(true));
        lose_shim(&sim, 1000);
        if restart {
            drop(engine);
            engine = sim.open();
        }
        sim.tick(&mut engine, 1000);
        assert_eq!(commands(&sim).len(), 1, "{restart}");
        assert_eq!(
            engine.status().facts.notes,
            [format!(
                "setup of {name}: shim lost; it counts as running until its command ends, and its \
                 exit code will be unknown"
            )]
        );
        groups.set_leaf_populated(&leaf, Some(false));
        sim.tick(&mut engine, 1);
        assert_eq!(commands(&sim)[1..], [format!("drop {name}")]);
        let events = engine.attach(id, None).unwrap();
        assert_eq!(outcome(&events), (Outcome::ResourceInterrupted, 71));
    }
}
