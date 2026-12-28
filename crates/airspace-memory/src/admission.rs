use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;

use airspace_model::{
    HostSnapshot, JobId, MemoryConfig, MemoryMode, PressureConfig, PressureLine, WaitReason,
    format_size,
};

use crate::pressure::Reopen;
use crate::{
    CapVerdict, Decision, DecisionKind, Estimate, PressureGate, PressureState, Would, cap_for,
};

const RECENT_GROWTH_MS: u64 = 2_000;
const FRESH_SAMPLES_TO_RELEASE: u32 = 2;

fn size(bytes: u64) -> String {
    for (unit, suffix) in [(1 << 30, "GiB"), (1 << 20, "MiB"), (1 << 10, "KiB")] {
        if bytes >= unit {
            let tenths = (bytes % unit * 10 + unit / 2) / unit;
            let whole = bytes / unit + tenths / 10;
            return if tenths.is_multiple_of(10) {
                format!("{whole} {suffix}")
            } else {
                format!("{whole}.{tenths} {suffix}")
            };
        }
    }
    format!("{bytes} B")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Usage {
    Leaf { anon: u64, shmem: u64 },
    Session { rss: u64 },
}

impl Usage {
    pub fn resident(self) -> u64 {
        match self {
            Self::Leaf { anon, shmem } => anon.saturating_add(shmem),
            Self::Session { rss } => rss,
        }
    }
}

/// A running job's learned growth over `memory.growth_horizon`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Growth {
    pub job: JobId,
    pub learned: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MemVerdict {
    Admit,
    Wait { reason: WaitReason, detail: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Assessment {
    pub verdict: MemVerdict,
    pub decision: Decision,
}

#[derive(Clone, Debug)]
struct Debit {
    bytes: u64,
    bursty: bool,
    charged_at_ms: u64,
    observed: u64,
    fresh_samples: u32,
}

impl Debit {
    fn outstanding(&self) -> u64 {
        self.bytes.saturating_sub(self.observed)
    }
}

#[derive(Clone, Debug)]
pub struct MemoryModel {
    config: MemoryConfig,
    cushion: u64,
    profile: Option<(String, u64)>,
    debits: BTreeMap<JobId, Debit>,
    samples: BTreeMap<JobId, VecDeque<(u64, u64)>>,
    pressure: PressureGate,
}

impl MemoryModel {
    pub fn new(memory: &MemoryConfig, pressure: &PressureConfig) -> Self {
        Self {
            config: memory.clone(),
            cushion: memory.desktop_cushion,
            profile: None,
            debits: BTreeMap::new(),
            samples: BTreeMap::new(),
            pressure: PressureGate::new(pressure, memory),
        }
    }

    /// Takes the active profile's `margin`.
    pub fn set_cushion(&mut self, bytes: u64) {
        self.cushion = bytes;
        self.pressure.set_cushion(bytes);
    }

    pub fn set_profile(&mut self, name: &str, total: u64) {
        if self.config.mode != MemoryMode::Enforce {
            self.profile = Some((name.to_owned(), total));
        }
    }

    pub fn cushion(&self) -> u64 {
        self.cushion
    }

    pub fn pressure(&self) -> &PressureGate {
        &self.pressure
    }

    pub fn pressure_mut(&mut self) -> &mut PressureGate {
        &mut self.pressure
    }

    /// Start debits not yet released, after subtracting what each start has been seen to hold.
    pub fn debits(&self) -> u64 {
        self.debits
            .values()
            .map(Debit::outstanding)
            .fold(0, u64::saturating_add)
    }

    /// `pending` holds the estimates admitted earlier in the same plan and not yet charged.
    pub fn assess(
        &self,
        job: &JobId,
        estimate: &Estimate,
        host: &HostSnapshot,
        running: &[Growth],
        pending: &[Estimate],
        now_ms: u64,
    ) -> Assessment {
        let growth_sum: u64 = running
            .iter()
            .map(|growth| growth.learned.max(self.recent_growth(&growth.job, now_ms)))
            .fold(0, u64::saturating_add);
        let debits = pending
            .iter()
            .map(|e| e.bytes)
            .fold(self.debits(), u64::saturating_add);
        let resident = running
            .iter()
            .filter_map(|growth| self.samples.get(&growth.job)?.back())
            .map(|&(_, bytes)| bytes)
            .fold(0, u64::saturating_add);
        let host_room = host
            .mem_available
            .saturating_sub(self.cushion)
            .saturating_sub(growth_sum)
            .saturating_sub(debits);

        let total = self.profile.as_ref().map_or(u64::MAX, |(_, total)| *total);
        let profile_room = total.saturating_sub(resident).saturating_sub(debits);
        let room = host_room.min(profile_room);
        let first = self.config.mode == MemoryMode::Hold
            && running.is_empty()
            && self.debits.is_empty()
            && pending.is_empty();
        let verdict = if first {
            MemVerdict::Admit
        } else if let Some(detail) = self.pressure_hold(pending) {
            MemVerdict::Wait {
                reason: WaitReason::Pressure,
                detail,
            }
        } else if estimate.bursty()
            && (self.config.mode == MemoryMode::Enforce || estimate.bytes <= room)
            && let Some(other) = self.unobserved_burst(pending)
        {
            MemVerdict::Wait {
                reason: WaitReason::StartBurst,
                detail: format!("start_burst: {other} is still unobserved"),
            }
        } else if let Some((name, total)) = &self.profile
            && (resident > *total || (profile_room <= host_room && estimate.bytes > profile_room))
        {
            let mut detail = format!(
                "the {name} profile allows {}, {} in use",
                size(*total),
                size(resident)
            );
            if resident > *total {
                let _ = write!(detail, ", {} over", size(resident - total));
            } else if debits > 0 {
                let _ = write!(detail, ", {} reserved for starts", size(debits));
            }
            MemVerdict::Wait {
                reason: WaitReason::Memory,
                detail,
            }
        } else if estimate.bytes > room {
            MemVerdict::Wait {
                reason: WaitReason::Memory,
                detail: format!(
                    "memory: needs {}, {} free after the {} kept",
                    size(estimate.bytes),
                    size(room),
                    size(self.cushion)
                ),
            }
        } else {
            MemVerdict::Admit
        };

        let (would, detail) = match &verdict {
            MemVerdict::Admit if first && estimate.bytes > room => (
                Would::Admit,
                "starting one job because none is running".into(),
            ),
            MemVerdict::Admit => (Would::Admit, format!("fits in {}", format_size(room))),
            MemVerdict::Wait { detail, .. } => (Would::Wait, detail.clone()),
        };
        let psi = |line: Option<PressureLine>| line.map_or(0.0, |line| line.avg10);
        Assessment {
            verdict,
            decision: Decision {
                ts_ms: now_ms,
                kind: DecisionKind::Admit,
                job: Some(job.clone()),
                would,
                enforced: self.config.mode != MemoryMode::Shadow,
                mem_available: host.mem_available,
                cushion: self.cushion,
                growth_sum,
                estimate: estimate.bytes,
                psi_some: psi(host.psi_memory.some),
                psi_full: psi(host.psi_memory.full),
                detail,
            },
        }
    }

    /// Debits a start before launch.
    pub fn charge(&mut self, job: &JobId, estimate: &Estimate, now_ms: u64) {
        self.debits.insert(
            job.clone(),
            Debit {
                bytes: estimate.bytes,
                bursty: estimate.bursty(),
                charged_at_ms: now_ms,
                observed: 0,
                fresh_samples: 0,
            },
        );
        self.pressure.start_charged(job);
    }

    /// A start's debit is released once `startup_settle` has passed and two samples were taken
    /// after it; until then it shrinks by the most resident memory the job was seen holding.
    pub fn observe(&mut self, job: &JobId, usage: Usage, now_ms: u64) {
        let resident = usage.resident();
        let samples = self.samples.entry(job.clone()).or_default();
        samples.push_back((now_ms, resident));
        while samples
            .front()
            .is_some_and(|&(at, _)| at.saturating_add(RECENT_GROWTH_MS) < now_ms)
        {
            samples.pop_front();
        }

        let settle_ms = u64::try_from(self.config.startup_settle.as_millis()).unwrap_or(u64::MAX);
        let Some(debit) = self.debits.get_mut(job) else {
            return;
        };
        debit.observed = debit.observed.max(resident);
        if now_ms >= debit.charged_at_ms.saturating_add(settle_ms) {
            debit.fresh_samples += 1;
        }
        if debit.fresh_samples >= FRESH_SAMPLES_TO_RELEASE {
            self.debits.remove(job);
            self.pressure.start_observed(job);
        }
    }

    /// Forgets a job that ended.
    pub fn release(&mut self, job: &JobId) {
        self.debits.remove(job);
        self.samples.remove(job);

        self.pressure.start_observed(job);
        self.pressure.victim_exited(job);
    }

    pub fn cap(&self, job: &JobId, estimate: &Estimate, mem_total: u64, now_ms: u64) -> CapVerdict {
        let bytes = cap_for(estimate, &self.config, mem_total, self.cushion);
        let detail = format!("cap {}", format_size(bytes));
        self.verdict(job, estimate, bytes, detail, now_ms)
    }

    /// The limit for a job that states no size, cut like a cap to what the machine can give.
    pub fn ceiling(
        &self,
        job: &JobId,
        estimate: &Estimate,
        ceiling: u64,
        mem_total: u64,
        now_ms: u64,
    ) -> CapVerdict {
        // A margin that leaves nothing must not become a limit of 0, which kills at once.
        let bytes = match mem_total.saturating_sub(self.cushion) {
            0 => ceiling,
            left => ceiling.min(left),
        };
        let detail = format!("ceiling {}", format_size(bytes));
        self.verdict(job, estimate, bytes, detail, now_ms)
    }

    fn verdict(
        &self,
        job: &JobId,
        estimate: &Estimate,
        bytes: u64,
        detail: String,
        now_ms: u64,
    ) -> CapVerdict {
        CapVerdict {
            bytes,
            decision: Decision {
                ts_ms: now_ms,
                kind: DecisionKind::Cap,
                job: Some(job.clone()),
                would: Would::Admit,
                enforced: self.config.mode == MemoryMode::Enforce,
                mem_available: 0,
                cushion: self.cushion,
                growth_sum: 0,
                estimate: estimate.bytes,
                psi_some: 0.0,
                psi_full: 0.0,
                detail,
            },
        }
    }

    fn recent_growth(&self, job: &JobId, now_ms: u64) -> u64 {
        let Some(samples) = self.samples.get(job) else {
            return 0;
        };
        let mut lowest = u64::MAX;
        let mut growth = 0;
        for &(_, resident) in samples
            .iter()
            .filter(|&&(at, _)| at <= now_ms && at.saturating_add(RECENT_GROWTH_MS) >= now_ms)
        {
            lowest = lowest.min(resident);
            growth = growth.max(resident - lowest);
        }
        growth
    }

    fn pressure_hold(&self, pending: &[Estimate]) -> Option<String> {
        match self.pressure.state() {
            PressureState::Paused => return Some("pressure: starts paused".into()),
            PressureState::Stopping => return Some("pressure: stopping a job".into()),
            PressureState::Open => {}
        }
        match self.pressure.reopen() {
            Reopen::Waiting if !pending.is_empty() => {}
            Reopen::Started(first) if self.debits.contains_key(first) => {}
            _ => return None,
        }
        Some("pressure: reopening with one start until it is observed".into())
    }

    fn unobserved_burst(&self, pending: &[Estimate]) -> Option<String> {
        if let Some(job) = self
            .debits
            .iter()
            .find_map(|(job, debit)| debit.bursty.then_some(job))
        {
            return Some(job.to_string());
        }
        pending
            .iter()
            .any(Estimate::bursty)
            .then(|| "a start admitted in this plan".into())
    }
}
