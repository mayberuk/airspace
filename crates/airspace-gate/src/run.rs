use airspace_model::Guard;

use crate::guard::{
    GuardResult, GuardRule, GuardSkip, SerialProposal, SkipReason, UnitsAlone, proposal,
};
use crate::plan::{GatePlan, ShardId, ShardKind, ShardSpec};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunContext {
    pub gate_id: String,
    /// `YYYY-MM-DD`, the `since` of every serial proposal this run makes.
    pub today: String,
    pub max_requeues: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InterruptKind {
    Environment,
    /// The shard hit its memory cap; re-run once with a raised prior.
    MemoryCap,
    /// Killed at a limit of its own group, the ceiling or a lower one; a re-run would meet it again.
    MemoryCeiling,
    /// A resource setup hook failed or timed out.
    Setup,
    /// The shard's process was lost and nothing of it is left; re-run when rerunnable.
    Lost,
    /// The shard's process was lost and its command may still run, so a re-run could do it twice.
    LostUnproven,
}

impl InterruptKind {
    pub fn code(self) -> &'static str {
        match self {
            Self::MemoryCap | Self::MemoryCeiling => "memory_cap",
            Self::Setup => "setup",
            Self::Environment => "environment",
            Self::Lost | Self::LostUnproven => "lost",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ShardOutcome {
    Passed,
    Failed(i32),
    Interrupted {
        kind: InterruptKind,
        detail: String,
    },
    /// Stopped by the engine for memory pressure.
    Stopped,
    /// Stopped by the engine to start it again with more threads; no pressure retry is used up.
    Restarted,
    Cancelled,
    TimedOut,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Passed,
    Failed,
    ResourceInterrupted,
    Cancelled,
    Deadline,
    Skipped,
}

impl Outcome {
    /// The `aspc gate` exit status for a gate ending with this outcome.
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Passed => 0,
            Self::Failed | Self::Skipped => 1,
            Self::ResourceInterrupted => 71,
            Self::Deadline => 124,
            Self::Cancelled => 130,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CancelReason {
    Cancelled,
    Deadline,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Retry {
    pub id: ShardId,
    pub raise_memory: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StepEnded {
    pub step: String,
    pub outcome: Outcome,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Followups {
    /// The finished shard goes back to the queue and is offered again by `ready_shards`.
    pub retry: Option<Retry>,
    /// Guard re-runs queued: parts of a failed shard, or one unit to run alone.
    pub guard: Vec<ShardId>,
    /// Shards the engine has started that it must now stop.
    pub stop: Vec<ShardId>,
    pub steps: Vec<StepEnded>,
    pub proposals: Vec<SerialProposal>,
    pub finished: Option<Outcome>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResourceInterruption {
    pub step: String,
    pub shard: u32,
    pub kind: String,
    pub detail: String,
}

/// A gate result without the fields only the engine measures (times, threads, logs, peaks,
/// waits); outcomes are `None` until they are known.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GateResult {
    pub gate: String,
    pub outcome: Option<Outcome>,
    pub exit_code: Option<i32>,
    pub steps: Vec<StepResult>,
    pub serial_proposals: Vec<SerialProposal>,
    pub resource_interruptions: Vec<ResourceInterruption>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StepResult {
    pub step: String,
    pub outcome: Option<Outcome>,
    pub needs: Vec<String>,
    pub shards: Vec<ShardResult>,
    pub guard: Vec<GuardResult>,
    /// What the guard left unchecked or unproposed.
    pub guard_skips: Vec<GuardSkip>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShardResult {
    pub id: ShardId,
    pub shard: u32,
    pub of: u32,
    pub kind: ShardKind,
    pub units: Vec<String>,
    pub attempts: u32,
    pub outcome: Option<Outcome>,
    pub exit_code: Option<i32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SlotState {
    Pending,
    Dispatched,
    Ended(Outcome),
}

#[derive(Debug)]
struct Slot {
    spec: ShardSpec,
    state: SlotState,
    step: usize,
    attempts: u32,
    requeues: u32,
    memory_retried: bool,
    exit_code: Option<i32>,
    /// For a guard re-run, the attempts it checks.
    rerun: Option<Rerun>,
    check: Check,
    /// The attempt that is out, or was out last, ran beside other work.
    overlapped: bool,
    /// This one-unit attempt failed beside other work, and its unit passed alone.
    proposed: bool,
}

#[derive(Clone, Copy, Debug)]
struct Rerun {
    /// The planned shard whose failure started the search.
    origin: usize,
    /// The attempt that this one is a part of, or whose unit it runs alone.
    parent: usize,
}

/// Whether the guard has yet to look into a failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Check {
    NotNeeded,
    Wanted,
    Done,
}

/// The four parts that the two halves of a failed shard split into.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Quarters {
    /// They can still all fail, so none that failed is split yet.
    Undecided,
    AllFail,
    NotAllFail,
}

#[derive(Debug)]
struct Skipped {
    origin: usize,
    units: u32,
    reason: SkipReason,
}

#[derive(Debug)]
struct StepRun {
    id: String,
    needs: Vec<String>,
    slots: Vec<usize>,
    outcome: Option<Outcome>,
    skipped: Vec<Skipped>,
    guard: Vec<GuardResult>,
}

/// Drives one gate plan: hands out shards as their needs pass, takes their outcomes, re-queues,
/// runs the guard, and decides step and gate outcomes. The engine starts and stops processes.
#[derive(Debug)]
pub struct GateRun {
    gate: String,
    guard: Guard,
    guard_max_units: u32,
    /// Set only for a plan with that rule.
    units_alone: Option<UnitsAlone>,
    context: RunContext,
    steps: Vec<StepRun>,
    slots: Vec<Slot>,
    proposals: Vec<SerialProposal>,
    interruptions: Vec<ResourceInterruption>,
    cancelled: Option<CancelReason>,
    outcome: Option<Outcome>,
}

impl GateRun {
    pub fn new(plan: GatePlan, context: RunContext) -> Self {
        let mut run = Self {
            gate: plan.gate,
            guard: plan.guard,
            guard_max_units: plan.guard_max_units,
            units_alone: (plan.guard_rule == GuardRule::UnitsAlone).then(UnitsAlone::default),
            context,
            steps: Vec::new(),
            slots: Vec::new(),
            proposals: Vec::new(),
            interruptions: Vec::new(),
            cancelled: None,
            outcome: None,
        };
        for step in plan.steps {
            let index = run.steps.len();
            let mut slots = Vec::new();
            for spec in step.shards {
                slots.push(run.push_slot(spec, index, None));
            }
            run.steps.push(StepRun {
                id: step.id,
                needs: step.needs,
                slots,
                outcome: None,
                skipped: Vec::new(),
                guard: Vec::new(),
            });
        }
        run.settle(&mut Followups::default());
        run
    }

    pub fn outcome(&self) -> Option<Outcome> {
        self.outcome
    }

    pub fn is_finished(&self) -> bool {
        self.outcome.is_some()
    }

    pub fn shard(&self, id: ShardId) -> Option<&ShardSpec> {
        self.slot_index(id).map(|index| &self.slots[index].spec)
    }

    /// Notes that a shard that is out ran beside other work, of this gate or any other.
    pub fn mark_overlapped(&mut self, id: ShardId) {
        if let Some(index) = self.slot_index(id)
            && self.slots[index].state == SlotState::Dispatched
        {
            self.slots[index].overlapped = true;
        }
    }

    /// The failed attempts whose overlap led to a proposal. `mark_overlapped` has to be told of
    /// them again when the run is replayed, or the replay proposes and excuses nothing.
    pub fn proposed_beside(&self) -> impl Iterator<Item = ShardId> {
        let slots = self.slots.iter();
        slots
            .filter(|slot| self.units_alone.is_none() && slot.proposed)
            .map(|slot| slot.spec.id)
    }

    /// Whether the guard has re-run or skipped anything. From then on an older version, which only
    /// knows `GuardRule::UnitsAlone`, expects other jobs than this run hands out.
    pub fn guard_acted(&self) -> bool {
        self.units_alone.is_none()
            && (self.slots.iter().any(|slot| slot.rerun.is_some())
                || self.steps.iter().any(|step| !step.skipped.is_empty()))
    }

    /// Shards that may start now, each handed out once per attempt. A serial or guard shard is
    /// handed out alone and only once no other shard of the gate is out; while one waits for
    /// that, nothing else is handed out, so it cannot be starved.
    pub fn ready_shards(&mut self) -> Vec<ShardSpec> {
        if self.outcome.is_some() || self.cancelled.is_some() {
            return Vec::new();
        }
        let out: Vec<usize> = (0..self.slots.len())
            .filter(|&index| self.slots[index].state == SlotState::Dispatched)
            .collect();
        if out.iter().any(|&index| self.slots[index].spec.exclusive()) {
            return Vec::new();
        }
        let eligible: Vec<usize> = (0..self.slots.len())
            .filter(|&index| self.eligible(index))
            .collect();
        if let Some(&first) = eligible
            .iter()
            .find(|&&index| self.slots[index].spec.exclusive())
        {
            return if out.is_empty() {
                vec![self.dispatch(first)]
            } else {
                Vec::new()
            };
        }
        eligible
            .into_iter()
            .map(|index| self.dispatch(index))
            .collect()
    }

    /// Records how a handed-out shard ended. An id that is unknown or not currently out (a
    /// duplicate or stale report) changes nothing and returns empty followups.
    pub fn on_shard_finished(&mut self, id: ShardId, outcome: ShardOutcome) -> Followups {
        let mut followups = Followups::default();
        let Some(index) = self.slot_index(id) else {
            return followups;
        };
        if self.slots[index].state != SlotState::Dispatched {
            return followups;
        }
        match outcome {
            ShardOutcome::Passed => self.end(index, Outcome::Passed, &mut followups),
            ShardOutcome::Failed(code) => {
                self.slots[index].exit_code = Some(code);
                let skip = (!(1..=124).contains(&code)).then_some(SkipReason::NotNormalExit(code));
                self.fail(index, skip, &mut followups);
            }
            ShardOutcome::TimedOut => {
                self.fail(index, Some(SkipReason::TimedOut), &mut followups);
            }
            ShardOutcome::Stopped | ShardOutcome::Restarted | ShardOutcome::Interrupted { .. }
                if self.cancelled.is_some() =>
            {
                self.end(index, Outcome::Cancelled, &mut followups);
            }
            ShardOutcome::Restarted => self.requeue(index, &mut followups),
            ShardOutcome::Stopped => {
                if self.slots[index].requeues < self.context.max_requeues {
                    self.slots[index].requeues += 1;
                    self.requeue(index, &mut followups);
                } else {
                    let detail = format!(
                        "stopped for memory pressure {} times",
                        self.slots[index].requeues + 1
                    );
                    self.interrupt(index, "pressure", detail, &mut followups);
                }
            }
            ShardOutcome::Interrupted { kind, detail } => {
                let slot = &mut self.slots[index];
                let retry = match kind {
                    InterruptKind::MemoryCap if !slot.memory_retried => {
                        slot.memory_retried = true;
                        slot.spec.raise_memory = true;
                        true
                    }
                    InterruptKind::Lost
                        if slot.spec.rerunnable && slot.requeues < self.context.max_requeues =>
                    {
                        slot.requeues += 1;
                        true
                    }
                    _ => false,
                };
                if retry {
                    self.requeue(index, &mut followups);
                } else {
                    self.interrupt(index, kind.code(), detail, &mut followups);
                }
            }
            ShardOutcome::Cancelled => {
                self.end(index, Outcome::Cancelled, &mut followups);
                if self.cancelled.is_none() {
                    self.cancel_pending(CancelReason::Cancelled, &mut followups);
                }
            }
        }
        self.search(index, &mut followups);
        self.settle(&mut followups);
        followups
    }

    /// Cancels every shard not yet out; `stop` lists the shards out, which still report back.
    pub fn cancel(&mut self, reason: CancelReason) -> Followups {
        let mut followups = Followups::default();
        if self.outcome.is_some() || self.cancelled.is_some() {
            return followups;
        }
        self.cancel_pending(reason, &mut followups);
        self.settle(&mut followups);
        followups
    }

    pub fn result(&self) -> GateResult {
        let mut proposals = self.proposals.clone();
        if self.units_alone.is_none() {
            proposals.sort_by_key(|item| self.unit_place(&item.step, &item.unit));
        }
        GateResult {
            gate: self.gate.clone(),
            outcome: self.outcome,
            exit_code: self.outcome.map(Outcome::exit_code),
            steps: self
                .steps
                .iter()
                .map(|step| StepResult {
                    step: step.id.clone(),
                    outcome: step.outcome,
                    needs: step.needs.clone(),
                    shards: step
                        .slots
                        .iter()
                        .map(|&index| {
                            let slot = &self.slots[index];
                            ShardResult {
                                id: slot.spec.id,
                                shard: slot.spec.shard,
                                of: slot.spec.of,
                                kind: slot.spec.kind,
                                units: slot.spec.units.clone(),
                                attempts: slot.attempts,
                                outcome: match slot.state {
                                    SlotState::Ended(outcome) => Some(outcome),
                                    SlotState::Pending | SlotState::Dispatched => None,
                                },
                                exit_code: slot.exit_code,
                            }
                        })
                        .collect(),
                    guard: {
                        let mut guard = step.guard.clone();
                        if self.units_alone.is_none() {
                            guard.sort_by_key(|item| self.unit_place(&step.id, &item.unit));
                        }
                        guard
                    },
                    guard_skips: step
                        .skipped
                        .iter()
                        .map(|skip| GuardSkip {
                            shard: self.slots[skip.origin].spec.shard,
                            units: skip.units,
                            reason: skip.reason.text(self.guard_max_units, skip.units),
                        })
                        .collect(),
                })
                .collect(),
            serial_proposals: proposals,
            resource_interruptions: self.interruptions.clone(),
        }
    }

    /// What the guard's findings are listed by: parts run beside each other, so which unit is settled
    /// first differs from run to run.
    fn unit_place(&self, step: &str, unit: &str) -> Option<(usize, usize)> {
        let slots = self.slots.iter().enumerate();
        slots
            .filter(|(_, slot)| slot.rerun.is_none() && self.steps[slot.step].id == step)
            .find_map(|(index, slot)| {
                let place = slot.spec.units.iter().position(|other| other == unit)?;
                Some((index, place))
            })
    }

    fn push_slot(&mut self, mut spec: ShardSpec, step: usize, rerun: Option<Rerun>) -> usize {
        let index = self.slots.len();
        spec.id = ShardId(u32::try_from(index).unwrap_or(u32::MAX));
        spec.attempt = 0;
        self.slots.push(Slot {
            spec,
            state: SlotState::Pending,
            step,
            attempts: 0,
            requeues: 0,
            memory_retried: false,
            exit_code: None,
            rerun,
            check: Check::NotNeeded,
            overlapped: false,
            proposed: false,
        });
        index
    }

    fn slot_index(&self, id: ShardId) -> Option<usize> {
        let index = usize::try_from(id.0).ok()?;
        (index < self.slots.len()).then_some(index)
    }

    fn needs_passed(&self, step: &StepRun) -> bool {
        step.needs.iter().all(|need| {
            self.steps
                .iter()
                .find(|other| &other.id == need)
                .is_none_or(|other| other.outcome == Some(Outcome::Passed))
        })
    }

    fn eligible(&self, index: usize) -> bool {
        let slot = &self.slots[index];
        let step = &self.steps[slot.step];
        slot.state == SlotState::Pending
            && step.outcome.is_none()
            && self.needs_passed(step)
            && (slot.spec.kind != ShardKind::Serial
                || step.slots.iter().all(|&other| {
                    let other = &self.slots[other];
                    other.spec.exclusive() || matches!(other.state, SlotState::Ended(_))
                }))
    }

    fn dispatch(&mut self, index: usize) -> ShardSpec {
        let slot = &mut self.slots[index];
        slot.state = SlotState::Dispatched;
        slot.attempts += 1;
        slot.overlapped = false;
        slot.spec.attempt = slot.attempts;
        slot.spec.clone()
    }

    fn requeue(&mut self, index: usize, followups: &mut Followups) {
        let slot = &mut self.slots[index];
        slot.state = SlotState::Pending;
        followups.retry = Some(Retry {
            id: slot.spec.id,
            raise_memory: slot.spec.raise_memory,
        });
    }

    fn end(&mut self, index: usize, outcome: Outcome, followups: &mut Followups) {
        self.slots[index].state = SlotState::Ended(outcome);
        if self.slots[index].spec.kind != ShardKind::Guard {
            return;
        }
        let Some(Rerun { origin, parent }) = self.slots[index].rerun else {
            return;
        };
        let Some(unit) = self.slots[index].spec.units.first().cloned() else {
            return;
        };
        let passed = outcome == Outcome::Passed;
        let step = self.slots[index].step;
        self.steps[step].guard.push(GuardResult {
            unit: unit.clone(),
            failed_in_parallel: true,
            passed_alone: passed,
        });
        if !passed {
            return;
        }
        if self.units_alone.is_none() && !self.slots[parent].overlapped {
            self.skip(origin, 1, SkipReason::NothingBeside);
            return;
        }
        self.slots[parent].proposed = true;
        let proposal = proposal(
            &self.steps[step].id,
            &unit,
            &self.context.gate_id,
            self.slots[parent].exit_code,
            &self.context.today,
        );
        followups.proposals.push(proposal.clone());
        self.proposals.push(proposal);
    }

    /// `skip` says why the guard must not run the shard again, when it must not.
    fn fail(&mut self, index: usize, skip: Option<SkipReason>, followups: &mut Followups) {
        self.end(index, Outcome::Failed, followups);
        let slot = &self.slots[index];
        if self.cancelled.is_some()
            || slot.spec.exclusive()
            || slot.spec.units.is_empty()
            || self.guard == Guard::Off
        {
            return;
        }
        let (step, units) = (slot.step, unit_count(&slot.spec));
        if let Some(units_alone) = &mut self.units_alone {
            if units_alone.admit(step, units, self.guard_max_units) {
                for unit in self.slots[index].spec.units.clone() {
                    self.push_rerun(index, vec![unit], ShardKind::Guard, followups);
                }
            }
        } else if let Some(reason) = skip {
            self.skip(self.origin(index), units, reason);
        } else {
            self.slots[index].check = Check::Wanted;
        }
    }

    /// Takes the search for the cause of a failed shard as far as it can go now that `ended`, the
    /// shard or a part of it, has ended.
    fn search(&mut self, ended: usize, followups: &mut Followups) {
        if self.cancelled.is_some()
            || self.units_alone.is_some()
            || !matches!(self.slots[ended].state, SlotState::Ended(_))
        {
            return;
        }
        let origin = self.origin(ended);
        self.note_unreproduced(ended);
        let halves = self.parts(origin);
        for index in std::iter::once(origin).chain(halves) {
            self.look_into(index, followups);
        }
        match self.quarters(origin) {
            Quarters::Undecided => {}
            Quarters::AllFail => {
                for half in self.parts(origin) {
                    for quarter in self.parts(half) {
                        self.slots[quarter].check = Check::Done;
                    }
                }
                let units = unit_count(&self.slots[origin].spec);
                self.skip(origin, units, SkipReason::EveryPartFails);
            }
            Quarters::NotAllFail => {
                for index in origin..self.slots.len() {
                    if self.origin(index) == origin {
                        self.look_into(index, followups);
                    }
                }
            }
        }
    }

    /// Splits a failed attempt, or runs its only unit alone, once and within the shard's budget.
    fn look_into(&mut self, index: usize, followups: &mut Followups) {
        if self.slots[index].check != Check::Wanted {
            return;
        }
        self.slots[index].check = Check::Done;
        let origin = self.origin(index);
        let units = self.slots[index].spec.units.clone();
        let (first, second) = units.split_at(units.len().div_ceil(2));
        let (kind, parts) = if second.is_empty() {
            (ShardKind::Guard, vec![first])
        } else {
            (ShardKind::Split, vec![first, second])
        };
        let used = self.slots.iter().filter_map(|slot| slot.rerun);
        let used = used.filter(|rerun| rerun.origin == origin).count();
        if u32::try_from(used + parts.len()).is_ok_and(|wanted| wanted <= self.guard_max_units) {
            for units in parts {
                self.push_rerun(index, units.to_vec(), kind, followups);
            }
        } else {
            let left = unit_count(&self.slots[index].spec);
            self.skip(origin, left, SkipReason::BudgetUsed);
        }
    }

    fn push_rerun(
        &mut self,
        parent: usize,
        units: Vec<String>,
        kind: ShardKind,
        followups: &mut Followups,
    ) {
        let origin = self.origin(parent);
        let step = self.slots[parent].step;
        let mut spec = self.slots[parent].spec.clone();
        spec.units = units;
        spec.kind = kind;
        let index = self.push_slot(spec, step, Some(Rerun { origin, parent }));
        self.steps[step].slots.push(index);
        followups.guard.push(self.slots[index].spec.id);
    }

    /// Skips for the same used-up budget add up, as they are one fact about the shard.
    fn skip(&mut self, origin: usize, units: u32, reason: SkipReason) {
        let skipped = &mut self.steps[self.slots[origin].step].skipped;
        let same = skipped.iter_mut().find(|skip| {
            reason == SkipReason::BudgetUsed && skip.reason == reason && skip.origin == origin
        });
        if let Some(skip) = same {
            skip.units = skip.units.saturating_add(units);
        } else {
            skipped.push(Skipped {
                origin,
                units,
                reason,
            });
        }
    }

    fn note_unreproduced(&mut self, ended: usize) {
        let slot = &self.slots[ended];
        let Some(rerun) = slot.rerun.filter(|_| slot.spec.kind == ShardKind::Split) else {
            return;
        };
        let mut parts = self.parts(rerun.parent).into_iter();
        if parts.all(|part| self.slots[part].state == SlotState::Ended(Outcome::Passed)) {
            let units = unit_count(&self.slots[rerun.parent].spec);
            self.skip(rerun.origin, units, SkipReason::NotReproduced);
        }
    }

    fn origin(&self, index: usize) -> usize {
        self.slots[index].rerun.map_or(index, |rerun| rerun.origin)
    }

    /// The two parts a failed attempt was split into, or none.
    fn parts(&self, parent: usize) -> Vec<usize> {
        (parent + 1..self.slots.len())
            .filter(|&index| {
                let slot = &self.slots[index];
                slot.spec.kind == ShardKind::Split
                    && slot.rerun.is_some_and(|rerun| rerun.parent == parent)
            })
            .collect()
    }

    fn quarters(&self, origin: usize) -> Quarters {
        let halves = self.parts(origin);
        if halves.is_empty() {
            return Quarters::NotAllFail;
        }
        let mut all_ended = true;
        for half in halves {
            let quarters = self.parts(half);
            let can_split = self.slots[half].spec.units.len() > 1;
            match self.slots[half].state {
                SlotState::Pending | SlotState::Dispatched if can_split => all_ended = false,
                SlotState::Ended(Outcome::Failed) if !quarters.is_empty() => {
                    for quarter in quarters {
                        match self.slots[quarter].state {
                            SlotState::Pending | SlotState::Dispatched => all_ended = false,
                            SlotState::Ended(Outcome::Failed) => {}
                            SlotState::Ended(_) => return Quarters::NotAllFail,
                        }
                    }
                }
                _ => return Quarters::NotAllFail,
            }
        }
        if all_ended {
            Quarters::AllFail
        } else {
            Quarters::Undecided
        }
    }

    /// Whether everything that failed in an attempt was traced to units proposed for the serial
    /// lane. A failure that none of its parts repeats was not.
    fn explained(&self, index: usize) -> bool {
        let slot = &self.slots[index];
        if slot.state != SlotState::Ended(Outcome::Failed) {
            return slot.state == SlotState::Ended(Outcome::Passed);
        }
        let parts = self.parts(index);
        if parts.is_empty() {
            return slot.proposed;
        }
        let passed = |part: &usize| self.slots[*part].state == SlotState::Ended(Outcome::Passed);
        !parts.iter().all(passed) && parts.iter().all(|&part| self.explained(part))
    }

    fn excused(&self, origin: usize) -> bool {
        let units = &self.slots[origin].spec.units;
        if self.units_alone.is_none() {
            return self.explained(origin) && (self.guard == Guard::Write || units.len() == 1);
        }
        !units.is_empty()
            && units.iter().all(|unit| {
                self.slots.iter().any(|slot| {
                    slot.rerun.is_some_and(|rerun| rerun.origin == origin)
                        && slot.spec.units.first() == Some(unit)
                        && slot.state == SlotState::Ended(Outcome::Passed)
                })
            })
    }

    fn interrupt(&mut self, index: usize, kind: &str, detail: String, followups: &mut Followups) {
        self.end(index, Outcome::ResourceInterrupted, followups);
        let slot = &self.slots[index];
        self.interruptions.push(ResourceInterruption {
            step: self.steps[slot.step].id.clone(),
            shard: slot.spec.shard,
            kind: kind.to_owned(),
            detail,
        });
    }

    fn cancel_pending(&mut self, reason: CancelReason, followups: &mut Followups) {
        self.cancelled = Some(reason);
        for slot in &mut self.slots {
            match slot.state {
                SlotState::Pending => slot.state = SlotState::Ended(Outcome::Cancelled),
                SlotState::Dispatched => followups.stop.push(slot.spec.id),
                SlotState::Ended(_) => {}
            }
        }
    }

    fn step_outcome(&self, index: usize) -> Outcome {
        let slots = || {
            let slots = self.steps[index].slots.iter();
            slots.map(|&index| (index, &self.slots[index]))
        };
        let any = |wanted: Outcome| {
            slots().any(|(_, slot)| slot.rerun.is_none() && slot.state == SlotState::Ended(wanted))
        };
        if slots().any(|(_, slot)| slot.state == SlotState::Ended(Outcome::Cancelled)) {
            return Outcome::Cancelled;
        }
        let over_budget = self
            .units_alone
            .as_ref()
            .is_some_and(|units_alone| units_alone.over_budget(index));
        // A re-run fails its step only through the planned shard it could not excuse.
        let failed = slots().any(|(index, slot)| {
            slot.rerun.is_none()
                && slot.state == SlotState::Ended(Outcome::Failed)
                && !self.excused(index)
        });
        if failed || over_budget {
            Outcome::Failed
        } else if any(Outcome::ResourceInterrupted) {
            Outcome::ResourceInterrupted
        } else {
            Outcome::Passed
        }
    }

    fn settle(&mut self, followups: &mut Followups) {
        for index in 0..self.steps.len() {
            if self.steps[index].outcome.is_some() {
                continue;
            }
            let blocked = self.steps[index].needs.iter().any(|need| {
                self.steps.iter().any(|other| {
                    &other.id == need
                        && other
                            .outcome
                            .is_some_and(|outcome| outcome != Outcome::Passed)
                })
            });
            let outcome = if blocked && self.cancelled.is_none() {
                for &slot in &self.steps[index].slots {
                    if self.slots[slot].state == SlotState::Pending {
                        self.slots[slot].state = SlotState::Ended(Outcome::Skipped);
                    }
                }
                Outcome::Skipped
            } else if self.steps[index]
                .slots
                .iter()
                .all(|&slot| matches!(self.slots[slot].state, SlotState::Ended(_)))
            {
                self.step_outcome(index)
            } else {
                continue;
            };
            self.steps[index].outcome = Some(outcome);
            followups.steps.push(StepEnded {
                step: self.steps[index].id.clone(),
                outcome,
            });
        }
        if self.outcome.is_none() && self.steps.iter().all(|step| step.outcome.is_some()) {
            let any = |wanted: Outcome| self.steps.iter().any(|step| step.outcome == Some(wanted));
            let outcome = match self.cancelled {
                Some(CancelReason::Cancelled) => Outcome::Cancelled,
                Some(CancelReason::Deadline) => Outcome::Deadline,
                None if any(Outcome::Failed) => Outcome::Failed,
                None if any(Outcome::ResourceInterrupted) => Outcome::ResourceInterrupted,
                None if any(Outcome::Cancelled) => Outcome::Cancelled,
                None => Outcome::Passed,
            };
            self.outcome = Some(outcome);
            followups.finished = Some(outcome);
        }
    }
}

fn unit_count(spec: &ShardSpec) -> u32 {
    u32::try_from(spec.units.len()).unwrap_or(u32::MAX)
}
