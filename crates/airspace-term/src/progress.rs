use airspace_proto::{GuardResult, GuardSkip, Outcome, Response, ShardState};

use crate::{Level, Line, Role, duration};

fn prefix(level: Level) -> Line {
    let mut line = Line::new(level, usize::MAX);
    line.styled("aspc:", Role::Label);
    line.plain(" ");
    line
}

/// Render the progress events shared by gate and run streams, and the gate's final summary.
pub fn render_progress(event: &Response, level: Level) -> Option<String> {
    let mut line = prefix(level);
    match event {
        Response::Queued {
            id,
            position,
            of,
            reason,
            ..
        } => {
            line.plain(&format!("{id} "));
            line.styled("queued", Role::Waiting);
            line.plain(&format!(
                " — position {position} of {of}, waiting for {reason}"
            ));
        }
        Response::Started { id, .. } => {
            line.plain(&format!("{id} "));
            line.styled("started", Role::Running);
        }
        Response::Shard {
            id,
            step,
            shard,
            of,
            state,
            duration_ms,
            reason,
            ..
        } => {
            let (word, role) = shard_style(*state);
            line.plain(&format!("gate {id} {step} {shard}/{of} "));
            line.styled(word, role);
            if let Some(ms) = duration_ms {
                line.plain(&format!(" {}", duration(*ms)));
            }
            if let (ShardState::Running, Some(reason)) = (state, reason) {
                line.plain(&format!(" — {reason}"));
            }
        }
        Response::Preempted { id, reason } => {
            line.plain(&format!("{id} "));
            line.styled("preempted", Role::Preempted);
            line.plain(&format!(" — {reason}"));
        }
        Response::GateFinished { id, result } => {
            let (word, role) = outcome_style(result.outcome);
            let passed = result
                .steps
                .iter()
                .filter(|step| step.outcome == Outcome::Passed)
                .count();
            line.plain(&format!("gate {id} "));
            line.styled(word, role);
            line.plain(&format!(
                " — {passed}/{} steps passed in {}",
                result.steps.len(),
                duration(result.wall_ms)
            ));
        }
        _ => return None,
    }
    Some(line.finish())
}

/// `proposed` says that the gate proposes the unit, which a pass alone is not enough for.
pub fn render_guard(id: &str, result: &GuardResult, proposed: bool, level: Level) -> String {
    let mut line = prefix(level);
    line.plain(&format!("gate {id} guard {} alone → ", result.unit));
    if result.passed_alone {
        line.styled("passed", Role::Passed);
        if proposed {
            line.plain(" ");
            line.styled("(serial proposal)", Role::Label);
        }
    } else {
        line.styled("failed", Role::Failed);
    }
    line.finish()
}

pub fn render_guard_skip(step: &str, skip: &GuardSkip, level: Level) -> String {
    let mut line = Line::new(level, usize::MAX);
    line.styled("guard:", Role::Label);
    line.plain(&format!(" {step} shard {}: {}", skip.shard, skip.reason));
    line.finish()
}

fn shard_style(state: ShardState) -> (&'static str, Role) {
    match state {
        ShardState::Queued => ("queued", Role::Waiting),
        ShardState::Provisioning => ("provisioning", Role::Running),
        ShardState::Running => ("running", Role::Running),
        ShardState::Passed => ("passed", Role::Passed),
        ShardState::Failed => ("failed", Role::Failed),
        ShardState::Interrupted => ("interrupted", Role::Preempted),
        ShardState::Retrying => ("retrying", Role::Preempted),
        ShardState::Guard => ("guard", Role::Running),
    }
}

fn outcome_style(outcome: Outcome) -> (&'static str, Role) {
    match outcome {
        Outcome::Passed => ("passed", Role::Passed),
        Outcome::Failed => ("failed", Role::Failed),
        Outcome::Queued => ("queued", Role::Waiting),
        Outcome::Preempted => ("preempted", Role::Preempted),
        Outcome::ResourceInterrupted => ("resource_interrupted", Role::Preempted),
        Outcome::Cancelled => ("cancelled", Role::Preempted),
        Outcome::Deadline => ("deadline", Role::Failed),
        Outcome::Skipped => ("skipped", Role::Idle),
        Outcome::Error => ("error", Role::Failed),
    }
}
