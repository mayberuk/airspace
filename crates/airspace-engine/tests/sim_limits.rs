mod sim_support;

use std::fs;
use std::sync::mpsc::Receiver;

use airspace_engine::Engine;
use airspace_host::fake::fake_holder_id;
use airspace_host::{
    CgroupSupport, CgroupUsage, Cgroups as _, Controllers, ExitRecord, HolderState, LeafSettings,
    MemoryLimits, Signal,
};
use airspace_model::RequestId;
use airspace_proto::{
    Amount, AskedLimits, GateResult, Guard, Message, Outcome, Request, RequestOptions,
    ResourceInterruption, Response,
};
use sim_support::{GIB, Sim, outcome};

const MIB: u64 = 1 << 20;

fn sim(mode: &str) -> Sim {
    sim_with(mode, "")
}

fn sim_with(mode: &str, memory: &str) -> Sim {
    Sim::new(
        &format!("[memory]\nmode = '{mode}'\n{memory}\n[enforcement]\nconflicts = []\n"),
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

/// Starts a run, does `before_restart` while no daemon runs, then starts a daemon again.
fn end_while_down(
    sim: &Sim,
    size: Option<u64>,
    before_restart: impl FnOnce(),
) -> (Outcome, i32, Option<String>) {
    let mut engine = sim.open();
    let (id, _) = start_run(sim, &mut engine, size);
    drop(engine);
    before_restart();
    let mut engine = sim.open();
    let result = finished(&engine.attach(id, None).unwrap());
    assert_eq!(sim.spawner.spawns().len(), 1);
    result
}

fn stopped(reason: &str) -> (Outcome, i32, Option<String>) {
    (Outcome::ResourceInterrupted, 71, Some(reason.into()))
}

/// Kills everything in the command's group. The shim is in another one, so it writes the record.
fn kill_command(sim: &Sim, pid: u32) {
    assert!(sim.spawner.finish(
        pid,
        ExitRecord {
            exit_code: None,
            signal: Some(Signal::KILL.as_raw()),
            ended_at: sim_support::EPOCH.parse().unwrap(),
            max_rss_kib: 128,
            launch_error: None,
            not_launched: false,
            output_lost: false,
        }
    ));
    sim.host.set_start_token(pid, None);
}

fn kill_group(sim: &Sim, engine: &mut Engine) {
    kill_command(sim, 1000);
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
fn a_limit_kill_that_left_no_exit_record_is_still_told_why() {
    let sim = sim("shadow");
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, Some(64 * MIB));
    script_events(&sim, &[OWN_LIMIT_KILL]);
    let groups = sim.groups.as_ref().unwrap();
    groups.set_leaf_populated(&leaf(&sim), Some(false));
    sim.host.set_start_token(1000, None);
    sim.tick(&mut engine, 100);
    assert_eq!(finished(&events), stopped(STOPPED_AT_576));
}

#[test]
fn a_group_that_disappears_leaves_the_result_to_the_exit_record() {
    for (code, expected) in [
        (Some(0), (Outcome::Passed, 0, None)),
        (Some(3), (Outcome::Failed, 3, None)),
        (None, (Outcome::Error, 70, None)),
    ] {
        let sim = sim("shadow");
        let mut engine = sim.open();
        let (_, events) = start_run(&sim, &mut engine, Some(64 * MIB));
        let reading = CgroupUsage {
            anon: 48 * MIB,
            memory_current: 50 * MIB,
            memory_peak: Some(56 * MIB),
            ..Default::default()
        };
        let groups = sim.groups.as_ref().unwrap();
        groups.script_usage(&leaf(&sim), [reading]);
        sim.tick(&mut engine, 100);
        assert_eq!(engine.status().running[0].mem_current, 48 * MIB);

        groups.lose_leaf(&leaf(&sim));
        sim.tick(&mut engine, 100);
        let status = engine.status();
        assert_eq!(status.running[0].mem_current, 48 * MIB);
        let job = &status.running[0].job;
        assert_eq!(
            status.facts.notes,
            [format!(
                "{job}: its memory cannot be read; the last figure is shown"
            )]
        );

        if let Some(code) = code {
            sim.finish(1000, code);
        } else {
            assert!(sim.spawner.lose_shim(1000));
            sim.host.set_start_token(1000, None);
        }
        sim.tick(&mut engine, 100);
        assert_eq!(finished(&events), expected);
        assert_eq!(engine.status().facts.notes, [] as [String; 0]);
        let rows = sim.rows("ledger.jsonl");
        let row = rows.iter().find(|row| row["rec"]["type"] == "job_finished");
        assert_eq!(row.unwrap()["rec"]["peak_bytes"], 56 * MIB);
    }
}

#[test]
fn a_killed_command_whose_group_counted_no_kill_is_not_blamed_on_memory() {
    let sim = sim("shadow");
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, Some(64 * MIB));
    script_events(&sim, &[NO_KILL]);
    kill_group(&sim, &mut engine);
    assert_eq!(finished(&events), (Outcome::Failed, 137, None));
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
fn a_kill_at_a_limit_the_run_lowered_itself_does_not_advise_a_larger_size() {
    let sim = sim("shadow");
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, Some(8 * GIB));
    assert_eq!(memory_limits(&sim), [Some(limit(10 * GIB))]);
    script_kill(&sim, &leaf(&sim), OWN_LIMIT_KILL, GIB);
    kill_group(&sim, &mut engine);
    assert_eq!(
        finished(&events),
        stopped(
            "memory_cap: the kernel killed this run for memory at a lower limit set inside the \
             run; it had not reached its limit of 10GiB (stated --mem 8GiB); it used 1GiB at its \
             peak"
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
    let (outcome, code, reason) = finished(&events);
    assert_eq!((outcome, code), (Outcome::ResourceInterrupted, 71));
    let reason = reason.unwrap();
    assert!(
        reason.starts_with("memory_cap: the kernel killed this run for memory; its limit was "),
        "{reason}"
    );
}

#[test]
fn an_uncapped_job_keeps_its_exit_status_after_a_counted_oom_kill() {
    for (code, outcome) in [(0, Outcome::Passed), (3, Outcome::Failed)] {
        let sim = Sim::new(
            "[enforcement]\nmode = 'advisory'\nconflicts = []\n",
            Some(CgroupSupport {
                controllers: Controllers {
                    cpu: true,
                    memory: true,
                    pids: true,
                },
                can_create_child: true,
            }),
        );
        let groups = sim.groups.as_ref().unwrap();
        groups.set_holder(HolderState::Ready(fake_holder_id()));
        let mut engine = sim.open();
        let (_, events) = start_run(&sim, &mut engine, None);
        assert_eq!(memory_limits(&sim), [None]);
        script_events(&sim, &[OUTSIDE_KILL]);
        sim.tick(&mut engine, 100);
        sim.finish(1000, code);
        sim.tick(&mut engine, 100);
        assert_eq!(finished(&events), (outcome, code, None));
    }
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
    let result = end_while_down(&sim, Some(64 * MIB), || {
        script_events(&sim, &[OWN_LIMIT_KILL]);
        kill_command(&sim, 1000);
    });
    assert_eq!(result, stopped(STOPPED_AT_576));
}

#[test]
fn a_run_whose_group_is_gone_at_restart_is_lost_with_its_limit_named() {
    let sim = sim("shadow");
    let result = end_while_down(&sim, Some(64 * MIB), || {
        sim.groups.as_ref().unwrap().remove(&leaf(&sim)).unwrap();
        sim.host.set_start_token(1000, None);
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

const CEILING: &str = "unstated_ceiling = '64MiB'";

const STOPPED_AT_CEILING: &str = "memory_cap: the kernel killed this run for memory; it states no \
     size, so its ceiling was 64MiB plus 8GiB of swap; its memory peaked at 64MiB, swap not \
     counted; to allow more, run it again with --mem SIZE of at least 8256MiB";

/// The limits of a job under the ceiling, which unlike a stated size may swap.
fn under_ceiling(max_bytes: u64) -> MemoryLimits {
    MemoryLimits {
        max_bytes,
        swap_max_bytes: 8 * GIB,
    }
}

fn script_kill(sim: &Sim, leaf: &str, events: (u64, u64), peak: u64) {
    sim.groups.as_ref().unwrap().script_usage(
        leaf,
        [CgroupUsage {
            memory_peak: Some(peak),
            events_oom: events.0,
            events_oom_kill: events.1,
            ..Default::default()
        }],
    );
}

fn start_gate(sim: &Sim, steps: &str) -> (Engine, RequestId, Receiver<Message>) {
    sim.declaration(steps);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let events = engine.attach(id.clone(), None).unwrap();
    sim.tick(&mut engine, 1);
    (engine, id, events)
}

fn gate_result(events: &Receiver<Message>) -> GateResult {
    events
        .try_iter()
        .find_map(|message| match message {
            Message::Response(Response::GateFinished { result, .. }) => Some(*result),
            _ => None,
        })
        .expect("gate result")
}

/// The pid and group of the step that runs `command`.
fn step_process(sim: &Sim, command: &str) -> (u32, String) {
    let spawn = sim
        .spawner
        .spawns()
        .into_iter()
        .find(|spawn| spawn.command == command)
        .expect("step was started");
    let groups = sim.groups.as_ref().unwrap();
    let leaf = groups.leaf_of(&spawn.cgroup_procs.unwrap()).unwrap();
    (spawn.pid, leaf)
}

const ONE_STEP: &str = "version = 1\n[steps.unit]\nrun = 'unit'\n[gates]\ndefault = ['unit']\n";

const STEP_STOPPED_AT_CEILING: &str = "memory_cap: the kernel killed this step for memory; it \
     states no size, so its ceiling was 64MiB plus 8GiB of swap; its memory peaked at 64MiB, swap \
     not counted; to allow more, set `mem` under [steps.unit] in airspace.toml, which leaves that \
     step with no memory limit";

#[test]
fn hold_records_the_rule_without_adding_an_estimate_limit() {
    let sim = sim_with("hold", CEILING);
    let mut engine = sim.open();
    start_run(&sim, &mut engine, None);
    assert_eq!(memory_limits(&sim), [Some(under_ceiling(64 * MIB))]);
    let rows = sim.rows("decisions.jsonl");
    assert_eq!(rows[0]["memory_rule"], "hold");
    assert_eq!(rows[0]["kind"], "admit");
}

#[test]
fn an_unstated_run_under_the_ceiling_passes() {
    let sim = sim_with("shadow", CEILING);
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, None);
    assert_eq!(memory_limits(&sim), [Some(under_ceiling(64 * MIB))]);
    script_kill(&sim, &leaf(&sim), NO_KILL, 64 * MIB - 4096);
    sim.finish(1000, 0);
    sim.tick(&mut engine, 100);
    assert_eq!(finished(&events), (Outcome::Passed, 0, None));
}

#[test]
fn an_unstated_run_over_the_ceiling_is_stopped_told_why_and_not_restarted() {
    let sim = sim_with("shadow", CEILING);
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, None);
    script_kill(&sim, &leaf(&sim), OWN_LIMIT_KILL, 64 * MIB);
    kill_group(&sim, &mut engine);
    assert_eq!(finished(&events), stopped(STOPPED_AT_CEILING));
    for _ in 0..3 {
        sim.tick(&mut engine, 60_000);
    }
    assert_eq!(sim.spawner.spawns().len(), 1);
}

#[test]
fn with_the_ceiling_off_an_unstated_run_gets_no_limit() {
    let sim = sim_with("shadow", "unstated_ceiling = 'off'");
    let mut engine = sim.open();
    start_run(&sim, &mut engine, None);
    assert_eq!(memory_limits(&sim), [None]);
}

#[test]
fn a_stated_size_above_the_ceiling_keeps_its_own_limit_and_message() {
    let sim = sim_with("shadow", "unstated_ceiling = '32MiB'");
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, Some(64 * MIB));
    assert_eq!(memory_limits(&sim), [Some(limit(576 * MIB))]);
    script_events(&sim, &[OWN_LIMIT_KILL]);
    kill_group(&sim, &mut engine);
    assert_eq!(finished(&events), stopped(STOPPED_AT_576));
}

#[test]
fn a_ceiling_above_what_the_machine_can_give_is_cut_to_it() {
    let sim = sim_with("shadow", "unstated_ceiling = '36GiB'");
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, None);
    // 36 GiB on the sim's 16 GiB of RAM, less the default profile's 2 GiB margin.
    assert_eq!(memory_limits(&sim), [Some(under_ceiling(14 * GIB))]);
    script_kill(&sim, &leaf(&sim), OWN_LIMIT_KILL, 14 * GIB);
    kill_group(&sim, &mut engine);
    assert_eq!(
        finished(&events),
        stopped(
            "memory_cap: the kernel killed this run for memory; it states no size, so its ceiling \
             was 14GiB, the most this machine allows, plus 8GiB of swap; its memory peaked at \
             14GiB, swap not counted"
        )
    );
}

#[test]
fn a_kill_from_outside_an_unstated_run_does_not_blame_the_ceiling() {
    let sim = sim_with("shadow", CEILING);
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, None);
    script_kill(&sim, &leaf(&sim), OUTSIDE_KILL, 8 * MIB);
    kill_group(&sim, &mut engine);
    assert_eq!(
        finished(&events),
        stopped(
            "memory_cap: the kernel killed this run because the machine, or a cgroup above the \
             run, ran out of memory; the run had not reached its ceiling of 64MiB; it used 8MiB \
             at its peak"
        )
    );
}

#[test]
fn an_unstated_run_stopped_while_the_daemon_was_down_is_told_the_ceiling_it_ran_under() {
    let sim = sim_with("shadow", CEILING);
    let result = end_while_down(&sim, None, || {
        script_kill(&sim, &leaf(&sim), OWN_LIMIT_KILL, 64 * MIB);
        kill_command(&sim, 1000);
        fs::write(&sim.config, "[memory]\nunstated_ceiling = 'off'\n").unwrap();
    });
    assert_eq!(result, stopped(STOPPED_AT_CEILING));
}

#[test]
fn an_unstated_run_whose_group_is_gone_at_restart_is_lost_with_its_ceiling_named() {
    let sim = sim_with("shadow", CEILING);
    let result = end_while_down(&sim, None, || {
        sim.groups.as_ref().unwrap().remove(&leaf(&sim)).unwrap();
        sim.host.set_start_token(1000, None);
    });
    assert_eq!(
        result,
        (
            Outcome::Error,
            70,
            Some(
                "lost: the daemon was down when this run ended and its cgroup cannot be read; its \
                 memory ceiling, for a job that states no size, was 64MiB"
                    .into()
            )
        )
    );
}

#[test]
fn a_kill_below_the_ceiling_names_a_limit_set_inside_the_run() {
    let sim = sim_with("shadow", CEILING);
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, None);
    script_kill(&sim, &leaf(&sim), OWN_LIMIT_KILL, 32 * MIB);
    kill_group(&sim, &mut engine);
    assert_eq!(
        finished(&events),
        stopped(
            "memory_cap: the kernel killed this run for memory at a lower limit set inside the \
             run; it had not reached its ceiling of 64MiB; it used 32MiB at its peak"
        )
    );
}

