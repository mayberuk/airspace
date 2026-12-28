use std::cmp::Reverse;
use std::collections::{BTreeMap, VecDeque};

use airspace_model::{
    CpuList, HostFacts, HostSnapshot, JobId, MachineConfig, NewWork, Priority, Profile, RequestId,
    WaitReason,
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

pub(crate) struct Outcome {
    pub(crate) plan: SchedPlan,
    pub(crate) proposed: Proposed,
    /// The first jobs of the requests past the age limit, the longest-waiting request first.
    pub(crate) first: Vec<JobId>,
}

/// A gate has nothing queued or running between two of its steps and must keep its place; the
/// scheduler is not told when a request ends, so an absent one is forgotten only after this long.
const ORDER_KEPT_MS: u64 = 600_000;

#[derive(Clone, Debug)]
pub(crate) struct RequestOrder {
    /// When its first job was queued, and that job's sequence number.
    pub(crate) submitted: (u64, u64),
    pub(crate) seen_ms: u64,
    clock: Clock,
    /// The job that got the last start, and the clock from before it.
    before_start: Option<(JobId, Clock)>,
}

impl RequestOrder {
    pub(crate) fn new(submitted: (u64, u64)) -> Self {
        Self {
            submitted,
            seen_ms: submitted.0,
            clock: Clock::default(),
            before_start: None,
        }
    }

    pub(crate) fn started(&mut self, job: &JobId, now_ms: u64) {
        self.before_start = Some((job.clone(), self.clock));
        self.clock = Clock {
            last_start_ms: now_ms,
            ..Clock::default()
        };
    }

    pub(crate) fn undo_start(&mut self, job: &JobId) {
        if let Some((_, clock)) = self.before_start.take_if(|(started, _)| started == job) {
            self.clock = clock;
        }
    }

    /// Forgets the pauses of an earlier wait, for a request that had nothing queued.
    pub(crate) fn waits_anew(&mut self) {
        self.clock = Clock {
            last_start_ms: self.clock.last_start_ms,
            ..Clock::default()
        };
    }
}

/// How long a request has waited for a start. Its zero is derived from the queue, so a job that
/// leaves the queue and returns with its old queueing time changes nothing.
#[derive(Clone, Copy, Debug, Default)]
struct Clock {
    last_start_ms: u64,
    paused_ms: u64,
    paused_since: Option<u64>,
}

impl Clock {
    /// Settles the time up to `now_ms` as the last plan left the clock, then runs or pauses it.
    fn tick(&mut self, now_ms: u64, runs: bool) {
        if let Some(since) = self.paused_since {
            self.paused_ms += now_ms.saturating_sub(since);
        }
        self.paused_since = (!runs).then_some(now_ms);
    }

    fn waited(&self, oldest_ms: u64, now_ms: u64) -> u64 {
        now_ms
            .saturating_sub(oldest_ms.max(self.last_start_ms))
            .saturating_sub(self.paused_ms)
    }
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
    /// Whether other jobs finishing can clear it. Holds, `new_work` policy and gate limits do not
    /// ease that way, so a request they block claims nothing and its clock pauses.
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
    refused: Vec<LeaseRefusal>,
}

struct LeaseRefusal {
    key: ResourceKey,
    kind: ResourceKind,
    refusal: Refusal,
}

struct Assessment {
    blocked: Vec<Blocked>,
    budget: Available,
    /// Whole threads free, before what requests past the age limit have claimed.
    ordinary: u32,
    credit: u32,
    grant_cap: u32,
    trial: Trial,
}

impl Assessment {
    fn clearable(&self) -> bool {
        self.blocked
            .iter()
            .all(|blocked| blocked.claims && !blocked.never_fits)
    }
}

/// What the first job of a request past the age limit keeps from every job placed after it. The
/// resources it could get are leased to it in the pass's book.
struct Claim {
    job: JobId,
    request: RequestId,
    threads: u32,
    uses: Vec<(ResourceKey, ResourceKind)>,
    missing: Vec<LeaseRefusal>,
}

/// Every port block comes from the one host range, so all of them compete.
fn competes(a: (&ResourceKey, ResourceKind), b: (&ResourceKey, ResourceKind)) -> bool {
    match (a.1, b.1) {
        (ResourceKind::Ports(_), ResourceKind::Ports(_)) => true,
        _ => a.0 == b.0,
    }
}

struct Pass<'a> {
    inputs: &'a Inputs<'a>,
    available: Available,
    ceiling: u32,
    pinned: Option<CpuList>,
    held_purposes: Option<String>,
    request_use: BTreeMap<&'a RequestId, RequestUse>,
    share: f64,
    used_credit: bool,
    book: ResourceBook,
    consumed: u32,
    /// Why only one job may start on this sample.
    one_start: Option<String>,
    claims: Vec<Claim>,
    plan: SchedPlan,
    proposed: Proposed,
}

