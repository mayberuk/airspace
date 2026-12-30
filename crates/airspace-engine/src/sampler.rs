use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use airspace_host::{CpuTimes, Pressure};
use airspace_memory::{DiskGuard, DiskReading, DiskState};
use airspace_model::{CpuList, HostSnapshot, WaitReason};
use airspace_proto::QueueEntry;
use airspace_sched::{Controls, Lag};

use crate::engine::{Time, millis};
use crate::{Engine, EngineDeps, EngineError};

/// The most one sample may add to the idle-while-waiting time, so that a suspended machine or a
/// stalled daemon cannot claim hours of it.
const MAX_SAMPLE_GAP_MS: u64 = 5_000;

/// Readings of growing counters by time, oldest first.
#[derive(Default)]
struct Window<T>(VecDeque<(u64, T)>);

impl<T> Window<T> {
    /// The reading to measure from: the newest that is at least a window old, or else the oldest.
    fn base(&mut self, now_ms: u64, window_ms: u64) -> Option<&(u64, T)> {
        let cutoff = now_ms.saturating_sub(window_ms);
        while self.0.get(1).is_some_and(|(at, _)| *at <= cutoff) {
            self.0.pop_front();
        }
        self.0.front()
    }

    fn push(&mut self, now_ms: u64, reading: T) {
        if self.0.back().is_some_and(|(at, _)| *at == now_ms) {
            self.0.pop_back();
        }
        self.0.push_back((now_ms, reading));
    }
}

/// How many threads a job kept busy over the window that the host's busy time covers.
#[derive(Default)]
pub(crate) struct CpuUse {
    /// Processor time in microseconds, without the steps back of the job's own counter.
    grown: Window<u64>,
    total: u64,
    counter: Option<u64>,
    used: Option<f64>,
    unknown_since: Option<u64>,
    /// The first time it was followed, and its age then.
    followed: Option<(u64, u64)>,
}

impl CpuUse {
    /// Takes the job's counter, or `None` when it cannot be read. `age_ms` counts only the first
    /// time, since it comes from the wall clock, which can be set.
    pub(crate) fn read(&mut self, now_ms: u64, window_ms: u64, counter: Option<u64>, age_ms: u64) {
        self.followed.get_or_insert((now_ms, age_ms));
        self.used = counter.and_then(|counter| self.measure(now_ms, window_ms, counter));
        if self.used.is_some() {
            self.unknown_since = None;
        } else {
            self.unknown_since.get_or_insert(now_ms);
        }
    }

    fn measure(&mut self, now_ms: u64, window_ms: u64, counter: u64) -> Option<f64> {
        let grown = counter.checked_sub(self.counter.replace(counter).unwrap_or(counter));
        self.total += grown.unwrap_or(0);
        let base = self.grown.base(now_ms, window_ms).copied();
        self.grown.push(now_ms, self.total);
        grown?;
        let (since, earlier) = base?;
        let span_us = now_ms.saturating_sub(since) * 1_000;
        #[expect(
            clippy::cast_precision_loss,
            reason = "processor time within a window stays far below 2^52 microseconds"
        )]
        let used = (self.total - earlier) as f64 / span_us as f64;
        (span_us > 0).then_some(used)
    }

    /// Brings the measured use up to `now_ms` without entering the reading into the window.
    pub(crate) fn refresh(&mut self, now_ms: u64, window_ms: u64, counter: u64) {
        let Some(grown) = self.counter.and_then(|last| counter.checked_sub(last)) else {
            return;
        };
        let Some(&(since, earlier)) = self.grown.base(now_ms, window_ms) else {
            return;
        };
        let span_us = now_ms.saturating_sub(since) * 1_000;
        if self.used.is_some() && span_us > 0 {
            #[expect(
                clippy::cast_precision_loss,
                reason = "processor time within a window stays far below 2^52 microseconds"
            )]
            let used = (self.total + grown - earlier) as f64 / span_us as f64;
            self.used = Some(used);
        }
    }

    /// Threads kept busy since the previous sample, or `None` when that cannot be read. A job first
    /// followed at this sample has run for no part of that time.
    pub(crate) fn since_last(&self, now_ms: u64) -> Option<f64> {
        if self.followed.is_none_or(|(at, _)| at >= now_ms) {
            return Some(0.0);
        }
        self.used?;
        let mut readings = self.grown.0.iter().rev();
        let ((now, total), (before, earlier)) = (readings.next()?, readings.next()?);
        let span_us = now.saturating_sub(*before) * 1_000;
        #[expect(
            clippy::cast_precision_loss,
            reason = "processor time between two samples stays far below 2^52 microseconds"
        )]
        let used = (total - earlier) as f64 / span_us as f64;
        (span_us > 0).then_some(used)
    }

    /// The measured use with the job's age or, without one, how long it has been unknown.
    pub(crate) fn at(&self, now_ms: u64) -> (Option<f64>, u64) {
        let age = if self.used.is_some() {
            self.followed
                .map_or(0, |(at, age)| age.saturating_add(now_ms.saturating_sub(at)))
        } else {
            self.unknown_since
                .map_or(0, |since| now_ms.saturating_sub(since))
        };
        (self.used, age)
    }
}

