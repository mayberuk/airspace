use std::collections::BTreeSet;
use std::path::PathBuf;

use airspace_decl::{RepoDecl, SerialFile};
use airspace_model::{GateConfig, Guard, ManifestShard};

use crate::guard::GuardRule;
use crate::plan::{
    DurationLookup, GatePlan, GateSource, PlanError, Planner, PortLease, Program, Resolved, Room,
    ShardEnv, ShardId, ShardKind, ShardSpec, StepPlan, resolve, serial_units, step_timeout,
};

/// Sebastiano Vigna's `SplitMix64`, so a seed gives the same sequence on every platform.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// Fisher-Yates from the last position down: position `i` swaps with
/// `next_u64() % (i + 1)` drawn from `SplitMix64::new(seed)`.
pub fn shuffle_units<T>(units: &mut [T], seed: u64) {
    let mut random = SplitMix64::new(seed);
    for index in (1..units.len()).rev() {
        let bound = u64::try_from(index + 1).unwrap_or(u64::MAX);
        let other = usize::try_from(random.next_u64() % bound).unwrap_or(0);
        units.swap(index, other);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Prove<'a> {
    pub step: &'a str,
    pub unit: &'a str,
    /// 0-based; the run's seed is `base_seed + run`.
    pub run: u32,
    pub base_seed: u64,
}

/// One prove run: the step and its needs, with `prove.unit` back among the step's parallel
/// units in an order shuffled by `base_seed + run`. The guard is off, because a guard re-run
/// passing alone would hide exactly the parallel failure prove looks for.
pub fn plan_prove(
    source: &GateSource<'_>,
    serial: &SerialFile,
    prove: &Prove<'_>,
    durations: &dyn DurationLookup,
    config: &GateConfig,
    room: Room,
) -> Result<GatePlan, PlanError> {
    let decl = source.decl.ok_or_else(|| PlanError::NoDeclaration {
        gate: prove.step.to_owned(),
    })?;
    if !decl.steps.contains_key(prove.step) {
        return Err(PlanError::UnknownStep {
            gate: prove.step.to_owned(),
            step: prove.step.to_owned(),
        });
    }
    let seed = prove.base_seed.wrapping_add(u64::from(prove.run));
    let planner = Planner::new(source, decl, durations, config, room, seed);
    let mut next_id = 0;
    let mut steps = Vec::new();
    for id in needs_closure(decl, prove.step) {
        let mut serial = serial_units(serial, &id);
        let target = id == prove.step;
        if target {
            serial.remove(prove.unit);
        }
        let step = planner.step(
            &decl.steps[&id],
            &serial,
            target.then_some(seed),
            &mut next_id,
        )?;
        if target
            && !step
                .shards
                .iter()
                .any(|shard| shard.units.iter().any(|unit| unit == prove.unit))
        {
            return Err(PlanError::UnknownUnit {
                step: prove.step.to_owned(),
                unit: prove.unit.to_owned(),
            });
        }
        steps.push(step);
    }
    Ok(GatePlan {
        gate: prove.step.to_owned(),
        seed,
        guard: Guard::Off,
        guard_rule: GuardRule::Halves,
        guard_max_units: config.guard_max_units,
        steps,
    })
}

/// One shard of a stored gate, alone, with its recorded units, environment, port blocks, thread
/// range and seed; the command, dir and resources come from `gate`'s current declaration.
/// `_room` matches the other planners: a recorded shard is never sized again.
pub fn plan_repro(
    source: &GateSource<'_>,
    gate: &str,
    manifest: &ManifestShard,
    config: &GateConfig,
    _room: Room,
) -> Result<GatePlan, PlanError> {
    let unknown_step = || PlanError::UnknownStep {
        gate: gate.to_owned(),
        step: manifest.step.clone(),
    };
    let (program, dir, uses, mem_prior, rerunnable, timeout) = match resolve(source, gate)? {
        Resolved::Declared(decl) => {
            let step = decl.steps.get(&manifest.step).ok_or_else(unknown_step)?;
            (
                Program::Shell(step.run.clone()),
                step.dir.clone(),
                step.uses.clone(),
                step.mem,
                step.rerunnable,
                step_timeout(Some(step), Some(decl), config),
            )
        }
        Resolved::Fallback(argv) => {
            if manifest.step != gate {
                return Err(unknown_step());
            }
            (
                Program::Argv(argv.to_vec()),
                PathBuf::from("."),
                Vec::new(),
                None,
                false,
                config.default_timeout,
            )
        }
    };
    let shard = ShardSpec {
        id: ShardId(0),
        step: manifest.step.clone(),
        shard: manifest.shard,
        of: manifest.of,
        units: manifest.units.clone(),
        kind: ShardKind::Parallel,
        threads: manifest.threads,
        uses,
        mem_prior,
        raise_memory: false,
        rerunnable,
        timeout,
        attempt: 0,
        seed: manifest.seed,
        program,
        dir,
        env: ShardEnv::Recorded(manifest.env.clone()),
        ports: PortLease::Exact(manifest.port_blocks.clone()),
        grow: None,
    };
    Ok(GatePlan {
        gate: gate.to_owned(),
        seed: manifest.seed,
        guard: Guard::Off,
        guard_rule: GuardRule::Halves,
        guard_max_units: config.guard_max_units,
        steps: vec![StepPlan {
            id: manifest.step.clone(),
            needs: Vec::new(),
            shards: vec![shard],
        }],
    })
}

fn needs_closure(decl: &RepoDecl, root: &str) -> Vec<String> {
    fn visit(decl: &RepoDecl, id: &str, seen: &mut BTreeSet<String>, order: &mut Vec<String>) {
        if !seen.insert(id.to_owned()) {
            return;
        }
        if let Some(step) = decl.steps.get(id) {
            for need in &step.needs {
                visit(decl, need, seen, order);
            }
        }
        order.push(id.to_owned());
    }
    let mut order = Vec::new();
    visit(decl, root, &mut BTreeSet::new(), &mut order);
    order
}
