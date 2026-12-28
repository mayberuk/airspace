mod sim_support;

use std::fs;
use std::path::Path;
use std::time::Duration;

use airspace_proto::{
    GateResult, Guard, GuardResult, GuardSkip, LintFinding, Message, Outcome, PROTOCOL,
    ResourceInterruption, Response, SerialProposal, ShardResult, ShardWait, StepResult, UseSummary,
};
use sim_support::{EPOCH, GIB, Sim};

#[test]
fn gate_result_converts_to_the_wire_type() {
    let sim = gate_fixture();
    sim.host.set_snapshot(Sim::snapshot(8, 16 * GIB));
    let mut engine = sim.open();
    let request_id = engine.submit_gate(sim.gate(Guard::Report)).unwrap();
    let events = engine.attach(request_id.clone(), None).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.running(), [] as [u32; 0]);
    sim.host.set_snapshot(Sim::snapshot(0, 16 * GIB));
    sim.tick(&mut engine, 7);
    let [install] = sim.spawner.spawns().try_into().unwrap();
    assert_eq!(install.command, "printf install");
    sim.clock.advance(Duration::from_millis(3));
    sim.finish(install.pid, 0);
    sim.tick(&mut engine, 1);

    let [_, failed, passed] = sim.spawner.spawns().try_into().unwrap();
    assert_eq!(failed.command, "printf '%s' 'fail.case'");
    assert_eq!(passed.command, "printf '%s' 'pass.case'");
    sim.clock.advance(Duration::from_millis(5));
    sim.finish(failed.pid, 7);
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.running(), [passed.pid]);
    sim.clock.advance(Duration::from_millis(4));
    sim.finish(passed.pid, 0);
    sim.tick(&mut engine, 1);

    let serial = sim.spawner.spawns().pop().unwrap();
    assert_eq!(serial.command, "printf '%s' 'serial.case'");
    assert_eq!(sim.spawner.running(), [serial.pid]);
    sim.clock.advance(Duration::from_millis(6));
    sim.finish(serial.pid, 0);
    sim.tick(&mut engine, 1);
    let guard = sim.spawner.spawns().pop().unwrap();
    assert_eq!(guard.command, failed.command);
    assert_eq!(sim.spawner.running(), [guard.pid]);
    sim.clock.advance(Duration::from_millis(8));
    sim.finish(guard.pid, 0);
    sim.tick(&mut engine, 1);

    let result = events
        .try_iter()
        .find_map(|message| match message {
            Message::Response(Response::GateFinished { id, result }) => {
                assert_eq!(id, request_id.as_str());
                Some(*result)
            }
            _ => None,
        })
        .expect("terminal gate result");
    let GateResult {
        proto,
        id,
        repo,
        gate,
        outcome,
        exit_code,
        submitted_at,
        finished_at,
        wall_ms,
        waited_ms,
        steps,
        serial_proposals,
        serial_written,
        lint,
        resource_interruptions,
    } = result;

    assert_eq!(proto, PROTOCOL);
    assert_eq!(id, request_id.as_str());
    assert_eq!(repo, sim.repo.display().to_string());
    assert_eq!(gate, "default");
    assert_eq!(outcome, Outcome::Passed);
    assert_eq!(exit_code, 0);
    assert_eq!(submitted_at, EPOCH);
    assert_eq!(finished_at, "2026-12-11T00:00:00.039Z");
    assert_eq!(wall_ms, 39);
    assert_eq!(waited_ms, 7);
    assert!(!serial_written);
    assert_eq!(lint, [] as [LintFinding; 0]);
    assert_eq!(resource_interruptions, [] as [ResourceInterruption; 0]);
    assert_eq!(
        serial_proposals,
        [SerialProposal {
            step: "unit".into(),
            unit: "fail.case".into(),
            reason: "fails when run beside other shards; passes alone".into(),
            evidence: format!("gate {id}: failed in parallel, passed alone"),
            since: "2026-12-11".into(),
            note: Some(
                "A parallel-only failure may be a real race in product code, not only test interference."
                    .into()
            ),
        }]
    );
    assert_steps(
        &steps,
        &sim.state.join("runs").join(id),
        &format!("{}.log", guard.env["AIRSPACE_JOB_ID"]),
    );
}

#[test]
fn a_shard_the_guard_left_alone_is_named_with_the_reason() {
    let sim = gate_fixture();
    let mut engine = sim.open();
    let id = engine.submit_gate(sim.gate(Guard::Report)).unwrap();
    let events = engine.attach(id, None).unwrap();
    sim.tick(&mut engine, 1);
    for code in [0, 137, 0, 0] {
        sim.finish(sim.spawner.running()[0], code);
        sim.tick(&mut engine, 1);
    }

    let result = events
        .try_iter()
        .find_map(|message| match message {
            Message::Response(Response::GateFinished { result, .. }) => Some(*result),
            _ => None,
        })
        .expect("terminal gate result");
    let skips: Vec<_> = result
        .steps
        .iter()
        .map(|step| (step.step.as_str(), step.guard_skips.clone()))
        .collect();
    let skipped = GuardSkip {
        shard: 1,
        units: 1,
        reason: "not re-run: the shard was stopped by signal or could not start (exit 137)".into(),
    };
    assert_eq!(skips, [("install", vec![]), ("unit", vec![skipped])]);
    assert_eq!(result.outcome, Outcome::Failed);
}