/// A job whose use the host's busy time still averages in.
pub(crate) struct EndedJob {
    seen: CpuUse,
    leaf: Option<String>,
    session: u32,
    /// None of its processes is left. Until then what they use cannot be told from what it used.
    emptied: bool,
}

impl EndedJob {
    pub(crate) fn new(seen: CpuUse, leaf: Option<String>, session: u32) -> Self {
        Self {
            seen,
            leaf,
            session,
            emptied: false,
        }
    }

    /// Processor time in microseconds since that sample. After failed reads it counts only from the
    /// next one that worked, which may hold use from before the sample.
    fn used_since(&self, at_ms: u64) -> u64 {
        let mut readings = self.seen.grown.0.iter();
        readings
            .find(|(at, _)| *at >= at_ms)
            .map_or(0, |(_, base)| self.seen.total - base)
    }
}

/// Idle time while requests waited, in the current history row.
#[derive(Default)]
struct IdleCount {
    thread_ms: u64,
    ms_by_reason: BTreeMap<String, u64>,
}

impl IdleCount {
    fn add(&mut self, reason: &str, gap_ms: u64, idle: u32) {
        if gap_ms == 0 || idle == 0 {
            return;
        }
        *self.ms_by_reason.entry(reason.into()).or_default() += gap_ms;
        if reason == WaitReason::Cpu.code() {
            self.thread_ms += gap_ms * u64::from(idle);
        }
    }

    fn cpu_ms(&self) -> u64 {
        let cpu = WaitReason::Cpu.code();
        self.ms_by_reason
            .get(cpu.as_ref())
            .copied()
            .unwrap_or_default()
    }
}

#[derive(Default)]
pub(crate) struct Sampler {
    cpu: Window<BTreeMap<u32, CpuTimes>>,
    busy_since_last: BTreeMap<u32, f64>,
    ended: Vec<EndedJob>,
    /// The CPUs the profile keeps free, and since when they are these.
    kept: Option<(CpuList, u64)>,
    elapsed: u64,
    samples: u32,
    busy_sum: f64,
    busy_max: f64,
    jobs_used_sum: f64,
    jobs_unseen_sum: f64,
    jobs_ended_sum: f64,
    mem_min: Option<u64>,
    pub(crate) disk: DiskGuard,
    pub(crate) disk_wait: Option<String>,
    disk_trips: u32,
    disk_clears: u32,
    interval_start_ms: u64,
    due_ms: Option<u64>,
    previous_sample_ms: Option<u64>,
    /// The wait at the previous sample that idle threads count against, and the controls then.
    waited_for: Option<(String, Controls)>,
    idle_averaged: IdleCount,
    idle_measured: IdleCount,
}

impl Sampler {
    /// For a job that starts now. It used nothing at the earlier samples, so that its use is spread
    /// over the same time as the host's.
    pub(crate) fn launched_now(&self, now_ms: u64) -> CpuUse {
        CpuUse {
            grown: Window(self.cpu.0.iter().map(|(at, _)| (*at, 0)).collect()),
            counter: Some(0),
            unknown_since: Some(now_ms),
            followed: Some((now_ms, 0)),
            ..CpuUse::default()
        }
    }

    pub(crate) fn job_ended(&mut self, job: EndedJob) {
        self.ended.push(job);
    }

