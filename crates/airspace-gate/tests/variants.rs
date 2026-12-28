use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use airspace_decl::{GoLister, RepoDecl, SerialFile, parse_repo};
use airspace_gate::{
    GateOptions, GatePlan, GateSource, PlanError, PortLease, Program, Prove, Room, ShardEnv,
    ShardKind, SplitMix64, plan_prove, plan_repro, shuffle_units,
};
use airspace_model::{GateConfig, Guard, ManifestShard, ThreadRange};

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

const REPO: &str = r#"
version = 1

[resources.mysql]
setup = "make db {name}"

[resources.e2e-ports]
ports = 4

[steps.install]
run = "make install"

[steps.unit]
run = "go test {units}"
needs = ["install"]
units = ["go:./..."]
uses = ["mysql", "e2e-ports"]
threads = "2..6"
mem = "1GiB"
dir = "svc"
timeout = "20m"
rerunnable = true

[gates]
unit = ["unit"]
"#;

const SERIAL: &str = r#"version = 1

[[serial]]
step = "unit"
unit = "./u3"
reason = "fails beside others"
since = 2026-12-10

[[serial]]
step = "unit"
unit = "./u5"
reason = "fails beside others"
since = 2026-12-10
"#;

fn decl() -> RepoDecl {
    parse_repo(REPO, Path::new("/repo/airspace.toml")).unwrap()
}

fn serial() -> SerialFile {
    SerialFile::parse(SERIAL, Path::new("/repo/airspace.serial.toml")).unwrap()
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

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|item| (*item).to_owned()).collect()
}

#[test]
fn splitmix64_matches_the_published_reference_for_seed_zero() {
    let mut random = SplitMix64::new(0);
    assert_eq!(random.next_u64(), 0xe220_a839_7b1d_cdaf);
    assert_eq!(random.next_u64(), 0x6e78_9e6a_a1b9_65f4);
    assert_eq!(random.next_u64(), 0x06c4_5d18_8009_454f);
}

#[test]
fn shuffle_units_is_fisher_yates_over_splitmix64() {
    let mut units = strings(&["a", "b", "c", "d"]);

    shuffle_units(&mut units, 0);

    // The reference draws mod 4, 3 and 2 are 3, 0 and 1: position 3 stays, positions 2 and 0
    // swap, position 1 stays.
    assert_eq!(units, strings(&["c", "b", "a", "d"]));
}

#[test]
fn shuffle_units_permutes_and_repeats_for_the_same_seed() {
    let sorted: Vec<String> = (0..50).map(|index| format!("u{index:02}")).collect();
    for seed in [0, 1, 7, 42, u64::MAX] {
        let mut first = sorted.clone();
        shuffle_units(&mut first, seed);
        let mut again = sorted.clone();
        shuffle_units(&mut again, seed);
        assert_eq!(first, again, "seed {seed}");
        let mut back = first.clone();
        back.sort();
        assert_eq!(back, sorted, "seed {seed}");
        assert_ne!(first, sorted, "seed {seed}");
    }
    let mut one = sorted.clone();
    shuffle_units(&mut one, 1);
    let mut two = sorted.clone();
    shuffle_units(&mut two, 2);
    assert_ne!(one, two);
}

#[test]
fn shuffling_nothing_or_one_unit_changes_nothing() {
    let mut empty: Vec<String> = Vec::new();
    shuffle_units(&mut empty, 3);
    assert_eq!(empty.len(), 0);
    let mut single = strings(&["only"]);
    shuffle_units(&mut single, 3);
    assert_eq!(single, ["only"]);
}

fn prove(
    decl: Option<&RepoDecl>,
    unit: &str,
    run: u32,
    base_seed: u64,
) -> Result<GatePlan, PlanError> {
    prove_in(ROOM, decl, unit, run, base_seed)
}

fn prove_in(
    room: Room,
    decl: Option<&RepoDecl>,
    unit: &str,
    run: u32,
    base_seed: u64,
) -> Result<GatePlan, PlanError> {
    let lister = FakeGo(8);
    let source = GateSource {
        repo_root: Path::new("/repo"),
        decl,
        fallback_argv: None,
        go: &lister,
    };
    let prove = Prove {
        step: "unit",
        unit,
        run,
        base_seed,
    };
    let measured = |_: &str, unit: &str| {
        let index: u64 = unit.strip_prefix("./u")?.parse().ok()?;
        Some(airspace_gate::UnitTime {
            time: Duration::from_secs(8 + index),
            alone: false,
        })
    };
    plan_prove(&source, &serial(), &prove, &measured, &config(), room)
}

fn parallel_order(plan: &GatePlan) -> Vec<String> {
    let step = plan.steps.iter().find(|step| step.id == "unit").unwrap();
    step.shards
        .iter()
        .filter(|shard| shard.kind == ShardKind::Parallel)
        .flat_map(|shard| shard.units.clone())
        .collect()
}

