mod sim_support;

use std::fs;
use std::sync::Arc;
use std::sync::mpsc::Receiver;

use airspace_engine::Engine;
use airspace_host::ExitRecord;
use airspace_model::RequestId;
use airspace_proto::{GateResult, Guard, GuardSkip, Message, Outcome, Response};
use sim_support::{KeptInputs, Sim};

const ONE_UNIT: &str = "version = 1\n[steps.unit]\nrun = 'test {units}'\nunits = ['*.case']\n\
     shards = 1\n[gates]\ndefault = ['unit']\n";
const NOTHING_BESIDE: &str = "passed alone, but nothing else ran beside it; not proposed";

/// A gate with one unit in one shard, in the mode that can turn its failure green.
struct World {
    sim: Sim,
    inputs: Arc<KeptInputs>,
}

impl World {
    fn new() -> Self {
        let sim = Sim::new("", None);
        sim.declaration(ONE_UNIT);
        fs::write(sim.repo.join("one.case"), "").unwrap();
        Self {
            sim,
            inputs: Arc::default(),
        }
    }

    fn open(&self) -> Engine {
        self.sim.open_keeping(&self.inputs)
    }

    /// Follows the gate from a new daemon, past the time in which it starts nothing beside the jobs
    /// it found.
    fn restart(&self, engine: Engine) -> (Engine, Receiver<Message>) {
        drop(engine);
        let mut engine = self.open();
        let events = engine.attach(gate_id(&self.sim), None).unwrap();
        self.sim.tick(&mut engine, 31_000);
        (engine, events)
    }

    /// Starts the shard, and returns its events and process.
    fn start(&self, engine: &mut Engine) -> (Receiver<Message>, u32) {
        let id = engine.submit_gate(self.sim.gate(Guard::Write)).unwrap();
        let events = engine.attach(id, None).unwrap();
        self.sim.tick(engine, 1);
        (events, self.newest())
    }

    fn newest(&self) -> u32 {
        let spawn = self.sim.spawner.spawns().pop().unwrap();
        assert_eq!(spawn.command, "test 'one.case'");
        spawn.pid
    }

    fn end(&self, engine: &mut Engine, pid: u32, code: i32) {
        self.sim.finish(pid, code);
        self.sim.tick(engine, 1);
    }

    /// Lets the shard's unit pass alone after the shard failed as `failed`.
    fn pass_alone(&self, engine: &mut Engine, failed: u32) {
        let alone = self.newest();
        assert_ne!(alone, failed, "the unit runs again");
        self.end(engine, alone, 0);
    }
}

fn result(events: &Receiver<Message>) -> GateResult {
    events
        .try_iter()
        .find_map(|message| match message {
            Message::Response(Response::GateFinished { result, .. }) => Some(*result),
            _ => None,
        })
        .expect("the gate has finished")
}

fn assert_proposed(result: &GateResult, context: &str) {
    let units: Vec<_> = result
        .serial_proposals
        .iter()
        .map(|item| item.unit.as_str())
        .collect();
    assert_eq!(units, ["one.case"], "{context}");
    assert_eq!(result.steps[0].guard_skips, [], "{context}");
    assert_eq!(result.outcome, Outcome::Passed, "{context}");
}

fn assert_not_proposed(result: &GateResult, context: &str) {
    assert_eq!(result.serial_proposals, [], "{context}");
    let skip = GuardSkip {
        shard: 1,
        units: 1,
        reason: NOTHING_BESIDE.into(),
    };
    assert_eq!(result.steps[0].guard_skips, [skip], "{context}");
    assert!(result.steps[0].guard[0].passed_alone, "{context}");
    assert_eq!(result.outcome, Outcome::Failed, "{context}");
}

#[test]
fn a_unit_that_failed_with_nothing_beside_it_is_not_proposed() {
    let world = World::new();
    let mut engine = world.open();
    let (events, shard) = world.start(&mut engine);
    world.end(&mut engine, shard, 1);
    world.pass_alone(&mut engine, shard);
    assert_not_proposed(&result(&events), "nothing else ever ran");
}

#[test]
fn work_of_another_request_counts_whichever_of_the_two_started_first() {
    for run_first in [true, false] {
        let world = World::new();
        let mut engine = world.open();
        if run_first {
            world.sim.start_beside(&mut engine);
        }
        let (events, shard) = world.start(&mut engine);
        if !run_first {
            world.sim.start_beside(&mut engine);
        }
        world.end(&mut engine, shard, 1);
        world.pass_alone(&mut engine, shard);
        assert_proposed(&result(&events), &format!("the run first: {run_first}"));
    }
}