pub(crate) fn plan(
    inputs: &Inputs<'_>,
    request_order: &mut BTreeMap<RequestId, RequestOrder>,
) -> Outcome {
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
    for entry in inputs.queue {
        request_use.entry(&entry.spec.request).or_default();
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
        claims: Vec::new(),
        plan: SchedPlan {
            candidates: Vec::new(),
            waits: Vec::new(),
            available,
        },
        proposed: Proposed::new(),
    };
    let mut queues = request_queues(inputs, request_order);
    let past_limit = pass.past_limit(&queues, request_order);
    let first = past_limit
        .iter()
        .map(|entry| entry.spec.id.clone())
        .collect();
    for queue in &mut queues {
        queue.retain(|(_, entry)| {
            !entry.set_aside && !past_limit.iter().any(|first| first.seq == entry.seq)
        });
    }
    queues.retain(|queue| !queue.is_empty());

    let mut position = 0_u32;
    for entry in past_limit.into_iter().filter(|entry| !entry.set_aside) {
        position = position.saturating_add(1);
        pass.place(entry, position, true);
    }
    while !queues.is_empty() {
        let index = pass.next_request(&queues);
        let queue = &mut queues[index];
        let (_, entry) = queue.pop_front().expect("queue has a next entry");
        position = position.saturating_add(1);
        pass.place(entry, position, false);
        if queue.is_empty() {
            queues.remove(index);
        }
    }
    Outcome {
        plan: pass.plan,
        proposed: pass.proposed,
        first,
    }
}