    /// Threads that ended jobs used on average over the window of the host's busy time.
    pub(crate) fn ended_use(&self, now_ms: u64) -> f64 {
        let Some((since, _)) = self.cpu.0.front() else {
            return 0.0;
        };
        let span_us = now_ms.saturating_sub(*since) * 1_000;
        if span_us == 0 {
            return 0.0;
        }
        // A job keeps the CPUs it was started on, so an older one may have used CPUs now kept free.
        let kept_since = self.kept.as_ref().map_or(0, |(_, since)| *since);
        let used_us: u64 = self
            .ended
            .iter()
            .filter(|job| job.emptied)
            .filter(|job| job.seen.followed.is_some_and(|(at, _)| at >= kept_since))
            .map(|job| job.used_since(*since))
            .sum();
        #[expect(
            clippy::cast_precision_loss,
            reason = "processor time within a window stays far below 2^52 microseconds"
        )]
        let threads = used_us as f64 / span_us as f64;
        threads
    }

    /// The processors' busy time over the window, without entering it into the window.
    pub(crate) fn cpu_busy_now(
        &mut self,
        deps: &EngineDeps,
        time: Time,
    ) -> Result<BTreeMap<u32, f64>, EngineError> {
        let counters = deps.host.cpu_times()?;
        Ok(self.busy_over_window(&counters, time.ms, millis(deps.config.cpu.window)))
    }

    fn busy_over_window(
        &mut self,
        counters: &BTreeMap<u32, CpuTimes>,
        now_ms: u64,
        window_ms: u64,
    ) -> BTreeMap<u32, f64> {
        let prior = self.cpu.base(now_ms, window_ms);
        counters
            .iter()
            .map(|(&cpu, times)| {
                let earlier = prior
                    .and_then(|(_, prior)| prior.get(&cpu))
                    .copied()
                    .unwrap_or_default();
                (cpu, times.busy_fraction_since(&earlier))
            })
            .collect()
    }

    pub(crate) fn sample(
        &mut self,
        deps: &EngineDeps,
        time: Time,
    ) -> Result<(HostSnapshot, Pressure), EngineError> {
        let counters = deps.host.cpu_times()?;
        let mem = deps.host.meminfo()?;
        // Unreadable pressure counts as missing, so the gate restarts its calm count.
        let pressure = deps.host.pressure().unwrap_or_default();
        let last = self.cpu.0.back();
        self.busy_since_last = counters
            .iter()
            .map(|(&cpu, times)| {
                let earlier = last.and_then(|(_, last)| last.get(&cpu));
                // A CPU that is not known to have been idle counts as busy.
                let busy = earlier
                    .filter(|earlier| times.total() > earlier.total())
                    .map_or(1.0, |earlier| times.busy_fraction_since(earlier));
                (cpu, busy)
            })
            .collect();
        let cpu_busy = self.busy_over_window(&counters, time.ms, millis(deps.config.cpu.window));
        self.cpu.push(time.ms, counters);
        if let Some((since, _)) = self.cpu.0.front() {
            self.ended.retain(|job| job.used_since(*since) > 0);
        }
        Ok((
            HostSnapshot {
                sampled_at: time.wall,
                cpu_busy,
                mem_total: mem.total,
                mem_available: mem.available,
                psi_memory: pressure.memory.sample(),
                psi_cpu: pressure.cpu.sample(),
            },
            pressure,
        ))
    }
}

/// Whether the job would start if more threads were free.
fn waits_for_thread(entry: &QueueEntry) -> bool {
    if entry.reason == WaitReason::Cpu.code() {
        // A limit that cannot be set carries this reason too.
        return !entry.detail.starts_with("no CPU limit");
    }
    // A job wider than the profile allows and new work it holds have other details, and more free
    // threads start neither.
    entry.reason == WaitReason::Profile.code()
        && entry.detail.contains(": need ")
        && entry.need.free < entry.need.need
}

impl Engine {
    pub(crate) fn note_kept_cpus(&mut self) {
        let keep = &self.controls.profile.keep_cpus;
        match &self.sampler.kept {
            Some((kept, _)) if kept == keep => {}
            Some(_) => self.sampler.kept = Some((keep.clone(), self.time.ms)),
            None => self.sampler.kept = Some((keep.clone(), 0)),
        }
    }

    pub(crate) fn note_emptied_jobs(&mut self) {
        for job in &mut self.sampler.ended {
            job.emptied = job.emptied
                || match (&job.leaf, &self.deps.cgroups) {
                    (Some(leaf), Some(groups)) => groups.leaf_populated(leaf) == Some(false),
                    (Some(_), None) => false,
                    (None, _) => {
                        let session = self.deps.host.session_usage(job.session);
                        session.is_ok_and(|usage| usage.processes == 0)
                    }
                };
        }
    }

