use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use airspace_model::{
    CpuList, HostFacts, HostSnapshot, JobId, JobSpec, MachineConfig, NewWork, Priority, Profile,
    RequestId, WaitReason,
};

use crate::cpu::{covers, lend, unaccounted, whole};
use crate::{
    Available, Candidate, Controls, Entry, Grant, Growing, Holder, Lag, Lease, Need, NeedKind,
    PortProbe, Refusal, ResourceBook, ResourceKey, ResourceKind, RunningJob, SchedPlan, Wait,
    affinity, available_threads, millis, new_work_holds, priority_of, thread_ceiling,
};

impl Entry {
    fn held_by(&self, profile: &Profile, heavy: u64, threads: u32) -> bool {
        new_work_holds(profile, &self.spec, heavy, threads)
            || (profile.new_work == NewWork::HoldHeavy
                && self.peak.is_some_and(|bytes| bytes >= heavy))
    }
}

pub(crate) struct Inputs<'a> {
    pub(crate) config: &'a MachineConfig,
    pub(crate) host: &'a HostFacts,
    pub(crate) queue: &'a [Entry],
    pub(crate) book: &'a ResourceBook,
    pub(crate) snapshot: &'a HostSnapshot,
    pub(crate) now_ms: u64,
    pub(crate) controls: &'a Controls,
    pub(crate) running: &'a [RunningJob],
    /// `running` with the lent threads taken off.
    pub(crate) loaded: &'a [RunningJob],
    pub(crate) lent: u32,
    pub(crate) fresh: f64,
    pub(crate) growable: &'a BTreeSet<JobId>,
    pub(crate) growing: &'a [Growing],
    pub(crate) lag: Lag,
    /// Whether a job has already started on this sample.
    pub(crate) started: bool,
    pub(crate) probe: &'a dyn PortProbe,
}

pub(crate) type Proposed = BTreeMap<JobId, Vec<(ResourceKey, Grant)>>;

/// Priority class first, then round-robin across requests (each request's k-th queued entry
/// before any request's k+1-th), then submission time.
pub(crate) fn order<'a>(queue: &'a [Entry], controls: &Controls) -> Vec<&'a Entry> {
    let mut by_request: BTreeMap<&RequestId, Vec<&Entry>> = BTreeMap::new();
    for entry in queue {
        by_request
            .entry(&entry.spec.request)
            .or_default()
            .push(entry);
    }
    let mut keyed = Vec::with_capacity(queue.len());
    for mut entries in by_request.into_values() {
        entries.sort_by_key(|entry| (entry.enqueued_ms, entry.spec.shard.unwrap_or(0), entry.seq));
        for (rank, entry) in entries.into_iter().enumerate() {
            let priority = priority_of(&controls.profile, &entry.spec);
            keyed.push((
                (Reverse(priority), rank, entry.enqueued_ms, entry.seq),
                entry,
            ));
        }
    }
    keyed.sort_by_key(|(key, _)| *key);
    keyed.into_iter().map(|(_, entry)| entry).collect()
}

struct Blocked {
    reason: WaitReason,
    need: Need,
    never_fits: bool,
    /// Holds, `new_work` policy and gate limits do not ease when others stop consuming, so an
    /// aged entry they block claims nothing from the entries behind it.
    claims: bool,
    detail: Option<String>,
}

impl Blocked {
    fn new(reason: WaitReason, need: Need, never_fits: bool, claims: bool) -> Self {
        Self {
            reason,
            need,
            never_fits,
            claims,
            detail: None,
        }
    }
}

struct Trial {
    book: ResourceBook,
    leases: Vec<(ResourceKey, Lease)>,
    refused: Option<LeaseRefusal>,
}

struct LeaseRefusal {
    key: ResourceKey,
    kind: ResourceKind,
    refusal: Refusal,
}

