use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use airspace_model::{
    ActiveProfile, CpuList, HostFacts, HostSnapshot, JobId, JobKind, JobSpec, MachineConfig,
    PressureSample, ProfileSource, RequestId, StartsHold, ThreadRange, ThreadsHold,
};
use airspace_sched::{
    Controls, Lag, Need, NeedKind, ResourceKind, ResourceUse, RunningJob, SchedPlan, Scheduler,
    UnknownProfile,
};

const TIMED: &str = "2026-12-11T15:40:00Z";
const LATER: &str = "2026-12-11T16:00:00Z";

fn all_free(_: u16) -> bool {
    true
}

fn host() -> HostFacts {
    HostFacts {
        name: "test".into(),
        threads: 32,
        mem_total: 60 << 30,
        l3_cpu0: CpuList::default(),
    }
}

fn config(toml: &str) -> MachineConfig {
    MachineConfig::resolve_with_state_dir(Some(toml), &host(), Path::new("/state")).unwrap()
}

fn scheduler(toml: &str) -> (Scheduler, Controls) {
    let config = config(toml);
    let controls = Controls::new(&config);
    (Scheduler::new(config, host()), controls)
}

/// 32 CPUs with the first `busy` fully busy and the rest idle.
fn snapshot(busy: u32) -> HostSnapshot {
    HostSnapshot {
        sampled_at: "2026-12-11T12:00:00Z".parse().unwrap(),
        cpu_busy: (0..32)
            .map(|cpu| (cpu, if cpu < busy { 1.0 } else { 0.0 }))
            .collect(),
        mem_total: 60 << 30,
        mem_available: 40 << 30,
        psi_memory: PressureSample::default(),
        psi_cpu: PressureSample::default(),
    }
}

fn job(id: &str, request: &str, min: u32, max: u32) -> JobSpec {
    JobSpec {
        id: JobId(id.into()),
        request: RequestId(request.into()),
        kind: JobKind::Shard,
        argv: vec!["true".into()],
        cwd: PathBuf::from("/repo"),
        env: BTreeMap::new(),
        threads: ThreadRange::new(min, max).unwrap(),
        mem_bytes: None,
        preemptible: true,
        rerunnable: true,
        label: None,
        client: None,
        repo: Some(PathBuf::from("/repo")),
        repo_name: Some("repo".into()),
        gate: Some("unit".into()),
        step: Some("unit".into()),
        shard: Some(1),
        seed: 0,
    }
}

fn plan(
    sched: &mut Scheduler,
    busy: u32,
    controls: &Controls,
    running: &[RunningJob],
) -> SchedPlan {
    sched.plan(
        &snapshot(busy),
        0,
        controls,
        running,
        Lag::default(),
        &all_free,
    )
}

fn granted(plan: &SchedPlan) -> Vec<(&str, u32)> {
    plan.candidates
        .iter()
        .map(|candidate| (candidate.job.as_str(), candidate.threads))
        .collect()
}

fn reasons(plan: &SchedPlan) -> Vec<(&str, u32, String)> {
    plan.waits
        .iter()
        .map(|wait| {
            (
                wait.job.as_str(),
                wait.position,
                wait.reason.code().into_owned(),
            )
        })
        .collect()
}

fn hold_threads(controls: &mut Controls, purpose: &str, threads: u32, until: &str) {
    controls.holds.threads.insert(
        purpose.into(),
        ThreadsHold {
            threads,
            until: until.parse().unwrap(),
        },
    );
}

fn running(job: &str, request: &str, threads: u32) -> RunningJob {
    RunningJob {
        job: JobId(job.into()),
        request: RequestId(request.into()),
        threads,
        used: Some(f64::from(threads)),
        age_ms: 60_000,
    }
}

fn unusable(name: &str) -> Vec<ResourceUse> {
    vec![ResourceUse {
        name: name.into(),
        kind: ResourceKind::Capacity(0),
        exact_base: None,
    }]
}