/// Each request's queued jobs in its own order, the request submitted first in front.
fn request_queues<'a>(
    inputs: &Inputs<'a>,
    request_order: &BTreeMap<RequestId, RequestOrder>,
) -> Vec<VecDeque<(Priority, &'a Entry)>> {
    let mut requests = BTreeMap::<_, Vec<_>>::new();
    for entry in inputs.queue {
        requests
            .entry(&entry.spec.request)
            .or_default()
            .push((priority_of(&inputs.controls.profile, &entry.spec), entry));
    }
    let mut queues: Vec<_> = requests
        .into_values()
        .map(|mut entries| {
            entries.sort_by_key(|(priority, entry)| {
                (
                    Reverse(*priority),
                    entry.enqueued_ms,
                    entry.spec.shard.unwrap_or(0),
                    entry.seq,
                )
            });
            VecDeque::from(entries)
        })
        .collect();
    queues.sort_by_key(|queue| request_order[&queue[0].1.spec.request].submitted);
    queues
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
    /// Runs every waiting request's clock and returns the first jobs of those past the age limit,
    /// the longest-waiting request first. A request's first job is the first that other jobs
    /// finishing could let start; without one its clock pauses.
    fn past_limit<'e>(
        &self,
        queues: &[VecDeque<(Priority, &'e Entry)>],
        request_order: &mut BTreeMap<RequestId, RequestOrder>,
    ) -> Vec<&'e Entry> {
        let now_ms = self.inputs.now_ms;
        let limit = millis(self.inputs.config.queue.backfill_age_limit);
        let mut past = Vec::new();
        for queue in queues {
            let first = queue
                .iter()
                .map(|&(_, entry)| entry)
                .find(|entry| entry.set_aside || self.assess(entry).clearable());
            let clock = &mut request_order
                .get_mut(&queue[0].1.spec.request)
                .expect("a queued request has a place")
                .clock;
            clock.tick(now_ms, first.is_some());
            let oldest_ms = queue.iter().map(|(_, entry)| entry.enqueued_ms).min();
            let waited = clock.waited(oldest_ms.unwrap_or(now_ms), now_ms);
            if let Some(entry) = first
                && waited > limit
            {
                past.push((waited, entry));
            }
        }
        past.sort_by_key(|&(waited, _)| Reverse(waited));
        past.into_iter().map(|(_, entry)| entry).collect()
    }

    fn next_request(&self, queues: &[VecDeque<(Priority, &Entry)>]) -> usize {
        let priority = queues.iter().map(|queue| queue[0].0).max();
        let usage = |queue: &VecDeque<(Priority, &Entry)>| {
            self.request_use[&queue[0].1.spec.request].charged
        };
        let next = |queue: &&VecDeque<(Priority, &Entry)>| Some(queue[0].0) == priority;
        let least = queues
            .iter()
            .filter(next)
            .map(usage)
            .min_by(f64::total_cmp)
            .unwrap_or_default();
        queues
            .iter()
            .position(|queue| next(&queue) && usage(queue) <= least + 0.5)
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

    /// Whether a job can start now, leaving the claims of requests past the age limit aside.
    fn assess(&self, entry: &Entry) -> Assessment {
        let spec = &entry.spec;
        let min = spec.threads.min;
        let budget = self.available.after(self.consumed);
        let ordinary = whole(budget.threads);
        let credit = self.credit(&spec.request, budget);
        let cpu_blocked = ordinary.max(credit) < min;
        let (mut blocked, grant_cap) = self.control_blockers(entry, budget, cpu_blocked);
        let trial = self.lease_trial(entry, self.book.clone());
        let unclaimed = (!trial.refused.is_empty() && !self.claims.is_empty()).then(|| {
            let mut book = self.book.clone();
            for claim in &self.claims {
                book.release(&claim.job);
            }
            self.lease_trial(entry, book)
        });
        for LeaseRefusal { key, refusal, .. } in &unclaimed.as_ref().unwrap_or(&trial).refused {
            blocked.push(Blocked::new(
                WaitReason::Resource(key.name.clone()),
                refusal.need.clone(),
                refusal.never_fits,
                true,
            ));
        }
        if cpu_blocked {
            let never_fits = min > self.ceiling;
            let claims = self.threads_can_clear(min, budget);
            match cpu_reason(budget, min) {
                WaitReason::Held => blocked.push(Blocked::new(
                    WaitReason::Held,
                    self.threads_need(NeedKind::Threads, self.held_purposes.clone(), min, budget),
                    never_fits,
                    claims,
                )),
                WaitReason::Cpu => blocked.push(Blocked::new(
                    WaitReason::Cpu,
                    self.threads_need(NeedKind::Threads, None, min, budget),
                    never_fits,
                    claims,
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

        Assessment {
            blocked,
            budget,
            ordinary,
            credit,
            grant_cap,
            trial,
        }
    }

    /// Whether enough threads for `min` come free once every job has finished.
    fn threads_can_clear(&self, min: u32, budget: Available) -> bool {
        min.saturating_add(budget.held_threads) <= self.ceiling
    }

    fn place(&mut self, entry: &Entry, position: u32, past_limit: bool) {
        let spec = &entry.spec;
        let mut assessment = self.assess(entry);
        let never_fits = assessment.blocked.iter().any(|blocked| blocked.never_fits);
        let first = if assessment.blocked.is_empty() {
            let Some(need) = self.claim_on(entry, &assessment) else {
                self.admit(entry, assessment);
                return;
            };
            Blocked::new(WaitReason::AgeLimit, need, false, true)
        } else {
            assessment.blocked.remove(0)
        };
        self.plan.waits.push(Wait {
            job: spec.id.clone(),
            reason: first.reason,
            position,
            need: first.need,
            never_fits,
            detail: first.detail,
        });
        if past_limit {
            self.book = assessment.trial.book;
            self.claims.push(Claim {
                job: spec.id.clone(),
                request: spec.request.clone(),
                threads: spec.threads.min,
                uses: uses(entry).collect(),
                missing: assessment.trial.refused,
            });
        }
    }

    fn claimed_threads(&self) -> u32 {
        self.claims
            .iter()
            .fold(0, |sum, claim| sum.saturating_add(claim.threads))
    }

    fn unclaimed_threads(&self) -> u32 {
        let taken = self.consumed.saturating_add(self.claimed_threads());
        whole(self.available.after(taken).threads)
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
            let claims = self.threads_can_clear(min, budget);
            blocked.push(Blocked::new(WaitReason::Profile, need, false, claims));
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

    /// Leases all that a job uses, and goes on past a refusal so that a claim covers the rest.
    fn lease_trial(&self, entry: &Entry, book: ResourceBook) -> Trial {
        let spec = &entry.spec;
        let holder = Holder {
            job: spec.id.clone(),
            request: spec.request.clone(),
        };
        let mut trial = Trial {
            book,
            leases: Vec::new(),
            refused: Vec::new(),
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
                Err(refusal) => trial.refused.push(LeaseRefusal {
                    key,
                    kind: resource.kind,
                    refusal,
                }),
            }
        }
        trial
    }

    /// What a request past the age limit has claimed that this otherwise startable job would take.
    fn claim_on(&self, entry: &Entry, assessment: &Assessment) -> Option<Need> {
        let min = entry.spec.threads.min;
        let oldest = self.claims.first()?;
        if self.unclaimed_threads() < min {
            return Some(Need {
                holder: Some(oldest.request.clone()),
                ..self.threads_need(NeedKind::Threads, None, min, assessment.budget)
            });
        }
        if let Some(LeaseRefusal { key, kind, refusal }) = assessment.trial.refused.first() {
            let holder = self.claims.iter().find(|claim| {
                claim
                    .uses
                    .iter()
                    .any(|(used, of)| competes((used, *of), (key, *kind)))
            });
            return Some(Need {
                holder: Some(holder.unwrap_or(oldest).request.clone()),
                ..refusal.need.clone()
            });
        }
        uses(entry).find_map(|(key, kind)| {
            self.claims.iter().find_map(|claim| {
                let missing = claim
                    .missing
                    .iter()
                    .find(|missing| competes((&missing.key, missing.kind), (&key, kind)))?;
                Some(Need {
                    holder: Some(claim.request.clone()),
                    ..missing.refusal.need.clone()
                })
            })
        })
    }

    fn admit(&mut self, entry: &Entry, assessment: Assessment) {
        let spec = &entry.spec;
        let Assessment {
            ordinary,
            credit,
            grant_cap,
            trial,
            ..
        } = assessment;
        self.used_credit |= ordinary < spec.threads.min;
        let threads = grant_cap.min(self.unclaimed_threads().max(credit));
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

fn uses(entry: &Entry) -> impl Iterator<Item = (ResourceKey, ResourceKind)> + '_ {
    entry.uses.iter().map(|resource| {
        let key = ResourceKey {
            repo: entry.spec.repo.clone(),
            name: resource.name.clone(),
        };
        (key, resource.kind)
    })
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