#[test]
fn a_ceiling_kill_counted_after_the_reading_is_still_named() {
    let sim = sim_with("shadow", CEILING);
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, None);
    sim.groups.as_ref().unwrap().script_usage(
        &leaf(&sim),
        [(NO_KILL, 8 * MIB), (OWN_LIMIT_KILL, 64 * MIB)].map(|(events, peak)| CgroupUsage {
            memory_peak: Some(peak),
            events_oom: events.0,
            events_oom_kill: events.1,
            ..Default::default()
        }),
    );
    kill_group(&sim, &mut engine);
    assert_eq!(finished(&events), stopped(STOPPED_AT_CEILING));
}

#[test]
fn an_unstated_command_that_ended_before_the_kill_keeps_its_status() {
    for (code, outcome) in [(0, Outcome::Passed), (3, Outcome::Failed)] {
        let sim = sim_with("shadow", CEILING);
        let mut engine = sim.open();
        let (_, events) = start_run(&sim, &mut engine, None);
        script_kill(&sim, &leaf(&sim), OWN_LIMIT_KILL, 64 * MIB);
        sim.finish(1000, code);
        sim.tick(&mut engine, 100);
        assert_eq!(finished(&events), (outcome, code, None));
    }
}

#[test]
fn a_margin_as_large_as_the_machine_does_not_cut_the_ceiling_to_nothing() {
    let sim = sim_with(
        "shadow",
        "unstated_ceiling = '64MiB'\ndesktop_cushion = '16GiB'",
    );
    let mut engine = sim.open();
    start_run(&sim, &mut engine, None);
    assert_eq!(memory_limits(&sim), [Some(under_ceiling(64 * MIB))]);
}

