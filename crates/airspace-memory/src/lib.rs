#![deny(unsafe_code)]

mod admission;
mod caps;
mod estimate;
mod pressure;

pub use admission::{Assessment, Growth, MemVerdict, MemoryModel, Usage};
pub use caps::{CapVerdict, cap_for, retry_allowed, retry_estimate};
pub use estimate::{Confidence, Estimate, estimate};
pub use pressure::{PressureGate, PressureState, PressureUpdate, Stop, Victim};

use airspace_model::JobId;

/// One `decisions.jsonl` row: what memory model D would do. `enforced` mirrors `memory.mode`; a
/// shadow-mode caller acts on none of them but the `cap` of a job that states a size or has a ceiling.
#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    pub ts_ms: u64,
    pub kind: DecisionKind,
    pub job: Option<JobId>,
    pub would: Would,
    pub enforced: bool,
    pub mem_available: u64,
    pub cushion: u64,
    pub growth_sum: u64,
    pub estimate: u64,
    /// Percent of time stalled.
    pub psi_some: f64,
    /// Percent of time stalled.
    pub psi_full: f64,
    pub detail: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecisionKind {
    Admit,
    Pause,
    Resume,
    Stop,
    Cap,
}

impl DecisionKind {
    pub fn code(self) -> &'static str {
        match self {
            Self::Admit => "admit",
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Stop => "stop",
            Self::Cap => "cap",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Would {
    Admit,
    Wait,
    Pause,
    Resume,
    Stop,
}

impl Would {
    pub fn code(self) -> &'static str {
        match self {
            Self::Admit => "admit",
            Self::Wait => "wait",
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Stop => "stop",
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "byte counts stay below 2^53, where f64 holds every integer exactly"
)]
fn scale(bytes: u64, factor: f64) -> u64 {
    let product = bytes as f64 * factor;
    let nearest = product.round();
    // Percentages such as 0.15 are inexact in binary; rounding noise must not add a byte.
    if (product - nearest).abs() <= product * f64::EPSILON * 4.0 {
        nearest as u64
    } else {
        product.ceil() as u64
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "stall and wall microseconds stay below 2^53"
)]
fn ratio(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}
