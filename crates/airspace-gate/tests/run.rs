use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use airspace_decl::{GoLister, SerialFile, parse_repo};
use airspace_gate::{
    CancelReason, Followups, GateOptions, GatePlan, GateRun, GateSource, InterruptKind, Outcome,
    ResourceInterruption, Retry, Room, RunContext, ShardId, ShardKind, ShardOutcome, ShardSpec,
    StepEnded,
};
use airspace_model::{GateConfig, Guard};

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

fn config() -> GateConfig {
    GateConfig {
        shard_target: Duration::from_secs(60),
        max_shards: 64,
        unknown_unit_duration: Duration::from_secs(5),
        default_timeout: Duration::from_secs(1800),
        guard: Guard::Write,
        guard_max_units: 16,
        prove_runs: 3,
    }
}

fn plan(text: &str, gate: &str, units: usize, serial: &str) -> GatePlan {
    let decl = parse_repo(text, Path::new("/repo/airspace.toml")).expect("valid airspace.toml");
    let serial = SerialFile::parse(serial, Path::new("/repo/airspace.serial.toml")).unwrap();
    let lister = FakeGo(units);
    let source = GateSource {
        repo_root: Path::new("/repo"),
        decl: Some(&decl),
        fallback_argv: None,
        go: &lister,
    };
    // Every unit takes one shard target, so each unit is its own shard.
    let durations = |_: &str, _: &str| {
        Some(airspace_gate::UnitTime {
            time: Duration::from_secs(60),
            alone: false,
        })
    };
    GatePlan::build(
        &source,
        &serial,
        gate,
        &GateOptions::default(),
        &durations,
        &config(),
        ROOM,
    )
    .expect("plan")
}

fn context(max_requeues: u32) -> RunContext {
    RunContext {
        gate_id: "g-1".into(),
        today: "2026-12-11".into(),
        max_requeues,
    }
}

fn label(spec: &ShardSpec) -> String {
    match spec.kind {
        ShardKind::Parallel => format!("{}#{}", spec.step, spec.shard),
        ShardKind::Serial => format!("{}#serial", spec.step),
        ShardKind::Guard => format!("{}#guard:{}", spec.step, spec.units.join(",")),
        ShardKind::Split => format!("{}#split:{}", spec.step, spec.units.join(",")),
    }
}

fn ready(run: &mut GateRun, out: &mut BTreeMap<String, ShardId>) -> Vec<String> {
    let specs = run.ready_shards();
    let labels = specs.iter().map(label).collect();
    for spec in specs {
        out.insert(label(&spec), spec.id);
    }
    labels
}

fn finish(
    run: &mut GateRun,
    out: &BTreeMap<String, ShardId>,
    shard: &str,
    outcome: ShardOutcome,
) -> Followups {
    let id = *out
        .get(shard)
        .unwrap_or_else(|| panic!("{shard} was never handed out"));
    run.on_shard_finished(id, outcome)
}

fn ended(step: &str, outcome: Outcome) -> StepEnded {
    StepEnded {
        step: step.into(),
        outcome,
    }
}

const CHAIN: &str = r#"
version = 1

[steps.install]
run = "make install"

[steps.unit]
run = "make unit"
needs = ["install"]

[steps.e2e]
run = "make e2e"
needs = ["unit"]

[steps.lint]
run = "make lint"

[gates]
all = ["e2e", "lint"]
"#;

#[test]
fn a_step_is_ready_only_once_all_its_needs_passed() {
    let mut run = GateRun::new(plan(CHAIN, "all", 0, "version = 1\n"), context(3));
    let mut out = BTreeMap::new();

    assert_eq!(ready(&mut run, &mut out), ["install#1", "lint#1"]);
    assert_eq!(ready(&mut run, &mut out).len(), 0);

    let followups = finish(&mut run, &out, "install#1", ShardOutcome::Passed);
    assert_eq!(followups.steps, [ended("install", Outcome::Passed)]);
    assert_eq!(followups.finished, None);
    assert_eq!(ready(&mut run, &mut out), ["unit#1"]);

    finish(&mut run, &out, "unit#1", ShardOutcome::Passed);
    assert_eq!(ready(&mut run, &mut out), ["e2e#1"]);
    finish(&mut run, &out, "e2e#1", ShardOutcome::Passed);
    let followups = finish(&mut run, &out, "lint#1", ShardOutcome::Passed);

    assert_eq!(followups.finished, Some(Outcome::Passed));
    assert_eq!(run.outcome(), Some(Outcome::Passed));
    let result = run.result();
    assert_eq!(result.exit_code, Some(0));
    let steps: Vec<(&str, Option<Outcome>, Vec<String>)> = result
        .steps
        .iter()
        .map(|step| (step.step.as_str(), step.outcome, step.needs.clone()))
        .collect();
    assert_eq!(
        steps,
        [
            ("install", Some(Outcome::Passed), vec![]),
            ("unit", Some(Outcome::Passed), vec!["install".to_owned()]),
            ("e2e", Some(Outcome::Passed), vec!["unit".to_owned()]),
            ("lint", Some(Outcome::Passed), vec![]),
        ]
    );
}