#[test]
fn a_step_killed_at_a_limit_set_inside_it_is_not_run_again() {
    let sim = sim_with("shadow", CEILING);
    let (mut engine, _, events) = start_gate(&sim, ONE_STEP);
    let (pid, group) = step_process(&sim, "unit");
    script_kill(&sim, &group, OWN_LIMIT_KILL, 32 * MIB);
    kill_command(&sim, pid);
    for _ in 0..3 {
        sim.tick(&mut engine, 100);
    }
    assert_eq!(sim.spawner.spawns().len(), 1);
    let result = gate_result(&events);
    assert_eq!(
        result.resource_interruptions[0].detail,
        "memory_cap: the kernel killed this step for memory at a lower limit set inside the step; \
         it had not reached its ceiling of 64MiB; it used 32MiB at its peak"
    );
}

/// Kills the step from outside its group and waits for the gate to start it again.
fn retry_after_outside_kill(sim: &Sim, engine: &mut Engine) {
    let (pid, group) = step_process(sim, "unit");
    script_kill(sim, &group, OUTSIDE_KILL, 8 * MIB);
    kill_command(sim, pid);
    for _ in 0..3 {
        sim.tick(engine, 100);
    }
    assert_eq!(sim.spawner.spawns().len(), 2);
}

#[test]
fn a_retried_step_survives_a_restart_and_is_recorded_as_older_programs_expect() {
    let sim = sim_with("shadow", CEILING);
    let (mut engine, id, _events) = start_gate(&sim, ONE_STEP);
    retry_after_outside_kill(&sim, &mut engine);
    let requeued: Vec<_> = sim
        .rows("ledger.jsonl")
        .into_iter()
        .filter(|row| row["rec"]["type"] == "job_requeued")
        .map(|row| row["rec"]["reason"].clone())
        .collect();
    assert_eq!(requeued, ["memory_cap"]);
    drop(engine);
    let mut engine = sim.open();
    let events = engine.attach(id, None).unwrap();
    sim.finish(sim.spawner.spawns()[1].pid, 0);
    sim.tick(&mut engine, 100);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
}

