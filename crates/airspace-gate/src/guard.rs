use std::collections::{BTreeMap, BTreeSet};

pub const SERIAL_REASON: &str = "fails when run beside other shards; passes alone";

pub const RACE_NOTE: &str =
    "A parallel-only failure may be a real race in product code, not only test interference.";

/// A unit the runtime guard found failing beside other shards and passing alone, shaped like an
/// `airspace.serial.toml` entry; `since` is a `YYYY-MM-DD` local date.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SerialProposal {
    pub step: String,
    pub unit: String,
    pub reason: String,
    pub evidence: String,
    pub since: String,
    pub note: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardResult {
    pub unit: String,
    pub failed_in_parallel: bool,
    pub passed_alone: bool,
}

/// Something the guard left unchecked or unproposed after `shard` failed, and why.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardSkip {
    pub shard: u32,
    /// How many units the reason applies to.
    pub units: u32,
    pub reason: String,
}

/// How a gate re-runs a failed parallel shard.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuardRule {
    /// In halves beside other work, down to one unit, which then runs once alone.
    Halves,
    /// Each unit alone, with one budget for the whole step. Only plans that an older version
    /// stored use it, because their recorded jobs match no other order.
    UnitsAlone,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SkipReason {
    BudgetUsed,
    EveryPartFails,
    NotReproduced,
    TimedOut,
    NotNormalExit(i32),
    NothingBeside,
}

impl SkipReason {
    pub(crate) fn text(self, budget: u32, units: u32) -> String {
        match self {
            Self::BudgetUsed => {
                format!("guard budget of {budget} re-runs used up; {units} units not checked")
            }
            Self::EveryPartFails => {
                "every part of the shard fails; not a clash between tests".into()
            }
            Self::NotReproduced => "not reproduced: every part passed on the second run".into(),
            Self::TimedOut => "not re-run: the shard timed out".into(),
            Self::NotNormalExit(code) => format!(
                "not re-run: the shard was stopped by signal or could not start (exit {code})"
            ),
            Self::NothingBeside => {
                "passed alone, but nothing else ran beside it; not proposed".into()
            }
        }
    }
}

/// The step budgets of `GuardRule::UnitsAlone`, by step index.
#[derive(Debug, Default)]
pub(crate) struct UnitsAlone {
    rerun: BTreeMap<usize, u32>,
    over_budget: BTreeSet<usize>,
}

impl UnitsAlone {
    /// Whether all `units` of a failed shard run again. One shard over the limit ends the guard
    /// for its step.
    pub(crate) fn admit(&mut self, step: usize, units: u32, max: u32) -> bool {
        if self.over_budget.contains(&step) {
            return false;
        }
        let rerun = self.rerun.entry(step).or_default();
        let wanted = rerun.saturating_add(units);
        if wanted > max {
            self.over_budget.insert(step);
            return false;
        }
        *rerun = wanted;
        true
    }

    pub(crate) fn over_budget(&self, step: usize) -> bool {
        self.over_budget.contains(&step)
    }
}

pub(crate) fn proposal(
    step: &str,
    unit: &str,
    gate_id: &str,
    parallel_exit: Option<i32>,
    today: &str,
) -> SerialProposal {
    let parallel = if parallel_exit.is_some() {
        "failed in parallel"
    } else {
        "timed out in parallel"
    };
    SerialProposal {
        step: step.to_owned(),
        unit: unit.to_owned(),
        reason: SERIAL_REASON.to_owned(),
        evidence: format!("gate {gate_id}: {parallel}, passed alone"),
        since: today.to_owned(),
        note: Some(RACE_NOTE.to_owned()),
    }
}