#[test]
fn held_starts_start_nothing_and_every_job_waits_with_hold() {
    let (mut sched, mut controls) = scheduler("");
    controls.holds.starts = Some(StartsHold { until: None });
    sched.enqueue(job("j1", "g1", 1, 1), vec![], 0);
    sched.enqueue(job("j2", "g2", 30, 30), vec![], 1);

    let plan = plan(&mut sched, 0, &controls, &[]);

    assert_eq!(plan.candidates, Vec::<airspace_sched::Candidate>::new());
    assert_eq!(
        reasons(&plan),
        [("j1", 1, "hold".into()), ("j2", 2, "hold".into())]
    );
    assert_eq!(plan.waits[0].need.kind, NeedKind::Hold);
}

#[test]
fn a_job_that_fits_only_without_held_threads_waits_with_held() {
    let (mut sched, mut controls) = scheduler("");
    hold_threads(&mut controls, "build", 20, TIMED);
    sched.enqueue(job("j1", "g1", 12, 12), vec![], 0);
    sched.enqueue(job("j2", "g2", 10, 10), vec![], 1);

    let plan = plan(&mut sched, 0, &controls, &[]);

    assert_eq!(granted(&plan), [("j2", 10)]);
    assert_eq!(reasons(&plan), [("j1", 1, "held".into())]);
    assert_eq!(
        plan.waits[0].need,
        Need {
            kind: NeedKind::Threads,
            name: Some("build".into()),
            need: 12,
            free: 10,
            total: 32,
            holder: None,
        }
    );
    assert_eq!(plan.available.held_threads, 20);
    assert_eq!(plan.available.free_threads, 10);
}

#[test]
fn held_threads_of_every_purpose_add_up_and_are_named() {
    let (mut sched, mut controls) = scheduler("");
    hold_threads(&mut controls, "build", 10, TIMED);
    hold_threads(&mut controls, "game", 10, LATER);
    sched.enqueue(job("j1", "g1", 11, 11), vec![], 0);

    let plan = plan(&mut sched, 0, &controls, &[]);

    assert_eq!(reasons(&plan), [("j1", 1, "held".into())]);
    assert_eq!(plan.waits[0].need.name.as_deref(), Some("build,game"));
    assert_eq!(plan.waits[0].need.free, 10);
}

#[test]
fn a_job_short_even_without_held_threads_waits_with_cpu() {
    let (mut sched, mut controls) = scheduler("");
    hold_threads(&mut controls, "build", 4, TIMED);
    sched.enqueue(job("j1", "g1", 8, 8), vec![], 0);

    // 32 - 25 busy - 2 headroom = 5 idle before the hold.
    let plan = plan(&mut sched, 25, &controls, &[]);

    assert_eq!(reasons(&plan), [("j1", 1, "cpu".into())]);
}

#[test]
fn a_gate_at_its_limit_keeps_further_shards_queued_and_grants_at_most_the_remainder() {
    let (mut sched, mut controls) = scheduler("");
    controls.gate_limits.insert(RequestId("g1".into()), 8);
    sched.enqueue(job("s1", "g1", 4, 8), vec![], 0);
    sched.enqueue(job("s2", "g1", 2, 8), vec![], 1);
    sched.enqueue(job("t1", "g2", 4, 8), vec![], 2);
    let running = [running("s0", "g1", 6)];

    let plan = plan(&mut sched, 0, &controls, &running);

    assert_eq!(granted(&plan), [("t1", 8), ("s2", 2)]);
    assert_eq!(reasons(&plan), [("s1", 1, "gate_limit".into())]);
    assert_eq!(
        plan.waits[0].need,
        Need {
            kind: NeedKind::GateLimit,
            name: Some("g1".into()),
            need: 4,
            free: 2,
            total: 8,
            holder: None,
        }
    );
}

#[test]
fn a_shard_that_reaches_the_limit_exactly_is_admitted() {
    let (mut sched, mut controls) = scheduler("");
    controls.gate_limits.insert(RequestId("g1".into()), 8);
    sched.enqueue(job("s1", "g1", 4, 8), vec![], 0);
    let running = [running("s0", "g1", 4)];

    let plan = plan(&mut sched, 0, &controls, &running);

    assert_eq!(granted(&plan), [("s1", 4)]);
}

#[test]
fn shards_admitted_in_the_same_plan_count_against_the_limit() {
    let (mut sched, mut controls) = scheduler("");
    controls.gate_limits.insert(RequestId("g1".into()), 8);
    sched.enqueue(job("s1", "g1", 4, 8), vec![], 0);
    sched.enqueue(job("s2", "g1", 4, 8), vec![], 1);

    let plan = plan(&mut sched, 0, &controls, &[]);

    assert_eq!(granted(&plan), [("s1", 8)]);
    assert_eq!(reasons(&plan), [("s2", 2, "gate_limit".into())]);
}