fn gate_fixture() -> Sim {
    let sim = Sim::new("[cpu]\nwindow = '1ms'\nstart_charge = '0s'\n", None);
    sim.declaration(
        r#"
version = 1
[steps.install]
run = "printf install"
[steps.unit]
needs = ["install"]
run = "printf '%s' {units}"
units = ["*.case"]
shards = 2
[gates]
default = ["unit"]
"#,
    );
    for unit in ["fail.case", "pass.case", "serial.case"] {
        fs::write(sim.repo.join(unit), "").unwrap();
    }
    fs::write(
        sim.repo.join("airspace.serial.toml"),
        r#"
version = 1
[[serial]]
step = "unit"
unit = "serial.case"
reason = "requires exclusive execution"
since = 2026-12-10
"#,
    )
    .unwrap();
    sim
}

fn assert_steps(steps: &[StepResult], run_dir: &Path, guard_log: &str) {
    let [
        StepResult {
            step: install,
            outcome: install_outcome,
            needs: install_needs,
            wall_ms: install_wall,
            shards: install_shards,
            guard: install_guard,
            guard_skips: install_skips,
        },
        StepResult {
            step: unit,
            outcome: unit_outcome,
            needs: unit_needs,
            wall_ms: unit_wall,
            shards: unit_shards,
            guard: unit_guard,
            guard_skips: unit_skips,
        },
    ] = steps
    else {
        panic!("expected two steps, got {steps:?}");
    };
    assert_eq!(install, "install");
    assert_eq!(*install_outcome, Outcome::Passed);
    assert_eq!(install_needs, &[] as &[String]);
    assert_eq!(*install_wall, 3);
    assert_eq!(install_guard, &[] as &[GuardResult]);
    assert_eq!(install_skips, &[] as &[GuardSkip]);
    assert_eq!(unit_skips, &[] as &[GuardSkip]);
    assert_eq!(unit, "unit");
    assert_eq!(*unit_outcome, Outcome::Passed);
    assert_eq!(unit_needs, &["install"]);
    assert_eq!(*unit_wall, 26);
    let [
        GuardResult {
            unit,
            failed_in_parallel,
            passed_alone,
        },
    ] = unit_guard.as_slice()
    else {
        panic!("expected one guard result, got {unit_guard:?}");
    };
    assert_eq!(unit, "fail.case");
    assert!(*failed_in_parallel);
    assert!(*passed_alone);

    let [install] = install_shards.as_slice() else {
        panic!("expected one install shard, got {install_shards:?}");
    };
    assert_shard(
        install,
        run_dir,
        &expected_shard(1, 1, false, None, 0, 3, "install-1.log"),
        &[ShardWait {
            reason: "cpu".into(),
            ms: 7,
        }],
    );
    assert_eq!(unit_shards.len(), 4);
    for (shard, expected) in unit_shards.iter().zip([
        expected_shard(1, 3, false, Some("fail.case"), 7, 5, "unit-1.log"),
        expected_shard(2, 3, false, Some("pass.case"), 0, 10, "unit-2.log"),
        expected_shard(3, 3, true, Some("serial.case"), 0, 6, "unit-3.log"),
        expected_shard(1, 3, false, Some("fail.case"), 0, 8, guard_log),
    ]) {
        assert_shard(shard, run_dir, &expected, &[]);
    }
}

struct ExpectedShard<'a> {
    index: u32,
    of: u32,
    serial: bool,
    unit: Option<&'a str>,
    exit_code: i32,
    duration_ms: u64,
    log_name: &'a str,
}

fn expected_shard<'a>(
    index: u32,
    of: u32,
    serial: bool,
    unit: Option<&'a str>,
    exit_code: i32,
    duration_ms: u64,
    log_name: &'a str,
) -> ExpectedShard<'a> {
    ExpectedShard {
        index,
        of,
        serial,
        unit,
        exit_code,
        duration_ms,
        log_name,
    }
}

fn assert_shard(
    actual: &ShardResult,
    run_dir: &Path,
    expected: &ExpectedShard<'_>,
    expected_waits: &[ShardWait],
) {
    let ShardResult {
        shard,
        of,
        serial,
        units,
        threads,
        attempts,
        outcome,
        exit_code,
        duration_ms,
        log,
        peak_bytes,
        waits,
        used,
    } = actual;
    assert_eq!(*shard, expected.index);
    assert_eq!(*of, expected.of);
    assert_eq!(*serial, expected.serial);
    assert_eq!(units, expected.unit.as_slice());
    assert_eq!(*threads, 1);
    assert_eq!(*attempts, 1);
    assert_eq!(
        *outcome,
        if expected.exit_code == 0 {
            Outcome::Passed
        } else {
            Outcome::Failed
        }
    );
    assert_eq!(*exit_code, Some(expected.exit_code));
    assert_eq!(*duration_ms, expected.duration_ms);
    assert_eq!(Path::new(log), run_dir.join(expected.log_name));
    assert_eq!(*peak_bytes, 128 * 1024);
    assert_eq!(waits, expected_waits);
    // Without a control group nothing can be read of a command that ended before the first reading,
    // and only this one ran past one.
    let expected_use = (expected.unit == Some("pass.case")).then(|| UseSummary {
        cpu_seconds: 0.0,
        cpu_peak: 0.0,
        cpu_limit: None,
        memory_peak: 128 * 1024,
        waited_ms: expected_waits.iter().map(|wait| wait.ms).sum(),
    });
    assert_eq!(*used, expected_use, "{log}");
}
