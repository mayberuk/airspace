mod sim_support;

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::Receiver;

use airspace_engine::Engine;
use airspace_host::ExitRecord;
use airspace_model::{PressureLine, RequestId};
use airspace_proto::{
    GateResult, Guard, GuardSkip, Message, Outcome, Request, Response, ShardState,
};
use sim_support::{GIB, KeptInputs, Sim, control};

const FOUR_UNITS: &str = "version = 1\n[steps.unit]\nrun = 'test {units}'\nunits = ['*.case']\n\
     shards = 1\n[gates]\ndefault = ['unit']\n";
const WHOLE: &str = "test 'a.case' 'b.case' 'c.case' 'd.case'";
const FIRST_HALF: &str = "test 'a.case' 'b.case'";
const SECOND_HALF: &str = "test 'c.case' 'd.case'";
const C: &str = "test 'c.case'";
const D: &str = "test 'd.case'";
const GATE: &str = "g-0001";

/// The units, outcome and exit code of each run of one step.
type Runs = Vec<(String, Outcome, Option<i32>)>;

/// What a gate decided, without the times that a restart changes.
#[derive(Debug, PartialEq)]
struct Decided {
    outcome: Outcome,
    exit_code: i32,
    /// The units, outcome and exit code of each run of the first step.
    runs: Vec<(String, Outcome, Option<i32>)>,
    /// Each unit that ran alone, and whether it passed.
    alone: Vec<(String, bool)>,
    skips: Vec<GuardSkip>,
    proposed: Vec<String>,
}

impl Decided {
    fn from(result: &GateResult) -> Self {
        let step = &result.steps[0];
        let runs = step.shards.iter();
        let alone = step.guard.iter();
        let proposed = result.serial_proposals.iter();
        Self {
            outcome: result.outcome,
            exit_code: result.exit_code,
            runs: runs
                .map(|run| (run.units.join(" "), run.outcome, run.exit_code))
                .collect(),
            alone: alone
                .map(|unit| (unit.unit.clone(), unit.passed_alone))
                .collect(),
            skips: step.guard_skips.clone(),
            proposed: proposed.map(|item| item.unit.clone()).collect(),
        }
    }
}

struct World {
    sim: Sim,
    inputs: Arc<KeptInputs>,
    /// Whether `c.case` passes when nothing runs beside it.
    c_passes_alone: bool,
}

impl World {
    fn new(declaration: &str, c_passes_alone: bool) -> Self {
        Self::on_machine("", declaration, c_passes_alone)
    }

    fn on_machine(machine: &str, declaration: &str, c_passes_alone: bool) -> Self {
        let sim = Sim::new(machine, None);
        sim.declaration(declaration);
        for unit in ["a", "b", "c", "d"] {
            fs::write(sim.repo.join(format!("{unit}.case")), "").unwrap();
        }
        Self {
            sim,
            inputs: Arc::default(),
            c_passes_alone,
        }
    }

    fn submit(&self, guard: Guard) -> (Engine, Receiver<Message>) {
        let mut engine = self.sim.open_keeping(&self.inputs);
        let id = engine.submit_gate(self.sim.gate(guard)).unwrap();
        assert_eq!(id.as_str(), GATE);
        let events = engine.attach(id, None).unwrap();
        self.sim.tick(&mut engine, 1);
        (engine, events)
    }

    /// Ticks past the time in which a new daemon starts nothing beside the jobs it found.
    fn reopen(&self) -> (Engine, Receiver<Message>) {
        let mut engine = self.sim.open_keeping(&self.inputs);
        let events = engine.attach(RequestId(GATE.into()), None).unwrap();
        self.sim.tick(&mut engine, 31_000);
        (engine, events)
    }

    /// Ends the process that has run longest: any that holds `c.case` fails.
    fn end_oldest(&self) -> bool {
        let running = self.sim.spawner.running();
        let Some(pid) = running.iter().min().copied() else {
            return false;
        };
        let commands = self.commands();
        let command = &commands[usize::try_from(pid - 1000).unwrap()];
        let again = commands.iter().filter(|other| *other == C).count() == 2;
        let passes = !command.contains("c.case") || (command == C && again && self.c_passes_alone);
        self.sim.finish(pid, i32::from(!passes));
        true
    }

    fn run_out(&self, engine: &mut Engine, events: &Receiver<Message>) -> Decided {
        while self.end_oldest() {
            self.sim.tick(engine, 1);
        }
        decided(events)
    }

    fn commands(&self) -> Vec<String> {
        let spawns = self.sim.spawner.spawns().into_iter();
        spawns.map(|spawn| spawn.command).collect()
    }

    fn plan_path(&self) -> PathBuf {
        self.sim.state.join("runs").join(GATE).join("plan.json")
    }

    fn plan(&self) -> serde_json::Value {
        serde_json::from_slice(&fs::read(self.plan_path()).unwrap()).unwrap()
    }
}

