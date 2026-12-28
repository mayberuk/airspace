use airspace_model::{CpuConfig, HostSnapshot};

use crate::{Controls, RunningJob, millis};

/// Summing per-CPU idle fractions drifts just below whole numbers, which would refuse a job whose
/// minimum the host covers exactly.
pub(crate) const EPSILON: f64 = 1e-6;

/// How long a job that cannot be measured is charged its full grant.
const UNMEASURED_CHARGE_MS: u64 = 2_000;

/// Threads airspace may use, each budget net of headroom and of what running jobs have not shown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Available {
    /// Admission budget with every control applied.
    pub threads: f64,
    /// The status `free_threads`: every control applied, unseen use not subtracted.
    pub free_threads: u32,
    pub kept_threads: u32,
    pub held_threads: u32,
    /// Budget with the profile's kept CPUs and thread cap lifted.
    pub without_profile: f64,
    /// Budget with the threads held for named purposes given back.
    pub without_held: f64,
    /// Budget with no control applied.
    pub unrestricted: f64,
    /// Threads the measured running jobs use.
    pub jobs_used: f64,
    /// Threads charged for running jobs beyond their measured use.
    pub jobs_unseen: f64,
}

impl Available {
    pub(crate) fn after(self, consumed: u32) -> Self {
        let consumed = f64::from(consumed);
        Self {
            threads: (self.threads - consumed).max(0.0),
            without_profile: (self.without_profile - consumed).max(0.0),
            without_held: (self.without_held - consumed).max(0.0),
            unrestricted: (self.unrestricted - consumed).max(0.0),
            ..self
        }
    }
}

/// Threads to charge for a job beyond what the host's busy time already shows of it.
pub fn unseen(job: &RunningJob, start_charge_ms: u64) -> f64 {
    let threads = f64::from(job.threads);
    match job.used {
        Some(used) => fade(job.age_ms, start_charge_ms) * (threads - used).max(0.0),
        None if job.age_ms <= UNMEASURED_CHARGE_MS => threads,
        None => 0.0,
    }
}

/// Whether nothing is charged for a job although its use is unknown.
pub(crate) fn unaccounted(job: &RunningJob) -> bool {
    job.used.is_none() && job.age_ms > UNMEASURED_CHARGE_MS
}

/// 1 up to `start_charge_ms`, then a straight line down to 0 at one and a half times that.
#[expect(
    clippy::cast_precision_loss,
    reason = "process ages measured in milliseconds"
)]
fn fade(age_ms: u64, start_charge_ms: u64) -> f64 {
    let Some(past) = age_ms.checked_sub(start_charge_ms).filter(|&past| past > 0) else {
        return 1.0;
    };
    (1.0 - past as f64 / (start_charge_ms as f64 / 2.0)).max(0.0)
}

pub fn available_threads(
    snapshot: &HostSnapshot,
    cpu: &CpuConfig,
    controls: &Controls,
    running: &[RunningJob],
) -> Available {
    let keep = &controls.profile.keep_cpus;
    let (mut idle_all, mut idle_allowed, mut kept) = (0.0, 0.0, 0_u32);
    for (&cpu_id, &busy) in &snapshot.cpu_busy {
        let idle = if busy.is_finite() {
            1.0 - busy.clamp(0.0, 1.0)
        } else {
            0.0
        };
        idle_all += idle;
        if keep.contains(cpu_id) {
            kept += 1;
        } else {
            idle_allowed += idle;
        }
    }
    let start_charge = millis(cpu.start_charge);
    let (mut used, mut charged) = (0.0, 0.0);
    let (mut capped_used, mut capped) = (0.0, 0.0);
    for job in running {
        let unseen = unseen(job, start_charge);
        charged += unseen;
        if let Some(measured) = job.used {
            used += measured;
            capped_used += measured;
            capped += measured + unseen;
        } else {
            // The whole grant already stands in for the use, so its charge is not added again.
            capped_used += f64::from(job.threads);
            capped += f64::from(job.threads);
        }
    }
    let headroom = f64::from(cpu.headroom_threads);
    let held_threads = controls.held_threads();
    let held = f64::from(held_threads);
    let most = f64::from(controls.profile.max_threads);
    let cap = most - capped;
    let net = |idle: f64, held: f64| idle - headroom - held;

    Available {
        threads: net(idle_allowed, held + charged).min(cap).max(0.0),
        free_threads: whole(net(idle_allowed, held).min(most - capped_used)),
        kept_threads: kept,
        held_threads,
        without_profile: net(idle_all, held + charged).max(0.0),
        without_held: net(idle_allowed, charged).min(cap).max(0.0),
        unrestricted: net(idle_all, charged).max(0.0),
        jobs_used: used,
        jobs_unseen: charged,
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub(crate) fn whole(threads: f64) -> u32 {
    (threads + EPSILON).floor().clamp(0.0, f64::from(u32::MAX)) as u32
}

pub(crate) fn covers(budget: f64, threads: u32) -> bool {
    budget + EPSILON >= f64::from(threads)
}
