use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use airspace_decl::{GoLister, SerialFile, parse_repo};
use airspace_gate::{
    Followups, GateOptions, GatePlan, GateRun, GateSource, GuardResult, GuardRule, GuardSkip,
    InterruptKind, Outcome, Room, RunContext, SerialProposal, ShardKind, ShardOutcome, ShardSpec,
    StepEnded, StepResult,
};
use airspace_model::{GateConfig, Guard};

const REASON: &str = "fails when run beside other shards; passes alone";
const NOTE: &str =
    "A parallel-only failure may be a real race in product code, not only test interference.";

const ROOM: Room = Room {
    host_threads: 8,
    usable_threads: 1,
};

struct FakeGo(usize);

impl GoLister for FakeGo {
    fn list(
        &self,
        dir: &Path,
        pattern: &str,
        _env: &std::collections::BTreeMap<String, String>,
    ) -> io::Result<Vec<PathBuf>> {
        assert_eq!(pattern, "./...", "unexpected go list pattern");
        Ok((0..self.0)
            .map(|index| dir.join(format!("u{index}")))
            .collect())
    }
}

const UNIT: &str = r#"
version = 1

[steps.unit]
run = "go test {units}"
units = ["go:./..."]

[steps.lint]
run = "make lint"

[steps.whole]
run = "go test {units}"
units = ["go:./..."]
shards = 1

[gates]
unit = ["unit"]
whole = ["whole"]
both = ["unit", "lint"]
"#;

fn run_with(gate: &str, units: usize, guard: Guard, guard_max_units: u32) -> GateRun {
    GateRun::new(plan_with(gate, units, guard, guard_max_units), context())
}

fn plan_with(gate: &str, units: usize, guard: Guard, guard_max_units: u32) -> GatePlan {
    let decl = parse_repo(UNIT, Path::new("/repo/airspace.toml")).unwrap();
    let serial =
        SerialFile::parse("version = 1\n", Path::new("/repo/airspace.serial.toml")).unwrap();
    let lister = FakeGo(units);
    let source = GateSource {
        repo_root: Path::new("/repo"),
        decl: Some(&decl),
        fallback_argv: None,
        go: &lister,
    };
    let config = GateConfig {
        shard_target: Duration::from_secs(60),
        max_shards: 64,
        unknown_unit_duration: Duration::from_secs(5),
        default_timeout: Duration::from_secs(1800),
        guard,
        guard_max_units,
        prove_runs: 3,
    };
    let durations = |_: &str, _: &str| {
        Some(airspace_gate::UnitTime {
            time: Duration::from_secs(30),
            alone: false,
        })
    };
    GatePlan::build(
        &source,
        &serial,
        gate,
        &GateOptions::default(),
        &durations,
        &config,
        ROOM,
    )
    .unwrap()
}

fn context() -> RunContext {
    RunContext {
        gate_id: "g-20261211T101500-0001".into(),
        today: "2026-12-11".into(),
        max_requeues: 3,
    }
}

fn proposal(unit: &str, parallel: &str) -> SerialProposal {
    SerialProposal {
        step: "unit".into(),
        unit: unit.into(),
        reason: REASON.into(),
        evidence: format!("gate g-20261211T101500-0001: {parallel} in parallel, passed alone"),
        since: "2026-12-11".into(),
        note: Some(NOTE.into()),
    }
}

fn guard_result(unit: &str, passed_alone: bool) -> GuardResult {
    GuardResult {
        unit: unit.into(),
        failed_in_parallel: true,
        passed_alone,
    }
}

fn skip(shard: u32, units: u32, reason: &str) -> GuardSkip {
    GuardSkip {
        shard,
        units,
        reason: reason.into(),
    }
}

const EVERY_PART: &str = "every part of the shard fails; not a clash between tests";
const NOT_REPRODUCED: &str = "not reproduced: every part passed on the second run";
const NOTHING_BESIDE: &str = "passed alone, but nothing else ran beside it; not proposed";

fn only(run: &mut GateRun) -> ShardSpec {
    let mut ready = run.ready_shards();
    assert_eq!(ready.len(), 1, "expected exactly one shard, got {ready:?}");
    ready.remove(0)
}

/// One shard that holds every unit, `./u0` to `./u{units - 1}`.
fn whole(units: usize, guard: Guard, budget: u32) -> GateRun {
    run_with("whole", units, guard, budget)
}