fn finished_result(events: &Receiver<Message>) -> GateResult {
    events
        .try_iter()
        .find_map(|message| match message {
            Message::Response(Response::GateFinished { result, .. }) => Some(*result),
            _ => None,
        })
        .expect("the gate has finished")
}

fn decided(events: &Receiver<Message>) -> Decided {
    Decided::from(&finished_result(events))
}

/// The id, outcome and runs of every step, without the times that a restart changes.
fn every_step(result: &GateResult) -> Vec<(String, Outcome, Runs)> {
    let steps = result.steps.iter();
    steps
        .map(|step| {
            let runs = step.shards.iter();
            let runs = runs.map(|run| (run.units.join(" "), run.outcome, run.exit_code));
            (step.step.clone(), step.outcome, runs.collect())
        })
        .collect()
}

fn run(units: &str, code: i32) -> (String, Outcome, Option<i32>) {
    let outcome = if code == 0 {
        Outcome::Passed
    } else {
        Outcome::Failed
    };
    (units.into(), outcome, Some(code))
}

/// What the split of the four units comes to, where the last run is of `c.case` alone.
fn split(c_alone: i32) -> Decided {
    Decided {
        outcome: Outcome::Failed,
        exit_code: 1,
        runs: vec![
            run("a.case b.case c.case d.case", 1),
            run("a.case b.case", 0),
            run("c.case d.case", 1),
            run("c.case", 1),
            run("d.case", 0),
            run("c.case", c_alone),
        ],
        alone: vec![("c.case".into(), c_alone == 0)],
        skips: vec![],
        proposed: vec![],
    }
}

fn keys(value: &serde_json::Value) -> BTreeSet<&str> {
    let object = value.as_object().unwrap();
    object.keys().map(String::as_str).collect()
}

#[test]
fn a_restart_at_any_step_of_a_split_goes_on_with_the_same_parts_to_the_same_result() {
    let steps = 6;
    for while_down in [false, true] {
        for restart in 0..steps {
            let context = format!("step {restart}, ended while down: {while_down}");
            let world = World::new(FOUR_UNITS, false);
            let (mut engine, _) = world.submit(Guard::Write);
            for _ in 0..restart {
                assert!(world.end_oldest(), "{context}");
                world.sim.tick(&mut engine, 1);
            }
            drop(engine);
            if while_down {
                assert!(world.end_oldest(), "{context}");
            }
            let (mut engine, events) = world.reopen();
            assert_eq!(world.run_out(&mut engine, &events), split(1), "{context}");
            assert_eq!(
                world.commands(),
                [WHOLE, FIRST_HALF, SECOND_HALF, C, D, C],
                "{context}"
            );
        }
    }
}

/// Four re-runs cover both halves and both quarters, so none is left to run `c.case` alone. The
/// machine has the default budget again when the gate is taken up.
#[test]
fn a_restart_keeps_the_budget_the_gate_was_submitted_with() {
    let out_of_budget = || Decided {
        runs: split(1).runs[..5].to_vec(),
        alone: vec![],
        skips: vec![GuardSkip {
            shard: 1,
            units: 1,
            reason: "guard budget of 4 re-runs used up; 1 units not checked".into(),
        }],
        ..split(1)
    };
    for restart in 0..5 {
        let world = World::on_machine("[gate]\nguard_max_units = 4\n", FOUR_UNITS, false);
        let (mut engine, _) = world.submit(Guard::Write);
        for _ in 0..restart {
            assert!(world.end_oldest());
            world.sim.tick(&mut engine, 1);
        }
        drop(engine);
        fs::write(&world.sim.config, "").unwrap();
        let (mut engine, events) = world.reopen();
        assert_eq!(
            world.run_out(&mut engine, &events),
            out_of_budget(),
            "step {restart}"
        );
        assert_eq!(
            world.commands(),
            [WHOLE, FIRST_HALF, SECOND_HALF, C, D],
            "step {restart}"
        );
    }
}

#[test]
fn a_shard_ended_by_a_signal_is_not_run_again() {
    let world = World::new(FOUR_UNITS, false);
    let (mut engine, events) = world.submit(Guard::Write);
    let pid = world.sim.spawner.running()[0];
    assert!(world.sim.spawner.finish(
        pid,
        ExitRecord {
            exit_code: None,
            signal: Some(9),
            ended_at: sim_support::EPOCH.parse().unwrap(),
            max_rss_kib: 128,
            launch_error: None,
            not_launched: false,
            output_lost: false,
        }
    ));
    world.sim.host.set_start_token(pid, None);
    world.sim.tick(&mut engine, 1);

    let decided = decided(&events);
    let skip = GuardSkip {
        shard: 1,
        units: 4,
        reason: "not re-run: the shard was stopped by signal or could not start (exit 137)".into(),
    };
    assert_eq!(decided.skips, [skip]);
    assert_eq!(decided.outcome, Outcome::Failed);
    assert_eq!(world.commands(), [WHOLE]);
}