#[test]
fn lowering_a_limit_below_running_shards_only_queues_new_ones() {
    let (mut sched, mut controls) = scheduler("");
    controls.gate_limits.insert(RequestId("g1".into()), 4);
    sched.enqueue(job("s2", "g1", 1, 8), vec![], 0);
    let running = [running("s0", "g1", 6), running("s1", "g1", 6)];

    let plan = plan(&mut sched, 0, &controls, &running);

    assert_eq!(plan.candidates, Vec::<airspace_sched::Candidate>::new());
    assert_eq!(reasons(&plan), [("s2", 1, "gate_limit".into())]);
}

type PrecedenceCase = (
    &'static str,
    &'static str,
    u32,
    Option<u32>,
    bool,
    bool,
    &'static str,
);

#[test]
fn wait_reasons_follow_their_precedence() {
    // (case, new_work, busy CPUs, gate limit, starts held, unusable resource, expected reason)
    let cases: [PrecedenceCase; 6] = [
        (
            "hold over profile",
            "hold-all",
            0,
            Some(0),
            true,
            true,
            "hold",
        ),
        (
            "profile over gate limit",
            "hold-all",
            0,
            Some(0),
            false,
            true,
            "profile",
        ),
        (
            "gate limit over resource",
            "start",
            0,
            Some(0),
            false,
            true,
            "gate_limit",
        ),
        (
            "resource over held",
            "start",
            10,
            None,
            false,
            true,
            "resource:db",
        ),
        (
            "held when only the hold is short",
            "start",
            10,
            None,
            false,
            false,
            "held",
        ),
        ("cpu alone", "start", 25, None, false, false, "cpu"),
    ];
    for (name, new_work, busy, limit, starts, resource, expected) in cases {
        let (mut sched, mut controls) =
            scheduler(&format!("[profiles.desk]\nnew_work = \"{new_work}\"\n"));
        controls.holds.starts = starts.then_some(StartsHold { until: None });
        if let Some(limit) = limit {
            controls.gate_limits.insert(RequestId("g1".into()), limit);
        }
        hold_threads(&mut controls, "build", 15, TIMED);
        let uses = if resource { unusable("db") } else { vec![] };
        sched.enqueue(job("j1", "g1", 8, 8), uses, 0);

        let plan = plan(&mut sched, busy, &controls, &[]);

        assert_eq!(reasons(&plan), [("j1", 1, expected.into())], "{name}");
    }
}

#[test]
fn an_entry_short_of_threads_behind_an_aged_one_reports_cpu_not_age_limit() {
    let (mut sched, controls) = scheduler("");
    sched.enqueue(job("big", "gbig", 16, 16), vec![], 0);
    sched.enqueue(job("mid", "gmid", 12, 12), vec![], 1);

    let plan = sched.plan(
        &snapshot(20),
        600_001,
        &controls,
        &[],
        Lag::default(),
        &all_free,
    );

    assert_eq!(
        reasons(&plan),
        [("big", 1, "cpu".into()), ("mid", 2, "cpu".into())]
    );
}

#[test]
fn expire_ends_a_thread_hold_at_its_time_and_not_before() {
    let config = config("");
    let mut controls = Controls::new(&config);
    hold_threads(&mut controls, "build", 8, TIMED);
    hold_threads(&mut controls, "game", 4, LATER);
    let at = controls.holds.threads["build"].until.as_millisecond();

    assert!(controls.expire(at - 1).is_empty());
    assert_eq!(controls.held_threads(), 12);

    let expired = controls.expire(at);
    assert_eq!(
        expired.threads,
        [(
            "build".to_owned(),
            ThreadsHold {
                threads: 8,
                until: TIMED.parse().unwrap(),
            }
        )]
    );
    assert_eq!(expired.starts, None);
    assert_eq!(expired.profile, None);
    assert_eq!(controls.holds.threads.keys().collect::<Vec<_>>(), ["game"]);
}

