#![deny(unsafe_code)]

mod guard;
mod plan;
mod run;
mod split;
mod variants;

pub use guard::{GuardResult, GuardRule, GuardSkip, RACE_NOTE, SERIAL_REASON, SerialProposal};
pub use plan::{
    DurationLookup, GateOptions, GatePlan, GateSource, PlanError, PortLease, Program, Room,
    ShardEnv, ShardId, ShardKind, ShardSpec, StepPlan, UnitTime,
};
pub use run::{
    CancelReason, Followups, GateResult, GateRun, InterruptKind, Outcome, ResourceInterruption,
    Retry, RunContext, ShardOutcome, ShardResult, StepEnded, StepResult,
};
pub use split::{MIN_BATCH, split_units};
pub use variants::{Prove, SplitMix64, plan_prove, plan_repro, shuffle_units};