/// What the guard re-ran, in the order it was handed out.
#[derive(Debug, Default, Eq, PartialEq)]
struct Reruns {
    pieces: Vec<Vec<String>>,
    alone: Vec<String>,
}

impl Reruns {
    fn count(&self) -> usize {
        self.pieces.len() + self.alone.len()
    }

    fn pieces(&self) -> Vec<Vec<&str>> {
        self.pieces
            .iter()
            .map(|units| units.iter().map(String::as_str).collect())
            .collect()
    }
}

/// Runs the gate to its end. Everything handed out together runs side by side, and `outcome` says
/// how an attempt ends, given its units and whether it runs alone.
fn drive(
    run: &mut GateRun,
    overlap: bool,
    outcome: impl Fn(&[&str], bool) -> ShardOutcome,
) -> Reruns {
    let mut reruns = Reruns::default();
    while !run.is_finished() {
        let batch = run.ready_shards();
        assert!(!batch.is_empty(), "an unfinished gate has nothing to run");
        if overlap && batch.len() > 1 {
            for spec in &batch {
                run.mark_overlapped(spec.id);
            }
        }
        for spec in batch {
            match spec.kind {
                ShardKind::Split => reruns.pieces.push(spec.units.clone()),
                ShardKind::Guard => reruns.alone.push(spec.units.concat()),
                ShardKind::Parallel | ShardKind::Serial => {}
            }
            let units: Vec<&str> = spec.units.iter().map(String::as_str).collect();
            run.on_shard_finished(spec.id, outcome(&units, spec.kind == ShardKind::Guard));
        }
    }
    reruns
}

fn fails_beside_others(bad: &'static [&'static str]) -> impl Fn(&[&str], bool) -> ShardOutcome {
    move |units, alone| {
        if !alone && units.iter().any(|unit| bad.contains(unit)) {
            ShardOutcome::Failed(1)
        } else {
            ShardOutcome::Passed
        }
    }
}

fn step(run: &GateRun) -> StepResult {
    run.result().steps.remove(0)
}

fn proposed(run: &GateRun) -> Vec<String> {
    let proposals = run.result().serial_proposals;
    proposals.into_iter().map(|item| item.unit).collect()
}

#[test]
fn one_bad_unit_in_454_is_named_within_the_default_budget() {
    let facts = airspace_model::HostFacts {
        name: "test".into(),
        threads: 8,
        mem_total: 1 << 34,
        l3_cpu0: airspace_model::CpuList::parse("0-7").unwrap(),
    };
    let budget = airspace_model::MachineConfig::resolve(None, &facts)
        .unwrap()
        .gate
        .guard_max_units;
    for bad in [&["./u0"], &["./u226"], &["./u227"], &["./u453"]] {
        let mut run = whole(454, Guard::Report, budget);
        let reruns = drive(&mut run, true, fails_beside_others(bad));

        assert_eq!(proposed(&run), *bad);
        // 454 halves nine times on the longest way to one unit, then it runs once alone.
        assert!(reruns.count() <= 19, "{bad:?}: {}", reruns.count());
        assert_eq!(reruns.alone, *bad);
        assert_eq!(step(&run).guard, [guard_result(bad[0], true)]);
        assert_eq!(step(&run).guard_skips, []);
        assert_eq!(run.outcome(), Some(Outcome::Failed), "report mode");
    }
}

#[test]
fn a_failed_shard_is_halved_in_unit_order_and_both_halves_run_beside_each_other() {
    let mut run = whole(5, Guard::Write, 32);
    let shard = only(&mut run);
    let followups = run.on_shard_finished(shard.id, ShardOutcome::Failed(1));
    assert_eq!(followups.guard.len(), 2);

    let halves = run.ready_shards();
    let seen: Vec<_> = halves
        .iter()
        .map(|half| (half.id, half.kind, half.units.join(" "), half.exclusive()))
        .collect();
    assert_eq!(
        seen,
        [
            (
                followups.guard[0],
                ShardKind::Split,
                "./u0 ./u1 ./u2".into(),
                false
            ),
            (
                followups.guard[1],
                ShardKind::Split,
                "./u3 ./u4".into(),
                false
            ),
        ]
    );
    for half in &halves {
        assert_eq!((half.shard, half.of), (shard.shard, shard.of));
        assert_eq!((half.seed, half.attempt), (shard.seed, 1));
        assert_eq!(half.step, shard.step);
    }
}

