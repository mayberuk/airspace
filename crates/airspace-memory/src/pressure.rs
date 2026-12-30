use airspace_model::{HostSnapshot, JobId, MemoryConfig, MemoryMode, PressureConfig, format_size};

use crate::{Decision, DecisionKind, Would, ratio};

/// Stalls count only while less than one part in this many of the RAM, or of a group's limit, is
/// available. With more, they come from one job at its own limit or a program being swapped in, and
/// holding starts helps neither.
const PLENTY_SHARE: u64 = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PressureState {
    Open,
    Paused,
    Stopping,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PressureUpdate {
    pub state: PressureState,
    /// Present when the state moved to `Paused` or back to `Open`; a stop is reported by
    /// [`PressureGate::pick_victim`].
    pub decision: Option<Decision>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Victim {
    pub job: JobId,
    pub rerunnable: bool,
    pub preemptible: bool,
    /// Anon plus shmem bytes, or the session's resident bytes in advisory enforcement.
    pub resident: u64,
    /// Work lost if the job is stopped now.
    pub elapsed_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Stop {
    pub job: JobId,
    pub decision: Decision,
}

#[derive(Clone, Copy, Debug)]
struct Reading {
    at_ms: u64,
    some_us: u64,
    full_us: u64,
}

impl Reading {
    fn of(host: &HostSnapshot, now_ms: u64) -> Option<Self> {
        Some(Self {
            at_ms: now_ms,
            some_us: host.psi_memory.some?.total_us,
            full_us: host.psi_memory.full?.total_us,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum StopProgress {
    None,
    Outstanding(JobId),
    AwaitingRead,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Reopen {
    Normal,
    Waiting,
    Started(JobId),
}

#[derive(Clone, Debug)]
pub struct PressureGate {
    config: PressureConfig,
    cushion: u64,
    mode: MemoryMode,
    state: PressureState,
    baseline: Option<Reading>,
    high_some_windows: u32,
    calm_windows: u32,
    stop: StopProgress,
    reopen: Reopen,
    some_pct: f64,
    full_pct: f64,
    mem_available: u64,
}

impl PressureGate {
    pub fn new(pressure: &PressureConfig, memory: &MemoryConfig) -> Self {
        Self {
            config: pressure.clone(),
            cushion: memory.desktop_cushion,
            mode: memory.mode,
            state: PressureState::Open,
            baseline: None,
            high_some_windows: 0,
            calm_windows: 0,
            stop: StopProgress::None,
            reopen: Reopen::Normal,
            some_pct: 0.0,
            full_pct: 0.0,
            mem_available: 0,
        }
    }

    pub fn set_cushion(&mut self, bytes: u64) {
        self.cushion = bytes;
    }

    pub fn state(&self) -> PressureState {
        self.state
    }

    /// Stall fractions come from the PSI totals across each `pressure.window`, not the kernel's
    /// ten-second average, which lags the two-second windows the thresholds are tuned for.
    pub fn update(&mut self, host: &HostSnapshot, now_ms: u64) -> PressureUpdate {
        self.update_in(host, now_ms, || None)
    }

    /// As [`Self::update`], for jobs that share a memory limit. `group` gives the limit and how much
    /// of it is available, and is asked once per window.
    pub fn update_in(
        &mut self,
        host: &HostSnapshot,
        now_ms: u64,
        group: impl FnOnce() -> Option<(u64, u64)>,
    ) -> PressureUpdate {
        let unchanged = PressureUpdate {
            state: self.state,
            decision: None,
        };
        // A gap in the readings is not calm, and no run of windows continues across it.
        let Some(reading) = Reading::of(host, now_ms) else {
            self.baseline = None;
            self.calm_windows = 0;
            self.high_some_windows = 0;
            return unchanged;
        };
        let Some(base) = self.baseline else {
            self.baseline = Some(reading);
            return unchanged;
        };
        let elapsed_ms = now_ms.saturating_sub(base.at_ms);
        let window_ms = u64::try_from(self.config.window.as_millis()).unwrap_or(u64::MAX);
        if elapsed_ms < window_ms.max(1) {
            return unchanged;
        }
        self.baseline = Some(reading);

        let wall_us = elapsed_ms.saturating_mul(1000);
        let some = ratio(reading.some_us.saturating_sub(base.some_us), wall_us);
        let full = ratio(reading.full_us.saturating_sub(base.full_us), wall_us);
        self.some_pct = some * 100.0;
        self.full_pct = full * 100.0;
        self.mem_available = host.mem_available;
        let short = host.mem_available < self.cushion.max(host.mem_total / PLENTY_SHARE)
            || group().is_some_and(|(limit, available)| available < limit / PLENTY_SHARE);
        self.high_some_windows = if some >= self.config.stop_some {
            self.high_some_windows.saturating_add(1)
        } else {
            0
        };
        let quiet = some < self.config.resume_some && full < self.config.resume_full;
        self.calm_windows = if quiet || !short {
            self.calm_windows.saturating_add(1)
        } else {
            0
        };

        match self.stop {
            StopProgress::Outstanding(_) => return unchanged,
            StopProgress::AwaitingRead => self.stop = StopProgress::None,
            StopProgress::None => {}
        }

        let stop = (short && full >= self.config.urgent_full)
            || (self.high_some_windows >= self.config.stop_windows
                && host.mem_available < self.cushion);
        let next = if stop && self.mode == MemoryMode::Hold {
            PressureState::Paused
        } else if stop {
            PressureState::Stopping
        } else {
            match self.state {
                PressureState::Open if short && some > self.config.pause_some => {
                    PressureState::Paused
                }
                PressureState::Open => PressureState::Open,
                PressureState::Paused | PressureState::Stopping
                    if self.calm_windows >= self.config.resume_windows =>
                {
                    PressureState::Open
                }
                PressureState::Paused | PressureState::Stopping => PressureState::Paused,
            }
        };
        if next == self.state {
            return unchanged;
        }

        let decision = match next {
            PressureState::Open => {
                self.reopen = Reopen::Waiting;
                Some(self.decision(
                    DecisionKind::Resume,
                    Would::Resume,
                    None,
                    0,
                    "reopen with one start".into(),
                ))
            }
            PressureState::Paused => {
                self.reopen = Reopen::Normal;
                if self.state == PressureState::Open {
                    self.calm_windows = 0;
                }
                let detail = format!(
                    "memory some {:.2}%, full {:.2}%",
                    self.some_pct, self.full_pct
                );
                Some(self.decision(DecisionKind::Pause, Would::Pause, None, 0, detail))
            }
            PressureState::Stopping => {
                self.reopen = Reopen::Normal;
                None
            }
        };
        self.state = next;
        PressureUpdate {
            state: next,
            decision,
        }
    }

    /// Picks the cheapest stoppable job: re-runnable, preemptible, holding resident memory, with
    /// the least elapsed work. Returns `None` outside `Stopping` or while an earlier stop has not
    /// exited and been followed by a fresh pressure window.
    pub fn pick_victim(&mut self, running: &[Victim], now_ms: u64) -> Option<Stop> {
        if self.state != PressureState::Stopping || self.stop != StopProgress::None {
            return None;
        }
        let victim = running
            .iter()
            .filter(|victim| victim.rerunnable && victim.preemptible && victim.resident > 0)
            .min_by(|a, b| {
                a.elapsed_ms
                    .cmp(&b.elapsed_ms)
                    .then(b.resident.cmp(&a.resident))
                    .then_with(|| a.job.cmp(&b.job))
            })?;
        self.stop = StopProgress::Outstanding(victim.job.clone());
        let detail = format!(
            "stop {} holding {} after {} ms",
            victim.job,
            format_size(victim.resident),
            victim.elapsed_ms
        );
        let mut decision = self.decision(
            DecisionKind::Stop,
            Would::Stop,
            Some(victim.job.clone()),
            victim.resident,
            detail,
        );
        decision.ts_ms = now_ms;
        Some(Stop {
            job: victim.job.clone(),
            decision,
        })
    }

    /// The next stop waits for a whole pressure window read after this exit.
    pub fn victim_exited(&mut self, job: &JobId) {
        if self.stop == StopProgress::Outstanding(job.clone()) {
            self.stop = StopProgress::AwaitingRead;
            self.baseline = None;
        }
    }

    pub(crate) fn reopen(&self) -> &Reopen {
        &self.reopen
    }

    pub(crate) fn start_charged(&mut self, job: &JobId) {
        if self.reopen == Reopen::Waiting {
            self.reopen = Reopen::Started(job.clone());
        }
    }

    pub(crate) fn start_observed(&mut self, job: &JobId) {
        if self.reopen == Reopen::Started(job.clone()) {
            self.reopen = Reopen::Normal;
        }
    }

    fn decision(
        &self,
        kind: DecisionKind,
        would: Would,
        job: Option<JobId>,
        estimate: u64,
        detail: String,
    ) -> Decision {
        Decision {
            ts_ms: self.baseline.map_or(0, |reading| reading.at_ms),
            kind,
            job,
            would,
            enforced: self.mode != MemoryMode::Shadow,
            mem_available: self.mem_available,
            cushion: self.cushion,
            growth_sum: 0,
            estimate,
            psi_some: self.some_pct,
            psi_full: self.full_pct,
            detail,
        }
    }
}
