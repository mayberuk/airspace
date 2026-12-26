use airspace_model::Guard;

use crate::guard::{GuardResult, SerialProposal, over_limit_note, proposal};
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
    /// Guard re-runs queued, one unit each.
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
    /// Why the guard did not re-run a failed shard's units.
    pub guard_note: Option<String>,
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
    /// For a guard re-run, the parallel shard whose failure it checks.
    origin: Option<usize>,
}

#[derive(Debug)]
struct StepRun {
    id: String,
    needs: Vec<String>,
    slots: Vec<usize>,
    outcome: Option<Outcome>,
    guarded_units: u32,
    guard_note: Option<String>,
    guard: Vec<GuardResult>,
}

/// Drives one gate plan: hands out shards as their needs pass, takes their outcomes, re-queues,
/// runs the guard, and decides step and gate outcomes. The engine starts and stops processes.
#[derive(Debug)]
pub struct GateRun {
    gate: String,
    guard: Guard,
    guard_max_units: u32,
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
                guarded_units: 0,
                guard_note: None,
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
                self.fail(index, &mut followups);
            }
            ShardOutcome::TimedOut => self.fail(index, &mut followups),
            ShardOutcome::Stopped | ShardOutcome::Interrupted { .. }
                if self.cancelled.is_some() =>
            {
                self.end(index, Outcome::Cancelled, &mut followups);
            }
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
                    guard: step.guard.clone(),
                    guard_note: step.guard_note.clone(),
                })
                .collect(),
            serial_proposals: self.proposals.clone(),
            resource_interruptions: self.interruptions.clone(),
        }
    }

    fn push_slot(&mut self, mut spec: ShardSpec, step: usize, origin: Option<usize>) -> usize {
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
            origin,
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
        let Some(origin) = self.slots[index].origin else {
            return;
        };
        let passed = outcome == Outcome::Passed;
        let step = self.slots[index].step;
        let Some(unit) = self.slots[index].spec.units.first().cloned() else {
            return;
        };
        self.steps[step].guard.push(GuardResult {
            unit: unit.clone(),
            failed_in_parallel: true,
            passed_alone: passed,
        });
        if passed {
            let proposal = proposal(
                &self.steps[step].id,
                &unit,
                &self.context.gate_id,
                self.slots[origin].exit_code,
                &self.context.today,
            );
            followups.proposals.push(proposal.clone());
            self.proposals.push(proposal);
        }
    }

    fn fail(&mut self, index: usize, followups: &mut Followups) {
        self.end(index, Outcome::Failed, followups);
        let slot = &self.slots[index];
        if self.cancelled.is_some()
            || slot.spec.exclusive()
            || slot.spec.units.is_empty()
            || self.guard == Guard::Off
        {
            return;
        }
        let step = slot.step;
        if self.steps[step].guard_note.is_some() {
            return;
        }
        let units = slot.spec.units.clone();
        let wanted = self.steps[step]
            .guarded_units
            .saturating_add(u32::try_from(units.len()).unwrap_or(u32::MAX));
        if wanted > self.guard_max_units {
            self.steps[step].guard_note = Some(over_limit_note(wanted, self.guard_max_units));
            return;
        }
        self.steps[step].guarded_units = wanted;
        for unit in units {
            let mut spec = self.slots[index].spec.clone();
            spec.units = vec![unit];
            spec.kind = ShardKind::Guard;
            let guard = self.push_slot(spec, step, Some(index));
            self.steps[step].slots.push(guard);
            followups.guard.push(self.slots[guard].spec.id);
        }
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

    fn step_outcome(&self, step: &StepRun) -> Outcome {
        let slots = || step.slots.iter().map(|&index| (index, &self.slots[index]));
        let ended = |state: SlotState, wanted: Outcome| state == SlotState::Ended(wanted);
        if slots().any(|(_, slot)| ended(slot.state, Outcome::Cancelled)) {
            return Outcome::Cancelled;
        }
        let absolved = |origin: usize| {
            let units = &self.slots[origin].spec.units;
            !units.is_empty()
                && units.iter().all(|unit| {
                    slots().any(|(_, guard)| {
                        guard.origin == Some(origin)
                            && guard.spec.units.first() == Some(unit)
                            && ended(guard.state, Outcome::Passed)
                    })
                })
        };
        let failed = step.guard_note.is_some()
            || slots().any(|(index, slot)| {
                let parallel = !slot.spec.exclusive();
                let failed_here = ended(slot.state, Outcome::Failed);
                let guard_unresolved = slot.spec.kind == ShardKind::Guard
                    && ended(slot.state, Outcome::ResourceInterrupted);
                (failed_here && !(parallel && absolved(index))) || guard_unresolved
            });
        if failed {
            Outcome::Failed
        } else if slots().any(|(_, slot)| ended(slot.state, Outcome::ResourceInterrupted)) {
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
                self.step_outcome(&self.steps[index])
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