#[test]
fn pieces_start_while_another_step_still_runs() {
    let mut run = run_with("both", 4, Guard::Write, 32);
    let specs = run.ready_shards();
    let labels: Vec<(&str, u32)> = specs
        .iter()
        .map(|spec| (spec.step.as_str(), spec.shard))
        .collect();
    assert_eq!(labels, [("unit", 1), ("unit", 2), ("lint", 1)]);

    run.on_shard_finished(specs[0].id, ShardOutcome::Failed(1));
    let pieces = run.ready_shards();
    let units: Vec<_> = pieces.iter().map(|piece| piece.units.concat()).collect();
    assert_eq!(units, ["./u0", "./u2"]);

    run.mark_overlapped(pieces[0].id);
    run.on_shard_finished(pieces[0].id, ShardOutcome::Failed(1));
    run.on_shard_finished(pieces[1].id, ShardOutcome::Passed);
    run.on_shard_finished(specs[1].id, ShardOutcome::Passed);
    assert_eq!(run.ready_shards(), [], "lint is still running");

    run.on_shard_finished(specs[2].id, ShardOutcome::Passed);
    let alone = only(&mut run);
    assert_eq!(
        (alone.kind, alone.units.concat()),
        (ShardKind::Guard, "./u0".into())
    );
    assert!(alone.exclusive());
    let followups = run.on_shard_finished(alone.id, ShardOutcome::Passed);
    assert_eq!(followups.proposals, [proposal("./u0", "failed")]);
    assert_eq!(
        followups.steps,
        [StepEnded {
            step: "unit".into(),
            outcome: Outcome::Passed
        }]
    );
    assert_eq!(followups.finished, Some(Outcome::Passed));
    assert_eq!(
        run.result().steps[0].shards[0].outcome,
        Some(Outcome::Failed)
    );
}

#[test]
fn two_units_that_clash_side_by_side_are_both_proposed() {
    let mut run = whole(8, Guard::Write, 32);
    let reruns = drive(&mut run, true, fails_beside_others(&["./u1", "./u6"]));

    assert_eq!(
        reruns.pieces(),
        [
            &["./u0", "./u1", "./u2", "./u3"][..],
            &["./u4", "./u5", "./u6", "./u7"],
            &["./u0", "./u1"],
            &["./u2", "./u3"],
            &["./u4", "./u5"],
            &["./u6", "./u7"],
            &["./u0"],
            &["./u1"],
            &["./u6"],
            &["./u7"],
        ]
    );
    assert_eq!(reruns.alone, ["./u1", "./u6"]);
    assert_eq!(proposed(&run), ["./u1", "./u6"]);
    assert_eq!(run.outcome(), Some(Outcome::Passed));
    assert_eq!(step(&run).guard_skips, []);
}

/// Neither of the two fails without the other in the same process.
#[test]
fn the_findings_are_listed_in_unit_order_whichever_part_ends_first() {
    let mut run = whole(2, Guard::Report, 32);
    let failed = only(&mut run);
    run.on_shard_finished(failed.id, ShardOutcome::Failed(1));
    let mut halves = run.ready_shards();
    halves.reverse();
    for half in &halves {
        run.mark_overlapped(half.id);
        run.on_shard_finished(half.id, ShardOutcome::Failed(1));
    }
    for expected in ["./u1", "./u0"] {
        let alone = only(&mut run);
        assert_eq!(alone.units, [expected]);
        run.on_shard_finished(alone.id, ShardOutcome::Passed);
    }
    assert_eq!(proposed(&run), ["./u0", "./u1"]);
    assert_eq!(
        step(&run).guard,
        [guard_result("./u0", true), guard_result("./u1", true)]
    );
}

#[test]
fn two_units_that_clash_only_in_one_process_are_not_blamed() {
    let clash = |units: &[&str], _: bool| {
        if units.contains(&"./u0") && units.contains(&"./u1") {
            ShardOutcome::Failed(1)
        } else {
            ShardOutcome::Passed
        }
    };
    let mut run = whole(8, Guard::Write, 32);
    let reruns = drive(&mut run, true, clash);

    assert_eq!(reruns.count(), 6);
    assert_eq!(proposed(&run), [""; 0]);
    assert_eq!(step(&run).guard_skips, [skip(1, 2, NOT_REPRODUCED)]);
    assert_eq!(run.outcome(), Some(Outcome::Failed));
}

