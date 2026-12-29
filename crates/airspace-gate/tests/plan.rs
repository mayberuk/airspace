use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use airspace_decl::{GoLister, RepoDecl, SerialFile, Substitution, parse_repo};
use airspace_gate::{
    GateOptions, GatePlan, GateSource, PlanError, PortLease, Program, Room, ShardEnv, ShardId,
    ShardKind,
};
use airspace_model::{Amounts, GateConfig, Guard, ManifestShard, ThreadRange};
use proptest::prelude::*;

const REPO: &str = "/repo";

struct FakeGo(BTreeMap<&'static str, Vec<String>>);

impl GoLister for FakeGo {
    fn list(
        &self,
        dir: &Path,
        pattern: &str,
        _env: &std::collections::BTreeMap<String, String>,
    ) -> io::Result<Vec<PathBuf>> {
        let packages = self
            .0
            .get(pattern)
            .unwrap_or_else(|| panic!("unexpected go list pattern {pattern}"));
        Ok(packages.iter().map(|name| dir.join(name)).collect())
    }
}

fn packages(count: usize) -> Vec<String> {
    (0..count).map(|index| format!("u{index:02}")).collect()
}

fn go(count: usize) -> FakeGo {
    FakeGo(BTreeMap::from([("./...", packages(count))]))
}

fn decl(text: &str) -> RepoDecl {
    parse_repo(text, Path::new("/repo/airspace.toml")).expect("valid airspace.toml")
}

fn serial(text: &str) -> SerialFile {
    SerialFile::parse(text, Path::new("/repo/airspace.serial.toml")).expect("valid serial file")
}

fn no_serial() -> SerialFile {
    serial("version = 1\n")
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

fn unknown(_: &str, _: &str) -> Option<airspace_gate::UnitTime> {
    None
}

fn units(list: &[&str]) -> Vec<String> {
    list.iter().map(|unit| (*unit).to_owned()).collect()
}

const UNIT_STEP: &str = r#"
version = 1

[steps.install]
run = "make install"

[steps.unit]
run = "go test {units}"
needs = ["install"]
units = ["go:./..."]

[gates]
unit = ["unit"]
"#;

fn build(
    decl: &RepoDecl,
    lister: &FakeGo,
    serial: &SerialFile,
    options: &GateOptions,
    durations: &dyn airspace_gate::DurationLookup,
    config: &GateConfig,
) -> Result<GatePlan, PlanError> {
    let source = GateSource {
        repo_root: Path::new(REPO),
        decl: Some(decl),
        fallback_argv: None,
        go: lister,
    };
    let room = Room {
        host_threads: 32,
        usable_threads: 1,
    };
    GatePlan::build(&source, serial, "unit", options, durations, config, room)
}

#[test]
fn shards_go_longest_first_and_marked_files_run_alone_with_room_left_for_the_rest() {
    let serial = serial(
        "version = 1\n[[serial]]\nstep = 'unit'\nunit = './u04'\nreason = 'r'\nsince = 2026-12-10\n",
    );
    let times = |step: &str, unit: &str| {
        assert_eq!(step, "unit");
        let seconds = match unit {
            "./u00" => 2,
            "./u01" => 3,
            "./u02" => 7,
            "./u03" => 9,
            "./u04" => 20,
            _ => panic!("unexpected unit {unit}"),
        };
        Some(airspace_gate::UnitTime {
            time: Duration::from_secs(seconds),
            alone: unit != "./u03",
        })
    };
    for (max_shards, expected) in [
        (1, vec![vec!["./u00", "./u01", "./u02", "./u03"]]),
        (
            3,
            vec![vec!["./u00", "./u03"], vec!["./u02"], vec!["./u01"]],
        ),
        (
            4,
            vec![vec!["./u03"], vec!["./u02"], vec!["./u01"], vec!["./u00"]],
        ),
    ] {
        let plan = build(
            &decl(UNIT_STEP),
            &go(5),
            &serial,
            &GateOptions::default(),
            &times,
            &GateConfig {
                max_shards,
                ..config()
            },
        )
        .unwrap();
        let (last, parallel) = plan.steps[1].shards.split_last().unwrap();
        assert_eq!(
            (last.kind, &last.units),
            (ShardKind::Serial, &units(&["./u04"]))
        );
        assert_eq!(
            parallel
                .iter()
                .map(|s| s.units.as_slice())
                .collect::<Vec<_>>(),
            expected
        );
        assert!(parallel.iter().all(|s| s.kind == ShardKind::Parallel));
    }
}

#[test]
fn measured_durations_of_ten_targets_plan_ten_shards() {
    let decl = decl(UNIT_STEP);
    let lister = go(20);
    let durations = |step: &str, unit: &str| {
        assert_eq!(step, "unit");
        let index: u64 = unit.trim_start_matches("./u").parse().unwrap();
        Some(airspace_gate::UnitTime {
            time: Duration::from_secs(if index < 10 { 50 } else { 10 }),
            alone: false,
        })
    };

    let plan = build(
        &decl,
        &lister,
        &no_serial(),
        &GateOptions::default(),
        &durations,
        &config(),
    )
    .unwrap();

    let step = &plan.steps[1];
    assert_eq!(step.id, "unit");
    assert_eq!(step.shards.len(), 10);
    for (index, shard) in step.shards.iter().enumerate() {
        // One 50 s unit and one 10 s unit per shard is the only 60 s split.
        let expected = units(&[&format!("./u{index:02}"), &format!("./u{:02}", index + 10)]);
        assert_eq!(shard.units, expected);
        assert_eq!(shard.shard, u32::try_from(index + 1).unwrap());
        assert_eq!(shard.of, 10);
        assert_eq!(shard.kind, ShardKind::Parallel);
    }
}

#[test]
fn the_shard_count_is_bounded_by_max_shards() {
    let decl = decl(UNIT_STEP);
    let lister = go(20);
    let durations = |_: &str, _: &str| {
        Some(airspace_gate::UnitTime {
            time: Duration::from_secs(30),
            alone: false,
        })
    };
    let config = GateConfig {
        max_shards: 4,
        ..config()
    };

    let plan = build(
        &decl,
        &lister,
        &no_serial(),
        &GateOptions::default(),
        &durations,
        &config,
    )
    .unwrap();

    assert_eq!(plan.steps[1].shards.len(), 4);
    assert!(plan.steps[1].shards.iter().all(|shard| shard.of == 4));
}

#[test]
fn unknown_unit_durations_default_to_unknown_unit_duration() {
    let decl = decl(UNIT_STEP);
    let lister = go(24);

    // 24 units at the 5 s default make 120 s, two 60 s targets.
    let plan = build(
        &decl,
        &lister,
        &no_serial(),
        &GateOptions::default(),
        &unknown,
        &config(),
    )
    .unwrap();
    assert_eq!(plan.steps[1].shards.len(), 2);

    let config = GateConfig {
        unknown_unit_duration: Duration::from_secs(10),
        ..config()
    };
    let plan = build(
        &decl,
        &lister,
        &no_serial(),
        &GateOptions::default(),
        &unknown,
        &config,
    )
    .unwrap();
    assert_eq!(plan.steps[1].shards.len(), 4);
}

#[test]
fn the_repo_shard_target_overrides_the_machine_one() {
    let decl = decl(&UNIT_STEP.replace(
        "version = 1\n",
        "version = 1\n[defaults]\nshard_target = \"30s\"\n",
    ));
    let lister = go(24);

    let plan = build(
        &decl,
        &lister,
        &no_serial(),
        &GateOptions::default(),
        &unknown,
        &config(),
    )
    .unwrap();

    assert_eq!(plan.steps[1].shards.len(), 4);
}

#[test]
fn a_step_shard_count_caps_the_plan() {
    let decl = decl(&UNIT_STEP.replace("units = [", "shards = 2\nunits = ["));
    let lister = go(20);
    let durations = |_: &str, _: &str| {
        Some(airspace_gate::UnitTime {
            time: Duration::from_secs(30),
            alone: false,
        })
    };

    let plan = build(
        &decl,
        &lister,
        &no_serial(),
        &GateOptions::default(),
        &durations,
        &config(),
    )
    .unwrap();

    assert_eq!(plan.steps[1].shards.len(), 2);
}

#[test]
fn a_step_shard_range_raises_a_small_plan_to_its_minimum() {
    let decl = decl(&UNIT_STEP.replace("units = [", "shards = \"3..5\"\nunits = ["));
    let lister = go(6);

    // 30 s of units would otherwise be one shard.
    let plan = build(
        &decl,
        &lister,
        &no_serial(),
        &GateOptions::default(),
        &unknown,
        &config(),
    )
    .unwrap();

    assert_eq!(plan.steps[1].shards.len(), 3);
}

#[test]
fn serial_units_move_to_one_serial_shard_after_the_parallel_ones() {
    let decl = decl(UNIT_STEP);
    let lister = go(24);
    let serial = serial(
        r#"version = 1

[[serial]]
step = "unit"
unit = "./u07"
reason = "fails beside others"
since = 2026-12-10

[[serial]]
step = "unit"
unit = "./u03"
reason = "fails beside others"
since = 2026-12-10

[[serial]]
step = "unit"
unit = "./gone"
reason = "no longer a unit"
since = 2026-12-10

[[serial]]
step = "install"
unit = "./u01"
reason = "another step"
since = 2026-12-10
"#,
    );

    let plan = build(
        &decl,
        &lister,
        &serial,
        &GateOptions::default(),
        &unknown,
        &config(),
    )
    .unwrap();

    let shards = &plan.steps[1].shards;
    // 22 parallel units at 5 s make 110 s, two shards, then the serial shard.
    assert_eq!(shards.len(), 3);
    let last = &shards[2];
    assert_eq!(last.kind, ShardKind::Serial);
    assert_eq!(last.units, units(&["./u03", "./u07"]));
    assert_eq!((last.shard, last.of), (3, 3));
    assert!(last.exclusive());
    let mut parallel: Vec<String> = shards[..2]
        .iter()
        .inspect(|shard| assert_eq!(shard.kind, ShardKind::Parallel))
        .flat_map(|shard| shard.units.clone())
        .collect();
    parallel.sort();
    let mut expected: Vec<String> = packages(24)
        .into_iter()
        .filter(|name| name != "u03" && name != "u07")
        .map(|name| format!("./{name}"))
        .collect();
    expected.sort();
    assert_eq!(parallel, expected);
    assert_eq!(plan.steps[0].shards[0].kind, ShardKind::Parallel);
}

#[test]
fn a_step_whose_units_are_all_serial_has_only_the_serial_shard() {
    let decl = decl(UNIT_STEP);
    let lister = go(1);
    let serial = serial(
        "version = 1\n[[serial]]\nstep = \"unit\"\nunit = \"./u00\"\nreason = \"r\"\nsince = 2026-12-10\n",
    );

    let plan = build(
        &decl,
        &lister,
        &serial,
        &GateOptions::default(),
        &unknown,
        &config(),
    )
    .unwrap();

    let shards = &plan.steps[1].shards;
    assert_eq!(shards.len(), 1);
    assert_eq!(shards[0].kind, ShardKind::Serial);
    assert_eq!((shards[0].shard, shards[0].of), (1, 1));
}

#[test]
fn the_gate_runs_needs_first_and_narrows_to_named_steps() {
    let text = r#"
version = 1

[steps.install]
run = "make install"

[steps.vet]
run = "go vet"

[steps.unit]
run = "go test"
needs = ["install"]

[gates]
unit = ["vet", "unit"]
"#;
    let decl = decl(text);
    let lister = go(0);

    let plan = build(
        &decl,
        &lister,
        &no_serial(),
        &GateOptions::default(),
        &unknown,
        &config(),
    )
    .unwrap();
    let ids: Vec<&str> = plan.steps.iter().map(|step| step.id.as_str()).collect();
    assert_eq!(ids, ["vet", "install", "unit"]);
    assert_eq!(plan.steps[2].needs, ["install"]);
    assert_eq!(plan.gate, "unit");

    let options = GateOptions {
        steps: vec!["unit".into()],
        ..GateOptions::default()
    };
    let plan = build(&decl, &lister, &no_serial(), &options, &unknown, &config()).unwrap();
    let ids: Vec<&str> = plan.steps.iter().map(|step| step.id.as_str()).collect();
    assert_eq!(ids, ["install", "unit"]);

    let options = GateOptions {
        steps: vec!["lint".into()],
        ..GateOptions::default()
    };
    assert_eq!(
        build(&decl, &lister, &no_serial(), &options, &unknown, &config()),
        Err(PlanError::UnknownStep {
            gate: "unit".into(),
            step: "lint".into()
        })
    );
}

#[test]
fn a_step_without_units_runs_as_one_shard() {
    let decl = decl(UNIT_STEP);
    let lister = go(3);

    let plan = build(
        &decl,
        &lister,
        &no_serial(),
        &GateOptions::default(),
        &unknown,
        &config(),
    )
    .unwrap();

    let install = &plan.steps[0];
    assert_eq!(install.shards.len(), 1);
    assert_eq!(install.shards[0].units.len(), 0);
    assert_eq!((install.shards[0].shard, install.shards[0].of), (1, 1));
    assert_eq!(
        install.shards[0].program,
        Program::Shell("make install".into())
    );
}

#[test]
fn unit_patterns_matching_nothing_are_refused() {
    let decl = decl(UNIT_STEP);
    let lister = go(0);

    assert_eq!(
        build(
            &decl,
            &lister,
            &no_serial(),
            &GateOptions::default(),
            &unknown,
            &config()
        ),
        Err(PlanError::NoUnits {
            step: "unit".into()
        })
    );
}

const STEP_SETTINGS: &str = r#"
version = 1

[defaults]
threads = "1..2"
timeout = "10m"

[resources.mysql]
setup = "make db {name}"

[resources.e2e-ports]
ports = 4

[steps.unit]
run = "go test {units} -p {threads}"
units = ["go:./..."]
uses = ["mysql", "e2e-ports"]
threads = "2..6"
request = { cpu = 0.5, memory = "2GiB" }
limit = { cpu = 4, memory = "3GiB" }
env = { PORT = "{port_base}" }
dir = "svc"
timeout = "20m"
rerunnable = true

[steps.lint]
run = "make lint"

[gates]
unit = ["unit", "lint"]
"#;

#[test]
fn requests_and_limits_apply_only_to_the_step_that_declares_them() {
    let decl = decl(STEP_SETTINGS);
    let unit_step = &decl.steps["unit"];
    assert_eq!(
        unit_step.request,
        Amounts {
            cpu: Some(0.5),
            memory: Some(2 << 30),
        }
    );
    assert_eq!(
        unit_step.limit,
        Amounts {
            cpu: Some(4.0),
            memory: Some(3 << 30),
        }
    );
    assert_eq!(decl.steps["lint"].request, Amounts::default());
    assert_eq!(decl.steps["lint"].limit, Amounts::default());
}

#[test]
fn shard_specs_carry_the_step_settings() {
    let decl = decl(STEP_SETTINGS);
    let lister = go(2);
    let options = GateOptions {
        seed: 4242,
        ..GateOptions::default()
    };
    let source = GateSource {
        repo_root: Path::new(REPO),
        decl: Some(&decl),
        fallback_argv: None,
        go: &lister,
    };

    let room = Room {
        host_threads: 4,
        usable_threads: 1,
    };
    let plan = GatePlan::build(
        &source,
        &no_serial(),
        "unit",
        &options,
        &unknown,
        &config(),
        room,
    )
    .unwrap();

    let unit = &plan.steps[0].shards[0];
    assert_eq!(unit.step, "unit");
    assert_eq!(unit.units, units(&["./u00", "./u01"]));
    assert_eq!(unit.threads, ThreadRange { min: 2, max: 4 });
    assert_eq!(unit.uses, ["mysql", "e2e-ports"]);
    assert_eq!(unit.mem_prior, Some(2 << 30));
    assert!(unit.rerunnable);
    assert!(!unit.raise_memory);
    assert_eq!(unit.timeout, Duration::from_secs(1200));
    assert_eq!(unit.seed, 4242);
    assert_eq!(unit.attempt, 0);
    assert_eq!(
        unit.program,
        Program::Shell("go test {units} -p {threads}".into())
    );
    assert_eq!(unit.dir, PathBuf::from("svc"));
    assert_eq!(
        unit.env,
        ShardEnv::Declared(BTreeMap::from([("PORT".into(), "{port_base}".into())]))
    );
    assert_eq!(unit.ports, PortLease::Any);

    let lint = &plan.steps[1].shards[0];
    assert_eq!(lint.threads, ThreadRange { min: 1, max: 2 });
    assert_eq!(lint.timeout, Duration::from_secs(600));
    assert!(!lint.rerunnable);
    assert_eq!(lint.mem_prior, None);
    assert_eq!(lint.step, "lint");
    assert_eq!(lint.id, ShardId(1));
    assert_eq!(unit.id, ShardId(0));

    let stored = unit.manifest(BTreeMap::new(), BTreeMap::new());
    let repro = airspace_gate::plan_repro(&source, "unit", &stored, &config(), room).unwrap();
    let repeated = &repro.steps[0].shards[0];
    assert_eq!(repeated.step, "unit");
    assert_eq!(repeated.mem_prior, Some(2 << 30));
}

#[test]
fn threads_and_timeout_fall_back_to_one_thread_and_the_machine_timeout() {
    let decl = decl(UNIT_STEP);
    let lister = go(1);

    let plan = build(
        &decl,
        &lister,
        &no_serial(),
        &GateOptions::default(),
        &unknown,
        &config(),
    )
    .unwrap();

    let install = &plan.steps[0].shards[0];
    assert_eq!(install.threads, ThreadRange { min: 1, max: 1 });
    assert_eq!(install.timeout, Duration::from_secs(1800));
}

#[test]
fn the_guard_comes_from_the_options_then_the_repo_then_the_machine() {
    let lister = go(1);
    let plain = decl(UNIT_STEP);
    let report = decl(&UNIT_STEP.replace(
        "version = 1\n",
        "version = 1\n[defaults]\nguard = \"report\"\n",
    ));
    let override_off = GateOptions {
        guard: Some(Guard::Off),
        ..GateOptions::default()
    };
    let machine_report = GateConfig {
        guard: Guard::Report,
        ..config()
    };
    let defaults = GateOptions::default();
    let empty = no_serial();

    let guard = |decl: &RepoDecl, options: &GateOptions, config: &GateConfig| {
        build(decl, &lister, &empty, options, &unknown, config)
            .unwrap()
            .guard
    };
    assert_eq!(guard(&plain, &defaults, &config()), Guard::Write);
    assert_eq!(guard(&plain, &defaults, &machine_report), Guard::Report);
    assert_eq!(guard(&report, &defaults, &config()), Guard::Report);
    assert_eq!(guard(&report, &override_off, &config()), Guard::Off);
    assert_eq!(
        build(&plain, &lister, &empty, &defaults, &unknown, &config())
            .unwrap()
            .guard_max_units,
        16
    );
}

fn fallback_plan(
    decl: Option<&RepoDecl>,
    argv: Option<&[String]>,
    options: &GateOptions,
) -> Result<GatePlan, PlanError> {
    let lister = go(0);
    let source = GateSource {
        repo_root: Path::new(REPO),
        decl,
        fallback_argv: argv,
        go: &lister,
    };
    GatePlan::build(
        &source,
        &no_serial(),
        "check",
        options,
        &unknown,
        &config(),
        Room {
            host_threads: 12,
            usable_threads: 4,
        },
    )
}

#[test]
fn without_a_declaration_the_fallback_command_is_one_step() {
    let argv = units(&["make", "test"]);
    let options = GateOptions {
        seed: 9,
        ..GateOptions::default()
    };

    let plan = fallback_plan(None, Some(&argv), &options).unwrap();

    assert_eq!(plan.gate, "check");
    assert_eq!(plan.steps.len(), 1);
    let step = &plan.steps[0];
    assert_eq!(step.id, "check");
    assert_eq!(step.needs.len(), 0);
    assert_eq!(step.shards.len(), 1);
    let shard = &step.shards[0];
    assert_eq!(shard.program, Program::Argv(argv));
    assert_eq!(shard.threads, ThreadRange { min: 1, max: 12 });
    assert_eq!(shard.uses.len(), 0);
    assert_eq!(shard.units.len(), 0);
    assert_eq!((shard.shard, shard.of), (1, 1));
    assert_eq!(shard.kind, ShardKind::Parallel);
    assert_eq!(shard.timeout, Duration::from_secs(1800));
    assert_eq!(shard.seed, 9);
    assert_eq!(shard.dir, PathBuf::from("."));
}

#[test]
fn an_undeclared_gate_uses_the_fallback_command() {
    let decl = decl(UNIT_STEP);
    let argv = units(&["make", "check"]);

    let plan = fallback_plan(Some(&decl), Some(&argv), &GateOptions::default()).unwrap();

    assert_eq!(plan.steps.len(), 1);
    assert_eq!(plan.steps[0].shards[0].program, Program::Argv(argv));
}

#[test]
fn an_undeclared_gate_without_a_fallback_is_refused() {
    let decl = decl(UNIT_STEP);
    let empty: Vec<String> = Vec::new();

    assert_eq!(
        fallback_plan(Some(&decl), None, &GateOptions::default()),
        Err(PlanError::UnknownGate {
            gate: "check".into()
        })
    );
    assert_eq!(
        fallback_plan(None, None, &GateOptions::default()),
        Err(PlanError::NoDeclaration {
            gate: "check".into()
        })
    );
    assert_eq!(
        fallback_plan(None, Some(&empty), &GateOptions::default()),
        Err(PlanError::NoDeclaration {
            gate: "check".into()
        })
    );
}

#[test]
fn a_fallback_gate_has_no_other_step_to_narrow_to() {
    let argv = units(&["make"]);
    let narrowed = |step: &str| GateOptions {
        steps: vec![step.to_owned()],
        ..GateOptions::default()
    };

    assert!(fallback_plan(None, Some(&argv), &narrowed("check")).is_ok());
    assert_eq!(
        fallback_plan(None, Some(&argv), &narrowed("unit")),
        Err(PlanError::UnknownStep {
            gate: "check".into(),
            step: "unit".into()
        })
    );
}

#[test]
fn the_manifest_lists_every_shard_with_its_seed() {
    let decl = decl(UNIT_STEP);
    let lister = go(24);
    let options = GateOptions {
        seed: 77,
        ..GateOptions::default()
    };

    let plan = build(&decl, &lister, &no_serial(), &options, &unknown, &config()).unwrap();
    let manifest = plan.manifest();

    let expected: Vec<ManifestShard> = plan
        .steps
        .iter()
        .flat_map(|step| &step.shards)
        .map(|shard| ManifestShard {
            step: shard.step.clone(),
            shard: shard.shard,
            of: shard.of,
            units: shard.units.clone(),
            env: BTreeMap::new(),
            generated_env_only: false,
            port_blocks: BTreeMap::new(),
            threads: shard.threads,
            seed: 77,
        })
        .collect();
    assert_eq!(manifest.len(), 3);
    assert_eq!(manifest, expected);
}

#[test]
fn a_shard_substitution_fills_what_the_plan_knows() {
    let decl = decl(UNIT_STEP);
    let lister = go(2);
    let options = GateOptions {
        seed: 5,
        ..GateOptions::default()
    };
    let plan = build(&decl, &lister, &no_serial(), &options, &unknown, &config()).unwrap();

    let unit = plan.steps[1].shards[0].substitution(Path::new(REPO));
    assert_eq!(
        unit,
        Substitution {
            units: Some(units(&["./u00", "./u01"])),
            shard: Some(1),
            shards: Some(1),
            repo: Some(PathBuf::from(REPO)),
            seed: Some(5),
            ..Substitution::default()
        }
    );
    assert_eq!(
        plan.steps[0].shards[0].substitution(Path::new(REPO)).units,
        None
    );
}

/// Plans the `unit` step over files of the given seconds, on a 32-thread host.
fn plan_files(
    text: &str,
    seconds: &[u64],
    usable_threads: u32,
    serial: &SerialFile,
) -> Vec<airspace_gate::ShardSpec> {
    let decl = decl(text);
    let lister = go(seconds.len());
    let durations = |_: &str, unit: &str| {
        let index: usize = unit.trim_start_matches("./u").parse().unwrap();
        Some(airspace_gate::UnitTime {
            time: Duration::from_secs(seconds[index]),
            alone: false,
        })
    };
    let source = GateSource {
        repo_root: Path::new(REPO),
        decl: Some(&decl),
        fallback_argv: None,
        go: &lister,
    };
    let room = Room {
        host_threads: 32,
        usable_threads,
    };
    let mut plan = GatePlan::build(
        &source,
        serial,
        "unit",
        &GateOptions::default(),
        &durations,
        &config(),
        room,
    )
    .unwrap();
    plan.steps.pop().unwrap().shards
}

fn threaded(threads: &str) -> String {
    UNIT_STEP.replace("units = [", &format!("threads = {threads}\nunits = ["))
}

fn range(min: u32, max: u32) -> ThreadRange {
    ThreadRange { min, max }
}

fn ranges(shards: &[airspace_gate::ShardSpec]) -> Vec<ThreadRange> {
    shards.iter().map(|shard| shard.threads).collect()
}

#[test]
fn a_step_is_split_for_the_usable_threads_not_the_host() {
    let short = UNIT_STEP.replace(
        "version = 1\n",
        "version = 1\n[defaults]\nshard_target = \"5s\"\n",
    );
    for (case, text, seconds, usable, batches) in [
        ("30 usable threads", UNIT_STEP, 5, 30, 15),
        ("2 usable threads", UNIT_STEP, 5, 2, 3),
        ("5 s target, 5 s files", &short, 5, 30, 30),
        ("5 s target, 2 s files", &short, 2, 30, 12),
    ] {
        let shards = plan_files(text, &[seconds; 30], usable, &no_serial());
        assert_eq!(shards.len(), batches, "{case}");
    }
}

#[test]
fn the_longest_file_is_planned_in_the_first_batch() {
    let mut seconds = [5; 23];
    seconds[7] = 40;

    let shards = plan_files(UNIT_STEP, &seconds, 30, &no_serial());

    assert_eq!(shards.len(), 15);
    assert_eq!(shards[0].shard, 1);
    assert_eq!(shards[0].units, units(&["./u07"]));
}

#[test]
fn a_batch_of_a_split_step_gets_its_share_of_the_usable_threads() {
    let longest_first = [40, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 7, 3];

    // 30 threads over 150 s is one thread for every 5 s, rounded up.
    for (case, threads, longest, long, ten, seven, three) in [
        (
            "longest file first",
            "\"1..8\"",
            0,
            range(1, 8),
            range(1, 2),
            range(1, 2),
            range(1, 1),
        ),
        (
            "longest file after a 10 s file",
            "\"1..8\"",
            1,
            range(1, 8),
            range(1, 2),
            range(1, 2),
            range(1, 1),
        ),
        (
            "minimum of four threads",
            "\"4..6\"",
            0,
            range(4, 6),
            range(4, 4),
            range(4, 4),
            range(4, 4),
        ),
        (
            "maximum of sixteen threads",
            "\"1..16\"",
            0,
            range(1, 8),
            range(1, 2),
            range(1, 2),
            range(1, 1),
        ),
        (
            "fixed thread count",
            "3",
            0,
            range(3, 3),
            range(3, 3),
            range(3, 3),
            range(3, 3),
        ),
    ] {
        let mut seconds = longest_first;
        seconds.swap(0, longest);
        let shards = plan_files(&threaded(threads), &seconds, 30, &no_serial());

        let mut expected = vec![long];
        expected.extend([ten; 10]);
        expected.extend([seven, three]);
        assert_eq!(ranges(&shards), expected, "{case}");

        let mut per_file = [ten; 13];
        per_file[longest] = long;
        per_file[11] = seven;
        per_file[12] = three;
        let expected: BTreeMap<_, _> = (0..)
            .zip(per_file)
            .map(|(index, threads)| (format!("./u{index:02}"), threads))
            .collect();
        let actual: BTreeMap<_, _> = shards
            .into_iter()
            .map(|shard| {
                let [unit] = shard.units.try_into().expect("one file per batch");
                (unit, shard.threads)
            })
            .collect();
        assert_eq!(actual, expected, "{case}");
    }

    let shards = plan_files(UNIT_STEP, &longest_first, 30, &no_serial());
    assert_eq!(ranges(&shards), [range(1, 1); 13]);
}

#[test]
fn a_step_of_one_batch_keeps_its_declared_most_threads() {
    let no_units = r#"
version = 1
[defaults]
threads = "1..16"
[steps.unit]
run = "true"
threads = "1..8"
[gates]
unit = ["unit"]
"#;
    for (case, text, seconds) in [
        (
            "with files",
            threaded("\"1..8\"").as_str(),
            [4, 4].as_slice(),
        ),
        ("without units", no_units, &[]),
    ] {
        let shards = plan_files(text, seconds, 2, &no_serial());
        assert_eq!(ranges(&shards), [range(1, 8)], "{case}");
    }
}

#[test]
fn serial_files_neither_take_a_share_nor_lose_threads() {
    let serial = serial(
        "version = 1\n[[serial]]\nstep = \"unit\"\nunit = \"./u02\"\nreason = \"r\"\nsince = 2026-12-10\n",
    );

    let shards = plan_files(&threaded("\"1..32\""), &[30, 10, 500], 8, &serial);

    // Only the 40 s that are split count: 8 threads give 6 to 30 s and 2 to 10 s.
    assert_eq!(ranges(&shards), [range(1, 6), range(1, 2), range(1, 32)]);
    assert_eq!(shards[2].kind, ShardKind::Serial);
}

#[test]
fn files_planned_at_no_time_keep_the_declared_threads() {
    let text = threaded("\"1..8\"").replace("units = [", "shards = 2\nunits = [");
    let text = text.replace("shards = 2", "shards = \"2..2\"");

    let shards = plan_files(&text, &[0, 0], 30, &no_serial());

    assert_eq!(ranges(&shards), [range(1, 8), range(1, 8)]);
}

proptest! {
    #[test]
    fn a_plan_keeps_every_file_once_and_stays_within_all_three_bounds(
        seconds in proptest::collection::vec(0u64..90, 1..24),
        usable in 0u32..64,
        min in 1u32..6,
        extra in 0u32..6,
    ) {
        let max = min + extra;
        let text = UNIT_STEP.replace("units = [", &format!("shards = \"{min}..{max}\"\nunits = ["));

        let shards = plan_files(&text, &seconds, usable, &no_serial());

        let mut planned: Vec<String> = shards.iter().flat_map(|shard| shard.units.clone()).collect();
        planned.sort();
        let expected: Vec<String> = packages(seconds.len())
            .iter()
            .map(|name| format!("./{name}"))
            .collect();
        prop_assert_eq!(planned, expected);
        let files = u32::try_from(seconds.len()).unwrap();
        let count = u32::try_from(shards.len()).unwrap();
        prop_assert!(count <= files.min(max).min(config().max_shards));
        prop_assert!(count >= files.min(min));
    }
}
