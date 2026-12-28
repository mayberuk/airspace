use std::collections::BTreeSet;

use airspace_model::{DiskConfig, JobId};

#[derive(Clone, Copy, Debug)]
pub struct DiskReading<'a> {
    pub blocked_tasks: Option<u32>,
    pub full_pct: Option<f64>,
    pub late_ms: u64,
    pub config: &'a DiskConfig,
}

impl DiskReading<'_> {
    pub fn detail(&self) -> String {
        let mut signals = Vec::new();
        if let Some(count) = self.blocked_tasks.filter(|&count| count > 0) {
            signals.push(format!("{count} blocked tasks"));
        }
        if let Some(full) = self.full_pct {
            signals.push(format!("{full}% of the time full"));
        }
        if self.late_ms > 1_000 {
            signals.push(format!("sample {} ms late", self.late_ms));
        }
        if signals.is_empty() {
            signals.push("waiting for recovery".into());
        }
        format!("the disk is stalled: {}", signals.join(", "))
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DiskState {
    #[default]
    Clear,
    Tripped,
}

#[derive(Debug, Default)]
pub struct DiskGuard {
    state: DiskState,
    last_ms: Option<u64>,
    blocked: bool,
    calm_since: Option<u64>,
    outstanding: BTreeSet<JobId>,
    last_start_ms: Option<u64>,
}

impl DiskGuard {
    pub fn record_heavy_or_unknown(&mut self, job: JobId, now_ms: u64) {
        self.outstanding.insert(job);
        self.last_start_ms = Some(now_ms);
    }

    pub fn retain_outstanding(&mut self, keep: impl FnMut(&JobId) -> bool) {
        self.outstanding.retain(keep);
    }

    pub fn holds_heavy_or_unknown(&self, now_ms: u64, gap_ms: u64) -> bool {
        self.state == DiskState::Tripped
            && (!self.outstanding.is_empty()
                || self
                    .last_start_ms
                    .is_some_and(|last| now_ms.saturating_sub(last) < gap_ms))
    }

    pub fn state(&self) -> DiskState {
        self.state
    }

    pub fn update(&mut self, reading: DiskReading<'_>, now_ms: u64) -> DiskState {
        self.observe(reading, now_ms, true)
    }

    pub fn observe(
        &mut self,
        reading: DiskReading<'_>,
        now_ms: u64,
        new_sample: bool,
    ) -> DiskState {
        if self.last_ms.is_some_and(|last| now_ms <= last) {
            return self.state;
        }
        self.last_ms = Some(now_ms);
        let line = reading.config.blocked;
        let blocked = reading.blocked_tasks.unwrap_or(0);
        let full = reading.full_pct.unwrap_or(0.0);
        let threshold = reading.config.full * 100.0;
        let late = reading.late_ms > 1_000
            && (reading.blocked_tasks.is_some() || reading.full_pct.is_some());
        if late || full >= threshold || (new_sample && blocked >= line && self.blocked) {
            self.state = DiskState::Tripped;
            self.calm_since = None;
        } else if self.state == DiskState::Tripped {
            if blocked < line.div_ceil(2) && full < 8.0 {
                let since = self.calm_since.get_or_insert(now_ms);
                if now_ms - *since >= 2_000 {
                    self.state = DiskState::Clear;
                    self.calm_since = None;
                }
            } else {
                self.calm_since = None;
            }
        }
        if new_sample {
            self.blocked = blocked >= line;
        }
        self.state
    }
}