#[test]
fn a_shard_whose_four_quarters_all_fail_is_split_no_further() {
    for units in [4, 8, 454] {
        let mut run = whole(units, Guard::Write, 32);
        let reruns = drive(&mut run, true, |_, alone| {
            assert!(!alone, "{units}: nothing runs alone");
            ShardOutcome::Failed(1)
        });

        assert_eq!(reruns.count(), 6, "{units}: two halves and four quarters");
        let units = u32::try_from(units).unwrap();
        assert_eq!(step(&run).guard_skips, [skip(1, units, EVERY_PART)]);
        assert_eq!(proposed(&run), [""; 0]);
        assert_eq!(run.outcome(), Some(Outcome::Failed));
    }
}

#[test]
fn three_failing_quarters_are_split_once_the_fourth_has_passed() {
    let mut run = whole(8, Guard::Write, 32);
    let shard = only(&mut run);
    run.on_shard_finished(shard.id, ShardOutcome::Failed(1));
    let halves = run.ready_shards();
    run.on_shard_finished(halves[0].id, ShardOutcome::Failed(1));
    let first = run.ready_shards();
    run.on_shard_finished(first[0].id, ShardOutcome::Failed(1));
    run.on_shard_finished(first[1].id, ShardOutcome::Failed(1));
    assert_eq!(run.ready_shards(), [], "the other half can still fail");
    run.on_shard_finished(halves[1].id, ShardOutcome::Failed(1));
    let second = run.ready_shards();
    run.on_shard_finished(second[0].id, ShardOutcome::Failed(1));
    assert_eq!(run.ready_shards(), [], "the last quarter can still fail");

    let followups = run.on_shard_finished(second[1].id, ShardOutcome::Passed);

    assert_eq!(followups.guard.len(), 6);
    let eighths: Vec<_> = run
        .ready_shards()
        .into_iter()
        .map(|piece| piece.units.concat())
        .collect();
    assert_eq!(eighths, ["./u0", "./u1", "./u2", "./u3", "./u4", "./u5"]);
    assert_eq!(step(&run).guard_skips, []);
}

/// Three units have no four quarters, so all failing is no reason to stop.
#[test]
fn a_shard_too_small_for_four_quarters_checks_each_unit() {
    let mut run = whole(3, Guard::Write, 32);
    let reruns = drive(
        &mut run,
        true,
        fails_beside_others(&["./u0", "./u1", "./u2"]),
    );

    assert_eq!(
        reruns.pieces(),
        [&["./u0", "./u1"][..], &["./u2"], &["./u0"], &["./u1"]]
    );
    assert_eq!(step(&run).guard_skips, []);
    // The third unit's half ran beside the other one, and the two others beside each other.
    assert_eq!(proposed(&run), ["./u0", "./u1", "./u2"]);
    assert_eq!(run.outcome(), Some(Outcome::Passed));
}

#[test]
fn a_failure_that_does_not_come_back_keeps_the_step_failed_and_says_so() {
    for mode in [Guard::Write, Guard::Report] {
        let mut run = whole(4, mode, 32);
        let reruns = drive(&mut run, true, |units, _| {
            if units.len() == 4 {
                ShardOutcome::Failed(1)
            } else {
                ShardOutcome::Passed
            }
        });

        assert_eq!(reruns.count(), 2);
        assert_eq!(step(&run).guard_skips, [skip(1, 4, NOT_REPRODUCED)]);
        assert_eq!(run.outcome(), Some(Outcome::Failed));
    }
}

#[test]
fn only_exit_codes_from_1_to_124_are_run_again() {
    let not_started = |code: i32| {
        format!("not re-run: the shard was stopped by signal or could not start (exit {code})")
    };
    for (outcome, reason) in [
        (
            ShardOutcome::TimedOut,
            Some("not re-run: the shard timed out".to_owned()),
        ),
        (ShardOutcome::Failed(1), None),
        (ShardOutcome::Failed(124), None),
        (ShardOutcome::Failed(125), Some(not_started(125))),
        (ShardOutcome::Failed(127), Some(not_started(127))),
        (ShardOutcome::Failed(137), Some(not_started(137))),
    ] {
        for (units, reruns) in [(1, 1), (4, 2)] {
            let mut run = whole(usize::try_from(units).unwrap(), Guard::Write, 32);
            let shard = only(&mut run);
            let followups = run.on_shard_finished(shard.id, outcome.clone());
            if let Some(reason) = &reason {
                assert_eq!(followups.guard, [], "{outcome:?}");
                assert_eq!(followups.finished, Some(Outcome::Failed), "{outcome:?}");
                assert_eq!(step(&run).guard_skips, [skip(1, units, reason)]);
            } else {
                assert_eq!(followups.guard.len(), reruns, "{outcome:?}");
                assert_eq!(step(&run).guard_skips, [], "{outcome:?}");
            }
        }
    }
}