/// `c.case` and `d.case` start together as the fourth and fifth process, once the second half has
/// ended. A daemon that did not start them cannot tell that they overlapped.
#[test]
fn a_restart_costs_the_proposal_only_once_the_overlapping_run_has_started() {
    for guard in [Guard::Write, Guard::Report] {
        for (restart, proposed) in [
            (0, true),
            (1, true),
            (2, true),
            (3, false),
            (4, false),
            (5, false),
        ] {
            let world = World::new(FOUR_UNITS, true);
            let (mut engine, _) = world.submit(guard);
            for _ in 0..restart {
                assert!(world.end_oldest());
                world.sim.tick(&mut engine, 1);
            }
            drop(engine);
            let (mut engine, events) = world.reopen();
            let expected = if !proposed {
                Decided {
                    skips: vec![GuardSkip {
                        shard: 1,
                        units: 1,
                        reason: "passed alone, but nothing else ran beside it; not proposed".into(),
                    }],
                    ..split(0)
                }
            } else if guard == Guard::Write {
                Decided {
                    outcome: Outcome::Passed,
                    exit_code: 0,
                    proposed: vec!["c.case".into()],
                    ..split(0)
                }
            } else {
                Decided {
                    proposed: vec!["c.case".into()],
                    ..split(0)
                }
            };
            assert_eq!(
                world.run_out(&mut engine, &events),
                expected,
                "{guard:?}, step {restart}"
            );
        }
    }
}

/// A daemon can die after any row, and between the row that ends a job and the write to
/// `plan.json` that follows. That file is on disk before the row of the first job.
#[test]
fn a_ledger_that_ends_after_any_row_of_a_split_leads_to_the_same_result() {
    let finished = || {
        let world = World::new(FOUR_UNITS, false);
        let (mut engine, events) = world.submit(Guard::Write);
        let open_plan = fs::read(world.plan_path()).unwrap();
        assert_eq!(world.run_out(&mut engine, &events), split(1));
        (world, open_plan)
    };
    let (world, _) = finished();
    let rows = world.sim.rows("ledger.jsonl");
    let of_kind = |kind: &str| -> Vec<_> {
        let rows = rows.iter().enumerate();
        rows.filter(|(_, row)| row["rec"]["type"] == kind)
            .map(|(index, _)| index)
            .collect()
    };
    let queued = of_kind("job_queued");
    assert_eq!(queued.len(), 6);
    assert_eq!(of_kind("request_finished"), [rows.len() - 1]);

    for kept in queued[0] + 1..rows.len() {
        for open in [false, true] {
            if open && kept > queued[1] {
                continue;
            }
            let (world, open_plan) = finished();
            let ledger = world.sim.state.join("ledger.jsonl");
            let text = fs::read_to_string(&ledger).unwrap();
            let lines: Vec<_> = text.split_inclusive('\n').take(kept).collect();
            fs::write(&ledger, lines.concat()).unwrap();
            if open {
                fs::write(world.plan_path(), open_plan).unwrap();
            }
            let (mut engine, events) = world.reopen();
            assert_eq!(
                world.run_out(&mut engine, &events),
                split(1),
                "{kept} rows, the plan as first stored: {open}"
            );
            let rows = world.sim.rows("ledger.jsonl").into_iter();
            let queued = rows.filter(|row| row["rec"]["type"] == "job_queued");
            assert_eq!(queued.count(), 6, "{kept} rows");
        }
    }
}

const PLAN: [&str; 7] = [
    "lint",
    "lint_complete",
    "lint_failed",
    "max_requeues",
    "plan",
    "prove",
    "resources",
];

/// The release before parts existed needs `guard_max_units`, and checks that a plan is whole before
/// it replays the ledger only when there is a `declaration`. It warns about this one and
/// starts, where a missing key found during the replay would stop it.
#[test]
fn the_first_split_leaves_a_plan_that_an_older_version_finds_unreadable() {
    let world = World::new(FOUR_UNITS, false);
    let (mut engine, events) = world.submit(Guard::Report);

    let before = world.plan();
    assert_eq!(keys(&before), BTreeSet::from(PLAN));
    assert_eq!(
        keys(&before["plan"]),
        BTreeSet::from([
            "gate",
            "guard",
            "guard_max_units",
            "guard_reruns",
            "seed",
            "steps"
        ])
    );
    assert_eq!(before["plan"]["guard_max_units"], 32);
    assert_eq!(before["plan"]["guard_reruns"], 32);

    assert!(world.end_oldest());
    world.sim.tick(&mut engine, 1);
    let after = world.plan();
    assert_eq!(world.commands(), [WHOLE, FIRST_HALF, SECOND_HALF]);
    let mut closed = BTreeSet::from(PLAN);
    closed.insert("declaration");
    assert_eq!(keys(&after), closed);
    assert!(after["declaration"].is_string());
    assert_eq!(
        keys(&after["plan"]),
        BTreeSet::from(["gate", "guard", "guard_reruns", "seed", "steps"])
    );
    assert_eq!(after["plan"]["guard_reruns"], 32);
    assert_eq!(after["plan"]["steps"], before["plan"]["steps"]);

    world.run_out(&mut engine, &events);
    drop(engine);
    let stored = fs::read(world.plan_path()).unwrap();
    drop(world.reopen());
    assert_eq!(fs::read(world.plan_path()).unwrap(), stored);
}

