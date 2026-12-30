#![deny(unsafe_code)]

mod controls;
mod cpu;
mod profiles;
mod queue;
mod resources;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use airspace_model::{
    CpuList, HostFacts, HostSnapshot, JobId, JobSpec, MachineConfig, RequestId, WaitReason,
};

pub use controls::{Controls, Expired, OwnLimits, UnknownProfile};
pub use cpu::{Available, Lag, available_threads, unseen};
pub use profiles::{affinity, is_heavy, new_work_holds, priority_of, thread_ceiling};
pub use resources::{
    Grant, Holder, Lease, PortProbe, Refusal, ResourceBook, ResourceKey, ResourceKind, ResourceUse,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NeedKind {
    Threads,
    Resource,
    Profile,
    Hold,
    GateLimit,
}

/// What a waiting job needs, in the shape of the status `need` object; `holder` is the request
/// that holds the resource, or the older request with first claim under the age limit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Need {
    pub kind: NeedKind,
    pub name: Option<String>,
    pub need: u64,
    pub free: u64,
    pub total: u64,
    pub holder: Option<RequestId>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RunningJob {
    pub job: JobId,
    pub request: RequestId,
    /// What it was granted.
    pub threads: u32,
    /// Threads it kept busy over the window that the host's busy time covers; `None` when that
    /// cannot be told.
    pub used: Option<f64>,
    /// Since it started or, while `used` is `None`, since its use has been unknown.
    pub age_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Candidate {
    pub job: JobId,
    pub threads: u32,
    pub leases: Vec<Lease>,
    pub affinity: Option<CpuList>,
}

/// `position` is 1-based in queue order; `never_fits` marks a need that the current profile and
/// resource declarations can never satisfy, so it claims nothing under the age limit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Wait {
    pub job: JobId,
    pub reason: WaitReason,
    pub position: u32,
    pub need: Need,
    pub never_fits: bool,
    /// The cause in words, where `need` does not tell it.
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SchedPlan {
    pub candidates: Vec<Candidate>,
    pub waits: Vec<Wait>,
    pub available: Available,
    /// Running jobs to give more threads, each with its new total.
    pub growth: Vec<(JobId, u32)>,
}

/// A running job that can take more threads.
#[derive(Clone, Debug)]
pub struct Growing {
    pub spec: JobSpec,
    pub threads: u32,
    /// The number it would get without a narrow start.
    pub most: u32,
    /// Processor time used beyond what was planned for it, past the margin that makes it overdue.
    pub overdue_ms: Option<u64>,
    /// Planned processor time it has left.
    pub left_ms: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub(crate) spec: JobSpec,
    pub(crate) peak: Option<u64>,
    pub(crate) uses: Vec<ResourceUse>,
    pub(crate) enqueued_ms: u64,
    pub(crate) seq: u64,
}

#[derive(Debug)]
pub struct Scheduler {
    config: MachineConfig,
    host: HostFacts,
    queue: Vec<Entry>,
    next_seq: u64,
    book: ResourceBook,
    last_start_ms: Option<u64>,
    proposed: BTreeMap<JobId, Vec<(ResourceKey, Grant)>>,
    /// Jobs of steps that have shown they can grow; only these start narrow and lend threads.
    growable: BTreeSet<JobId>,
    /// The number each planned candidate would have got without a narrow start.
    most: BTreeMap<JobId, u32>,
    /// Threads given to running jobs that the host's busy time does not show yet.
    fresh: f64,
}

impl Scheduler {
    pub fn new(config: MachineConfig, host: HostFacts) -> Self {
        let book = ResourceBook::new(config.ports.range.clone());
        Self {
            config,
            host,
            queue: Vec::new(),
            next_seq: 0,
            book,
            last_start_ms: None,
            proposed: BTreeMap::new(),
            growable: BTreeSet::new(),
            most: BTreeMap::new(),
            fresh: 0.0,
        }
    }

    /// Queues a job with the resources its step uses; a job id already queued keeps its original
    /// entry and place, and the call returns false.
    pub fn enqueue(&mut self, spec: JobSpec, uses: Vec<ResourceUse>, now_ms: u64) -> bool {
        if self.queue.iter().any(|entry| entry.spec.id == spec.id) {
            return false;
        }
        self.next_seq += 1;
        self.queue.push(Entry {
            spec,
            peak: None,
            uses,
            enqueued_ms: now_ms,
            seq: self.next_seq,
        });
        true
    }

    pub fn set_memory(&mut self, job: &JobId, bytes: u64) {
        if let Some(entry) = self.queue.iter_mut().find(|entry| &entry.spec.id == job) {
            entry.peak = Some(bytes);
        }
    }

    pub fn remove(&mut self, job: &JobId) -> Option<JobSpec> {
        self.proposed.remove(job);
        let index = self.queue.iter().position(|entry| &entry.spec.id == job)?;
        Some(self.queue.remove(index).spec)
    }

    pub fn queued(&self) -> impl Iterator<Item = &JobSpec> {
        self.queue.iter().map(|entry| &entry.spec)
    }

    pub fn set_growable(&mut self, job: &JobId, growable: bool) {
        if growable {
            self.growable.insert(job.clone());
        } else {
            self.growable.remove(job);
        }
    }

    pub fn is_growable(&self, job: &JobId) -> bool {
        self.growable.contains(job)
    }

    pub fn any_growable(&self) -> bool {
        !self.growable.is_empty()
    }

    pub fn most(&self, job: &JobId) -> Option<u32> {
        self.most.get(job).copied()
    }

    pub fn set_fresh(&mut self, threads: f64) {
        self.fresh = threads;
    }

    /// The running jobs with the threads of loading ones lent to others.
    fn lent_out<'a>(&self, running: &'a [RunningJob]) -> (Cow<'a, [RunningJob]>, u32) {
        if self.growable.is_empty() {
            return (Cow::Borrowed(running), 0);
        }
        let mut lent = 0;
        let jobs = running
            .iter()
            .map(|job| {
                let mut job = job.clone();
                if self.growable.contains(&job.job) {
                    let share = cpu::lend(job.threads, job.age_ms, lent);
                    lent += share;
                    job.threads -= share;
                }
                job
            })
            .collect();
        (Cow::Owned(jobs), lent)
    }

    /// `now_ms` names the sample: plans and starts with the same one share its limit on starts.
    pub fn plan(
        &mut self,
        snapshot: &HostSnapshot,
        now_ms: u64,
        controls: &Controls,
        running: &[RunningJob],
        lag: Lag,
        probe: &dyn PortProbe,
    ) -> SchedPlan {
        self.plan_growing(snapshot, now_ms, controls, running, lag, probe, &[])
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "`plan` and the jobs that can grow"
    )]
    pub fn plan_growing(
        &mut self,
        snapshot: &HostSnapshot,
        now_ms: u64,
        controls: &Controls,
        running: &[RunningJob],
        lag: Lag,
        probe: &dyn PortProbe,
        growing: &[Growing],
    ) -> SchedPlan {
        let (loaded, lent) = self.lent_out(running);
        let (plan, proposed, most) = queue::plan(&queue::Inputs {
            config: &self.config,
            host: &self.host,
            queue: &self.queue,
            book: &self.book,
            snapshot,
            now_ms,
            controls,
            running,
            loaded: &loaded,
            lent,
            fresh: self.fresh,
            growable: &self.growable,
            growing,
            lag,
            started: self.last_start_ms == Some(now_ms),
            probe,
        });
        self.proposed = proposed;
        self.most = most;
        plan
    }

    pub fn available(
        &self,
        snapshot: &HostSnapshot,
        controls: &Controls,
        running: &[RunningJob],
        lag: Lag,
    ) -> Available {
        let (running, _) = self.lent_out(running);
        available_threads(snapshot, &self.config.cpu, controls, &running, lag).charge(self.fresh)
    }

    /// Takes a planned job off the queue and commits the leases its plan granted.
    pub fn on_started(&mut self, job: &JobId, _threads: u32, now_ms: u64) {
        if let Some(index) = self.queue.iter().position(|entry| &entry.spec.id == job) {
            let entry = self.queue.remove(index);
            let holder = Holder {
                job: entry.spec.id.clone(),
                request: entry.spec.request.clone(),
            };
            for (key, grant) in self.proposed.remove(job).unwrap_or_default() {
                self.book.commit(&holder, &key, grant);
            }
        }
        self.last_start_ms = Some(now_ms);
    }

    pub fn on_finished(&mut self, job: &JobId) -> Vec<Lease> {
        self.proposed.remove(job);
        self.growable.remove(job);
        self.book.release(job)
    }

    pub fn set_config(&mut self, config: MachineConfig) {
        self.book.set_port_range(config.ports.range.clone());
        self.config = config;
    }

    pub fn config(&self) -> &MachineConfig {
        &self.config
    }

    pub fn resources(&self) -> &ResourceBook {
        &self.book
    }

    /// For re-adopting a running job's leases after a daemon restart.
    pub fn resources_mut(&mut self) -> &mut ResourceBook {
        &mut self.book
    }
}

pub(crate) fn millis(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