struct Pass<'a> {
    inputs: &'a Inputs<'a>,
    available: Available,
    ceiling: u32,
    age_limit: u64,
    pinned: Option<CpuList>,
    held_purposes: Option<String>,
    gate_used: BTreeMap<RequestId, u32>,
    /// Threads this plan has admitted, per request.
    own_used: BTreeMap<RequestId, u32>,
    book: ResourceBook,
    consumed: u32,
    lent: u32,
    /// Threads the waiting requests could use, by priority class.
    wanted: BTreeMap<Priority, u32>,
    most: BTreeMap<JobId, u32>,
    /// Why only one job may start on this sample.
    one_start: Option<String>,
    thread_claim: Option<RequestId>,
    port_claim: Option<Need>,
    resource_claims: BTreeMap<ResourceKey, Need>,
    plan: SchedPlan,
    proposed: Proposed,
}

pub(crate) fn plan(inputs: &Inputs<'_>) -> (SchedPlan, Proposed, BTreeMap<JobId, u32>) {
    let Inputs {
        config,
        host,
        controls,
        ..
    } = *inputs;
    let profile = &controls.profile;
    let available = available_threads(
        inputs.snapshot,
        &config.cpu,
        controls,
        inputs.loaded,
        inputs.lag,
    )
    .charge(inputs.fresh);
    let mut gate_used: BTreeMap<RequestId, u32> = BTreeMap::new();
    for job in inputs.running {
        let used = gate_used.entry(job.request.clone()).or_default();
        *used = used.saturating_add(job.threads);
    }
    let ceiling = thread_ceiling(profile, host.threads, config.cpu.headroom_threads);
    let wanted = if inputs.growable.is_empty() {
        BTreeMap::new()
    } else {
        wanted(inputs, &gate_used, ceiling)
    };
    let mut pass = Pass {
        inputs,
        available,
        ceiling,
        wanted,
        lent: inputs.lent,
        most: BTreeMap::new(),
        age_limit: millis(config.queue.backfill_age_limit),
        pinned: affinity(profile, host.threads),
        held_purposes: (!controls.holds.threads.is_empty()).then(|| {
            let purposes: Vec<&str> = controls.holds.threads.keys().map(String::as_str).collect();
            purposes.join(",")
        }),
        gate_used,
        own_used: BTreeMap::new(),
        book: inputs.book.clone(),
        consumed: 0,
        one_start: one_start(inputs),
        thread_claim: None,
        port_claim: None,
        resource_claims: BTreeMap::new(),
        plan: SchedPlan {
            candidates: Vec::new(),
            waits: Vec::new(),
            available,
            growth: Vec::new(),
        },
        proposed: Proposed::new(),
    };
    // A job past its planned time goes before the jobs that wait, the rest after them.
    let mut growing: Vec<&Growing> = inputs.growing.iter().collect();
    growing.sort_by_key(|job| (Reverse(job.overdue_ms), Reverse(job.left_ms)));
    let overdue = growing.partition_point(|job| job.overdue_ms.is_some());
    for job in &growing[..overdue] {
        pass.grow(job);
    }
    for (index, entry) in order(inputs.queue, controls).into_iter().enumerate() {
        pass.place(entry, u32::try_from(index + 1).unwrap_or(u32::MAX));
    }
    if !pass.plan.waits.iter().any(waits_for_processor) {
        for job in &growing[overdue..] {
            pass.grow(job);
        }
    }
    (pass.plan, pass.proposed, pass.most)
}

fn waits_for_processor(wait: &Wait) -> bool {
    wait.reason == WaitReason::Cpu
        || wait.reason == WaitReason::Profile
            && wait.need.kind == NeedKind::Threads
            && wait.need.free < wait.need.need
}