#[test]
fn a_piece_that_times_out_or_dies_is_not_split_while_its_sibling_is() {
    for (outcome, reason) in [
        (ShardOutcome::TimedOut, "not re-run: the shard timed out"),
        (
            ShardOutcome::Failed(139),
            "not re-run: the shard was stopped by signal or could not start (exit 139)",
        ),
    ] {
        let mut run = whole(8, Guard::Write, 32);
        let reruns = drive(&mut run, true, |units, alone| match units {
            [_, _, _, _] if units[0] == "./u0" => outcome.clone(),
            _ => fails_beside_others(&["./u5"])(units, alone),
        });

        assert_eq!(reruns.count(), 7, "2 halves, 2 quarters, 2 units, 1 alone");
        assert_eq!(proposed(&run), ["./u5"]);
        assert_eq!(step(&run).guard_skips, [skip(1, 4, reason)]);
        assert_eq!(run.outcome(), Some(Outcome::Failed));
    }
}

#[test]
fn a_used_up_budget_stops_the_search_and_counts_the_units_left() {
    // Seven re-runs find one bad unit of eight: 2 halves, 2 quarters, 2 units, 1 alone.
    for (budget, reruns, left) in [
        (0, 0, 8),
        (1, 0, 8),
        (2, 2, 4),
        (3, 2, 4),
        (4, 4, 2),
        (6, 6, 1),
        (7, 7, 0),
    ] {
        let mut run = whole(8, Guard::Write, budget);
        let ran = drive(&mut run, true, fails_beside_others(&["./u5"]));

        assert_eq!(ran.count(), reruns, "budget {budget}");
        let result = step(&run);
        if left == 0 {
            assert_eq!(result.guard_skips, []);
            assert_eq!(run.outcome(), Some(Outcome::Passed));
        } else {
            let reason =
                format!("guard budget of {budget} re-runs used up; {left} units not checked");
            assert_eq!(result.guard_skips, [skip(1, left, &reason)]);
            assert_eq!(run.outcome(), Some(Outcome::Failed));
            assert_eq!(proposed(&run), [""; 0]);
        }
    }
}

#[test]
fn units_left_by_several_pieces_are_counted_in_one_skip() {
    let mut run = whole(8, Guard::Write, 6);
    let reruns = drive(
        &mut run,
        true,
        fails_beside_others(&["./u0", "./u2", "./u4"]),
    );

    assert_eq!(reruns.count(), 6);
    assert_eq!(
        step(&run).guard_skips,
        [skip(
            1,
            6,
            "guard budget of 6 re-runs used up; 6 units not checked"
        )]
    );
}

#[test]
fn each_failed_shard_has_its_own_budget() {
    let mut run = run_with("unit", 4, Guard::Write, 3);
    let reruns = drive(&mut run, true, fails_beside_others(&["./u0", "./u1"]));

    assert_eq!(reruns.count(), 6);
    assert_eq!(proposed(&run), ["./u0", "./u1"]);
    assert_eq!(step(&run).guard_skips, []);
    assert_eq!(run.outcome(), Some(Outcome::Passed));
}

#[test]
fn a_skip_names_the_shard_it_belongs_to() {
    let mut run = run_with("unit", 4, Guard::Write, 32);
    let specs = run.ready_shards();
    run.on_shard_finished(specs[0].id, ShardOutcome::Passed);
    run.on_shard_finished(specs[1].id, ShardOutcome::TimedOut);
    assert_eq!(
        step(&run).guard_skips,
        [skip(2, 2, "not re-run: the shard timed out")]
    );
}