#[test]
fn three_prove_runs_give_three_orders_across_measured_shards() {
    let decl = decl();
    let plans: Vec<GatePlan> = (0..3)
        .map(|run| prove(Some(&decl), "./u3", run, 42).unwrap())
        .collect();
    let orders: Vec<Vec<String>> = plans.iter().map(parallel_order).collect();

    // ./u3 is back among the parallel units; ./u5 stays in the serial lane.
    let expected = strings(&["./u0", "./u1", "./u2", "./u3", "./u4", "./u6", "./u7"]);
    for order in &orders {
        let mut sorted = order.clone();
        sorted.sort();
        assert_eq!(sorted, expected);
    }
    assert_ne!(orders[0], orders[1]);
    assert_ne!(orders[1], orders[2]);
    assert_ne!(orders[0], orders[2]);

    for (run, plan) in (0u64..).zip(&plans) {
        assert_eq!(plan.seed, 42 + run);
        assert!(
            plan.steps
                .iter()
                .flat_map(|step| &step.shards)
                .all(|shard| shard.seed == 42 + run)
        );
        assert_eq!(plan.guard, Guard::Off);
        assert_eq!(plan.gate, "unit");
        let ids: Vec<&str> = plan.steps.iter().map(|step| step.id.as_str()).collect();
        assert_eq!(ids, ["install", "unit"]);
        let unit = &plan.steps[1];
        assert_eq!(
            unit.shards
                .iter()
                .filter(|shard| shard.kind == ShardKind::Parallel)
                .count(),
            2
        );
        let serial = unit.shards.last().unwrap();
        assert_eq!(serial.kind, ShardKind::Serial);
        assert_eq!(serial.units, ["./u5"]);
    }
}

#[test]
fn a_prove_run_order_comes_from_the_base_seed_plus_the_run_index() {
    let decl = decl();
    for run in 0..3 {
        let indexed = prove(Some(&decl), "./u3", run, 42).unwrap();
        let shifted = prove(Some(&decl), "./u3", 0, 42 + u64::from(run)).unwrap();
        assert_eq!(
            parallel_order(&indexed),
            parallel_order(&shifted),
            "run {run}"
        );
    }
    let wrapped = prove(Some(&decl), "./u3", 1, u64::MAX).unwrap();
    assert_eq!(wrapped.seed, 0);
}

#[test]
fn the_same_prove_seed_gives_the_same_orders_again() {
    let decl = decl();
    let orders = |base: u64| -> Vec<Vec<String>> {
        (0..3)
            .map(|run| parallel_order(&prove(Some(&decl), "./u3", run, base).unwrap()))
            .collect()
    };

    assert_eq!(orders(42), orders(42));
    assert_ne!(orders(42), orders(1042));
}

#[test]
fn an_ordinary_gate_keeps_the_sorted_unit_order() {
    let decl = decl();
    let lister = FakeGo(8);
    let source = GateSource {
        repo_root: Path::new("/repo"),
        decl: Some(&decl),
        fallback_argv: None,
        go: &lister,
    };
    let options = GateOptions {
        seed: 42,
        ..GateOptions::default()
    };

    let plan = GatePlan::build(
        &source,
        &serial(),
        "unit",
        &options,
        &unknown,
        &config(),
        ROOM,
    )
    .unwrap();

    assert_eq!(
        parallel_order(&plan),
        strings(&["./u0", "./u1", "./u2", "./u4", "./u6", "./u7"])
    );
}

#[test]
fn a_prove_run_sizes_its_batches_to_the_usable_threads() {
    let decl = decl();
    let room = Room {
        host_threads: 8,
        usable_threads: 8,
    };

    let plan = prove_in(room, Some(&decl), "./u3", 0, 42).unwrap();

    // 79 s over 8 threads is under the 10 s floor, so eight batches fit and seven units fill seven.
    let step = plan.steps.iter().find(|step| step.id == "unit").unwrap();
    let parallel = step
        .shards
        .iter()
        .filter(|shard| shard.kind == ShardKind::Parallel);
    assert_eq!(parallel.count(), 7);
}

#[test]
fn prove_refuses_an_unknown_unit_step_or_missing_declaration() {
    let decl = decl();

    assert_eq!(
        prove(Some(&decl), "./nope", 0, 1),
        Err(PlanError::UnknownUnit {
            step: "unit".into(),
            unit: "./nope".into()
        })
    );
    assert_eq!(
        prove(None, "./u3", 0, 1),
        Err(PlanError::NoDeclaration {
            gate: "unit".into()
        })
    );
    let other = parse_repo(
        "version = 1\n[steps.lint]\nrun = \"make lint\"\n[gates]\nlint = [\"lint\"]\n",
        Path::new("/repo/airspace.toml"),
    )
    .unwrap();
    assert_eq!(
        prove(Some(&other), "./u3", 0, 1),
        Err(PlanError::UnknownStep {
            gate: "unit".into(),
            step: "unit".into()
        })
    );
}