#[test]
fn a_failed_need_skips_every_dependent_and_fails_the_gate() {
    let mut run = GateRun::new(plan(CHAIN, "all", 0, "version = 1\n"), context(3));
    let mut out = BTreeMap::new();
    ready(&mut run, &mut out);

    let followups = finish(&mut run, &out, "install#1", ShardOutcome::Failed(2));

    assert_eq!(
        followups.steps,
        [
            ended("install", Outcome::Failed),
            ended("unit", Outcome::Skipped),
            ended("e2e", Outcome::Skipped),
        ]
    );
    assert_eq!(followups.finished, None);
    assert_eq!(ready(&mut run, &mut out).len(), 0);

    let followups = finish(&mut run, &out, "lint#1", ShardOutcome::Passed);
    assert_eq!(followups.steps, [ended("lint", Outcome::Passed)]);
    assert_eq!(followups.finished, Some(Outcome::Failed));

    let result = run.result();
    assert_eq!(result.outcome, Some(Outcome::Failed));
    assert_eq!(result.exit_code, Some(1));
    assert_eq!(result.steps[0].shards[0].exit_code, Some(2));
    assert_eq!(result.steps[1].shards[0].outcome, Some(Outcome::Skipped));
    assert_eq!(result.steps[2].shards[0].outcome, Some(Outcome::Skipped));
    assert_eq!(result.steps[1].shards[0].attempts, 0);
}

#[test]
fn an_interrupted_need_skips_dependents_and_the_gate_is_resource_interrupted() {
    let mut run = GateRun::new(plan(CHAIN, "all", 0, "version = 1\n"), context(3));
    let mut out = BTreeMap::new();
    ready(&mut run, &mut out);

    let interrupted = ShardOutcome::Interrupted {
        kind: InterruptKind::Setup,
        detail: "mysql setup exited 1".into(),
    };
    let followups = finish(&mut run, &out, "install#1", interrupted);
    assert_eq!(
        followups.steps,
        [
            ended("install", Outcome::ResourceInterrupted),
            ended("unit", Outcome::Skipped),
            ended("e2e", Outcome::Skipped),
        ]
    );
    let followups = finish(&mut run, &out, "lint#1", ShardOutcome::Passed);

    assert_eq!(followups.finished, Some(Outcome::ResourceInterrupted));
    let result = run.result();
    assert_eq!(result.exit_code, Some(71));
    assert_eq!(
        result.resource_interruptions,
        [ResourceInterruption {
            step: "install".into(),
            shard: 1,
            kind: "setup".into(),
            detail: "mysql setup exited 1".into(),
        }]
    );
}

#[test]
fn a_test_failure_beside_an_interruption_fails_the_gate() {
    let mut run = GateRun::new(plan(CHAIN, "all", 0, "version = 1\n"), context(3));
    let mut out = BTreeMap::new();
    ready(&mut run, &mut out);

    let interrupted = ShardOutcome::Interrupted {
        kind: InterruptKind::Setup,
        detail: "hook timed out".into(),
    };
    finish(&mut run, &out, "install#1", interrupted);
    let followups = finish(&mut run, &out, "lint#1", ShardOutcome::Failed(1));

    assert_eq!(followups.finished, Some(Outcome::Failed));
    assert_eq!(run.result().exit_code, Some(1));
}

const SERIAL_STEP: &str = r#"
version = 1

[steps.unit]
run = "go test {units}"
units = ["go:./..."]

[steps.lint]
run = "make lint"

[steps.e2e]
run = "make e2e"
needs = ["lint"]

[gates]
all = ["unit", "e2e"]
"#;