/// The machine has room for one part only, so the other is still queued.
#[test]
fn the_parts_of_a_split_show_as_guard_work_whether_queued_or_running() {
    let world = World::new(FOUR_UNITS, false);
    world.sim.host.set_snapshot(Sim::snapshot(6, 16 * GIB));
    let (mut engine, events) = world.submit(Guard::Report);
    assert!(world.end_oldest());
    world.sim.tick(&mut engine, 1);
    assert_eq!(world.commands(), [WHOLE, FIRST_HALF]);

    let request = Request::GateDetail { id: GATE.into() };
    let Response::GateDetail(detail) = control(&mut engine, request) else {
        panic!("gate detail");
    };
    assert_eq!(detail.guard, Some(Guard::Report));
    let shards = detail.shards.into_iter();
    let shown: Vec<_> = shards
        .map(|shard| (shard.units.join(" "), shard.guard, shard.state))
        .collect();
    assert_eq!(
        shown,
        [
            (
                "a.case b.case c.case d.case".into(),
                false,
                ShardState::Failed
            ),
            ("a.case b.case".into(), true, ShardState::Running),
            ("c.case d.case".into(), true, ShardState::Guard),
        ]
    );
    let board: Vec<_> = engine.status().gates[0].steps[0]
        .shards
        .iter()
        .map(|shard| shard.state)
        .collect();
    assert_eq!(
        board,
        [ShardState::Failed, ShardState::Running, ShardState::Guard]
    );
    let told = events.try_iter().filter(|message| {
        matches!(
            message,
            Message::Response(Response::Shard {
                state: ShardState::Guard,
                ..
            })
        )
    });
    assert_eq!(told.count(), 2, "each part is announced as guard work");
}

#[test]
fn a_gate_the_guard_had_no_part_in_stays_readable_to_an_older_version() {
    for (guard, passes) in [(Guard::Write, true), (Guard::Off, false)] {
        let world = World::new(
            "version = 1\n[steps.unit]\nrun = 'test {units}'\nunits = ['*.case']\nshards = 1\n\
             [steps.other]\nrun = 'other'\n[gates]\ndefault = ['unit', 'other']\n",
            false,
        );
        let (mut engine, events) = world.submit(guard);
        let stored = fs::read(world.plan_path()).unwrap();
        let commands = world.commands();
        for pid in world.sim.spawner.running() {
            let unit = commands[usize::try_from(pid - 1000).unwrap()] == WHOLE;
            world.sim.finish(pid, i32::from(unit && !passes));
        }
        world.sim.tick(&mut engine, 1);
        let outcome = decided(&events).outcome;
        assert_eq!(outcome == Outcome::Passed, passes, "{guard:?}");
        assert_eq!(fs::read(world.plan_path()).unwrap(), stored, "{guard:?}");
        assert_eq!(world.commands().len(), 2, "{guard:?}");
    }
}

/// An older version would have run the units of the failed shard alone here, ahead of `after`.
#[test]
fn a_timeout_is_still_a_timeout_after_a_restart_and_closes_the_plan_before_the_next_job() {
    let world = World::new(
        "version = 1\n[steps.unit]\nrun = 'test {units}'\nunits = ['*.case']\nshards = 1\n\
         timeout = '1m'\n[steps.first]\nrun = 'first'\n[steps.after]\nneeds = ['first']\n\
         run = 'after'\n[gates]\ndefault = ['unit', 'after']\n",
        false,
    );
    let (mut engine, _) = world.submit(Guard::Write);
    let pid_of = |command: &str| {
        let spawns = world.sim.spawner.spawns();
        let spawn = spawns.iter().rfind(|spawn| spawn.command == command);
        spawn.unwrap().pid
    };
    for _ in 0..12 {
        world.sim.tick(&mut engine, 5_000);
    }
    world.sim.tick(&mut engine, 1_000);
    world.sim.finish(pid_of(WHOLE), 143);
    world.sim.tick(&mut engine, 1);
    assert!(world.plan().get("declaration").is_none());
    world.sim.finish(pid_of("first"), 0);
    world.sim.tick(&mut engine, 1);
    assert_eq!(world.plan()["plan"].get("guard_max_units"), None);
    let after = pid_of("after");
    drop(engine);

    let (mut engine, events) = world.reopen();
    world.sim.finish(after, 0);
    world.sim.tick(&mut engine, 1);
    let result = decided(&events);
    let timed_out = GuardSkip {
        shard: 1,
        units: 4,
        reason: "not re-run: the shard timed out".into(),
    };
    assert_eq!(result.skips, [timed_out]);
    assert_eq!(result.outcome, Outcome::Failed);
    let mut commands = world.commands();
    commands.sort();
    assert_eq!(commands, ["after", "first", WHOLE]);
}