#[test]
fn expire_ends_a_timed_starts_hold_and_keeps_an_open_one() {
    let config = config("");
    let mut timed = Controls::new(&config);
    let until = TIMED.parse().unwrap();
    timed.holds.starts = Some(StartsHold { until: Some(until) });
    let at = until.as_millisecond();

    assert!(timed.expire(at - 1).is_empty());
    assert_eq!(
        timed.expire(at).starts,
        Some(StartsHold { until: Some(until) })
    );
    assert_eq!(timed.holds.starts, None);

    let mut open = Controls::new(&config);
    open.holds.starts = Some(StartsHold { until: None });
    assert!(open.expire(i64::MAX).is_empty());
    assert_eq!(open.holds.starts, Some(StartsHold { until: None }));
}

#[test]
fn expire_returns_a_timed_profile_to_the_configured_default() {
    let config = config(
        "[profile]\ndefault = \"quiet\"\n[profiles.quiet]\nmax_threads = 20\n[profiles.gaming]\ncpu = 12.5\n",
    );
    let mut controls = Controls::new(&config);
    assert_eq!(controls.active.name, "quiet");
    let gaming = ActiveProfile {
        name: "gaming".into(),
        source: ProfileSource::Set,
        until: Some(TIMED.parse().unwrap()),
    };
    controls.use_profile(&config, gaming.clone()).unwrap();
    assert!((controls.profile.cpu - 12.5).abs() < f64::EPSILON);
    let at = gaming.until.unwrap().as_millisecond();

    assert!(controls.expire(at - 1).is_empty());
    let expired = controls.expire(at);

    assert_eq!(expired.profile, Some(gaming));
    assert_eq!(
        controls.active,
        ActiveProfile {
            name: "quiet".into(),
            source: ProfileSource::Default,
            until: None,
        }
    );
    assert!((controls.profile.cpu - 20.0).abs() < f64::EPSILON);
}

#[test]
fn an_untimed_profile_never_expires() {
    let config = config("[profiles.gaming]\nmax_threads = 12\n");
    let mut controls = Controls::new(&config);
    controls
        .use_profile(
            &config,
            ActiveProfile {
                name: "gaming".into(),
                source: ProfileSource::Set,
                until: None,
            },
        )
        .unwrap();

    assert!(controls.expire(i64::MAX).is_empty());
    assert_eq!(controls.active.name, "gaming");
}

#[test]
fn using_an_unknown_profile_is_refused_and_changes_nothing() {
    let config = config("");
    let mut controls = Controls::new(&config);
    let before = controls.clone();

    let refused = controls.use_profile(
        &config,
        ActiveProfile {
            name: "nope".into(),
            source: ProfileSource::Set,
            until: None,
        },
    );

    assert_eq!(refused, Err(UnknownProfile("nope".into())));
    assert_eq!(controls, before);
}

#[test]
fn reconfigure_refreshes_dials_and_falls_back_when_the_active_profile_is_gone() {
    let mut controls = Controls::new(&config(""));
    let with_quiet = config("[profiles.quiet]\nmax_threads = 12\n");
    let quiet = ActiveProfile {
        name: "quiet".into(),
        source: ProfileSource::Set,
        until: None,
    };
    controls.use_profile(&with_quiet, quiet.clone()).unwrap();

    assert_eq!(
        controls.reconfigure(&config("[profiles.quiet]\nmax_threads = 6\n")),
        None
    );
    assert!((controls.profile.cpu - 6.0).abs() < f64::EPSILON);

    assert_eq!(controls.reconfigure(&config("")), Some(quiet));
    assert_eq!(controls.active.name, "desk");
    assert_eq!(controls.active.source, ProfileSource::Default);
    assert!((controls.profile.cpu - 30.0).abs() < f64::EPSILON);
}

#[test]
fn profile_outranks_held_when_lifting_either_would_fit_the_job() {
    let (mut sched, mut controls) = scheduler("[profiles.desk]\nkeep_cpus = \"0-7\"\n");
    hold_threads(&mut controls, "build", 5, TIMED);
    // 24 allowed idle - 2 headroom - 5 held = 17; without the kept CPUs 25, without the hold 22.
    sched.enqueue(job("j1", "g1", 20, 20), vec![], 0);

    let plan = plan(&mut sched, 0, &controls, &[]);

    assert_eq!(reasons(&plan), [("j1", 1, "profile".into())]);
}
