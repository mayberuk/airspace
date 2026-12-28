#![deny(unsafe_code)]

mod controls;
mod cpu;
mod profiles;
mod queue;
mod resources;

use std::collections::BTreeMap;

use airspace_model::{
    CpuList, HostFacts, HostSnapshot, JobId, JobSpec, MachineConfig, RequestId, WaitReason,
};

pub use controls::{Controls, Expired, UnknownProfile};
pub use cpu::{Available, available_threads, unseen};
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
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub(crate) spec: JobSpec,
    pub(crate) peak: Option<u64>,
    pub(crate) uses: Vec<ResourceUse>,
    pub(crate) enqueued_ms: u64,
    pub(crate) seq: u64,
    pub(crate) set_aside: bool,
}

#[derive(Debug)]
pub struct Scheduler {
    config: MachineConfig,
    host: HostFacts,
    queue: Vec<Entry>,
    next_seq: u64,
    request_order: BTreeMap<RequestId, queue::RequestOrder>,
    book: ResourceBook,
    last_start_ms: Option<u64>,
    proposed: BTreeMap<JobId, Vec<(ResourceKey, Grant)>>,
    first: Vec<JobId>,
}

impl Scheduler {
    pub fn new(config: MachineConfig, host: HostFacts) -> Self {
        let book = ResourceBook::new(config.ports.range.clone());
        Self {
            config,
            host,
            queue: Vec::new(),
            next_seq: 0,
            request_order: BTreeMap::new(),
            book,
            last_start_ms: None,
            proposed: BTreeMap::new(),
            first: Vec::new(),
        }
    }

    /// Queues a job with the resources its step uses; a job id already queued keeps its original
    /// entry and place, and the call returns false.
    pub fn enqueue(&mut self, spec: JobSpec, uses: Vec<ResourceUse>, now_ms: u64) -> bool {
        if self.queue.iter().any(|entry| entry.spec.id == spec.id) {
            return false;
        }
        self.next_seq += 1;
        let submitted = (now_ms, self.next_seq);
        let order = self
            .request_order
            .entry(spec.request.clone())
            .or_insert(queue::RequestOrder::new(submitted));
        order.submitted = order.submitted.min(submitted);
        if !self
            .queue
            .iter()
            .any(|entry| entry.spec.request == spec.request)
        {
            order.waits_anew();
        }
        self.queue.push(Entry {
            spec,
            peak: None,
            uses,
            enqueued_ms: now_ms,
            seq: self.next_seq,
            set_aside: false,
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

    /// Tells a restarted scheduler when a queued request last got a start.
    pub fn restore_start(&mut self, request: &RequestId, job: &JobId, started_ms: u64) {
        if let Some(order) = self.request_order.get_mut(request) {
            order.started(job, started_ms);
        }
    }

    /// Gives a request its wait back when the job that got its last start never ran.
    pub fn undo_start(&mut self, request: &RequestId, job: &JobId) {
        if let Some(order) = self.request_order.get_mut(request) {
            order.undo_start(job);
        }
    }

    /// Leaves a planned job that cannot start on this sample out of further plans, until
    /// `restore_set_aside`. It stays queued, so its request waits on as before.
    pub fn set_aside(&mut self, job: &JobId) {
        self.proposed.remove(job);
        if let Some(entry) = self.queue.iter_mut().find(|entry| &entry.spec.id == job) {
            entry.set_aside = true;
        }
    }

    pub fn restore_set_aside(&mut self) {
        for entry in &mut self.queue {
            entry.set_aside = false;
        }
    }

    /// Whether the last plan put this job first because its request is past the age limit.
    pub fn past_age_limit(&self, job: &JobId) -> bool {
        self.first.contains(job)
    }

    pub fn queued(&self) -> impl Iterator<Item = &JobSpec> {
        self.queue.iter().map(|entry| &entry.spec)
    }

    /// `now_ms` names the sample: plans and starts with the same one share its limit on starts.
    pub fn plan(
        &mut self,
        snapshot: &HostSnapshot,
        now_ms: u64,
        controls: &Controls,
        running: &[RunningJob],
        probe: &dyn PortProbe,
    ) -> SchedPlan {
        let outcome = queue::plan(
            &queue::Inputs {
                config: &self.config,
                host: &self.host,
                queue: &self.queue,
                book: &self.book,
                snapshot,
                now_ms,
                controls,
                running,
                started: self.last_start_ms == Some(now_ms),
                probe,
            },
            &mut self.request_order,
        );
        self.proposed = outcome.proposed;
        self.first = outcome.first;
        outcome.plan
    }

    pub fn available(
        &self,
        snapshot: &HostSnapshot,
        controls: &Controls,
        running: &[RunningJob],
    ) -> Available {
        available_threads(snapshot, &self.config.cpu, controls, running)
    }

    /// Takes a planned job off the queue and commits the leases its plan granted.
    pub fn on_started(&mut self, job: &JobId, _threads: u32, now_ms: u64) {
        if let Some(index) = self.queue.iter().position(|entry| &entry.spec.id == job) {
            let entry = self.queue.remove(index);
            if let Some(order) = self.request_order.get_mut(&entry.spec.request) {
                order.started(job, now_ms);
            }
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
