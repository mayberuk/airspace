use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

use airspace_decl::{
    DeclError, GoLister, RepoDecl, SerialFile, Shards, StepDecl, Substitution, expand_units,
};
use airspace_model::{GateConfig, Guard, ManifestShard, ThreadRange};

use crate::guard::GuardRule;
use crate::split::split_within;
use crate::variants::shuffle_units;

pub struct GateSource<'a> {
    pub repo_root: &'a Path,
    /// The repository's `airspace.toml`, `None` when it has none.
    pub decl: Option<&'a RepoDecl>,
    /// The command after `--`, run as the gate's only step when the gate is not declared.
    pub fallback_argv: Option<&'a [String]>,
    pub go: &'a dyn GoLister,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GateOptions {
    pub seed: u64,
    /// Narrows the gate to these steps and their needs; empty runs the whole gate.
    pub steps: Vec<String>,
    /// Overrides the repository and machine guard setting.
    pub guard: Option<Guard>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UnitTime {
    pub time: Duration,
    pub alone: bool,
}

pub trait DurationLookup {
    fn unit_duration(&self, step: &str, unit: &str) -> Option<UnitTime>;
}

impl<F: Fn(&str, &str) -> Option<UnitTime>> DurationLookup for F {
    fn unit_duration(&self, step: &str, unit: &str) -> Option<UnitTime> {
        self(step, unit)
    }
}

/// Unique within one gate run, across re-queues and guard re-runs, unlike the shard index.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ShardId(pub u32);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShardKind {
    Parallel,
    /// The step's units listed in `airspace.serial.toml`, run after its parallel shards.
    Serial,
    /// One unit of a failed parallel shard, re-run alone by the runtime guard.
    Guard,
    /// A part of a failed parallel shard, re-run by the runtime guard beside other work.
    Split,
}

