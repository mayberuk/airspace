mod sim_support;

use std::sync::mpsc::Receiver;

use airspace_engine::Engine;
use airspace_host::{
    CgroupSupport, CgroupUsage, Cgroups as _, Controllers, LeafSettings, MemoryLimits,
};
use airspace_model::RequestId;
use airspace_proto::{Guard, Message, Outcome, Request, Response};
use sim_support::{GIB, Sim, outcome};

const MIB: u64 = 1 << 20;

fn sim(mode: &str) -> Sim {
    Sim::new(
        &format!("[memory]\nmode = '{mode}'\n[enforcement]\nconflicts = []\n"),
        Some(CgroupSupport {
            controllers: Controllers {
                cpu: true,
                memory: true,
                pids: true,
            },
            can_create_child: true,
        }),
    )
}

fn start_run(sim: &Sim, engine: &mut Engine, size: Option<u64>) -> (RequestId, Receiver<Message>) {
    let mut request = sim.run(1, 1, false, true);
    let Request::SubmitRun { mem_bytes, .. } = &mut request else {
        unreachable!();
    };
    *mem_bytes = size;
    sim.tick(engine, 1);
    let id = engine.submit_run(request, sim.stdio()).unwrap();
    let events = engine.attach(id.clone(), None).unwrap();
    sim.tick(engine, 1);
    (id, events)
}

fn memory_limits(sim: &Sim) -> Vec<Option<MemoryLimits>> {
    let leaves = sim.groups.as_ref().unwrap().leaves();
    leaves.values().map(|leaf| leaf.memory).collect()
}

/// `memory.events` counts `oom` when the group reaches its own limit and `oom_kill` on any kill.
const NO_KILL: (u64, u64) = (0, 0);
const OWN_LIMIT_KILL: (u64, u64) = (1, 1);
const OUTSIDE_KILL: (u64, u64) = (0, 1);

fn leaf(sim: &Sim) -> String {
    let groups = sim.groups.as_ref().unwrap();
    groups.leaves().into_keys().next().unwrap()
}

fn script_events(sim: &Sim, readings: &[(u64, u64)]) {
    sim.groups.as_ref().unwrap().script_usage(
        &leaf(sim),
        readings
            .iter()
            .map(|&(events_oom, events_oom_kill)| CgroupUsage {
                events_oom,
                events_oom_kill,
                ..Default::default()
            }),
    );
}

/// Ends a run the way a group kill while no daemon runs does, then starts a daemon again.
fn kill_while_down(sim: &Sim, before_restart: impl FnOnce()) -> (Outcome, i32, Option<String>) {
    let mut engine = sim.open();
    let (id, _) = start_run(sim, &mut engine, Some(64 * MIB));
    drop(engine);
    sim.host.set_start_token(1000, None);
    before_restart();
    let mut engine = sim.open();
    let result = finished(&engine.attach(id, None).unwrap());
    assert_eq!(sim.spawner.spawns().len(), 1);
    result
}

fn stopped(reason: &str) -> (Outcome, i32, Option<String>) {
    (Outcome::ResourceInterrupted, 71, Some(reason.into()))
}

/// The limit kills the whole group, so the shim leaves no exit record.
fn kill_group(sim: &Sim, engine: &mut Engine) {
    sim.host.set_start_token(1000, None);
    sim.tick(engine, 100);
}

fn finished(events: &Receiver<Message>) -> (Outcome, i32, Option<String>) {
    events
        .try_iter()
        .find_map(|message| match message {
            Message::Response(Response::RunFinished {
                outcome,
                exit_code,
                reason,
                ..
            }) => Some((outcome, exit_code, reason)),
            _ => None,
        })
        .expect("terminal event")
}

fn limit(max_bytes: u64) -> MemoryLimits {
    MemoryLimits {
        max_bytes,
        swap_max_bytes: 0,
    }
}

const STOPPED_AT_576: &str = "memory_cap: the kernel killed this run for memory; its limit was \
     576MiB (stated --mem 64MiB); to allow more, run it again with a larger --mem SIZE";

#[test]
fn a_run_over_its_stated_size_is_stopped_told_why_and_not_restarted() {
    let sim = sim("shadow");
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, Some(64 * MIB));
    assert_eq!(memory_limits(&sim), [Some(limit(576 * MIB))]);
    script_events(&sim, &[OWN_LIMIT_KILL]);
    kill_group(&sim, &mut engine);
    assert_eq!(finished(&events), stopped(STOPPED_AT_576));
    for _ in 0..3 {
        sim.tick(&mut engine, 60_000);
    }
    assert_eq!(sim.spawner.spawns().len(), 1);
}

#[test]
fn an_oom_kill_counted_after_the_reading_still_stops_a_run_as_over_its_size() {
    let sim = sim("shadow");
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, Some(64 * MIB));
    script_events(&sim, &[NO_KILL, OWN_LIMIT_KILL]);
    kill_group(&sim, &mut engine);
    assert_eq!(finished(&events), stopped(STOPPED_AT_576));
}