#[test]
fn a_retry_after_an_outside_kill_is_sized_by_what_the_step_used() {
    let sim = sim_with(
        "shadow",
        "unstated_ceiling = '64MiB'\nunknown_estimate = '1MiB'",
    );
    let (mut engine, _, _events) = start_gate(&sim, ONE_STEP);
    retry_after_outside_kill(&sim, &mut engine);
    let estimates: Vec<_> = sim
        .rows("decisions.jsonl")
        .into_iter()
        .filter(|row| row["kind"] == "cap")
        .map(|row| row["estimate"].as_u64().unwrap())
        .collect();
    // The 8 MiB it used by the default retry factor of 1.25, not the 64 MiB ceiling by it.
    assert_eq!(estimates, [MIB, 10 * MIB]);
}

#[test]
fn a_step_whose_group_is_gone_at_restart_is_not_reported_as_a_test_failure() {
    let sim = sim_with("shadow", CEILING);
    let (engine, id, _events) = start_gate(&sim, ONE_STEP);
    let (pid, group) = step_process(&sim, "unit");
    drop(engine);
    sim.host.set_start_token(pid, None);
    sim.groups.as_ref().unwrap().remove(&group).unwrap();
    let mut engine = sim.open();
    let events = engine.attach(id, None).unwrap();
    sim.tick(&mut engine, 100);
    let result = gate_result(&events);
    assert_eq!(
        (result.outcome, result.exit_code),
        (Outcome::ResourceInterrupted, 71)
    );
}