    fn sample_interval(&self) -> Duration {
        let memory = &self.deps.config.memory;
        if self.jobs.is_empty() && self.hooks.is_empty() && self.recovered_setups.is_empty() {
            memory.idle_sample_interval
        } else {
            memory.sample_interval
        }
    }

    pub(crate) fn time_to_sample(&self) -> Duration {
        let due = self.sampler.due_ms.unwrap_or(self.time.ms);
        Duration::from_millis(due.saturating_sub(self.deps.clock.now_ms()))
    }

    pub(crate) fn update_admission_sample(&mut self) -> Result<(), EngineError> {
        let interval = millis(self.sample_interval());
        let sampler = &mut self.sampler;
        let new_sample = sampler.due_ms.is_none()
            || self.time.ms.saturating_sub(sampler.interval_start_ms) >= interval;
        if new_sample {
            sampler.interval_start_ms = self.time.ms;
        }
        let due = sampler.interval_start_ms.saturating_add(interval);
        let late_ms = sampler
            .due_ms
            .replace(due)
            .map_or(0, |at| self.time.ms.saturating_sub(at));
        let reading = DiskReading {
            blocked_tasks: self.pressure.blocked_tasks,
            full_pct: self.pressure.io.full.map(|line| line.avg10),
            late_ms,
            config: &self.deps.config.disk,
        };
        sampler.disk.retain_outstanding(|id| {
            self.jobs
                .get(id)
                .is_some_and(|job| job.reservation.is_some())
        });
        let previous = sampler.disk.state();
        let state = sampler.disk.observe(reading, self.time.ms, new_sample);
        sampler.disk_wait = (state == DiskState::Tripped).then(|| reading.detail());
        if previous != state {
            let (would, detail) = if let Some(detail) = &sampler.disk_wait {
                sampler.disk_trips += 1;
                ("pause", detail.as_str())
            } else {
                sampler.disk_clears += 1;
                ("resume", "the disk has recovered")
            };
            self.decisions_log.append(&serde_json::json!({
                "ts": self.time.wall, "kind": "disk", "would": would, "enforced": true,
                "memory_rule": self.deps.config.memory.mode,
                "job": null, "detail": detail, "blocked_tasks": reading.blocked_tasks,
                "io_full_avg10": reading.full_pct, "late_ms": late_ms,
            }))?;
        }
        Ok(())
    }

    /// The wait that idle threads count against now, if any: one reason, and the processor first.
    fn idle_wait(&self) -> Option<String> {
        if self.controls.holds.starts.is_some() {
            return None;
        }
        let cpu = WaitReason::Cpu.code();
        let memory = WaitReason::Memory.code();
        let pace = WaitReason::StartBurst.code();
        let pressure = WaitReason::Pressure.code();
        let queued = self.queue();
        if queued.iter().any(waits_for_thread) {
            return Some(cpu.into_owned());
        }
        queued.into_iter().find_map(|entry| {
            let reason = entry.reason.as_str();
            let eligible = reason == pace
                || reason == memory && entry.detail.starts_with("memory:")
                || reason == pressure
                    && self.sampler.disk_wait.as_deref() != Some(entry.detail.as_str());
            eligible.then_some(entry.reason)
        })
    }

    /// Whole threads that were idle and allowed since the previous sample, under its controls.
    fn idle_since_last(&self, controls: &Controls) -> u32 {
        let snapshot = HostSnapshot {
            cpu_busy: self.sampler.busy_since_last.clone(),
            ..self.snapshot.clone()
        };
        let mut running = self.sched_running();
        for entry in &mut running {
            if let Some(process) = &self.jobs[&entry.job].running {
                entry.used = process.watch.cpu.since_last(self.time.ms);
            }
        }
        self.scheduler
            .available(&snapshot, controls, &running, Lag::default())
            .free_threads
    }