#[test]
fn a_kill_from_outside_the_run_does_not_blame_its_limit() {
    let sim = sim("shadow");
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, Some(64 * MIB));
    script_events(&sim, &[OUTSIDE_KILL]);
    kill_group(&sim, &mut engine);
    assert_eq!(
        finished(&events),
        stopped(
            "memory_cap: the kernel killed this run because the machine, or a cgroup above the \
             run, ran out of memory; the run had not reached its limit of 576MiB (stated --mem \
             64MiB)"
        )
    );
}

#[test]
fn a_limit_cut_short_by_the_machine_advises_no_larger_size() {
    let sim = sim("shadow");
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, Some(64 * GIB));
    // 16 GiB of RAM less the default profile's margin, max(2 GiB, 7% of RAM).
    assert_eq!(memory_limits(&sim), [Some(limit(14 * GIB))]);
    script_events(&sim, &[OWN_LIMIT_KILL]);
    kill_group(&sim, &mut engine);
    assert_eq!(
        finished(&events),
        stopped(
            "memory_cap: the kernel killed this run for memory; its limit was 14GiB (stated \
             --mem 64GiB), the most this machine allows"
        )
    );
}

#[test]
fn a_size_that_is_not_round_is_told_in_whole_mebibytes() {
    let sim = sim("shadow");
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, Some(100_000_000));
    assert_eq!(memory_limits(&sim), [Some(limit(636_870_912))]);
    script_events(&sim, &[OWN_LIMIT_KILL]);
    kill_group(&sim, &mut engine);
    assert_eq!(
        finished(&events),
        stopped(
            "memory_cap: the kernel killed this run for memory; its limit was 607MiB (stated \
             --mem 95MiB); to allow more, run it again with a larger --mem SIZE"
        )
    );
}

#[test]
fn without_a_stated_size_a_counted_kill_outranks_the_exit_record() {
    let sim = sim("enforce");
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, None);
    script_events(&sim, &[OWN_LIMIT_KILL]);
    sim.finish(1000, 0);
    sim.tick(&mut engine, 100);
    assert_eq!(finished(&events), (Outcome::ResourceInterrupted, 71, None));
}

#[test]
fn a_command_that_ended_before_the_kill_keeps_its_status() {
    let sim = sim("shadow");
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, Some(64 * MIB));
    script_events(&sim, &[OWN_LIMIT_KILL]);
    sim.finish(1000, 0);
    sim.tick(&mut engine, 100);
    assert_eq!(finished(&events), (Outcome::Passed, 0, None));
}

#[test]
fn a_run_killed_by_its_limit_while_the_daemon_was_down_is_told_why() {
    let sim = sim("shadow");
    let result = kill_while_down(&sim, || script_events(&sim, &[OWN_LIMIT_KILL]));
    assert_eq!(result, stopped(STOPPED_AT_576));
}

#[test]
fn a_run_whose_group_is_gone_at_restart_is_lost_with_its_limit_named() {
    let sim = sim("shadow");
    let result = kill_while_down(&sim, || {
        sim.groups.as_ref().unwrap().remove(&leaf(&sim)).unwrap();
    });
    assert_eq!(
        result,
        (
            Outcome::Error,
            70,
            Some(
                "lost: the daemon was down when this run ended and its cgroup cannot be read; its \
                 memory limit was 576MiB (stated --mem 64MiB)"
                    .into()
            )
        )
    );
}

#[test]
fn a_run_under_its_stated_size_passes() {
    let sim = sim("shadow");
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, Some(4 * GIB));
    assert_eq!(memory_limits(&sim), [Some(limit(5 * GIB))]);
    sim.finish(1000, 0);
    sim.tick(&mut engine, 100);
    assert_eq!(finished(&events), (Outcome::Passed, 0, None));
}

#[test]
fn a_run_stating_no_size_gets_no_limit_in_shadow() {
    let sim = sim("shadow");
    let mut engine = sim.open();
    start_run(&sim, &mut engine, None);
    assert_eq!(memory_limits(&sim), [None]);
}

#[test]
fn a_stated_size_sets_the_same_limit_in_enforce() {
    let sim = sim("enforce");
    let mut engine = sim.open();
    start_run(&sim, &mut engine, Some(64 * MIB));
    assert_eq!(memory_limits(&sim), [Some(limit(576 * MIB))]);
}

#[test]
fn a_gate_step_stating_a_size_gets_no_limit_in_shadow() {
    let sim = sim("shadow");
    sim.declaration(
        "version = 1\n[steps.unit]\nrun = 'unit'\nmem = '64MiB'\n[gates]\ndefault = ['unit']\n",
    );
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let events = engine.attach(id, None).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(
        sim.groups
            .as_ref()
            .unwrap()
            .leaves()
            .into_values()
            .collect::<Vec<LeafSettings>>(),
        [LeafSettings {
            threads: 1,
            memory: None
        }]
    );
    sim.finish(1000, 0);
    sim.tick(&mut engine, 100);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
}