impl ShardKind {
    /// Whether the runtime guard added the shard, so that no plan or manifest lists it.
    pub fn is_guard_work(self) -> bool {
        matches!(self, Self::Guard | Self::Split)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Program {
    /// A step's `run` template, rendered and then run by `/bin/sh -c`.
    Shell(String),
    /// The fallback command, executed as given.
    Argv(Vec<String>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ShardEnv {
    /// The step's `env` templates, rendered when the shard starts.
    Declared(BTreeMap<String, String>),
    /// A recorded, already rendered environment, used verbatim.
    Recorded(BTreeMap<String, String>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PortLease {
    Any,
    /// Lease exactly these first ports, by ports resource name.
    Exact(BTreeMap<String, u16>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShardSpec {
    pub id: ShardId,
    pub step: String,
    /// 1-based; guard re-runs keep the index of the parallel shard they came from.
    pub shard: u32,
    pub of: u32,
    pub units: Vec<String>,
    pub kind: ShardKind,
    pub threads: ThreadRange,
    pub uses: Vec<String>,
    pub mem_prior: Option<u64>,
    /// Set after a memory cap interruption so the next attempt starts with a larger prior.
    pub raise_memory: bool,
    pub rerunnable: bool,
    pub timeout: Duration,
    /// 1-based once handed out by `GateRun::ready_shards`; 0 in a plan.
    pub attempt: u32,
    pub seed: u64,
    pub program: Program,
    /// Relative to the repository root.
    pub dir: PathBuf,
    pub env: ShardEnv,
    pub ports: PortLease,
    /// The fingerprint of the step's declaration, for a step that declares `grow`.
    pub grow: Option<u64>,
}

impl ShardSpec {
    /// Serial and guard shards run with no other shard of their gate beside them.
    pub fn exclusive(&self) -> bool {
        matches!(self.kind, ShardKind::Serial | ShardKind::Guard)
    }

    /// The placeholders known before the shard starts; the engine adds threads, ports, name and
    /// tmpdir.
    pub fn substitution(&self, repo_root: &Path) -> Substitution {
        Substitution {
            units: (!self.units.is_empty()).then(|| self.units.clone()),
            shard: Some(self.shard),
            shards: Some(self.of),
            repo: Some(repo_root.to_path_buf()),
            seed: Some(self.seed),
            ..Substitution::default()
        }
    }

    pub fn manifest(
        &self,
        env: BTreeMap<String, String>,
        port_blocks: BTreeMap<String, u16>,
    ) -> ManifestShard {
        ManifestShard {
            step: self.step.clone(),
            shard: self.shard,
            of: self.of,
            units: self.units.clone(),
            env,
            generated_env_only: false,
            port_blocks,
            threads: self.threads,
            seed: self.seed,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StepPlan {
    pub id: String,
    pub needs: Vec<String>,
    /// Parallel shards first, then the serial shard when the step has serial units.
    pub shards: Vec<ShardSpec>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GatePlan {
    pub gate: String,
    pub seed: u64,
    pub guard: Guard,
    pub guard_rule: GuardRule,
    /// The most guard re-runs for one failed shard.
    pub guard_max_units: u32,
    /// Every needed step before the steps that need it.
    pub steps: Vec<StepPlan>,
}

/// The processors a plan is sized for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Room {
    /// Bounds the threads a step declares.
    pub host_threads: u32,
    /// What the active profile allows; batch sizes and thread shares follow it.
    pub usable_threads: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlanError {
    /// The repository has no `airspace.toml` and no fallback command was given.
    NoDeclaration {
        gate: String,
    },
    UnknownGate {
        gate: String,
    },
    UnknownStep {
        gate: String,
        step: String,
    },
    UnknownUnit {
        step: String,
        unit: String,
    },
    /// The step declares unit patterns that match nothing, which would otherwise pass unseen.
    NoUnits {
        step: String,
    },
    Units(DeclError),
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDeclaration { gate } => write!(
                f,
                "no airspace.toml declares gate {gate:?}; pass a fallback command after --"
            ),
            Self::UnknownGate { gate } => write!(f, "no gate named {gate:?} is declared"),
            Self::UnknownStep { gate, step } => {
                write!(f, "gate {gate:?} does not run step {step:?}")
            }
            Self::UnknownUnit { step, unit } => {
                write!(f, "step {step:?} has no unit {unit:?}")
            }
            Self::NoUnits { step } => write!(f, "the units of step {step:?} match no files"),
            Self::Units(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for PlanError {}

impl GatePlan {
    pub fn build(
        source: &GateSource<'_>,
        serial: &SerialFile,
        gate: &str,
        options: &GateOptions,
        durations: &dyn DurationLookup,
        config: &GateConfig,
        room: Room,
    ) -> Result<Self, PlanError> {
        let decl = match resolve(source, gate)? {
            Resolved::Fallback(argv) => {
                if let Some(step) = options.steps.iter().find(|step| *step != gate) {
                    return Err(PlanError::UnknownStep {
                        gate: gate.to_owned(),
                        step: step.clone(),
                    });
                }
                return Ok(fallback_plan(
                    gate,
                    argv,
                    options,
                    config,
                    room.host_threads,
                ));
            }
            Resolved::Declared(decl) => decl,
        };
        let unknown = |_: DeclError| PlanError::UnknownGate {
            gate: gate.to_owned(),
        };
        let whole = decl.gate_steps(gate, &[]).map_err(unknown)?;
        if let Some(step) = options.steps.iter().find(|step| !whole.contains(step)) {
            return Err(PlanError::UnknownStep {
                gate: gate.to_owned(),
                step: step.clone(),
            });
        }
        let order = decl.gate_steps(gate, &options.steps).map_err(unknown)?;
        let planner = Planner::new(source, decl, durations, config, room, options.seed);
        let mut next_id = 0;
        let steps = order
            .iter()
            .map(|id| {
                let step = &decl.steps[id];
                planner.step(step, &serial_units(serial, id), None, &mut next_id)
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            gate: gate.to_owned(),
            seed: options.seed,
            guard: options
                .guard
                .or(decl.defaults.guard)
                .unwrap_or(config.guard),
            guard_rule: GuardRule::Halves,
            guard_max_units: config.guard_max_units,
            steps,
        })
    }

    /// One entry per planned shard. The rendered environment and leased port blocks exist only
    /// once a shard starts, so entries carry them empty unless they were recorded, and the
    /// engine fills them in through `ShardSpec::manifest`.
    pub fn manifest(&self) -> Vec<ManifestShard> {
        self.steps
            .iter()
            .flat_map(|step| &step.shards)
            .map(|shard| {
                let env = match &shard.env {
                    ShardEnv::Recorded(env) => env.clone(),
                    ShardEnv::Declared(_) => BTreeMap::new(),
                };
                let ports = match &shard.ports {
                    PortLease::Exact(ports) => ports.clone(),
                    PortLease::Any => BTreeMap::new(),
                };
                shard.manifest(env, ports)
            })
            .collect()
    }
}

pub(crate) enum Resolved<'a> {
    Declared(&'a RepoDecl),
    Fallback(&'a [String]),
}

pub(crate) fn resolve<'a>(source: &GateSource<'a>, gate: &str) -> Result<Resolved<'a>, PlanError> {
    let fallback = source.fallback_argv.filter(|argv| !argv.is_empty());
    match (source.decl, fallback) {
        (Some(decl), _) if decl.gates.contains_key(gate) => Ok(Resolved::Declared(decl)),
        (_, Some(argv)) => Ok(Resolved::Fallback(argv)),
        (Some(_), None) => Err(PlanError::UnknownGate {
            gate: gate.to_owned(),
        }),
        (None, None) => Err(PlanError::NoDeclaration {
            gate: gate.to_owned(),
        }),
    }
}

pub(crate) fn serial_units(serial: &SerialFile, step: &str) -> BTreeSet<String> {
    serial
        .entries()
        .iter()
        .filter(|entry| entry.step == step)
        .map(|entry| entry.unit.clone())
        .collect()
}

pub(crate) fn step_timeout(
    step: Option<&StepDecl>,
    decl: Option<&RepoDecl>,
    config: &GateConfig,
) -> Duration {
    step.and_then(|step| step.timeout)
        .or_else(|| decl.and_then(|decl| decl.defaults.timeout))
        .unwrap_or(config.default_timeout)
}

fn host_range(host_threads: u32) -> ThreadRange {
    ThreadRange {
        min: 1,
        max: host_threads.max(1),
    }
}

fn fallback_plan(
    gate: &str,
    argv: &[String],
    options: &GateOptions,
    config: &GateConfig,
    host_threads: u32,
) -> GatePlan {
    let shard = ShardSpec {
        id: ShardId(0),
        step: gate.to_owned(),
        shard: 1,
        of: 1,
        units: Vec::new(),
        kind: ShardKind::Parallel,
        threads: host_range(host_threads),
        uses: Vec::new(),
        mem_prior: None,
        raise_memory: false,
        rerunnable: false,
        timeout: config.default_timeout,
        attempt: 0,
        seed: options.seed,
        program: Program::Argv(argv.to_vec()),
        dir: PathBuf::from("."),
        env: ShardEnv::Declared(BTreeMap::new()),
        ports: PortLease::Any,
        grow: None,
    };
    GatePlan {
        gate: gate.to_owned(),
        seed: options.seed,
        guard: options.guard.unwrap_or(config.guard),
        guard_rule: GuardRule::Halves,
        guard_max_units: config.guard_max_units,
        steps: vec![StepPlan {
            id: gate.to_owned(),
            needs: Vec::new(),
            shards: vec![shard],
        }],
    }
}

pub(crate) struct Planner<'a> {
    source: &'a GateSource<'a>,
    decl: &'a RepoDecl,
    durations: &'a dyn DurationLookup,
    config: &'a GateConfig,
    room: Room,
    seed: u64,
}

impl<'a> Planner<'a> {
    pub(crate) fn new(
        source: &'a GateSource<'a>,
        decl: &'a RepoDecl,
        durations: &'a dyn DurationLookup,
        config: &'a GateConfig,
        room: Room,
        seed: u64,
    ) -> Self {
        Self {
            source,
            decl,
            durations,
            config,
            room,
            seed,
        }
    }

    /// Plans one step; `shuffle` reorders its parallel units by that seed before packing.
    pub(crate) fn step(
        &self,
        step: &StepDecl,
        serial: &BTreeSet<String>,
        shuffle: Option<u64>,
        next_id: &mut u32,
    ) -> Result<StepPlan, PlanError> {
        let declared = self.threads(step);
        let mut groups: Vec<(Vec<String>, bool, ThreadRange)> = Vec::new();
        if step.units.is_empty() {
            groups.push((Vec::new(), false, declared));
        } else {
            let units = expand_units(step, self.source.repo_root, self.source.go)
                .map_err(PlanError::Units)?;
            if units.is_empty() {
                return Err(PlanError::NoUnits {
                    step: step.id.clone(),
                });
            }
            let (serial_units, mut parallel): (Vec<String>, Vec<String>) =
                units.into_iter().partition(|unit| serial.contains(unit));
            if let Some(seed) = shuffle {
                shuffle_units(&mut parallel, seed);
            }
            let lookup = |unit: &str| self.durations.unit_duration(&step.id, unit);
            let duration = |unit: &str| {
                lookup(unit).map_or(self.config.unknown_unit_duration, |value| value.time)
            };
            let (min, max) = shard_range(step.shards);
            let target = self
                .decl
                .defaults
                .shard_target
                .unwrap_or(self.config.shard_target);
            let max = max.min(self.config.max_shards).max(1);
            let planned = |units: &[String]| -> u128 {
                units.iter().map(|unit| duration(unit).as_nanos()).sum()
            };
            let total = planned(&parallel);
            let mut batches = crate::split::take_alone(&mut parallel, &lookup, max);
            let taken = u32::try_from(batches.len()).unwrap_or(max);
            batches.extend(split_within(
                &parallel,
                &duration,
                target,
                self.room.usable_threads,
                min.saturating_sub(taken),
                max - taken,
                shuffle.is_none(),
            ));
            if shuffle.is_none() {
                batches.sort_by_key(|batch| std::cmp::Reverse(planned(batch)));
            }
            let shared = batches.len() > 1 && total > 0;
            for group in batches {
                let threads = if shared {
                    self.share(declared, planned(&group), total)
                } else {
                    declared
                };
                groups.push((group, false, threads));
            }
            if !serial_units.is_empty() {
                groups.push((serial_units, true, declared));
            }
        }

        let of = u32::try_from(groups.len()).unwrap_or(u32::MAX);
        let timeout = step_timeout(Some(step), Some(self.decl), self.config);
        let shards = groups
            .into_iter()
            .zip(1..)
            .map(|((units, serial, threads), shard)| {
                let id = ShardId(*next_id);
                *next_id += 1;
                ShardSpec {
                    id,
                    step: step.id.clone(),
                    shard,
                    of,
                    units,
                    kind: if serial {
                        ShardKind::Serial
                    } else {
                        ShardKind::Parallel
                    },
                    threads,
                    uses: step.uses.clone(),
                    mem_prior: step.request.memory,
                    raise_memory: false,
                    rerunnable: step.rerunnable,
                    timeout,
                    attempt: 0,
                    seed: self.seed,
                    program: Program::Shell(step.run.clone()),
                    dir: step.dir.clone(),
                    env: ShardEnv::Declared(step.env.clone()),
                    ports: PortLease::Any,
                    grow: step.grow.then(|| fingerprint(step, declared)),
                }
            })
            .collect();
        Ok(StepPlan {
            id: step.id.clone(),
            needs: step.needs.clone(),
            shards,
        })
    }

    /// Bounded by the host so a declaration written for a larger machine still fits here.
    fn threads(&self, step: &StepDecl) -> ThreadRange {
        let declared = step
            .threads
            .or(self.decl.defaults.threads)
            .unwrap_or(ThreadRange { min: 1, max: 1 });
        let host = self.room.host_threads.max(1);
        ThreadRange {
            min: declared.min.min(host),
            max: declared.max.min(host),
        }
    }

    /// Caps a batch at its part of the usable threads, by planned time, so that the batches
    /// started first leave threads for the ones still waiting.
    fn share(&self, declared: ThreadRange, planned: u128, total: u128) -> ThreadRange {
        let part = (u128::from(self.room.usable_threads) * planned).div_ceil(total);
        ThreadRange {
            min: declared.min,
            max: u32::try_from(part)
                .unwrap_or(u32::MAX)
                .clamp(declared.min, declared.max),
        }
    }
}

/// Changes with anything that changes what a part runs or may use; a unit pattern's line does not.
fn fingerprint(step: &StepDecl, threads: ThreadRange) -> u64 {
    let mut step = step.clone();
    for unit in &mut step.units {
        unit.line = 0;
    }
    let mut hasher = std::hash::DefaultHasher::new();
    format!("{step:?}{threads:?}").hash(&mut hasher);
    hasher.finish()
}

fn shard_range(shards: Shards) -> (u32, u32) {
    match shards {
        Shards::Auto => (1, u32::MAX),
        Shards::Range { min, max } => (min, max),
    }
}