const SERIAL_U2: &str = r#"version = 1

[[serial]]
step = "unit"
unit = "./u2"
reason = "fails beside others"
since = 2026-12-10
"#;

#[test]
fn a_serial_shard_runs_after_the_step_and_alone_in_its_gate() {
    let plan = plan(SERIAL_STEP, "all", 3, SERIAL_U2);
    let unit = &plan.steps[0];
    assert_eq!(unit.shards[2].units, ["./u2"]);
    let mut run = GateRun::new(plan, context(3));
    let mut out = BTreeMap::new();

    assert_eq!(ready(&mut run, &mut out), ["unit#1", "unit#2", "lint#1"]);

    finish(&mut run, &out, "unit#1", ShardOutcome::Passed);
    assert_eq!(
        ready(&mut run, &mut out).len(),
        0,
        "unit#2 is still running"
    );

    finish(&mut run, &out, "unit#2", ShardOutcome::Passed);
    assert_eq!(
        ready(&mut run, &mut out).len(),
        0,
        "lint#1 of the same gate is still running"
    );

    // lint passing readies e2e too, but the waiting serial shard goes first and alone.
    finish(&mut run, &out, "lint#1", ShardOutcome::Passed);
    assert_eq!(ready(&mut run, &mut out), ["unit#serial"]);
    assert_eq!(ready(&mut run, &mut out).len(), 0);

    let serial = run.shard(out["unit#serial"]).unwrap();
    assert!(serial.exclusive());
    assert_eq!((serial.shard, serial.of), (3, 3));

    let followups = finish(&mut run, &out, "unit#serial", ShardOutcome::Passed);
    assert_eq!(followups.steps, [ended("unit", Outcome::Passed)]);
    assert_eq!(ready(&mut run, &mut out), ["e2e#1"]);
    let followups = finish(&mut run, &out, "e2e#1", ShardOutcome::Passed);
    assert_eq!(followups.finished, Some(Outcome::Passed));
}

#[test]
fn a_failing_serial_shard_fails_its_step_without_a_guard_rerun() {
    let mut run = GateRun::new(plan(SERIAL_STEP, "all", 3, SERIAL_U2), context(3));
    let mut out = BTreeMap::new();
    ready(&mut run, &mut out);
    for shard in ["unit#1", "unit#2", "lint#1"] {
        finish(&mut run, &out, shard, ShardOutcome::Passed);
    }
    assert_eq!(ready(&mut run, &mut out), ["unit#serial"]);

    let followups = finish(&mut run, &out, "unit#serial", ShardOutcome::Failed(1));

    assert_eq!(followups.guard.len(), 0);
    assert_eq!(followups.steps, [ended("unit", Outcome::Failed)]);
    assert_eq!(ready(&mut run, &mut out), ["e2e#1"]);
    let followups = finish(&mut run, &out, "e2e#1", ShardOutcome::Passed);
    assert_eq!(followups.finished, Some(Outcome::Failed));
}

/// `u2` holds the only shard besides the serial one, so its failure is split first.
#[test]
fn the_serial_lane_waits_for_the_parts_of_a_failed_shard_and_goes_before_what_runs_alone() {
    let text = SERIAL_STEP.replace(
        "units = [\"go:./...\"]",
        "units = [\"go:./...\"]\nshards = 1",
    );
    let mut run = GateRun::new(plan(&text, "all", 3, SERIAL_U2), context(3));
    let mut out = BTreeMap::new();
    assert_eq!(ready(&mut run, &mut out), ["unit#1", "lint#1"]);
    finish(&mut run, &out, "unit#1", ShardOutcome::Failed(1));
    assert_eq!(
        ready(&mut run, &mut out),
        ["unit#split:./u0", "unit#split:./u1"]
    );
    finish(&mut run, &out, "lint#1", ShardOutcome::Passed);
    finish(&mut run, &out, "unit#split:./u0", ShardOutcome::Failed(1));
    assert_eq!(ready(&mut run, &mut out).len(), 0, "a part is still out");

    let followups = finish(&mut run, &out, "unit#split:./u1", ShardOutcome::Passed);

    assert_eq!(followups.steps, []);
    assert_eq!(ready(&mut run, &mut out), ["unit#serial"]);
    finish(&mut run, &out, "unit#serial", ShardOutcome::Passed);
    assert_eq!(ready(&mut run, &mut out), ["unit#guard:./u0"]);
}