/// `after` is queued only because the proposal excused `unit`, so a daemon that works the gate out
/// again without it expects no `after` job and cannot place the recorded one.
#[test]
fn a_step_behind_an_excused_one_is_still_there_after_a_restart() {
    const NEEDS_UNIT: &str = "version = 1\n[steps.unit]\nrun = 'test {units}'\n\
         units = ['c.case']\nshards = 1\n[steps.after]\nneeds = ['unit']\nrun = 'after'\n\
         [gates]\ndefault = ['unit', 'after']\n";
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum After {
        Queued,
        Running,
        Finished,
    }
    for guard in [Guard::Write, Guard::Report] {
        for stopped_at in [After::Queued, After::Running, After::Finished] {
            let context = format!("{guard:?}, `after` {stopped_at:?}");
            let world = World::new(NEEDS_UNIT, true);
            let (mut engine, _) = world.submit(guard);
            let shard = world.sim.spawner.running()[0];
            world.sim.start_beside(&mut engine);
            world.sim.finish(shard, 1);
            world.sim.tick(&mut engine, 1);
            let spawned = |command: &str| {
                let spawns = world.sim.spawner.spawns();
                let spawn = spawns.iter().rfind(|spawn| spawn.command == command);
                spawn.map(|spawn| spawn.pid)
            };
            let alone = spawned(C).unwrap();
            assert_ne!(alone, shard, "{context}");
            if stopped_at == After::Queued {
                let hold = Request::HoldStarts {
                    for_ms: None,
                    until: None,
                };
                control(&mut engine, hold);
            }
            world.sim.finish(alone, 0);
            world.sim.tick(&mut engine, 1);
            let started = spawned("after").is_some();
            assert_eq!(started, stopped_at != After::Queued, "{context}");
            if stopped_at == After::Finished {
                world.sim.finish(spawned("after").unwrap(), 0);
                world.sim.tick(&mut engine, 1);
            }
            drop(engine);

            let (mut engine, events) = world.reopen();
            if stopped_at == After::Queued {
                control(&mut engine, Request::ReleaseStarts {});
                world.sim.tick(&mut engine, 1);
            }
            if stopped_at != After::Finished {
                world.sim.finish(spawned("after").unwrap(), 0);
                world.sim.tick(&mut engine, 1);
            }
            let result = finished_result(&events);
            assert_eq!(result.outcome, Outcome::Passed, "{context}");
            let proposals = result.serial_proposals.iter();
            let proposed: Vec<_> = proposals.map(|item| item.unit.as_str()).collect();
            assert_eq!(proposed, ["c.case"], "{context}");
            let unit = vec![run("c.case", 1), run("c.case", 0)];
            assert_eq!(
                every_step(&result),
                [
                    ("unit".into(), Outcome::Passed, unit),
                    ("after".into(), Outcome::Passed, vec![run("", 0)]),
                ],
                "{context}"
            );
        }
    }
}

/// A plan with no `guard_reruns` is one that the release before parts existed has stored. That one
/// ran each unit of a failed shard alone, and proposed every unit that then passed.
#[test]
fn a_gate_begun_by_an_older_version_goes_on_by_its_rule() {
    let world = World::new(FOUR_UNITS, true);
    let (engine, _) = world.submit(Guard::Write);
    drop(engine);
    let mut plan = world.plan();
    let fields = plan["plan"].as_object_mut().unwrap();
    fields.remove("guard_reruns").unwrap();
    let stored = serde_json::to_vec(&plan).unwrap();
    fs::write(world.plan_path(), &stored).unwrap();

    for ended in 1..=5 {
        let (mut engine, events) = world.reopen();
        let running = world.sim.spawner.running();
        assert_eq!(running.len(), 1, "one unit at a time");
        world.sim.finish(running[0], i32::from(ended == 1));
        world.sim.tick(&mut engine, 1);
        if ended == 5 {
            let units = ["a.case", "b.case", "c.case", "d.case"];
            let mut runs = vec![run(&units.join(" "), 1)];
            runs.extend(units.map(|unit| run(unit, 0)));
            let expected = Decided {
                outcome: Outcome::Passed,
                exit_code: 0,
                runs,
                alone: units.map(|unit| (unit.into(), true)).into(),
                skips: vec![],
                proposed: units.map(Into::into).into(),
            };
            assert_eq!(decided(&events), expected);
        }
    }
    let commands = [WHOLE, "test 'a.case'", "test 'b.case'", C, D];
    assert_eq!(world.commands(), commands);
    assert_eq!(fs::read(world.plan_path()).unwrap(), stored);
}