/// The unit that fails, whether the step's one shard held just that unit, the overlap, and how the
/// unit ends alone.
#[test]
fn a_proposal_needs_a_parallel_failure_real_overlap_and_a_pass_alone() {
    for units in [1, 2] {
        for (overlap, passes_alone) in [(true, true), (true, false), (false, true), (false, false)]
        {
            let mut run = whole(units, Guard::Write, 32);
            let mut proposals = Vec::new();
            while !run.is_finished() {
                for spec in run.ready_shards() {
                    if overlap {
                        run.mark_overlapped(spec.id);
                    }
                    let bad = spec.units.contains(&"./u0".to_owned());
                    let fails = bad && (spec.kind != ShardKind::Guard || !passes_alone);
                    let outcome = if fails {
                        ShardOutcome::Failed(1)
                    } else {
                        ShardOutcome::Passed
                    };
                    proposals.extend(run.on_shard_finished(spec.id, outcome).proposals);
                }
            }

            let context = format!("{units} units, overlap {overlap}, alone {passes_alone}");
            let result = step(&run);
            assert_eq!(
                result.guard,
                [guard_result("./u0", passes_alone)],
                "{context}"
            );
            let skipped = if passes_alone && !overlap {
                vec![skip(1, 1, NOTHING_BESIDE)]
            } else {
                vec![]
            };
            assert_eq!(result.guard_skips, skipped, "{context}");
            let named = overlap && passes_alone;
            assert_eq!(proposals.len(), usize::from(named), "{context}");
            let expected = if named {
                Outcome::Passed
            } else {
                Outcome::Failed
            };
            assert_eq!(run.outcome(), Some(expected), "{context}");
        }
    }
}

#[test]
fn an_overlap_of_the_whole_shard_is_not_inherited_by_its_one_unit_part() {
    for (shard_overlapped, part_overlapped) in [(true, false), (false, true)] {
        let mut run = whole(2, Guard::Write, 32);
        let shard = only(&mut run);
        if shard_overlapped {
            run.mark_overlapped(shard.id);
        }
        run.on_shard_finished(shard.id, ShardOutcome::Failed(1));
        let parts = run.ready_shards();
        if part_overlapped {
            run.mark_overlapped(parts[0].id);
        }
        run.on_shard_finished(parts[0].id, ShardOutcome::Failed(1));
        run.on_shard_finished(parts[1].id, ShardOutcome::Passed);
        let alone = only(&mut run);
        assert_eq!(alone.units, ["./u0"]);
        run.on_shard_finished(alone.id, ShardOutcome::Passed);

        let (named, skips, outcome): (&[&str], _, _) = if part_overlapped {
            (&["./u0"], vec![], Outcome::Passed)
        } else {
            (&[], vec![skip(1, 1, NOTHING_BESIDE)], Outcome::Failed)
        };
        assert_eq!(
            proposed(&run),
            named,
            "the part overlapped: {part_overlapped}"
        );
        assert_eq!(step(&run).guard_skips, skips);
        assert_eq!(run.outcome(), Some(outcome));
    }
}

/// A mark belongs to one attempt, so an attempt that was run again has to overlap by itself.
#[test]
fn an_overlap_of_an_earlier_attempt_does_not_count() {
    let mut run = whole(1, Guard::Write, 32);
    let first = only(&mut run);
    run.mark_overlapped(first.id);
    run.on_shard_finished(first.id, ShardOutcome::Stopped);
    let second = only(&mut run);
    assert_eq!((second.id, second.attempt), (first.id, 2));
    run.on_shard_finished(second.id, ShardOutcome::Failed(1));
    let alone = only(&mut run);
    run.on_shard_finished(alone.id, ShardOutcome::Passed);

    assert_eq!(proposed(&run), [""; 0]);
    assert_eq!(step(&run).guard_skips, [skip(1, 1, NOTHING_BESIDE)]);
}

#[test]
fn a_mark_for_a_shard_that_is_not_out_changes_nothing() {
    let mut run = whole(1, Guard::Write, 32);
    run.mark_overlapped(airspace_gate::ShardId(0));
    run.mark_overlapped(airspace_gate::ShardId(9));
    drive(&mut run, false, fails_beside_others(&["./u0"]));
    assert_eq!(proposed(&run), [""; 0]);
}