const ONE_STEP: &str = r#"
version = 1

[steps.unit]
run = "make unit"
rerunnable = true

[gates]
unit = ["unit"]
"#;

#[test]
fn a_shard_stopped_for_pressure_is_requeued_up_to_max_requeues() {
    let mut run = GateRun::new(plan(ONE_STEP, "unit", 0, "version = 1\n"), context(3));
    let mut out = BTreeMap::new();

    for attempt in 1..=3 {
        let specs = run.ready_shards();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].attempt, attempt);
        let followups = run.on_shard_finished(specs[0].id, ShardOutcome::Stopped);
        assert_eq!(
            followups.retry,
            Some(Retry {
                id: specs[0].id,
                raise_memory: false
            })
        );
        assert_eq!(followups.finished, None);
    }
    assert_eq!(ready(&mut run, &mut out), ["unit#1"]);
    assert_eq!(run.shard(out["unit#1"]).unwrap().attempt, 4);

    let followups = finish(&mut run, &out, "unit#1", ShardOutcome::Stopped);

    assert_eq!(followups.retry, None);
    assert_eq!(followups.finished, Some(Outcome::ResourceInterrupted));
    let result = run.result();
    assert_eq!(result.exit_code, Some(71));
    assert_eq!(result.steps[0].shards[0].attempts, 4);
    assert_eq!(result.resource_interruptions.len(), 1);
    assert_eq!(result.resource_interruptions[0].kind, "pressure");
}

#[test]
fn with_no_requeues_allowed_the_first_stop_interrupts() {
    let mut run = GateRun::new(plan(ONE_STEP, "unit", 0, "version = 1\n"), context(0));
    let mut out = BTreeMap::new();
    ready(&mut run, &mut out);

    let followups = finish(&mut run, &out, "unit#1", ShardOutcome::Stopped);

    assert_eq!(followups.retry, None);
    assert_eq!(followups.finished, Some(Outcome::ResourceInterrupted));
}

#[test]
fn a_memory_cap_requeues_once_with_a_raised_prior() {
    let mut run = GateRun::new(plan(ONE_STEP, "unit", 0, "version = 1\n"), context(0));
    let mut out = BTreeMap::new();
    ready(&mut run, &mut out);
    let cap = || ShardOutcome::Interrupted {
        kind: InterruptKind::MemoryCap,
        detail: "memory.max reached".into(),
    };

    let followups = finish(&mut run, &out, "unit#1", cap());
    assert_eq!(
        followups.retry,
        Some(Retry {
            id: out["unit#1"],
            raise_memory: true
        })
    );
    let again = run.ready_shards();
    assert_eq!(again.len(), 1);
    assert!(again[0].raise_memory);
    assert_eq!(again[0].attempt, 2);

    let followups = finish(&mut run, &out, "unit#1", cap());
    assert_eq!(followups.retry, None);
    assert_eq!(followups.finished, Some(Outcome::ResourceInterrupted));
    assert_eq!(
        run.result().resource_interruptions,
        [ResourceInterruption {
            step: "unit".into(),
            shard: 1,
            kind: "memory_cap".into(),
            detail: "memory.max reached".into(),
        }]
    );
}

#[test]
fn a_setup_failure_interrupts_without_a_retry() {
    let mut run = GateRun::new(plan(ONE_STEP, "unit", 0, "version = 1\n"), context(3));
    let mut out = BTreeMap::new();
    ready(&mut run, &mut out);

    let followups = finish(
        &mut run,
        &out,
        "unit#1",
        ShardOutcome::Interrupted {
            kind: InterruptKind::Setup,
            detail: "setup exited 3".into(),
        },
    );

    assert_eq!(followups.retry, None);
    assert_eq!(followups.finished, Some(Outcome::ResourceInterrupted));
}