/// The files that commit 020d5f7 left behind for a gate whose guard turned a failure green.
const OLD_LEDGER: &str = r#"{"rec":{"pid":1,"ts":"2026-12-11T00:00:00Z","type":"daemon_started"},"v":1}
{"rec":{"id":"g-0001","request":{"base":null,"client":null,"deadline_ms":null,"env":{},"fail_fast":false,"fallback_argv":null,"gate":"default","guard":"report","label":null,"repo":"REPO","steps":[],"type":"submit_gate"},"ts":"2026-12-11T00:00:00Z","type":"request_submitted"},"v":1}
{"rec":{"job":{"argv":[],"client":null,"cwd":"REPO/.","env":{},"gate":"default","id":"j-0002","kind":"shard","label":null,"mem_bytes":null,"preemptible":false,"repo":"REPO","repo_name":"repo","request":"g-0001","rerunnable":false,"seed":16582234528351240428,"shard":1,"step":"unit","threads":{"max":1,"min":1}},"ts":"2026-12-11T00:00:00Z","type":"job_queued"},"v":1}
{"rec":{"job":"j-0002","leaf":null,"pid":1000,"start_token":{"boot_id":"fake-boot","starttime":1000},"ts":"2026-12-11T00:00:00.001Z","type":"job_started"},"v":1}
{"rec":{"duration_ms":0,"exit_code":1,"job":"j-0002","outcome":"failed","peak_bytes":131072,"ts":"2026-12-11T00:00:00.001Z","type":"job_finished"},"v":1}
{"rec":{"job":{"argv":[],"client":null,"cwd":"REPO/.","env":{},"gate":"default","id":"j-0003","kind":"shard","label":null,"mem_bytes":null,"preemptible":false,"repo":"REPO","repo_name":"repo","request":"g-0001","rerunnable":false,"seed":16582234528351240428,"shard":1,"step":"unit","threads":{"max":1,"min":1}},"ts":"2026-12-11T00:00:00.002Z","type":"job_queued"},"v":1}
{"rec":{"job":"j-0003","leaf":null,"pid":1001,"start_token":{"boot_id":"fake-boot","starttime":1001},"ts":"2026-12-11T00:00:00.002Z","type":"job_started"},"v":1}
{"rec":{"duration_ms":0,"exit_code":0,"job":"j-0003","outcome":"passed","peak_bytes":131072,"ts":"2026-12-11T00:00:00.002Z","type":"job_finished"},"v":1}
{"rec":{"job":{"argv":[],"client":null,"cwd":"REPO/.","env":{},"gate":"default","id":"j-0004","kind":"shard","label":null,"mem_bytes":null,"preemptible":false,"repo":"REPO","repo_name":"repo","request":"g-0001","rerunnable":false,"seed":16582234528351240428,"shard":1,"step":"unit","threads":{"max":1,"min":1}},"ts":"2026-12-11T00:00:00.003Z","type":"job_queued"},"v":1}
{"rec":{"job":"j-0004","leaf":null,"pid":1002,"start_token":{"boot_id":"fake-boot","starttime":1002},"ts":"2026-12-11T00:00:00.003Z","type":"job_started"},"v":1}
{"rec":{"duration_ms":0,"exit_code":0,"job":"j-0004","outcome":"passed","peak_bytes":131072,"ts":"2026-12-11T00:00:00.003Z","type":"job_finished"},"v":1}
{"rec":{"job":{"argv":[],"client":null,"cwd":"REPO/.","env":{},"gate":"default","id":"j-0005","kind":"shard","label":null,"mem_bytes":null,"preemptible":false,"repo":"REPO","repo_name":"repo","request":"g-0001","rerunnable":false,"seed":16582234528351240428,"shard":1,"step":"after","threads":{"max":1,"min":1}},"ts":"2026-12-11T00:00:00.004Z","type":"job_queued"},"v":1}
{"rec":{"job":"j-0005","leaf":null,"pid":1003,"start_token":{"boot_id":"fake-boot","starttime":1003},"ts":"2026-12-11T00:00:00.004Z","type":"job_started"},"v":1}
{"rec":{"duration_ms":0,"exit_code":0,"job":"j-0005","outcome":"passed","peak_bytes":131072,"ts":"2026-12-11T00:00:00.004Z","type":"job_finished"},"v":1}
{"rec":{"proposal":{"failed_in_parallel":true,"gate":"g-0001","observed_at":"2026-12-11T00:00:00.005Z","passed_alone":true,"step":"unit","unit":"one.case"},"repo":"REPO","ts":"2026-12-11T00:00:00.005Z","type":"proposal_pending"},"v":1}
{"rec":{"proposal":{"failed_in_parallel":true,"gate":"g-0001","observed_at":"2026-12-11T00:00:00.005Z","passed_alone":true,"step":"unit","unit":"two.case"},"repo":"REPO","ts":"2026-12-11T00:00:00.005Z","type":"proposal_pending"},"v":1}
{"rec":{"result":{"exit_code":0,"finished_at":"2026-12-11T00:00:00.005Z","gate":"default","id":"g-0001","lint":[],"outcome":"passed","proto":1,"repo":"REPO","resource_interruptions":[],"serial_proposals":[{"evidence":"gate g-0001: failed in parallel, passed alone","note":"A parallel-only failure may be a real race in product code, not only test interference.","reason":"fails when run beside other shards; passes alone","since":"2026-12-11","step":"unit","unit":"one.case"},{"evidence":"gate g-0001: failed in parallel, passed alone","note":"A parallel-only failure may be a real race in product code, not only test interference.","reason":"fails when run beside other shards; passes alone","since":"2026-12-11","step":"unit","unit":"two.case"}],"serial_written":false,"steps":[{"guard":[{"failed_in_parallel":true,"passed_alone":true,"unit":"one.case"},{"failed_in_parallel":true,"passed_alone":true,"unit":"two.case"}],"needs":[],"outcome":"passed","shards":[{"attempts":1,"duration_ms":0,"exit_code":1,"log":"STATE/runs/g-0001/unit-1.log","of":1,"outcome":"failed","peak_bytes":131072,"serial":false,"shard":1,"threads":1,"units":["one.case","two.case"],"waits":[]},{"attempts":1,"duration_ms":0,"exit_code":0,"log":"STATE/runs/g-0001/j-0003.log","of":1,"outcome":"passed","peak_bytes":131072,"serial":false,"shard":1,"threads":1,"units":["one.case"],"waits":[]},{"attempts":1,"duration_ms":0,"exit_code":0,"log":"STATE/runs/g-0001/j-0004.log","of":1,"outcome":"passed","peak_bytes":131072,"serial":false,"shard":1,"threads":1,"units":["two.case"],"waits":[]}],"step":"unit","wall_ms":2},{"guard":[],"needs":["unit"],"outcome":"passed","shards":[{"attempts":1,"duration_ms":0,"exit_code":0,"log":"STATE/runs/g-0001/after-1.log","of":1,"outcome":"passed","peak_bytes":131072,"serial":false,"shard":1,"threads":1,"units":[],"waits":[]}],"step":"after","wall_ms":0}],"submitted_at":"2026-12-11T00:00:00Z","type":"gate_result","waited_ms":0,"wall_ms":5},"ts":"2026-12-11T00:00:00.005Z","type":"request_finished"},"v":1}
"#;
const OLD_PLAN: &str = r#"{"lint":[],"lint_complete":true,"lint_failed":false,"max_requeues":3,"plan":{"gate":"default","guard":"report","guard_max_units":16,"seed":16582234528351240428,"steps":[{"id":"unit","needs":[],"shards":[{"attempt":0,"dir":".","id":0,"kind":"Parallel","mem_prior":null,"of":1,"ports":"Any","program":{"Shell":"test {units}"},"raise_memory":false,"rerunnable":false,"seed":16582234528351240428,"shard":1,"step":"unit","threads":{"max":1,"min":1},"timeout":{"nanos":0,"secs":1800},"units":["one.case","two.case"],"uses":[]}]},{"id":"after","needs":["unit"],"shards":[{"attempt":0,"dir":".","id":1,"kind":"Parallel","mem_prior":null,"of":1,"ports":"Any","program":{"Shell":"true"},"raise_memory":false,"rerunnable":false,"seed":16582234528351240428,"shard":1,"step":"after","threads":{"max":1,"min":1},"timeout":{"nanos":0,"secs":1800},"units":[],"uses":[]}]}]},"prove":null,"resources":{}}"#;
const OLD_MANIFEST: &str = r#"{"gate":"default","id":"g-0001","repo":"REPO","seed":16582234528351240428,"shards":[{"env":{},"generated_env_only":true,"of":1,"port_blocks":{},"seed":16582234528351240428,"shard":1,"step":"unit","threads":{"max":1,"min":1},"units":["one.case","two.case"]},{"env":{},"generated_env_only":true,"of":1,"port_blocks":{},"seed":16582234528351240428,"shard":1,"step":"after","threads":{"max":1,"min":1},"units":[]}]}"#;