#[test]
fn work_that_ended_before_or_started_after_the_failure_does_not_count() {
    let world = World::new();
    let mut engine = world.open();
    let run = world.sim.start_beside(&mut engine);
    world.end(&mut engine, run, 0);
    let (events, shard) = world.start(&mut engine);
    world.end(&mut engine, shard, 1);
    world.sim.start_beside(&mut engine);
    let alone = world.sim.spawner.running()[0];
    world.end(&mut engine, alone, 0);
    assert_not_proposed(&result(&events), "never at the same moment");
}

#[test]
fn a_restart_between_the_failure_and_the_run_alone_forgets_the_overlap() {
    let world = World::new();
    let mut engine = world.open();
    let run = world.sim.start_beside(&mut engine);
    let (_, shard) = world.start(&mut engine);
    world.end(&mut engine, run, 0);
    world.sim.finish(shard, 1);
    world.sim.tick(&mut engine, 1);
    let alone = world.newest();
    assert_ne!(alone, shard);

    let (mut engine, events) = world.restart(engine);

    world.end(&mut engine, alone, 0);
    assert_not_proposed(&result(&events), "the overlap was before the restart");
}

/// The daemon that sees the failure did not see the overlap, unless something starts under it.
#[test]
fn a_restart_during_the_failing_run_leaves_only_what_starts_after_it() {
    for starts_after in [false, true] {
        let world = World::new();
        let mut engine = world.open();
        world.sim.start_beside(&mut engine);
        let (_, shard) = world.start(&mut engine);

        let (mut engine, events) = world.restart(engine);
        if starts_after {
            world.sim.start_beside(&mut engine);
        }
        world.end(&mut engine, shard, 1);
        world.pass_alone(&mut engine, shard);

        let context = format!("something starts after the restart: {starts_after}");
        if starts_after {
            assert_proposed(&result(&events), &context);
        } else {
            assert_not_proposed(&result(&events), &context);
        }
    }
}

fn refuse_launch(world: &World, pid: u32) {
    assert!(world.sim.spawner.finish(
        pid,
        ExitRecord {
            exit_code: Some(125),
            signal: None,
            ended_at: sim_support::EPOCH.parse().unwrap(),
            max_rss_kib: 0,
            launch_error: None,
            not_launched: true,
            output_lost: false,
        }
    ));
    world.sim.host.set_start_token(pid, None);
}

#[test]
fn a_neighbour_whose_command_never_ran_is_no_overlap() {
    for real_neighbour in [false, true] {
        let world = World::new();
        let mut engine = world.open();
        if real_neighbour {
            world.sim.start_beside(&mut engine);
        }
        let (events, shard) = world.start(&mut engine);
        let refused = world.sim.start_beside(&mut engine);
        refuse_launch(&world, refused);
        world.sim.tick(&mut engine, 1);
        world.end(&mut engine, shard, 1);
        world.pass_alone(&mut engine, shard);

        let context = format!("another job did run beside it: {real_neighbour}");
        if real_neighbour {
            assert_proposed(&result(&events), &context);
        } else {
            assert_not_proposed(&result(&events), &context);
        }
    }
}

/// The launch beside the run never got to the command, so the attempt that failed ran by itself.
#[test]
fn a_launch_that_did_not_happen_leaves_no_overlap() {
    let world = World::new();
    let mut engine = world.open();
    let run = world.sim.start_beside(&mut engine);
    let (events, refused) = world.start(&mut engine);
    world.sim.finish(run, 0);
    refuse_launch(&world, refused);
    world.sim.tick(&mut engine, 1);
    world.sim.tick(&mut engine, 1000);
    let shard = world.newest();
    assert_ne!(shard, refused, "it is launched again");
    world.end(&mut engine, shard, 1);
    world.pass_alone(&mut engine, shard);
    assert_not_proposed(&result(&events), "the launch was refused");
}

fn gate_id(sim: &Sim) -> RequestId {
    let rows = sim.rows("ledger.jsonl").into_iter();
    rows.map(|row| row["rec"].clone())
        .filter(|record| record["type"] == "request_submitted")
        .filter_map(|record| record["id"].as_str().map(str::to_owned))
        .find(|id| id.starts_with("g-"))
        .map(RequestId)
        .unwrap()
}