#[test]
fn a_lost_shard_is_requeued_only_when_rerunnable_and_nothing_of_it_is_left() {
    let lost = |kind| ShardOutcome::Interrupted {
        kind,
        detail: "daemon restarted".into(),
    };
    let mut run = GateRun::new(plan(ONE_STEP, "unit", 0, "version = 1\n"), context(3));
    let mut out = BTreeMap::new();
    ready(&mut run, &mut out);
    let followups = finish(&mut run, &out, "unit#1", lost(InterruptKind::Lost));
    assert!(followups.retry.is_some());

    let once = ONE_STEP.replace("rerunnable = true\n", "");
    for (declaration, kind) in [
        (once.as_str(), InterruptKind::Lost),
        (once.as_str(), InterruptKind::LostUnproven),
        (ONE_STEP, InterruptKind::LostUnproven),
    ] {
        let mut run = GateRun::new(plan(declaration, "unit", 0, "version = 1\n"), context(3));
        let mut out = BTreeMap::new();
        ready(&mut run, &mut out);
        let followups = finish(&mut run, &out, "unit#1", lost(kind));
        assert_eq!(followups.retry, None, "{kind:?}");
        assert_eq!(followups.finished, Some(Outcome::ResourceInterrupted));
        assert_eq!(run.result().resource_interruptions[0].kind, "lost");
    }
}

#[test]
fn a_timed_out_shard_is_a_failure() {
    let mut run = GateRun::new(plan(ONE_STEP, "unit", 0, "version = 1\n"), context(3));
    let mut out = BTreeMap::new();
    ready(&mut run, &mut out);

    let followups = finish(&mut run, &out, "unit#1", ShardOutcome::TimedOut);

    assert_eq!(followups.retry, None);
    assert_eq!(followups.finished, Some(Outcome::Failed));
    let result = run.result();
    assert_eq!(result.steps[0].shards[0].outcome, Some(Outcome::Failed));
    assert_eq!(result.steps[0].shards[0].exit_code, None);
    assert_eq!(result.resource_interruptions.len(), 0);
}

#[test]
fn cancelling_stops_running_shards_and_cancels_the_rest() {
    let mut run = GateRun::new(plan(CHAIN, "all", 0, "version = 1\n"), context(3));
    let mut out = BTreeMap::new();
    ready(&mut run, &mut out);

    let followups = run.cancel(CancelReason::Cancelled);
    assert_eq!(followups.stop, [out["install#1"], out["lint#1"]]);
    assert_eq!(followups.finished, None);
    assert_eq!(ready(&mut run, &mut out).len(), 0);

    finish(&mut run, &out, "install#1", ShardOutcome::Cancelled);
    let followups = finish(&mut run, &out, "lint#1", ShardOutcome::Passed);

    assert_eq!(followups.finished, Some(Outcome::Cancelled));
    let result = run.result();
    assert_eq!(result.exit_code, Some(130));
    assert_eq!(result.steps[1].shards[0].outcome, Some(Outcome::Cancelled));
    assert_eq!(result.steps[3].outcome, Some(Outcome::Passed));
    assert_eq!(run.cancel(CancelReason::Deadline), Followups::default());
}

#[test]
fn a_deadline_ends_the_gate_with_the_deadline_outcome() {
    let mut run = GateRun::new(plan(ONE_STEP, "unit", 0, "version = 1\n"), context(3));
    let mut out = BTreeMap::new();
    ready(&mut run, &mut out);

    run.cancel(CancelReason::Deadline);
    let followups = finish(&mut run, &out, "unit#1", ShardOutcome::Cancelled);

    assert_eq!(followups.finished, Some(Outcome::Deadline));
    assert_eq!(run.result().exit_code, Some(124));
}

const RERUNNABLE_UNIT_STEP: &str = r#"
version = 1

[steps.unit]
run = "go test {units}"
units = ["go:./..."]
rerunnable = true

[gates]
unit = ["unit"]
"#;

fn assert_late_report_finishes_gate(reason: CancelReason, expected: Outcome, report: ShardOutcome) {
    let plan = plan(RERUNNABLE_UNIT_STEP, "unit", 1, "version = 1\n");
    let mut run = GateRun::new(plan, context(3));
    let [shard]: [ShardSpec; 1] = run.ready_shards().try_into().expect("one running shard");

    let cancelled = run.cancel(reason);
    assert_eq!(cancelled.stop, [shard.id]);
    assert_eq!(cancelled.finished, None);

    let followups = run.on_shard_finished(shard.id, report);

    assert!(
        run.is_finished(),
        "late report left work pending: {followups:?}"
    );
    assert_eq!(run.outcome(), Some(expected));
    assert_eq!(followups.finished, Some(expected));
    assert_eq!(followups.guard, []);
    assert_eq!(followups.retry, None);
    assert_eq!(run.ready_shards(), []);
    assert!(
        run.result()
            .steps
            .iter()
            .flat_map(|step| &step.shards)
            .all(|shard| shard.outcome.is_some())
    );
}