/// With its last row the gate is only read back. Without it the gate is worked out again from the
/// jobs, which must come to what the older version recorded in that row.
#[test]
fn a_gate_stored_by_an_older_version_replays_to_the_result_it_recorded() {
    for dropped in [0, 1, 3] {
        let world = World::new(FOUR_UNITS, false);
        let fill = |text: &str| {
            text.replace("REPO", &world.sim.repo.display().to_string())
                .replace("STATE", &world.sim.state.display().to_string())
        };
        let ledger = fill(OLD_LEDGER);
        let rows: Vec<_> = ledger.split_inclusive('\n').collect();
        let last: serde_json::Value = serde_json::from_str(rows[rows.len() - 1]).unwrap();
        let recorded: GateResult = serde_json::from_value(last["rec"]["result"].clone()).unwrap();
        assert_eq!(recorded.outcome, Outcome::Passed);

        fs::create_dir_all(world.plan_path().parent().unwrap()).unwrap();
        fs::write(world.plan_path(), OLD_PLAN).unwrap();
        let manifest = world.plan_path().with_file_name("manifest.json");
        fs::write(manifest, fill(OLD_MANIFEST)).unwrap();
        let kept = rows[..rows.len() - dropped].concat();
        fs::write(world.sim.state.join("ledger.jsonl"), kept).unwrap();

        let (_engine, events) = world.reopen();
        let replayed = finished_result(&events);
        assert_eq!(
            Decided::from(&replayed),
            Decided::from(&recorded),
            "{dropped} rows dropped"
        );
        assert_eq!(
            every_step(&replayed),
            every_step(&recorded),
            "{dropped} rows dropped"
        );
        assert_eq!(world.commands(), [""; 0], "{dropped} rows dropped");
        assert_eq!(fs::read_to_string(world.plan_path()).unwrap(), OLD_PLAN);
    }
}

