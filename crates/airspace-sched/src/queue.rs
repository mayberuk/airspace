use std::cmp::Reverse;
use std::collections::{BTreeMap, VecDeque};

use airspace_model::{
    CpuList, HostFacts, HostSnapshot, JobId, MachineConfig, NewWork, Profile, RequestId, WaitReason,
};

use crate::cpu::{covers, unaccounted, whole};
use crate::{
    Available, Candidate, Controls, Entry, Grant, Holder, Lease, Need, NeedKind, PortProbe,
    Refusal, ResourceBook, ResourceKey, ResourceKind, RunningJob, SchedPlan, Wait, affinity,
    available_threads, millis, new_work_holds, priority_of, thread_ceiling, unseen,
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
    /// Whether a job has already started on this sample.
    pub(crate) started: bool,
    pub(crate) probe: &'a dyn PortProbe,
}

pub(crate) type Proposed = BTreeMap<JobId, Vec<(ResourceKey, Grant)>>;

/// A gate has nothing queued or running between two of its steps and must keep its place; the
/// scheduler is not told when a request ends, so an absent one is forgotten only after this long.
const ORDER_KEPT_MS: u64 = 600_000;

#[derive(Clone, Copy, Debug)]
pub(crate) struct RequestOrder {
    /// When its first job was queued, and that job's sequence number.
    pub(crate) submitted: (u64, u64),
    pub(crate) seen_ms: u64,
}

#[derive(Default)]
struct RequestUse {
    charged: f64,
    granted: u32,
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
    request_use: BTreeMap<&'a RequestId, RequestUse>,
    share: f64,
    used_credit: bool,
    book: ResourceBook,
    consumed: u32,
    /// Why only one job may start on this sample.
    one_start: Option<String>,
    thread_claim: Option<RequestId>,
    port_claim: Option<Need>,
    resource_claims: BTreeMap<ResourceKey, Need>,
    plan: SchedPlan,
    proposed: Proposed,
}