/// The mode, the units of the failed shard, and the step's outcome when the one unit at fault is
/// proposed.
#[test]
fn each_mode_excuses_only_what_it_may() {
    for (mode, units, reruns, outcome) in [
        (Guard::Write, 1, 1, Outcome::Passed),
        (Guard::Write, 4, 5, Outcome::Passed),
        (Guard::Report, 1, 1, Outcome::Passed),
        (Guard::Report, 4, 5, Outcome::Failed),
        (Guard::Off, 1, 0, Outcome::Failed),
        (Guard::Off, 4, 0, Outcome::Failed),
    ] {
        let mut run = whole(units, mode, 32);
        let shard = only(&mut run);
        run.mark_overlapped(shard.id);
        run.on_shard_finished(shard.id, ShardOutcome::Failed(1));
        let ran = drive(&mut run, true, fails_beside_others(&["./u0"]));

        let context = format!("{mode:?} with {units} units");
        assert_eq!(ran.count(), reruns, "{context}");
        assert_eq!(run.outcome(), Some(outcome), "{context}");
        let result = step(&run);
        assert_eq!(result.guard_skips, [], "{context}");
        if mode == Guard::Off {
            assert_eq!(result.guard, [], "{context}");
            assert_eq!(proposed(&run), [""; 0], "{context}");
        } else {
            assert_eq!(result.guard, [guard_result("./u0", true)], "{context}");
            assert_eq!(proposed(&run), ["./u0"], "{context}");
        }
    }
}

#[test]
fn guard_off_records_nothing_for_a_timeout_either() {
    let mut run = whole(4, Guard::Off, 32);
    let reruns = drive(&mut run, true, |_, _| ShardOutcome::TimedOut);
    assert_eq!(reruns, Reruns::default());
    assert_eq!(step(&run).guard_skips, []);
    assert_eq!(run.outcome(), Some(Outcome::Failed));
}

#[test]
fn a_second_bad_unit_that_also_fails_alone_keeps_the_step_failed() {
    let mut run = whole(8, Guard::Write, 32);
    let reruns = drive(&mut run, true, |units, alone| {
        if units == ["./u6"] {
            ShardOutcome::Failed(1)
        } else {
            fails_beside_others(&["./u1", "./u6"])(units, alone)
        }
    });

    assert_eq!(reruns.alone, ["./u1", "./u6"]);
    assert_eq!(proposed(&run), ["./u1"]);
    assert_eq!(
        step(&run).guard,
        [guard_result("./u1", true), guard_result("./u6", false)]
    );
    assert_eq!(run.outcome(), Some(Outcome::Failed));
}

fn setup_failure() -> ShardOutcome {
    ShardOutcome::Interrupted {
        kind: InterruptKind::Setup,
        detail: "setup exited 1".into(),
    }
}

#[test]
fn an_interrupted_piece_or_single_run_leaves_the_failure_standing() {
    for interrupted_alone in [true, false] {
        let mut run = whole(2, Guard::Write, 32);
        drive(&mut run, true, |units, alone| {
            let interrupted = if interrupted_alone {
                alone
            } else {
                units == ["./u1"]
            };
            if interrupted {
                setup_failure()
            } else {
                fails_beside_others(&["./u0"])(units, alone)
            }
        });

        assert_eq!(run.outcome(), Some(Outcome::Failed));
        let result = run.result();
        assert_eq!(result.resource_interruptions.len(), 1);
        assert_eq!(
            result.steps[0].guard,
            [guard_result("./u0", !interrupted_alone)]
        );
        assert_eq!(result.steps[0].guard_skips, []);
    }
}

/// With a quarter cut short, not every part has failed, so the others are still split.
#[test]
fn an_interrupted_quarter_is_not_a_failed_one() {
    let mut run = whole(8, Guard::Write, 32);
    let reruns = drive(&mut run, true, |units, alone| {
        if units == ["./u0", "./u1"] {
            setup_failure()
        } else if alone {
            ShardOutcome::Passed
        } else {
            ShardOutcome::Failed(1)
        }
    });
    assert_eq!(
        reruns.alone,
        ["./u2", "./u3", "./u4", "./u5", "./u6", "./u7"]
    );
    assert_eq!(run.outcome(), Some(Outcome::Failed));
}

#[test]
fn a_retried_piece_does_not_use_the_budget_twice() {
    let mut run = whole(2, Guard::Write, 3);
    let shard = only(&mut run);
    run.on_shard_finished(shard.id, ShardOutcome::Failed(1));
    let pieces = run.ready_shards();
    let followups = run.on_shard_finished(pieces[0].id, ShardOutcome::Stopped);
    assert_eq!(followups.retry.map(|retry| retry.id), Some(pieces[0].id));
    let again = only(&mut run);
    assert_eq!((again.id, again.attempt), (pieces[0].id, 2));
    run.mark_overlapped(again.id);
    run.on_shard_finished(again.id, ShardOutcome::Failed(1));
    run.on_shard_finished(pieces[1].id, ShardOutcome::Passed);
    let alone = only(&mut run);
    run.on_shard_finished(alone.id, ShardOutcome::Passed);

    assert_eq!(proposed(&run), ["./u0"]);
    assert_eq!(run.outcome(), Some(Outcome::Passed));
}