/// A request counts for no more than the machine or its own limit lets it use at once, and a job
/// that free threads would not start does not count.
fn wanted(
    inputs: &Inputs<'_>,
    gate_used: &BTreeMap<RequestId, u32>,
    ceiling: u32,
) -> BTreeMap<Priority, u32> {
    let controls = inputs.controls;
    let heavy = inputs.config.memory.heavy;
    let mut book = inputs.book.clone();
    let mut requests: BTreeMap<&RequestId, (Priority, u32)> = BTreeMap::new();
    for entry in inputs.queue {
        let spec = &entry.spec;
        if entry.held_by(&controls.profile, heavy, inputs.host.threads)
            || !leases_fit(&mut book, entry, inputs.probe)
        {
            continue;
        }
        let (_, threads) = requests
            .entry(&spec.request)
            .or_insert_with(|| (priority_of(&controls.profile, spec), 0));
        *threads = threads.saturating_add(spec.threads.max);
    }
    let mut wanted: BTreeMap<Priority, u32> = BTreeMap::new();
    for (request, (priority, threads)) in requests {
        let used = gate_used.get(request).copied().unwrap_or(0);
        let limits = [
            controls
                .gate_limits
                .get(request)
                .map(|limit| limit.saturating_sub(used)),
            controls.own_limits.threads_left.get(request).copied(),
        ];
        let most = limits.into_iter().flatten().fold(ceiling, u32::min);
        let class = wanted.entry(priority).or_default();
        *class = class.saturating_add(threads.min(most));
    }
    wanted
}

/// Leases what the job uses, except ports: finding free ones probes the host.
fn leases_fit(book: &mut ResourceBook, entry: &Entry, probe: &dyn PortProbe) -> bool {
    let holder = Holder {
        job: entry.spec.id.clone(),
        request: entry.spec.request.clone(),
    };
    entry
        .uses
        .iter()
        .filter(|used| !matches!(used.kind, ResourceKind::Ports(_)))
        .all(|used| {
            let key = ResourceKey {
                repo: entry.spec.repo.clone(),
                name: used.name.clone(),
            };
            book.lease(&holder, &key, used.kind, probe).is_ok()
        })
}

/// Why this sample allows one start only: the free figure cannot be trusted for more.
fn one_start(inputs: &Inputs<'_>) -> Option<String> {
    let limit = (inputs.config.cpu.crowded * 1e4).round() / 100.0;
    let pressure = inputs.snapshot.psi_cpu.some.map_or(0.0, |line| line.avg10);
    if pressure > limit {
        return Some(format!(
            "processor pressure is {pressure:.1}%, over the {limit}% that counts as crowded, so \
             jobs start one at a time"
        ));
    }
    let job = &inputs.running.iter().find(|job| unaccounted(job))?.job;
    Some(format!(
        "the processor use of job {job} cannot be read, so jobs start one at a time"
    ))
}

