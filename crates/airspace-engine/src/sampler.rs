use std::collections::{BTreeMap, VecDeque};

use airspace_host::{CpuTimes, Pressure};
use airspace_model::{HostSnapshot, WaitReason};

use crate::engine::{Time, millis};
use crate::{Engine, EngineDeps, EngineError};

type CpuReading = (u64, BTreeMap<u32, CpuTimes>);

/// The most one sample may add to the idle-while-waiting time, so that a suspended machine or a
/// stalled daemon cannot claim hours of it.
const MAX_SAMPLE_GAP_MS: u64 = 5_000;

#[derive(Default)]
pub(crate) struct Sampler {
    cpu: VecDeque<CpuReading>,
    elapsed: u64,
    samples: u32,
    busy_sum: f64,
    busy_max: f64,
    mem_min: Option<u64>,
    previous_sample_ms: Option<u64>,
    idle_waiting_ms: u64,
    idle_waiting_thread_ms: u64,
}

impl Sampler {
    pub(crate) fn sample(
        &mut self,
        deps: &EngineDeps,
        time: Time,
    ) -> Result<(HostSnapshot, Pressure), EngineError> {
        let counters = deps.host.cpu_times()?;
        let mem = deps.host.meminfo()?;
        // Unreadable pressure counts as missing, so the gate restarts its calm count.
        let pressure = deps.host.pressure().unwrap_or_default();
        let cutoff = time.ms.saturating_sub(millis(deps.config.cpu.window));
        while self.cpu.get(1).is_some_and(|(at, _)| *at <= cutoff) {
            self.cpu.pop_front();
        }
        let prior = self.cpu.front();
        let cpu_busy = counters
            .iter()
            .map(|(&cpu, times)| {
                let earlier = prior
                    .and_then(|(_, prior)| prior.get(&cpu))
                    .copied()
                    .unwrap_or_default();
                (cpu, times.busy_fraction_since(&earlier))
            })
            .collect();
        if self.cpu.back().is_some_and(|(at, _)| *at == time.ms) {
            self.cpu.pop_back();
        }
        self.cpu.push_back((time.ms, counters));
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

impl Engine {
    fn record_idle_waiting(&mut self) {
        let gap = self
            .sampler
            .previous_sample_ms
            .replace(self.time.ms)
            .map_or(0, |previous| {
                self.time.ms.saturating_sub(previous).min(MAX_SAMPLE_GAP_MS)
            });
        let idle = self
            .scheduler
            .available(&self.snapshot, &self.controls, &self.sched_running())
            .free_threads;
        let for_a_thread = WaitReason::Cpu.code();
        if idle > 0
            && self
                .queue()
                .iter()
                .any(|entry| entry.reason == for_a_thread)
        {
            self.sampler.idle_waiting_ms += gap;
            self.sampler.idle_waiting_thread_ms += gap * u64::from(idle);
        }
    }

    pub(crate) fn record_utilisation(&mut self) -> Result<(), EngineError> {
        self.record_idle_waiting();
        let sampler = &mut self.sampler;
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
        self.utilisation_log.append(&serde_json::json!({
            "ts": self.time.wall, "threads": self.facts.threads,
            "busy_avg": sampler.busy_sum / f64::from(sampler.samples), "busy_max": sampler.busy_max,
            "mem_total": self.snapshot.mem_total, "mem_available_min": sampler.mem_min,
            "psi_mem_some_avg60": self.pressure.memory.some.map(|line| line.avg60),
            "running": self.jobs.values().filter(|job| job.running.is_some()).count(),
            "queued": queued,
            "idle_waiting_ms": sampler.idle_waiting_ms,
            "idle_waiting_thread_ms": sampler.idle_waiting_thread_ms,
            "mode": self.controls.active.name, "enforcement": self.enforcement.doc.state,
        }))?;
        sampler.elapsed = self.time.ms;
        sampler.samples = 0;
        sampler.busy_sum = 0.0;
        sampler.busy_max = 0.0;
        sampler.mem_min = None;
        sampler.idle_waiting_ms = 0;
        sampler.idle_waiting_thread_ms = 0;
        Ok(())
    }
}