#[test]
fn enforce_mode_keeps_an_estimate_limit_tighter_than_the_ceiling() {
    let sim = sim_with(
        "enforce",
        "unknown_estimate = '1GiB'\nunstated_ceiling = '10GiB'",
    );
    let mut engine = sim.open();
    let (_, events) = start_run(&sim, &mut engine, None);
    assert_eq!(memory_limits(&sim), [Some(limit(GIB + 512 * MIB))]);
    script_events(&sim, &[OWN_LIMIT_KILL]);
    kill_group(&sim, &mut engine);
    assert_eq!(
        finished(&events),
        stopped(
            "memory_cap: the kernel killed this run for memory; its limit was 1.5GiB, set from \
             its memory estimate"
        )
    );
}

#[test]
fn a_ceiling_tighter_than_the_enforce_estimate_wins() {
    let sim = sim_with("enforce", CEILING);
    let mut engine = sim.open();
    start_run(&sim, &mut engine, None);
    assert_eq!(memory_limits(&sim), [Some(under_ceiling(64 * MIB))]);
}

#[test]
fn a_gate_step_over_the_ceiling_is_stopped_once_and_told_the_key_to_set() {
    let sim = sim_with("shadow", CEILING);
    let (mut engine, _, events) = start_gate(&sim, ONE_STEP);
    assert_eq!(memory_limits(&sim), [Some(under_ceiling(64 * MIB))]);
    let (pid, group) = step_process(&sim, "unit");
    script_kill(&sim, &group, OWN_LIMIT_KILL, 64 * MIB);
    kill_command(&sim, pid);
    for _ in 0..3 {
        sim.tick(&mut engine, 100);
    }
    assert_eq!(sim.spawner.spawns().len(), 1);
    let result = gate_result(&events);
    assert_eq!(
        (result.outcome, result.exit_code),
        (Outcome::ResourceInterrupted, 71)
    );
    assert_eq!(
        result.resource_interruptions,
        [ResourceInterruption {
            step: "unit".into(),
            shard: 1,
            kind: "memory_cap".into(),
            detail: STEP_STOPPED_AT_CEILING.into(),
        }]
    );
}