#[test]
fn cancelling_during_a_split_ends_the_pieces_and_starts_no_more() {
    let mut run = whole(8, Guard::Write, 32);
    let shard = only(&mut run);
    run.on_shard_finished(shard.id, ShardOutcome::Failed(1));
    let halves = run.ready_shards();
    let followups = run.cancel(airspace_gate::CancelReason::Cancelled);
    assert_eq!(followups.stop, [halves[0].id, halves[1].id]);
    let followups = run.on_shard_finished(halves[0].id, ShardOutcome::Failed(1));
    assert_eq!(followups, Followups::default());
    let followups = run.on_shard_finished(halves[1].id, ShardOutcome::Cancelled);
    assert_eq!(followups.finished, Some(Outcome::Cancelled));
}

fn units_alone(units: usize, guard: Guard, budget: u32) -> (GateRun, Vec<ShardSpec>) {
    let mut plan = plan_with("unit", units, guard, budget);
    plan.guard_rule = GuardRule::UnitsAlone;
    let mut run = GateRun::new(plan, context());
    let specs = run.ready_shards();
    let units: Vec<Vec<String>> = specs.iter().map(|spec| spec.units.clone()).collect();
    assert_eq!(units, [vec!["./u0", "./u2"], vec!["./u1", "./u3"]]);
    (run, specs)
}

/// The rule of older versions: every unit alone at once, a pass alone is a proposal, and the step
/// is excused in either mode.
#[test]
fn a_plan_of_an_older_version_keeps_its_rule_and_outcome() {
    for mode in [Guard::Write, Guard::Report] {
        for (outcome, evidence) in [
            (ShardOutcome::Failed(1), "failed"),
            (ShardOutcome::Failed(137), "failed"),
            (ShardOutcome::TimedOut, "timed out"),
        ] {
            let (mut run, specs) = units_alone(4, mode, 2);
            let followups = run.on_shard_finished(specs[0].id, outcome);
            assert_eq!(followups.guard.len(), 2);
            run.on_shard_finished(specs[1].id, ShardOutcome::Passed);
            for unit in ["./u0", "./u2"] {
                let alone = only(&mut run);
                assert_eq!(
                    (alone.kind, alone.units.concat()),
                    (ShardKind::Guard, unit.into())
                );
                let followups = run.on_shard_finished(alone.id, ShardOutcome::Passed);
                assert_eq!(followups.proposals, [proposal(unit, evidence)]);
            }
            assert_eq!(run.outcome(), Some(Outcome::Passed));
            assert_eq!(step(&run).guard_skips, []);
            assert!(!run.guard_acted(), "the plan is one an older version reads");
        }
    }
}

#[test]
fn a_plan_of_an_older_version_keeps_one_budget_for_the_step() {
    let (mut run, specs) = units_alone(4, Guard::Write, 3);
    let followups = run.on_shard_finished(specs[0].id, ShardOutcome::Failed(1));
    assert_eq!(followups.guard.len(), 2);
    let followups = run.on_shard_finished(specs[1].id, ShardOutcome::Failed(1));
    assert_eq!(followups.guard, [], "four units pass the limit of three");
    for _ in 0..2 {
        let alone = only(&mut run);
        run.on_shard_finished(alone.id, ShardOutcome::Passed);
    }
    assert_eq!(run.outcome(), Some(Outcome::Failed));
}

#[test]
fn the_guard_has_acted_once_it_re_ran_or_skipped_something() {
    let mut run = whole(4, Guard::Report, 32);
    let shard = only(&mut run);
    assert!(!run.guard_acted());
    run.on_shard_finished(shard.id, ShardOutcome::Failed(1));
    assert!(run.guard_acted());

    let mut run = whole(4, Guard::Report, 32);
    let shard = only(&mut run);
    run.on_shard_finished(shard.id, ShardOutcome::TimedOut);
    assert!(run.guard_acted());

    let mut run = whole(4, Guard::Off, 32);
    let shard = only(&mut run);
    run.on_shard_finished(shard.id, ShardOutcome::Failed(1));
    assert!(!run.guard_acted());
}