/// A budget of one does not cover the two units, so the older version ran neither alone.
#[test]
fn a_stored_limit_that_refused_a_rerun_still_refuses_it() {
    let world = World::new(FOUR_UNITS, false);
    let fill = |text: &str| text.replace("REPO", &world.sim.repo.display().to_string());
    let plan = OLD_PLAN.replace(r#""guard_max_units":16"#, r#""guard_max_units":1"#);
    assert_ne!(plan, OLD_PLAN);
    fs::create_dir_all(world.plan_path().parent().unwrap()).unwrap();
    fs::write(world.plan_path(), plan).unwrap();
    let manifest = world.plan_path().with_file_name("manifest.json");
    fs::write(manifest, fill(OLD_MANIFEST)).unwrap();
    // Up to the row that ends the failed shard, before anything the guard queued.
    let rows: String = fill(OLD_LEDGER).split_inclusive('\n').take(5).collect();
    fs::write(world.sim.state.join("ledger.jsonl"), rows).unwrap();

    let (_engine, events) = world.reopen();

    let expected = Decided {
        outcome: Outcome::Failed,
        exit_code: 1,
        runs: vec![run("one.case two.case", 1)],
        alone: vec![],
        skips: vec![],
        proposed: vec![],
    };
    assert_eq!(decided(&events), expected);
    assert_eq!(world.commands(), [""; 0]);
}

fn under_pressure(world: &World, engine: &mut Engine, some_us: u64) {
    let mut snapshot = Sim::snapshot(0, GIB);
    snapshot.psi_memory.some = Some(PressureLine {
        avg10: 50.0,
        total_us: some_us,
    });
    snapshot.psi_memory.full = Some(PressureLine {
        avg10: 0.0,
        total_us: 0,
    });
    world.sim.host.set_snapshot(snapshot);
    world.sim.tick(engine, 100);
}

#[test]
fn a_part_stopped_for_memory_runs_again_after_a_restart() {
    let machine = "[memory]\nmode = 'enforce'\n[pressure]\nwindow = '100ms'\n\
         stop_windows = 2\nresume_windows = 1\n[stop]\ngrace = '10ms'\n";
    let rerunnable = FOUR_UNITS.replace("shards = 1\n", "shards = 1\nrerunnable = true\n");
    let world = World::on_machine(machine, &rerunnable, false);
    let (mut engine, _) = world.submit(Guard::Write);
    assert!(world.end_oldest());
    world.sim.tick(&mut engine, 1);
    for window in 0..10 {
        if world.sim.spawner.signals().is_empty() {
            under_pressure(&world, &mut engine, window * 50_000);
        }
    }
    let signalled: Vec<_> = world.sim.spawner.signals();
    let (stopped, signal) = *signalled.first().expect("pressure stops a part");
    assert!(world.sim.spawner.finish(
        stopped,
        ExitRecord {
            exit_code: None,
            signal: Some(signal.as_raw()),
            ended_at: sim_support::EPOCH.parse().unwrap(),
            max_rss_kib: 128,
            launch_error: None,
            not_launched: false,
            output_lost: false,
        }
    ));
    world.sim.host.set_start_token(stopped, None);
    world.sim.tick(&mut engine, 100);
    let requeued = world.sim.rows("ledger.jsonl").into_iter();
    let requeued = requeued.filter(|row| row["rec"]["type"] == "job_requeued");
    assert_eq!(requeued.count(), 1);
    let again = world.commands()[usize::try_from(stopped - 1000).unwrap()].clone();
    drop(engine);
    world.sim.host.set_snapshot(Sim::snapshot(0, 16 * GIB));

    let (mut engine, events) = world.reopen();

    assert_eq!(world.run_out(&mut engine, &events), split(1));
    let commands = world.commands();
    assert_eq!(
        commands.iter().filter(|command| **command == again).count(),
        2
    );
    assert_eq!(commands.len(), 7, "{commands:?}");
}