    fn record_idle_waiting(&mut self, averaged: u32) {
        let gap = self
            .sampler
            .previous_sample_ms
            .replace(self.time.ms)
            .map_or(0, |previous| {
                self.time.ms.saturating_sub(previous).min(MAX_SAMPLE_GAP_MS)
            });
        // The time since the previous sample belongs to the wait that was on then: the starts at
        // this sample used none of it.
        if let Some((wait, controls)) = self.sampler.waited_for.take() {
            let idle = self.idle_since_last(&controls);
            self.sampler.idle_measured.add(&wait, gap, idle);
        }
        let wait = self.idle_wait();
        if let Some(wait) = &wait {
            self.sampler.idle_averaged.add(wait, gap, averaged);
        }
        self.sampler.waited_for = wait.map(|wait| (wait, self.controls.clone()));
    }

    pub(crate) fn record_utilisation(&mut self) -> Result<(), EngineError> {
        let threads = self.scheduler.available(
            &self.snapshot,
            &self.controls,
            &self.sched_running(),
            self.lag(),
        );
        self.record_idle_waiting(threads.free_threads);
        let sampler = &mut self.sampler;
        sampler.jobs_used_sum += threads.jobs_used;
        sampler.jobs_unseen_sum += threads.jobs_unseen;
        sampler.jobs_ended_sum += threads.jobs_ended;
        let busy: f64 = self.snapshot.cpu_busy.values().sum();
        sampler.busy_max = sampler.busy_max.max(busy);
        sampler.busy_sum += busy;
        sampler.samples = sampler.samples.saturating_add(1);
        let available = self.snapshot.mem_available;
        sampler.mem_min = Some(
            sampler
                .mem_min
                .map_or(available, |minimum| minimum.min(available)),
        );
        if self.time.ms.saturating_sub(sampler.elapsed)
            < millis(self.deps.config.sampler.history_interval)
        {
            return Ok(());
        }
        let queued = self.queue().len();
        let sampler = &mut self.sampler;
        let taken = f64::from(sampler.samples);
        self.utilisation_log.append(&serde_json::json!({
            "ts": self.time.wall, "threads": self.facts.threads,
            "busy_avg": sampler.busy_sum / taken, "busy_max": sampler.busy_max,
            "jobs_used_avg": sampler.jobs_used_sum / taken,
            "jobs_unseen_avg": sampler.jobs_unseen_sum / taken,
            "jobs_ended_avg": sampler.jobs_ended_sum / taken,
            "mem_total": self.snapshot.mem_total, "mem_available_min": sampler.mem_min,
            "psi_mem_some_avg60": self.pressure.memory.some.map(|line| line.avg60),
            "running": self.jobs.values().filter(|job| job.running.is_some()).count(),
            "queued": queued,
            "disk_trips": sampler.disk_trips, "disk_clears": sampler.disk_clears,
            "idle_waiting_ms": sampler.idle_averaged.cpu_ms(),
            "missed_starts": sampler.idle_averaged.ms_by_reason,
            "idle_waiting_thread_ms": sampler.idle_averaged.thread_ms,
            "corrected": {
                "idle_waiting_ms": sampler.idle_measured.cpu_ms(),
                "missed_starts": sampler.idle_measured.ms_by_reason,
                "idle_waiting_thread_ms": sampler.idle_measured.thread_ms,
            },
            "mode": self.controls.active.name, "enforcement": self.enforcement.doc.state,
        }))?;
        sampler.elapsed = self.time.ms;
        sampler.samples = 0;
        sampler.busy_sum = 0.0;
        sampler.busy_max = 0.0;
        sampler.jobs_used_sum = 0.0;
        sampler.jobs_unseen_sum = 0.0;
        sampler.jobs_ended_sum = 0.0;
        sampler.mem_min = None;
        sampler.disk_trips = 0;
        sampler.disk_clears = 0;
        sampler.idle_averaged = IdleCount::default();
        sampler.idle_measured = IdleCount::default();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{CpuUse, EndedJob};

    #[test]
    fn a_reading_after_failed_ones_gives_back_nothing_from_before_the_window() {
        let mut seen = CpuUse::default();
        seen.read(0, 2_000, Some(0), 0);
        seen.read(250, 2_000, None, 0);
        // One thread busy all the time, and read again only at 5 s.
        for (at_ms, used_us) in [(5_000, 5_000_000), (5_250, 5_250_000)] {
            seen.read(at_ms, 2_000, Some(used_us), 0);
        }
        let job = EndedJob::new(seen, None, 1);
        for (since_ms, used_us) in [(4_750, 250_000), (5_000, 250_000), (5_250, 0), (6_000, 0)] {
            assert_eq!(job.used_since(since_ms), used_us, "{since_ms}");
        }
    }
}