fn stored_shard() -> ManifestShard {
    ManifestShard {
        step: "unit".into(),
        shard: 3,
        of: 6,
        units: strings(&["./b", "./a"]),
        env: BTreeMap::from([
            ("AIRSPACE_PORT_BASE".to_owned(), "20100".to_owned()),
            (
                "DSN".to_owned(),
                "mysql://airspace_unit_3/{literal}".to_owned(),
            ),
        ]),
        generated_env_only: false,
        port_blocks: BTreeMap::from([("e2e-ports".to_owned(), 20_100)]),
        threads: ThreadRange { min: 2, max: 4 },
        seed: 77,
    }
}

#[test]
fn a_repro_plan_reproduces_the_stored_shard_field_for_field() {
    let decl = decl();
    let lister = FakeGo(8);
    let source = GateSource {
        repo_root: Path::new("/repo"),
        decl: Some(&decl),
        fallback_argv: None,
        go: &lister,
    };
    let stored = stored_shard();

    let plan = plan_repro(&source, "unit", &stored, &config(), ROOM).unwrap();

    assert_eq!(plan.gate, "unit");
    assert_eq!(plan.seed, 77);
    assert_eq!(plan.guard, Guard::Off);
    assert_eq!(plan.steps.len(), 1);
    let step = &plan.steps[0];
    assert_eq!(step.id, "unit");
    assert_eq!(step.needs.len(), 0);
    assert_eq!(step.shards.len(), 1);
    let shard = &step.shards[0];
    assert_eq!(shard.step, "unit");
    assert_eq!((shard.shard, shard.of), (3, 6));
    assert_eq!(shard.units, strings(&["./b", "./a"]));
    assert_eq!(shard.env, ShardEnv::Recorded(stored.env.clone()));
    assert_eq!(shard.ports, PortLease::Exact(stored.port_blocks.clone()));
    assert_eq!(shard.threads, ThreadRange { min: 2, max: 4 });
    assert_eq!(shard.seed, 77);
    assert_eq!(shard.kind, ShardKind::Parallel);
    assert_eq!(shard.program, Program::Shell("go test {units}".into()));
    assert_eq!(shard.dir, PathBuf::from("svc"));
    assert_eq!(shard.uses, ["mysql", "e2e-ports"]);
    assert_eq!(shard.mem_prior, Some(1 << 30));
    assert_eq!(shard.timeout, Duration::from_secs(1200));
    assert!(shard.rerunnable);
    assert_eq!(plan.manifest(), [stored]);
}

#[test]
fn a_repro_of_a_fallback_gate_runs_the_fallback_command() {
    let lister = FakeGo(0);
    let argv = strings(&["make", "check"]);
    let source = GateSource {
        repo_root: Path::new("/repo"),
        decl: None,
        fallback_argv: Some(&argv),
        go: &lister,
    };
    let stored = ManifestShard {
        step: "check".into(),
        shard: 1,
        of: 1,
        units: Vec::new(),
        env: BTreeMap::new(),
        generated_env_only: false,
        port_blocks: BTreeMap::new(),
        threads: ThreadRange { min: 1, max: 8 },
        seed: 5,
    };

    let plan = plan_repro(&source, "check", &stored, &config(), ROOM).unwrap();
    let shard = &plan.steps[0].shards[0];
    assert_eq!(shard.program, Program::Argv(argv.clone()));
    assert_eq!(shard.timeout, Duration::from_secs(1800));
    assert_eq!(plan.manifest(), std::slice::from_ref(&stored));

    let other = ManifestShard {
        step: "unit".into(),
        ..stored
    };
    assert_eq!(
        plan_repro(&source, "check", &other, &config(), ROOM),
        Err(PlanError::UnknownStep {
            gate: "check".into(),
            step: "unit".into()
        })
    );
}

#[test]
fn a_repro_of_a_step_no_longer_declared_is_refused() {
    let decl = decl();
    let lister = FakeGo(0);
    let source = GateSource {
        repo_root: Path::new("/repo"),
        decl: Some(&decl),
        fallback_argv: None,
        go: &lister,
    };
    let stored = ManifestShard {
        step: "e2e".into(),
        ..stored_shard()
    };

    assert_eq!(
        plan_repro(&source, "unit", &stored, &config(), ROOM),
        Err(PlanError::UnknownStep {
            gate: "unit".into(),
            step: "e2e".into()
        })
    );
}