impl Pass<'_> {
    fn place(&mut self, entry: &Entry, position: u32) {
        let spec = &entry.spec;
        let min = spec.threads.min;
        let budget = self.available.after(self.consumed);
        let cpu_blocked = !covers(budget.threads, min);
        let (mut blocked, grant_cap) = self.control_blockers(entry, budget);
        let trial = self.lease_trial(entry);
        if let Some(LeaseRefusal { key, refusal, .. }) = &trial.refused {
            blocked.push(Blocked::new(
                WaitReason::Resource(key.name.clone()),
                refusal.need.clone(),
                refusal.never_fits,
                true,
            ));
        }
        if cpu_blocked {
            let never_fits = min > self.ceiling;
            match cpu_reason(budget, min) {
                WaitReason::Held => blocked.push(Blocked::new(
                    WaitReason::Held,
                    self.threads_need(NeedKind::Threads, self.held_purposes.clone(), min, budget),
                    never_fits,
                    true,
                )),
                WaitReason::Cpu => blocked.push(Blocked::new(
                    WaitReason::Cpu,
                    self.threads_need(NeedKind::Threads, None, min, budget),
                    never_fits,
                    true,
                )),
                _ => {}
            }
        } else if let Some(cause) = &self.one_start
            && (self.inputs.started || !self.plan.candidates.is_empty())
        {
            let need = self.threads_need(NeedKind::Threads, None, min, budget);
            blocked.push(Blocked {
                detail: Some(cause.clone()),
                ..Blocked::new(WaitReason::Cpu, need, false, true)
            });
        }

        if blocked.is_empty() {
            if let Some(need) = self.claim_on(entry, &trial, budget) {
                self.plan.waits.push(Wait {
                    job: spec.id.clone(),
                    reason: WaitReason::AgeLimit,
                    position,
                    need,
                    never_fits: false,
                    detail: None,
                });
            } else {
                let free = whole(budget.threads);
                let mut threads = grant_cap.min(free);
                if self.inputs.growable.contains(&spec.id) {
                    // Today's number is the part's cap, not what happens to be free right now.
                    self.most
                        .insert(spec.id.clone(), grant_cap.min(self.ceiling));
                    threads = threads.min(self.widest(spec));
                }
                self.admit(entry, trial, threads);
            }
            return;
        }

        let never_fits = blocked.iter().any(|blocked| blocked.never_fits);
        let aged = self.inputs.now_ms.saturating_sub(entry.enqueued_ms) > self.age_limit;
        if aged && !never_fits && blocked.iter().all(|blocked| blocked.claims) {
            if cpu_blocked && self.thread_claim.is_none() {
                self.thread_claim = Some(spec.request.clone());
            }
            if let Some(LeaseRefusal { key, kind, refusal }) = trial.refused {
                let need = Need {
                    holder: Some(spec.request.clone()),
                    ..refusal.need
                };
                match kind {
                    ResourceKind::Ports(_) => self.port_claim.get_or_insert(need),
                    _ => self.resource_claims.entry(key).or_insert(need),
                };
            }
        }
        let first = blocked.remove(0);
        self.plan.waits.push(Wait {
            job: spec.id.clone(),
            reason: first.reason,
            position,
            need: first.need,
            never_fits,
            detail: first.detail,
        });
    }

    /// The most threads to start a job with: its part of the machine when the requests waiting in
    /// its class and above could use more than there is.
    fn widest(&self, spec: &JobSpec) -> u32 {
        let class = priority_of(&self.inputs.controls.profile, spec);
        let wanted: u64 = self.wanted.range(class..).map(|(_, &n)| u64::from(n)).sum();
        let ceiling = u64::from(self.ceiling);
        if wanted <= ceiling {
            return spec.threads.max;
        }
        let part = (u64::from(spec.threads.max.min(self.ceiling)) * ceiling).div_ceil(wanted);
        // Parts are ordered longest first, and the longest one decides when the run ends.
        let floor = if spec.shard == Some(1) {
            spec.threads.max.min(5).max(spec.threads.min)
        } else {
            spec.threads.min
        };
        u32::try_from(part).unwrap_or(u32::MAX).max(floor)
    }

    fn grow(&mut self, job: &Growing) {
        let Inputs {
            config,
            host,
            controls,
            ..
        } = *self.inputs;
        let spec = &job.spec;
        if controls.holds.starts.is_some()
            || new_work_holds(&controls.profile, spec, config.memory.heavy, host.threads)
            || self.one_start.is_some()
                && (self.inputs.started
                    || !self.plan.candidates.is_empty()
                    || !self.plan.growth.is_empty())
        {
            return;
        }
        let gate = controls.gate_limits.get(&spec.request).map(|&limit| {
            limit.saturating_sub(self.gate_used.get(&spec.request).copied().unwrap_or(0))
        });
        let own = controls
            .own_limits
            .threads_left
            .get(&spec.request)
            .map(|&left| {
                left.saturating_sub(self.own_used.get(&spec.request).copied().unwrap_or(0))
            });
        let add = [
            job.most.min(self.ceiling).saturating_sub(job.threads),
            whole(self.available.after(self.consumed).threads),
            gate.unwrap_or(u32::MAX),
            own.unwrap_or(u32::MAX),
        ]
        .into_iter()
        .min()
        .unwrap_or(0);
        if add == 0 {
            return;
        }
        self.consume(&spec.request, add, add);
        self.plan.growth.push((spec.id.clone(), job.threads + add));
    }

    fn consume(&mut self, request: &RequestId, threads: u32, charged: u32) {
        self.consumed = self.consumed.saturating_add(charged);
        let used = self.gate_used.entry(request.clone()).or_default();
        *used = used.saturating_add(threads);
        let own = self.own_used.entry(request.clone()).or_default();
        *own = own.saturating_add(threads);
    }

    fn profile_wait(&self, entry: &Entry, budget: Available) -> Blocked {
        let Inputs {
            config,
            host,
            controls,
            ..
        } = *self.inputs;
        let min = entry.spec.threads.min;
        let active = &controls.active.name;
        let allowed = if controls.profile.whole_cpus() == self.ceiling {
            controls.profile.cpu
        } else {
            f64::from(self.ceiling)
        };
        let fits = config
            .profiles
            .iter()
            .filter(|(_, p)| {
                min <= thread_ceiling(p, host.threads, config.cpu.headroom_threads)
                    && !entry.held_by(p, config.memory.heavy, host.threads)
            })
            .min_by_key(|(name, _)| match name.as_str() {
                "desk" => 0,
                "gaming" => 1,
                "server" => 2,
                _ => 3,
            });
        let (reason, need) =
            if controls.profile.cpu_stated || controls.profile.keep_cpus.count() > 0 {
                (
                    WaitReason::Profile,
                    self.threads_need(NeedKind::Profile, Some(active.clone()), min, budget),
                )
            } else {
                (
                    WaitReason::Cpu,
                    self.threads_need(NeedKind::Threads, None, min, budget),
                )
            };
        let detail = format!("needs {min} CPUs; the {active} profile allows {allowed}");
        let detail = match fits {
            Some((name, _)) => format!("{detail}; fits in {name}"),
            None => detail,
        };
        Blocked {
            detail: Some(detail),
            ..Blocked::new(reason, need, true, false)
        }
    }

    fn control_blockers(&self, entry: &Entry, budget: Available) -> (Vec<Blocked>, u32) {
        let Inputs {
            config,
            host,
            controls,
            ..
        } = *self.inputs;
        let spec = &entry.spec;
        let min = spec.threads.min;
        let profile_name = Some(controls.active.name.clone());
        let mut blocked = Vec::new();
        if controls.holds.starts.is_some() {
            let need = self.threads_need(NeedKind::Hold, None, min, budget);
            blocked.push(Blocked::new(WaitReason::Hold, need, false, false));
        }
        if min > self.ceiling {
            blocked.push(self.profile_wait(entry, budget));
        } else if entry.held_by(&controls.profile, config.memory.heavy, host.threads) {
            let need = self.threads_need(NeedKind::Profile, profile_name.clone(), min, budget);
            blocked.push(Blocked {
                detail: Some(format!("{} holds new work", controls.active.name)),
                ..Blocked::new(WaitReason::Profile, need, false, false)
            });
        }
        let most = config.cpu.max_jobs;
        if self.inputs.running.len() + self.plan.candidates.len() >= most as usize {
            let need = self.threads_need(NeedKind::Threads, None, min, budget);
            blocked.push(Blocked {
                detail: Some(format!("{most} jobs is the most at once here")),
                ..Blocked::new(WaitReason::Cpu, need, false, true)
            });
        }
        if min <= self.ceiling
            && !covers(budget.threads, min)
            && cpu_reason(budget, min) == WaitReason::Profile
        {
            let need = self.threads_need(NeedKind::Profile, profile_name, min, budget);
            blocked.push(Blocked::new(WaitReason::Profile, need, false, true));
        }

        let mut grant_cap = spec.threads.max;
        if let Some(&limit) = controls.gate_limits.get(&spec.request) {
            let used = self.gate_used.get(&spec.request).copied().unwrap_or(0);
            let remainder = limit.saturating_sub(used);
            if remainder < min {
                let need = Need {
                    kind: NeedKind::GateLimit,
                    name: Some(spec.request.to_string()),
                    need: u64::from(min),
                    free: u64::from(remainder),
                    total: u64::from(limit),
                    holder: None,
                };
                blocked.push(Blocked::new(
                    WaitReason::GateLimit,
                    need,
                    min > limit,
                    false,
                ));
            }
            grant_cap = grant_cap.min(remainder);
        }
        let own = &controls.own_limits;
        let left = own.threads_left.get(&spec.request).map(|&left| {
            left.saturating_sub(self.own_used.get(&spec.request).copied().unwrap_or(0))
        });
        if own.unsettable.contains(&spec.id) || left.is_some_and(|left| left < min) {
            let need = Need {
                kind: NeedKind::GateLimit,
                name: Some(spec.request.to_string()),
                need: u64::from(min),
                free: u64::from(left.unwrap_or(0)),
                total: u64::from(self.inputs.host.threads),
                holder: None,
            };
            blocked.push(Blocked::new(WaitReason::GateLimit, need, false, false));
        }
        grant_cap = grant_cap.min(left.unwrap_or(u32::MAX));
        (blocked, grant_cap)
    }

    fn lease_trial(&self, entry: &Entry) -> Trial {
        let spec = &entry.spec;
        let holder = Holder {
            job: spec.id.clone(),
            request: spec.request.clone(),
        };
        let mut trial = Trial {
            book: self.book.clone(),
            leases: Vec::new(),
            refused: None,
        };
        for resource in &entry.uses {
            let key = ResourceKey {
                repo: spec.repo.clone(),
                name: resource.name.clone(),
            };
            let probe = self.inputs.probe;
            let outcome = match (resource.kind, resource.exact_base) {
                (ResourceKind::Ports(count), Some(base)) => {
                    trial.book.lease_exact(&holder, &key, count, base, probe)
                }
                (kind, _) => trial.book.lease(&holder, &key, kind, probe),
            };
            match outcome {
                Ok(lease) => trial.leases.push((key, lease)),
                Err(refusal) => {
                    trial.refused = Some(LeaseRefusal {
                        key,
                        kind: resource.kind,
                        refusal,
                    });
                    break;
                }
            }
        }
        trial
    }

    /// What an older entry past the age limit has first claim on that this entry would consume.
    fn claim_on(&self, entry: &Entry, trial: &Trial, budget: Available) -> Option<Need> {
        if let Some(request) = &self.thread_claim {
            return Some(Need {
                holder: Some(request.clone()),
                ..self.threads_need(NeedKind::Threads, None, entry.spec.threads.min, budget)
            });
        }
        trial
            .leases
            .iter()
            .find_map(|(key, lease)| match lease.grant {
                Grant::Ports { .. } => self.port_claim.as_ref(),
                _ => self.resource_claims.get(key),
            })
            .cloned()
    }

    fn admit(&mut self, entry: &Entry, trial: Trial, threads: u32) {
        let spec = &entry.spec;
        let lend = if self.inputs.growable.contains(&spec.id) {
            lend(threads, 0, self.lent)
        } else {
            0
        };
        self.lent += lend;
        self.consume(&spec.request, threads, threads - lend);
        self.book = trial.book;
        self.proposed.insert(
            spec.id.clone(),
            trial
                .leases
                .iter()
                .map(|(key, lease)| (key.clone(), lease.grant))
                .collect(),
        );
        self.plan.candidates.push(Candidate {
            job: spec.id.clone(),
            threads,
            leases: trial.leases.into_iter().map(|(_, lease)| lease).collect(),
            affinity: self.pinned.clone(),
        });
    }

    fn threads_need(
        &self,
        kind: NeedKind,
        name: Option<String>,
        min: u32,
        budget: Available,
    ) -> Need {
        Need {
            kind,
            name,
            need: u64::from(min),
            free: u64::from(whole(budget.threads)),
            total: u64::from(self.inputs.host.threads),
            holder: None,
        }
    }
}

/// Names the control that keeps a job off CPUs it would otherwise fit on: the profile first, then
/// threads held for a named purpose; `cpu` only when the host is short with every control lifted.
fn cpu_reason(budget: Available, min: u32) -> WaitReason {
    if covers(budget.without_profile, min) {
        WaitReason::Profile
    } else if covers(budget.without_held, min) {
        WaitReason::Held
    } else if covers(budget.unrestricted, min) {
        WaitReason::Profile
    } else {
        WaitReason::Cpu
    }
}