pub(crate) fn plan(
    inputs: &Inputs<'_>,
    request_order: &mut BTreeMap<RequestId, RequestOrder>,
) -> (SchedPlan, Proposed) {
    let Inputs {
        config,
        host,
        controls,
        ..
    } = *inputs;
    let profile = &controls.profile;
    let available = available_threads(inputs.snapshot, &config.cpu, controls, inputs.running);
    let start_charge = millis(config.cpu.start_charge);
    let mut request_use: BTreeMap<&RequestId, RequestUse> = BTreeMap::new();
    for job in inputs.running {
        let usage = request_use.entry(&job.request).or_default();
        usage.charged += job.used.map_or_else(
            || f64::from(job.threads),
            |used| used + unseen(job, start_charge),
        );
        usage.granted = usage.granted.saturating_add(job.threads);
    }
    let mut priorities = BTreeMap::<_, BTreeMap<_, Vec<_>>>::new();
    for entry in inputs.queue {
        let request = &entry.spec.request;
        request_use.entry(request).or_default();
        priorities
            .entry(Reverse(priority_of(profile, &entry.spec)))
            .or_default()
            .entry(request)
            .or_default()
            .push(entry);
    }
    request_order.retain(|id, order| {
        if request_use.contains_key(id) {
            order.seen_ms = inputs.now_ms;
        }
        inputs.now_ms.saturating_sub(order.seen_ms) <= ORDER_KEPT_MS
    });
    let share =
        profile.cpu / f64::from(u32::try_from(request_use.len()).unwrap_or(u32::MAX).max(1));
    let mut pass = Pass {
        inputs,
        available,
        ceiling: thread_ceiling(profile, host.threads, config.cpu.headroom_threads),
        age_limit: millis(config.queue.backfill_age_limit),
        pinned: affinity(profile, host.threads),
        held_purposes: (!controls.holds.threads.is_empty()).then(|| {
            let purposes: Vec<&str> = controls.holds.threads.keys().map(String::as_str).collect();
            purposes.join(",")
        }),
        request_use,
        share,
        used_credit: false,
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
        },
        proposed: Proposed::new(),
    };
    let mut position = 0_u32;
    for requests in priorities.into_values() {
        let mut queues: Vec<VecDeque<_>> = requests
            .into_values()
            .map(|mut entries| {
                entries.sort_by_key(|entry| {
                    (entry.enqueued_ms, entry.spec.shard.unwrap_or(0), entry.seq)
                });
                VecDeque::from(entries)
            })
            .collect();
        queues.sort_by_key(|queue| request_order[&queue[0].spec.request].submitted);
        while !queues.is_empty() {
            let index = pass.next_request(&queues);
            let queue = &mut queues[index];
            let entry = queue.pop_front().expect("queue has a next entry");
            position = position.saturating_add(1);
            pass.place(entry, position);
            if queue.is_empty() {
                queues.remove(index);
            }
        }
    }
    (pass.plan, pass.proposed)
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
    fn aged(&self, entry: &Entry) -> bool {
        self.inputs.now_ms.saturating_sub(entry.enqueued_ms) > self.age_limit
    }

    fn next_request(&self, queues: &[VecDeque<&Entry>]) -> usize {
        if let Some((index, _)) = queues
            .iter()
            .enumerate()
            .map(|(index, queue)| (index, queue[0]))
            .filter(|(_, entry)| {
                self.aged(entry)
                    && (entry.spec.threads.min > 1
                        || (!entry.uses.is_empty()
                            && self.request_use[&entry.spec.request].charged < self.share))
            })
            .min_by_key(|(_, entry)| (entry.enqueued_ms, entry.seq))
        {
            return index;
        }
        let usage = |queue: &VecDeque<&Entry>| self.request_use[&queue[0].spec.request].charged;
        let least = queues
            .iter()
            .map(usage)
            .min_by(f64::total_cmp)
            .unwrap_or_default();
        queues
            .iter()
            .position(|queue| usage(queue) <= least + 0.5)
            .expect("at least the least-used request fits the tie range")
    }

    fn credit(&self, request: &RequestId, budget: Available) -> u32 {
        if self.used_credit
            || whole(budget.threads) > 0
            || budget.held_threads > 0
            || !self.inputs.controls.enforced()
        {
            return 0;
        }
        let deficit = self.share - self.request_use[request].charged;
        if whole(deficit) == 0 {
            return 0;
        }
        let excess: f64 = self
            .request_use
            .iter()
            .filter(|&(&other, _)| other != request)
            .map(|(_, usage)| (usage.charged - self.share).max(0.0))
            .sum();
        whole(deficit.min(excess))
    }

    fn place(&mut self, entry: &Entry, position: u32) {
        let spec = &entry.spec;
        let min = spec.threads.min;
        let budget = self.available.after(self.consumed);
        let ordinary = whole(budget.threads);
        let credit = self.credit(&spec.request, budget);
        let cpu_blocked = ordinary.max(credit) < min;
        let (mut blocked, grant_cap) = self.control_blockers(entry, budget, cpu_blocked);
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
                self.used_credit |= ordinary < min;
                self.admit(entry, trial, grant_cap.min(ordinary.max(credit)));
            }
            return;
        }

        let never_fits = blocked.iter().any(|blocked| blocked.never_fits);
        if self.aged(entry) && !never_fits && blocked.iter().all(|blocked| blocked.claims) {
            // Only wider jobs need idle threads to accumulate across samples.
            if cpu_blocked && min > 1 && self.thread_claim.is_none() {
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

    fn control_blockers(
        &self,
        entry: &Entry,
        budget: Available,
        cpu_blocked: bool,
    ) -> (Vec<Blocked>, u32) {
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
            blocked.push(Blocked::new(WaitReason::Profile, need, false, false));
        }
        let most = config.cpu.max_jobs;
        if self.inputs.running.len() + self.plan.candidates.len() >= most as usize {
            let need = self.threads_need(NeedKind::Threads, None, min, budget);
            blocked.push(Blocked {
                detail: Some(format!("{most} jobs is the most at once here")),
                ..Blocked::new(WaitReason::Cpu, need, false, true)
            });
        }
        if min <= self.ceiling && cpu_blocked && cpu_reason(budget, min) == WaitReason::Profile {
            let need = self.threads_need(NeedKind::Profile, profile_name, min, budget);
            blocked.push(Blocked::new(WaitReason::Profile, need, false, true));
        }

        let mut grant_cap = spec.threads.max;
        if let Some(&limit) = controls.gate_limits.get(&spec.request) {
            let used = self.request_use[&spec.request].granted;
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
        self.consumed = self.consumed.saturating_add(threads);
        let usage = self
            .request_use
            .get_mut(&spec.request)
            .expect("queued request");
        usage.charged += f64::from(threads);
        usage.granted = usage.granted.saturating_add(threads);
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