#[test]
fn a_gate_step_killed_from_outside_is_run_again() {
    let sim = sim_with("shadow", CEILING);
    let (mut engine, _, _events) = start_gate(&sim, ONE_STEP);
    let (pid, group) = step_process(&sim, "unit");
    script_kill(&sim, &group, OUTSIDE_KILL, 8 * MIB);
    kill_command(&sim, pid);
    for _ in 0..3 {
        sim.tick(&mut engine, 100);
    }
    assert_eq!(sim.spawner.spawns().len(), 2);
}

#[test]
fn a_step_stopped_at_the_ceiling_is_still_explained_after_a_restart() {
    let sim = sim_with("shadow", CEILING);
    let (mut engine, id, _events) = start_gate(
        &sim,
        "version = 1\n[steps.unit]\nrun = 'unit'\n[steps.other]\nrun = 'other'\n[gates]\n\
         default = ['unit', 'other']\n",
    );
    let (pid, group) = step_process(&sim, "unit");
    let (other, _) = step_process(&sim, "other");
    script_kill(&sim, &group, OWN_LIMIT_KILL, 64 * MIB);
    kill_command(&sim, pid);
    sim.tick(&mut engine, 100);
    drop(engine);
    let mut engine = sim.open();
    let events = engine.attach(id, None).unwrap();
    sim.finish(other, 0);
    sim.tick(&mut engine, 100);
    let result = gate_result(&events);
    let interrupted: Vec<_> = result
        .resource_interruptions
        .iter()
        .map(|item| (item.kind.as_str(), item.detail.as_str()))
        .collect();
    assert_eq!(interrupted, [("memory_cap", STEP_STOPPED_AT_CEILING)]);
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
    let sim = sim_with("shadow", CEILING);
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

#[test]
fn a_job_blocked_by_its_requests_own_cpu_limit_holds_nothing() {
    let sim = sim_with(
        "shadow",
        "[cpu]\nwindow = '1ms'\nstart_charge = '0s'\nheadroom_threads = 0\n\
         [queue]\nbackfill_age_limit = '600s'",
    );
    sim.declaration(
        "version = 1\n[steps.foura]\nrun = 'foura'\nthreads = 4\n[steps.fourb]\nrun = 'fourb'\n\
         threads = 4\n[steps.inner]\nrun = 'inner'\n[gates]\npair = ['foura', 'fourb']\n\
         inner = ['inner']\n",
    );
    let mut engine = sim.open();
    let submit = |engine: &mut Engine, name: &str, options: &RequestOptions| {
        let mut request = sim.gate(Guard::Off);
        let Request::SubmitGate { gate, .. } = &mut request else {
            unreachable!();
        };
        *gate = name.into();
        engine.submit_gate_with(request, options).unwrap();
    };
    let limited = RequestOptions {
        limits: Some(AskedLimits {
            cpu: Some(Amount::Exact(4.0)),
            memory: None,
        }),
        ..RequestOptions::default()
    };
    submit(&mut engine, "pair", &limited);
    sim.tick(&mut engine, 2);
    assert_eq!(sim.spawner.spawns().len(), 1);
    // Four threads of the gate and two of outside work.
    sim.host.set_snapshot(Sim::snapshot(6, 16 * GIB));
    for _ in 0..11 {
        sim.tick(&mut engine, 60_000);
    }
    assert_eq!(sim.spawner.spawns().len(), 1);
    submit(&mut engine, "inner", &RequestOptions::default());
    for _ in 0..60 {
        sim.tick(&mut engine, 60_000);
    }
    assert_eq!(sim.spawner.spawns().len(), 2, "{:?}", engine.queue());
    assert_eq!(engine.queue()[0].reason, "gate_limit");
}