macro_rules! late_shard_report_tests {
    ($cancelled:ident, $deadline:ident, $report:expr) => {
        #[test]
        fn $cancelled() {
            assert_late_report_finishes_gate(CancelReason::Cancelled, Outcome::Cancelled, $report);
        }

        #[test]
        fn $deadline() {
            assert_late_report_finishes_gate(CancelReason::Deadline, Outcome::Deadline, $report);
        }
    };
}

late_shard_report_tests!(
    a_failed_shard_finishes_after_cancel,
    a_failed_shard_finishes_after_deadline,
    ShardOutcome::Failed(1)
);
late_shard_report_tests!(
    a_timed_out_shard_finishes_after_cancel,
    a_timed_out_shard_finishes_after_deadline,
    ShardOutcome::TimedOut
);
late_shard_report_tests!(
    a_stopped_shard_finishes_after_cancel,
    a_stopped_shard_finishes_after_deadline,
    ShardOutcome::Stopped
);
late_shard_report_tests!(
    a_memory_capped_shard_finishes_after_cancel,
    a_memory_capped_shard_finishes_after_deadline,
    ShardOutcome::Interrupted {
        kind: InterruptKind::MemoryCap,
        detail: "memory.max reached".into(),
    }
);
late_shard_report_tests!(
    a_rerunnable_lost_shard_finishes_after_cancel,
    a_rerunnable_lost_shard_finishes_after_deadline,
    ShardOutcome::Interrupted {
        kind: InterruptKind::Lost,
        detail: "daemon restarted".into(),
    }
);

#[test]
fn a_shard_reported_cancelled_cancels_its_gate() {
    let mut run = GateRun::new(plan(CHAIN, "all", 0, "version = 1\n"), context(3));
    let mut out = BTreeMap::new();
    ready(&mut run, &mut out);

    let followups = finish(&mut run, &out, "install#1", ShardOutcome::Cancelled);

    assert_eq!(followups.stop, [out["lint#1"]]);
    assert_eq!(ready(&mut run, &mut out).len(), 0);
    let followups = finish(&mut run, &out, "lint#1", ShardOutcome::Cancelled);
    assert_eq!(followups.finished, Some(Outcome::Cancelled));
}

#[test]
fn duplicate_unknown_and_unstarted_reports_change_nothing() {
    let mut run = GateRun::new(plan(CHAIN, "all", 0, "version = 1\n"), context(3));
    let mut out = BTreeMap::new();
    ready(&mut run, &mut out);
    let before = run.result();

    assert_eq!(
        run.on_shard_finished(ShardId(99), ShardOutcome::Passed),
        Followups::default()
    );
    // Shard 1 is unit's, which has not been handed out.
    assert_eq!(
        run.on_shard_finished(ShardId(1), ShardOutcome::Failed(1)),
        Followups::default()
    );
    assert_eq!(run.result(), before);

    finish(&mut run, &out, "install#1", ShardOutcome::Passed);
    let after = run.result();
    assert_eq!(
        finish(&mut run, &out, "install#1", ShardOutcome::Failed(1)),
        Followups::default()
    );
    assert_eq!(run.result(), after);
}

#[test]
fn the_fallback_step_runs_as_the_whole_gate() {
    let lister = FakeGo(0);
    let argv = vec!["make".to_owned(), "check".to_owned()];
    let serial =
        SerialFile::parse("version = 1\n", Path::new("/repo/airspace.serial.toml")).unwrap();
    let source = GateSource {
        repo_root: Path::new("/repo"),
        decl: None,
        fallback_argv: Some(&argv),
        go: &lister,
    };
    let plan = GatePlan::build(
        &source,
        &serial,
        "check",
        &GateOptions::default(),
        &|_: &str, _: &str| None,
        &config(),
        ROOM,
    )
    .unwrap();
    let mut run = GateRun::new(plan, context(3));
    let mut out = BTreeMap::new();

    assert_eq!(ready(&mut run, &mut out), ["check#1"]);
    let followups = finish(&mut run, &out, "check#1", ShardOutcome::Failed(2));

    assert_eq!(
        followups.guard.len(),
        0,
        "the fallback step has no units to guard"
    );
    assert_eq!(followups.finished, Some(Outcome::Failed));
}
