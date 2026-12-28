use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use airspace_model::{
    HostFacts, HostSnapshot, JobId, JobKind, JobSpec, MachineConfig, PressureSample, RequestId,
    ThreadRange, WaitReason,
};
use airspace_sched::{
    Controls, Need, NeedKind, ResourceKind, ResourceUse, RunningJob, SchedPlan, Scheduler, Wait,
};
use proptest::prelude::*;
use proptest::test_runner::{RngAlgorithm, TestRng, TestRunner};

const AGE_LIMIT_MS: u64 = 600_000;

fn all_free(_: u16) -> bool {
    true
}

fn scheduler(toml: &str) -> (Scheduler, Controls) {
    let host = HostFacts {
        name: "test".into(),
        threads: 32,
        mem_total: 60 << 30,
        l3_cpu0: airspace_model::CpuList::default(),
    };
    let config =
        MachineConfig::resolve_with_state_dir(Some(toml), &host, Path::new("/state")).unwrap();
    let controls = Controls::new(&config);
    (Scheduler::new(config, host), controls)
}

/// 32 CPUs with `busy` whole CPUs fully busy and the rest idle.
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

fn shard(id: &str, request: &str, shard: u32, min: u32, max: u32) -> JobSpec {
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
        shard: Some(shard),
        seed: 0,
    }
}

fn plan(sched: &mut Scheduler, busy: u32, now_ms: u64, controls: &Controls) -> SchedPlan {
    sched.plan(&snapshot(busy), now_ms, controls, &[], &all_free)
}

fn started(plan: &SchedPlan) -> Vec<&str> {
    plan.candidates
        .iter()
        .map(|candidate| candidate.job.as_str())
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

#[test]
fn request_use_includes_unseen_and_changes_with_each_grant() {
    let (mut sched, controls) = scheduler("[cpu]\nstart_charge = \"1s\"\n");
    for index in [3, 1, 2] {
        sched.enqueue(shard(&format!("a{index}"), "ga", index, 2, 2), vec![], 0);
        sched.enqueue(shard(&format!("b{index}"), "gb", index, 2, 2), vec![], 5);
    }
    let running = [running("ga", 4, 0.0, 100), running("gb", 12, 1.0, 2_000)];

    let plan = sched.plan(&snapshot(1), 10, &controls, &running, &all_free);

    assert_eq!(started(&plan), ["b1", "b2", "a1", "b3", "a2", "a3"]);
}

fn running(request: &str, threads: u32, used: f64, age_ms: u64) -> RunningJob {
    RunningJob {
        job: JobId(format!("running-{request}")),
        request: RequestId(request.into()),
        threads,
        used: Some(used),
        age_ms,
    }
}

#[test]
fn the_older_request_wins_within_half_a_thread_of_the_least_use() {
    for (usage, expected) in [(4.0, "old-next"), (4.5, "old-next"), (4.625, "new")] {
        let (mut sched, controls) = scheduler("");
        let mut first = shard("old-first", "z-old", 1, 1, 1);
        first.kind = JobKind::Run;
        sched.enqueue(first, vec![], 0);
        assert_eq!(started(&plan(&mut sched, 29, 0, &controls)), ["old-first"]);
        sched.on_started(&JobId("old-first".into()), 1, 0);
        sched.enqueue(shard("new", "a-new", 1, 1, 1), vec![], 1);
        sched.enqueue(shard("old-next", "z-old", 2, 1, 1), vec![], 2);
        let running = [
            running("z-old", 6, usage, 60_000),
            running("a-new", 4, 4.0, 60_000),
        ];

        let plan = sched.plan(&snapshot(29), 60_000, &controls, &running, &all_free);

        assert_eq!(started(&plan), [expected], "older request uses {usage}");
    }
}

#[test]
fn full_machine_credit_is_limited_by_the_deficit_and_others_excess() {
    for (name, enforced, max_jobs, busy, uses, min, max, expected, wait) in [
        ("deficit", true, 48, 32, [20.0, 10.0, 0.0], 1, 8, 5, "cpu"),
        ("excess", true, 48, 32, [16.75, 0.0, 0.0], 1, 8, 1, "cpu"),
        (
            "two donors",
            true,
            48,
            32,
            [11.75, 0.0, 12.5],
            1,
            8,
            4,
            "cpu",
        ),
        (
            "too little excess",
            true,
            48,
            32,
            [15.75, 0.0, 0.0],
            1,
            8,
            0,
            "cpu",
        ),
        (
            "at its share",
            true,
            48,
            32,
            [18.0, 15.0, 0.0],
            1,
            8,
            0,
            "cpu",
        ),
        (
            "no enforcement",
            false,
            48,
            32,
            [20.0, 10.0, 0.0],
            1,
            8,
            0,
            "cpu",
        ),
        ("max jobs", true, 2, 32, [20.0, 10.0, 0.0], 1, 8, 0, "cpu"),
        ("spare room", true, 48, 25, [20.0, 0.0, 0.0], 1, 8, 5, ""),
        (
            "partial room",
            true,
            48,
            27,
            [20.0, 0.0, 0.0],
            4,
            8,
            0,
            "cpu",
        ),
        (
            "job too wide",
            true,
            48,
            32,
            [20.0, 10.0, 0.0],
            6,
            8,
            0,
            "cpu",
        ),
    ] {
        let (mut sched, mut controls) = scheduler(&format!("[cpu]\nmax_jobs = {max_jobs}\n"));
        controls.set_enforced(enforced);
        sched.enqueue(shard("next", "borrower", 1, min, max), vec![], 0);
        let running: Vec<_> = ["donor", "borrower", "other"]
            .into_iter()
            .zip(uses)
            .filter(|&(_, used)| used > 0.0)
            .map(|(request, used)| running(request, 32, used, 60_000))
            .collect();

        let plan = sched.plan(&snapshot(busy), 60_000, &controls, &running, &all_free);
        assert_credit_outcome(&plan, name, expected, wait);
    }
}

fn assert_credit_outcome(plan: &SchedPlan, name: &str, expected_threads: u32, wait_reason: &str) {
    let grants: Vec<_> = plan
        .candidates
        .iter()
        .map(|candidate| (candidate.job.as_str(), candidate.threads))
        .collect();
    if expected_threads == 0 {
        assert_eq!(grants, [], "{name}");
        assert_eq!(reasons(plan), [("next", 1, wait_reason.into())], "{name}");
        if name == "max jobs" {
            assert_eq!(
                plan.waits[0].detail.as_deref(),
                Some("2 jobs is the most at once here")
            );
        }
    } else {
        assert_eq!(grants, [("next", expected_threads)], "{name}");
        assert_eq!(plan.waits, [], "{name}");
    }
}

#[test]
fn credit_uses_the_fractional_profile_cap_at_capacity() {
    let (mut sched, mut controls) = scheduler("[profiles.desk]\ncpu = 9.5\n");
    controls.set_enforced(true);
    sched.enqueue(shard("next", "borrower", 1, 1, 8), vec![], 0);
    let running = [running("donor", 10, 9.5, 60_000)];

    let plan = sched.plan(&snapshot(10), 60_000, &controls, &running, &all_free);

    assert_eq!(started(&plan), ["next"]);
    assert_eq!(plan.candidates[0].threads, 4);
    assert_eq!(plan.waits, []);
}

#[test]
fn named_cpu_holds_leave_no_credit() {
    let (mut sched, mut controls) = scheduler("");
    controls.set_enforced(true);
    controls.holds.threads.insert(
        "outside work".into(),
        airspace_model::ThreadsHold {
            threads: 1,
            until: "2026-12-11T12:01:00Z".parse().unwrap(),
        },
    );
    sched.enqueue(shard("next", "borrower", 1, 1, 8), vec![], 0);
    let running = [running("donor", 29, 29.0, 60_000)];

    let plan = sched.plan(&snapshot(29), 60_000, &controls, &running, &all_free);

    assert_eq!(plan.candidates, []);
    assert_eq!(reasons(&plan), [("next", 1, "held".into())]);
}

#[test]
fn only_one_job_uses_credit_and_control_waits_still_apply() {
    for (name, min, limit, uses, hold, reason) in [
        ("starts held", 1, 30, vec![], true, "hold"),
        ("gate limit", 1, 0, vec![], false, "gate_limit"),
        (
            "resource",
            1,
            30,
            vec![ResourceUse {
                name: "db".into(),
                kind: ResourceKind::Capacity(0),
                exact_base: None,
            }],
            false,
            "resource:db",
        ),
        ("never fits", 31, 31, vec![], false, "cpu"),
        ("one loan", 1, 30, vec![], false, "cpu"),
    ] {
        let (mut sched, mut controls) = scheduler("");
        controls.set_enforced(true);
        if hold {
            controls.holds.starts = Some(airspace_model::StartsHold { until: None });
        }
        controls
            .gate_limits
            .insert(RequestId("borrower".into()), limit);
        sched.enqueue(shard("first", "borrower", 1, min, min), uses.clone(), 0);
        sched.enqueue(shard("next", "borrower", 2, min, min), uses, 0);
        let running = [running("donor", 30, 30.0, 60_000)];

        let plan = sched.plan(&snapshot(32), 60_000, &controls, &running, &all_free);

        if name == "one loan" {
            assert_eq!(started(&plan), ["first"]);
            assert_eq!(plan.candidates[0].threads, 1);
            assert_eq!(reasons(&plan), [("next", 2, reason.into())]);
        } else {
            assert!(plan.candidates.is_empty(), "{name}: {:?}", plan.candidates);
            assert_eq!(
                reasons(&plan),
                [("first", 1, reason.into()), ("next", 2, reason.into())],
                "{name}"
            );
            assert!(
                plan.waits.iter().all(|wait| wait.never_fits != hold),
                "{name}"
            );
        }
    }
}

#[test]
fn positions_show_request_order_when_nothing_fits() {
    let (mut sched, controls) = scheduler("");
    sched.enqueue(shard("a1", "ga", 1, 4, 4), vec![], 0);
    sched.enqueue(shard("a2", "ga", 2, 4, 4), vec![], 0);
    sched.enqueue(shard("b1", "gb", 1, 4, 4), vec![], 5);

    let plan = plan(&mut sched, 32, 10, &controls);

    assert_eq!(
        reasons(&plan),
        [
            ("a1", 1, "cpu".into()),
            ("a2", 2, "cpu".into()),
            ("b1", 3, "cpu".into()),
        ]
    );
}

#[test]
fn a_high_priority_client_is_ordered_before_an_earlier_normal_entry() {
    let (mut sched, controls) = scheduler("[profiles.desk]\npriority = { dp = \"high\" }\n");
    sched.enqueue(shard("n1", "gn", 1, 4, 4), vec![], 0);
    let mut high = shard("h1", "gh", 1, 4, 4);
    high.client = Some("dp".into());
    sched.enqueue(high, vec![], 100);

    // 32 - 24 busy - 2 headroom leaves room for exactly one.
    let plan = plan(&mut sched, 24, 200, &controls);

    assert_eq!(started(&plan), ["h1"]);
    assert_eq!(reasons(&plan), [("n1", 2, "cpu".into())]);
}

#[test]
fn a_low_priority_repo_is_ordered_after_a_later_normal_entry() {
    let (mut sched, controls) = scheduler("[profiles.desk]\npriority = { api = \"low\" }\n");
    let mut low = shard("l1", "gl", 1, 4, 4);
    low.repo_name = Some("api".into());
    sched.enqueue(low, vec![], 0);
    sched.enqueue(shard("n1", "gn", 1, 4, 4), vec![], 100);

    let plan = plan(&mut sched, 24, 200, &controls);

    assert_eq!(started(&plan), ["n1"]);
    assert_eq!(reasons(&plan), [("l1", 2, "cpu".into())]);
}

#[test]
fn the_client_priority_wins_over_the_repo_priority() {
    let (mut sched, controls) =
        scheduler("[profiles.desk]\npriority = { dp = \"high\", api = \"low\" }\n");
    sched.enqueue(shard("n1", "gn", 1, 4, 4), vec![], 0);
    let mut both = shard("x1", "gx", 1, 4, 4);
    both.client = Some("dp".into());
    both.repo_name = Some("api".into());
    sched.enqueue(both, vec![], 100);

    let plan = plan(&mut sched, 24, 200, &controls);

    assert_eq!(started(&plan), ["x1"]);
}

#[test]
fn small_jobs_backfill_past_a_blocked_large_one_until_its_age_limit() {
    let (mut sched, controls) = scheduler("");
    sched.enqueue(shard("big", "gbig", 1, 16, 16), vec![], 0);
    sched.enqueue(shard("s1", "gs1", 1, 2, 2), vec![], 1);
    sched.enqueue(shard("s2", "gs2", 1, 2, 2), vec![], 2);

    // 32 - 20 busy - 2 headroom = 10 idle: too few for the large job, enough for both small.
    let young = plan(&mut sched, 20, AGE_LIMIT_MS, &controls);
    assert_eq!(started(&young), ["s1", "s2"]);
    assert_eq!(reasons(&young), [("big", 1, "cpu".into())]);

    let aged = plan(&mut sched, 20, AGE_LIMIT_MS + 1, &controls);
    assert_eq!(aged.candidates, Vec::<airspace_sched::Candidate>::new());
    assert_eq!(
        reasons(&aged),
        [
            ("big", 1, "cpu".into()),
            ("s1", 2, "age_limit".into()),
            ("s2", 3, "age_limit".into()),
        ]
    );
    assert_eq!(
        aged.waits[1].need,
        Need {
            kind: NeedKind::Threads,
            name: None,
            need: 2,
            free: 10,
            total: 32,
            holder: Some(RequestId("gbig".into())),
        }
    );
}

#[test]
fn the_aged_entry_starts_once_it_fits_and_backfill_resumes() {
    let (mut sched, controls) = scheduler("");
    sched.enqueue(shard("big", "gbig", 1, 16, 16), vec![], 0);
    sched.enqueue(shard("s1", "gs1", 1, 2, 2), vec![], 1);

    let plan = plan(&mut sched, 0, AGE_LIMIT_MS + 1, &controls);

    assert_eq!(started(&plan), ["big", "s1"]);
}

#[test]
fn an_aged_entry_that_can_never_fit_is_reported_and_backfill_continues() {
    let (mut sched, controls) = scheduler("");
    sched.enqueue(shard("huge", "ghuge", 1, 31, 31), vec![], 0);
    sched.enqueue(shard("s1", "gs1", 1, 2, 2), vec![], 1);

    let plan = plan(&mut sched, 0, AGE_LIMIT_MS + 1, &controls);

    assert_eq!(started(&plan), ["s1"]);
    assert_eq!(
        plan.waits,
        [Wait {
            job: JobId("huge".into()),
            reason: WaitReason::Cpu,
            position: 1,
            need: Need {
                kind: NeedKind::Threads,
                name: None,
                need: 31,
                free: 30,
                total: 32,
                holder: None,
            },
            never_fits: true,
            detail: Some("needs 31 CPUs; the desk profile allows 30; fits in server".into()),
        }]
    );
}

#[test]
fn an_aged_port_block_holds_later_users_of_the_host_port_range() {
    let (mut sched, controls) = scheduler("[ports]\nrange = \"20000-20029\"\n");
    let ports = |name: &str, count| {
        vec![ResourceUse {
            name: name.into(),
            kind: ResourceKind::Ports(count),
            exact_base: None,
        }]
    };
    sched.enqueue(shard("r1", "gr1", 1, 1, 1), ports("ports", 10), 0);
    sched.enqueue(shard("r2", "gr2", 1, 1, 1), ports("ports", 10), 0);
    let first = plan(&mut sched, 0, 0, &controls);
    assert_eq!(started(&first), ["r1", "r2"]);
    sched.on_started(&JobId("r1".into()), 1, 0);
    sched.on_started(&JobId("r2".into()), 1, 0);
    sched.on_finished(&JobId("r1".into()));

    sched.enqueue(shard("wide", "gw", 1, 1, 1), ports("ports", 20), 1);
    sched.enqueue(shard("narrow", "gn", 1, 1, 1), ports("ports", 5), 2);
    let mut other_repo = shard("other-repo", "g-repo", 1, 1, 1);
    other_repo.repo = Some(PathBuf::from("/other-repo"));
    other_repo.repo_name = Some("other-repo".into());
    sched.enqueue(other_repo, ports("ports", 5), 3);
    sched.enqueue(
        shard("other-name", "g-name", 1, 1, 1),
        ports("service-ports", 5),
        4,
    );
    sched.enqueue(shard("plain", "gp", 1, 1, 1), vec![], 5);

    let young = plan(&mut sched, 0, AGE_LIMIT_MS, &controls);
    assert_eq!(
        started(&young),
        ["narrow", "other-repo", "other-name", "plain"]
    );
    assert_eq!(reasons(&young), [("wide", 1, "resource:ports".into())]);

    let aged = plan(&mut sched, 0, AGE_LIMIT_MS + 2, &controls);
    assert_eq!(started(&aged), ["plain"]);
    assert_eq!(
        reasons(&aged),
        [
            ("wide", 1, "resource:ports".into()),
            ("narrow", 2, "age_limit".into()),
            ("other-repo", 3, "age_limit".into()),
            ("other-name", 4, "age_limit".into()),
        ]
    );
    for wait in &aged.waits[1..] {
        assert_eq!(wait.need.holder, Some(RequestId("gw".into())));
    }
}

#[test]
fn an_entry_blocked_for_a_higher_reason_reports_that_reason_behind_an_aged_entry() {
    let (mut sched, controls) = scheduler("");
    sched.enqueue(shard("big", "gbig", 1, 16, 16), vec![], 0);
    let db = vec![ResourceUse {
        name: "db".into(),
        kind: ResourceKind::Capacity(0),
        exact_base: None,
    }];
    sched.enqueue(shard("s1", "gs1", 1, 2, 2), db, 1);

    let plan = plan(&mut sched, 20, AGE_LIMIT_MS + 1, &controls);

    assert_eq!(
        reasons(&plan),
        [("big", 1, "cpu".into()), ("s1", 2, "resource:db".into())]
    );
}

proptest! {
    #[test]
    fn an_aged_fit_has_first_claim_as_jobs_end(
        width in 2_u32..30,
        arrivals in proptest::collection::vec(1_u32..10, 1..12),
    ) {
        let (mut sched, controls) = scheduler("");
        sched.enqueue(shard("wide", "older", 1, width, width), vec![], 0);
        for (i, min) in arrivals.into_iter().enumerate() {
            let id = format!("new-{i}");
            sched.enqueue(shard(&id, &id, 1, min, min), vec![], AGE_LIMIT_MS);
        }
        let running = [running("older", 1, 1.0, AGE_LIMIT_MS)];
        let released = sched.plan(
            &snapshot(30 - width),
            AGE_LIMIT_MS + 1,
            &controls,
            &running,
            &all_free,
        );
        prop_assert_eq!(started(&released), ["wide"]);
    }

    #[test]
    fn finite_mixed_work_starts_within_one_limit_per_job_as_jobs_end(
        widths in proptest::collection::vec(1_u32..30, 1..8),
    ) {
        let (mut sched, controls) = scheduler("[queue]\nbackfill_age_limit = \"60s\"\n");
        for index in 1..=29 {
            sched.enqueue(shard(&format!("first-{index}"), "gate", index, 1, 1), vec![], 0);
        }
        let mut running_jobs = std::collections::VecDeque::new();
        for candidate in plan(&mut sched, 1, 0, &controls).candidates {
            sched.on_started(&candidate.job, candidate.threads, 0);
            running_jobs.push_back((candidate.job, candidate.threads));
        }
        prop_assert_eq!(running_jobs.len(), 29);
        let mut pending = std::collections::BTreeSet::new();
        // One job ends each second, so the 29 jobs beside the lasting one take 29 s to make room,
        // and at most two newcomers can have waited longer.
        let bound_ms = u64::try_from(widths.len()).unwrap() * (60_000 + 1_000 + 29_000 + 2_000);
        for (i, width) in widths.into_iter().enumerate() {
            let id = format!("finite-{i}");
            sched.enqueue(shard(&id, "gate", 1, width, width), vec![], 0);
            pending.insert(JobId(id));
        }

        let mut arrivals = 0;
        for now_ms in (1_000..=bound_ms).step_by(1_000) {
            if let Some((job, _)) = running_jobs.pop_front() {
                sched.on_finished(&job);
            }
            while sched.queued().filter(|spec| spec.id.0.starts_with("new-")).count() < 2 {
                arrivals += 1;
                let id = format!("new-{arrivals}");
                sched.enqueue(shard(&id, &id, 1, 1, 1), vec![], now_ms);
            }
            let mut running_now = vec![running("other", 1, 1.0, AGE_LIMIT_MS)];
            running_now.extend(running_jobs.iter().map(|(job, threads)| RunningJob {
                job: job.clone(),
                ..running("gate", *threads, f64::from(*threads), AGE_LIMIT_MS)
            }));
            let busy = running_now.iter().map(|job| job.threads).sum();

            let pass = sched.plan(&snapshot(busy), now_ms, &controls, &running_now, &all_free);

            for candidate in pass.candidates {
                pending.remove(&candidate.job);
                sched.on_started(&candidate.job, candidate.threads, now_ms);
                running_jobs.push_back((candidate.job, candidate.threads));
            }
            if pending.is_empty() {
                break;
            }
        }
        prop_assert!(pending.is_empty(), "still waiting: {pending:?}");
    }
}

mod fair_share_regression {
    use super::*;

    /// A gate that filled the machine at 0 and has more batches queued, and a gate that arrives as
    /// the first one passes the age limit.
    fn busy_gate_and_newcomer(
        toml: &str,
        width: u32,
        uses: &[ResourceUse],
        enforced: bool,
    ) -> (Scheduler, Controls, Vec<RunningJob>) {
        let (mut sched, mut controls) = scheduler(toml);
        controls.set_enforced(enforced);
        for index in 1..=200 {
            let id = format!("old-{index}");
            sched.enqueue(shard(&id, "old", index, width, width), uses.to_vec(), 0);
        }
        let initial = plan(&mut sched, 0, 0, &controls);
        assert_eq!(initial.candidates.len(), (30 / width) as usize);
        let mut running_jobs = Vec::new();
        for candidate in initial.candidates {
            sched.on_started(&candidate.job, candidate.threads, 0);
            running_jobs.push(RunningJob {
                job: candidate.job,
                ..running("old", width, f64::from(width), AGE_LIMIT_MS)
            });
        }
        for index in 1..=20 {
            let id = format!("new-{index}");
            sched.enqueue(shard(&id, "new", index, width, width), vec![], AGE_LIMIT_MS);
        }
        (sched, controls, running_jobs)
    }

    fn start_after_one_finish(
        sched: &mut Scheduler,
        controls: &Controls,
        running_jobs: &mut Vec<RunningJob>,
        now_ms: u64,
    ) -> Vec<String> {
        sched.on_finished(&running_jobs.remove(0).job);
        let busy = running_jobs.iter().map(|job| job.threads).sum();
        let pass = sched.plan(&snapshot(busy), now_ms, controls, running_jobs, &all_free);
        for candidate in &pass.candidates {
            sched.on_started(&candidate.job, candidate.threads, now_ms);
            let request = candidate.job.as_str().split('-').next().unwrap();
            running_jobs.push(RunningJob {
                job: candidate.job.clone(),
                ..running(request, candidate.threads, f64::from(candidate.threads), 0)
            });
        }
        started(&pass).into_iter().map(String::from).collect()
    }

    #[test]
    fn an_aged_gate_starts_one_job_then_yields_to_the_new_gate() {
        for (width, next) in [(1, "old-31"), (2, "old-16")] {
            let (mut sched, controls, mut jobs) = busy_gate_and_newcomer("", width, &[], false);

            let order: Vec<_> = (1..=3)
                .flat_map(|pass| {
                    start_after_one_finish(&mut sched, &controls, &mut jobs, AGE_LIMIT_MS + pass)
                })
                .collect();

            assert_eq!(order, [next, "new-1", "new-2"], "width {width}");
        }
    }

    #[test]
    fn an_aged_one_thread_port_batch_goes_first_whatever_its_share() {
        for enforced in [true, false] {
            let ports = [ResourceUse {
                name: "ports".into(),
                kind: ResourceKind::Ports(1),
                exact_base: None,
            }];
            let toml = "[ports]\nrange = \"20000-20039\"\n";
            let (mut sched, controls, mut jobs) = busy_gate_and_newcomer(toml, 1, &ports, enforced);

            let first = start_after_one_finish(&mut sched, &controls, &mut jobs, AGE_LIMIT_MS + 1);
            let second = start_after_one_finish(&mut sched, &controls, &mut jobs, AGE_LIMIT_MS + 2);

            assert_eq!(first[0], "old-31", "enforced {enforced}");
            assert!(
                first.iter().chain(&second).any(|id| id == "new-1"),
                "{first:?} {second:?}"
            );
            assert!(!second.contains(&"old-32".into()), "{second:?}");
        }
    }

    #[test]
    fn a_newer_gate_keeps_its_one_credit_start_while_aged_wide_batches_claim_freed_threads() {
        let (mut sched, mut controls) = scheduler("");
        controls.set_enforced(true);
        for index in 1..=2 {
            sched.enqueue(
                shard(&format!("wide-{index}"), "old", index, 2, 2),
                vec![],
                0,
            );
            sched.enqueue(
                shard(&format!("new-{index}"), "new", index, 1, 1),
                vec![],
                AGE_LIMIT_MS,
            );
        }

        let full = sched.plan(
            &snapshot(30),
            AGE_LIMIT_MS,
            &controls,
            &[running("old", 30, 30.0, AGE_LIMIT_MS)],
            &all_free,
        );
        assert_eq!(started(&full), ["new-1"]);
        sched.on_started(&full.candidates[0].job, 1, AGE_LIMIT_MS);

        let one_free = sched.plan(
            &snapshot(29),
            AGE_LIMIT_MS + 1,
            &controls,
            &[
                running("old", 28, 28.0, AGE_LIMIT_MS + 1),
                running("new", 1, 1.0, 1),
            ],
            &all_free,
        );

        assert_eq!(one_free.candidates, [] as [airspace_sched::Candidate; 0]);
        let waiting = one_free
            .waits
            .iter()
            .find(|wait| wait.job.as_str() == "new-2")
            .unwrap();
        assert_eq!(waiting.reason, WaitReason::AgeLimit);
        assert_eq!(waiting.need.holder, Some(RequestId("old".into())));
    }

    #[test]
    fn an_aged_step_wider_than_its_gates_jobs_gathers_freed_threads() {
        let (mut sched, controls) = scheduler("");
        sched.enqueue(shard("wide", "a", 1, 8, 8), vec![], 0);
        for index in 1..=20 {
            sched.enqueue(
                shard(&format!("next-{index}"), "a", index + 1, 1, 1),
                vec![],
                1,
            );
        }
        let mut running_jobs = vec![running("b", 1, 1.0, AGE_LIMIT_MS)];
        running_jobs.extend((1..=29).map(|index| RunningJob {
            job: JobId(format!("running-a-{index}")),
            ..running("a", 1, 1.0, AGE_LIMIT_MS)
        }));

        for freed in 0..=8 {
            if freed > 0 {
                let finished = running_jobs.pop().unwrap();
                sched.on_finished(&finished.job);
            }

            let pass = sched.plan(
                &snapshot(30 - freed),
                AGE_LIMIT_MS + 2 + u64::from(freed),
                &controls,
                &running_jobs,
                &all_free,
            );

            if freed < 8 {
                assert!(
                    pass.candidates.is_empty(),
                    "started {:?} with {freed} threads free",
                    started(&pass)
                );
            } else {
                assert_eq!(started(&pass), ["wide"]);
            }
        }
    }

    #[test]
    fn an_aged_step_has_first_claim_whatever_its_requests_share() {
        // The share is 15: the widest job of `a`, then the one-thread jobs that keep `a` there.
        for (widest, narrow_a) in [(20, 0), (8, 7)] {
            let (mut sched, controls) = scheduler("");
            sched.enqueue(shard("wide", "a", 1, 8, 8), vec![], 0);
            let mut running_jobs = vec![running("a", widest, f64::from(widest), AGE_LIMIT_MS)];
            running_jobs.extend((1..=narrow_a).map(|index| RunningJob {
                job: JobId(format!("running-a-{index}")),
                ..running("a", 1, 1.0, AGE_LIMIT_MS)
            }));
            running_jobs.extend((1..=30 - widest - narrow_a).map(|index| RunningJob {
                job: JobId(format!("running-b-{index}")),
                ..running("b", 1, 1.0, AGE_LIMIT_MS)
            }));

            for freed in 0..=8 {
                let now_ms = AGE_LIMIT_MS + 1 + u64::from(freed);
                if freed > 0 {
                    let finished = running_jobs.pop().unwrap();
                    sched.on_finished(&finished.job);
                    sched.enqueue(
                        shard(&format!("b-{freed}"), "b", freed, 1, 1),
                        vec![],
                        now_ms,
                    );
                }

                let pass = sched.plan(
                    &snapshot(30 - freed),
                    now_ms,
                    &controls,
                    &running_jobs,
                    &all_free,
                );

                if freed < 8 {
                    assert!(
                        pass.candidates.is_empty(),
                        "started {:?} with {freed} threads free beside a {widest}-thread job",
                        started(&pass)
                    );
                } else {
                    assert_eq!(started(&pass), ["wide"], "beside a {widest}-thread job");
                }
            }
        }
    }

    #[test]
    fn an_older_gate_keeps_its_place_while_it_is_between_steps() {
        let (mut sched, controls) = scheduler("");
        sched.enqueue(shard("old-first", "old", 1, 1, 1), vec![], 0);
        assert_eq!(started(&plan(&mut sched, 29, 0, &controls)), ["old-first"]);
        sched.on_started(&JobId("old-first".into()), 1, 0);
        sched.enqueue(shard("new-first", "new", 1, 1, 1), vec![], 1);
        sched.on_finished(&JobId("old-first".into()));
        plan(&mut sched, 30, 1_000, &controls);

        sched.enqueue(shard("old-next", "old", 2, 1, 1), vec![], 2_000);
        let pass = plan(&mut sched, 29, 2_000, &controls);

        assert_eq!(started(&pass), ["old-next"]);
    }

    #[test]
    fn an_unreadable_job_counts_its_grant_for_order_and_credit() {
        for busy in [22, 30] {
            let (mut sched, mut controls) = scheduler("");
            controls.set_enforced(true);
            sched.enqueue(shard("unreadable-next", "unreadable", 1, 1, 1), vec![], 0);
            sched.enqueue(shard("measured-next", "measured", 1, 1, 1), vec![], 1);
            let running = [
                RunningJob {
                    used: None,
                    ..running("unreadable", 20, 0.0, 3_000)
                },
                running("measured", 2, 2.0, 3_000),
            ];

            let pass = sched.plan(&snapshot(busy), 3_000, &controls, &running, &all_free);

            assert_eq!(started(&pass), ["measured-next"], "busy {busy}");
        }
    }

    proptest! {
        #[test]
        fn an_aged_wide_job_accumulates_threads_as_narrow_jobs_finish(width in 2_u32..=8) {
            let (mut sched, controls) = scheduler("");
            for index in 1..=60 {
                sched.enqueue(shard(&format!("narrow-{index}"), "narrow", index, 1, 1), vec![], 0);
            }
            let first = plan(&mut sched, 0, 0, &controls);
            prop_assert_eq!(first.candidates.len(), 30);
            let mut running: Vec<_> = first.candidates.into_iter().map(|candidate| {
                // After the wide job was queued, so that the wide one has waited longer.
                sched.on_started(&candidate.job, candidate.threads, 2_000);
                RunningJob {
                    job: candidate.job,
                    ..running("narrow", 1, 1.0, AGE_LIMIT_MS + 1_000)
                }
            }).collect();
            sched.enqueue(shard("wide", "wide", 1, width, width), vec![], 1_000);
            let full = sched.plan(&snapshot(30), AGE_LIMIT_MS + 1_000, &controls, &running, &all_free);
            prop_assert!(full.candidates.is_empty());

            for released in 1..=width {
                let finished = running.pop().unwrap();
                sched.on_finished(&finished.job);
                let pass = sched.plan(
                    &snapshot(30 - released),
                    AGE_LIMIT_MS + 1_000 + u64::from(released),
                    &controls,
                    &running,
                    &all_free,
                );
                if released < width {
                    prop_assert!(pass.candidates.is_empty(), "started {:?} with only {} threads free", started(&pass), released);
                } else {
                    prop_assert_eq!(started(&pass), ["wide"]);
                }
            }
        }
    }
}

#[test]
fn enqueueing_a_queued_job_again_keeps_its_original_place() {
    let (mut sched, controls) = scheduler("");
    assert!(sched.enqueue(shard("a1", "ga", 1, 4, 4), vec![], 0));
    assert!(sched.enqueue(shard("b1", "gb", 1, 4, 4), vec![], 5));
    assert!(!sched.enqueue(shard("a1", "ga", 1, 4, 4), vec![], 10));

    let plan = plan(&mut sched, 32, 20, &controls);

    assert_eq!(
        reasons(&plan),
        [("a1", 1, "cpu".into()), ("b1", 2, "cpu".into())]
    );
}

#[test]
fn a_removed_job_leaves_the_queue_and_later_entries_move_up() {
    let (mut sched, controls) = scheduler("");
    sched.enqueue(shard("a1", "ga", 1, 4, 4), vec![], 0);
    sched.enqueue(shard("b1", "gb", 1, 4, 4), vec![], 5);

    assert_eq!(
        sched.remove(&JobId("a1".into())).map(|spec| spec.id),
        Some(JobId("a1".into()))
    );
    assert_eq!(sched.remove(&JobId("a1".into())), None);
    let plan = plan(&mut sched, 32, 20, &controls);

    assert_eq!(reasons(&plan), [("b1", 1, "cpu".into())]);
}

#[test]
fn a_started_job_leaves_the_queue() {
    let (mut sched, controls) = scheduler("");
    sched.enqueue(shard("a1", "ga", 1, 4, 4), vec![], 0);
    let first = plan(&mut sched, 0, 0, &controls);
    assert_eq!(started(&first), ["a1"]);

    sched.on_started(&JobId("a1".into()), 4, 0);
    let second = plan(&mut sched, 0, 1, &controls);

    assert_eq!(second.candidates, Vec::<airspace_sched::Candidate>::new());
    assert_eq!(second.waits, Vec::<airspace_sched::Wait>::new());
    assert_eq!(sched.queued().count(), 0);
}

mod request_clock {
    use super::*;

    const LIMIT_MS: u64 = 60_000;
    const SHORT_LIMIT: &str = "[queue]\nbackfill_age_limit = \"60s\"\n";

    fn slot(name: &str) -> ResourceUse {
        ResourceUse {
            name: name.into(),
            kind: ResourceKind::Capacity(1),
            exact_base: None,
        }
    }

    fn holder_of<'a>(plan: &'a SchedPlan, job: &str) -> Option<&'a str> {
        let wait = plan.waits.iter().find(|wait| wait.job.as_str() == job)?;
        wait.need.holder.as_ref().map(RequestId::as_str)
    }

    struct Live {
        job: JobId,
        request: String,
        threads: u32,
        since_ms: u64,
        until_ms: u64,
    }

    /// Runs what the scheduler starts, each job keeping its threads fully busy until it ends.
    struct Machine {
        sched: Scheduler,
        controls: Controls,
        live: Vec<Live>,
        requests: BTreeMap<JobId, (String, u64)>,
    }

    impl Machine {
        fn new(toml: &str, enforced: bool) -> Self {
            let (sched, mut controls) = scheduler(toml);
            controls.set_enforced(enforced);
            Self {
                sched,
                controls,
                live: Vec::new(),
                requests: BTreeMap::new(),
            }
        }

        fn queue(&mut self, spec: JobSpec, uses: Vec<ResourceUse>, lasts_ms: u64, now_ms: u64) {
            let request = spec.request.as_str().to_owned();
            self.requests.insert(spec.id.clone(), (request, lasts_ms));
            assert!(self.sched.enqueue(spec, uses, now_ms));
        }

        fn threads(&self) -> u32 {
            self.live.iter().map(|live| live.threads).sum()
        }

        fn finish(&mut self, now_ms: u64) {
            let sched = &mut self.sched;
            self.live.retain(|live| {
                let runs = live.until_ms > now_ms;
                if !runs {
                    sched.on_finished(&live.job);
                }
                runs
            });
        }

        fn start(&mut self, now_ms: u64) -> Vec<(String, u32)> {
            let running: Vec<_> = self
                .live
                .iter()
                .map(|live| RunningJob {
                    job: live.job.clone(),
                    ..running(
                        &live.request,
                        live.threads,
                        f64::from(live.threads),
                        now_ms - live.since_ms,
                    )
                })
                .collect();
            let busy = snapshot(self.threads());
            let pass = self
                .sched
                .plan(&busy, now_ms, &self.controls, &running, &all_free);
            pass.candidates
                .into_iter()
                .map(|candidate| {
                    self.sched
                        .on_started(&candidate.job, candidate.threads, now_ms);
                    let (request, lasts_ms) = self.requests.remove(&candidate.job).unwrap();
                    let id = candidate.job.as_str().to_owned();
                    self.live.push(Live {
                        job: candidate.job,
                        request,
                        threads: candidate.threads,
                        since_ms: now_ms,
                        until_ms: now_ms + lasts_ms,
                    });
                    (id, candidate.threads)
                })
                .collect()
        }
    }

    /// 60 s jobs of two threads arrive as fast as 30 threads finish them, behind a backlog that
    /// takes longer than the age limit, and one job of one thread is queued among them.
    fn one_thread_wait(one_gate: bool, enforced: bool) -> Option<u64> {
        const BACKLOG: u32 = 195;
        const BETWEEN_MS: u64 = 4_000;
        const ASKED_MS: u64 = 1_000_000;
        // At worst every request queued before it goes first, and one job ends each 4 s.
        const BOUND_MS: u64 = (BACKLOG as u64 + 1) * BETWEEN_MS;
        let mut machine = Machine::new("", enforced);
        let mut arrived = 0;
        let mut arrive = |machine: &mut Machine, now_ms| {
            arrived += 1;
            let id = format!("wide-{arrived}");
            let request = if one_gate { "gate" } else { &id };
            let spec = shard(&id, request, arrived, 2, 2);
            machine.queue(spec, vec![], 60_000, now_ms);
        };
        // The first 15 jobs end 4 s apart, so that one job ends at a time from then on.
        for index in 1..=15 {
            machine.live.push(Live {
                job: JobId(format!("first-{index}")),
                request: if one_gate {
                    "gate".into()
                } else {
                    format!("first-{index}")
                },
                threads: 2,
                since_ms: 0,
                until_ms: index * BETWEEN_MS,
            });
        }
        for _ in 0..BACKLOG {
            arrive(&mut machine, 0);
        }
        for now_ms in (BETWEEN_MS..=ASKED_MS + BOUND_MS).step_by(4_000) {
            arrive(&mut machine, now_ms);
            if now_ms == ASKED_MS {
                machine.queue(shard("single", "single", 1, 1, 1), vec![], 60_000, now_ms);
            }
            machine.finish(now_ms);
            if machine.start(now_ms).iter().any(|(id, _)| id == "single") {
                return Some(now_ms - ASKED_MS);
            }
        }
        None
    }

    #[test]
    fn a_one_thread_job_is_not_passed_forever_by_younger_wide_jobs() {
        for one_gate in [true, false] {
            for enforced in [true, false] {
                let waited = one_thread_wait(one_gate, enforced);
                assert!(waited.is_some(), "one gate {one_gate}, enforced {enforced}");
            }
        }
    }

    #[test]
    fn a_wide_job_behind_its_requests_narrow_job_starts_within_two_limits() {
        let mut machine = Machine::new(SHORT_LIMIT, false);
        // `b` fills every thread but one; one of its jobs ends each second and another arrives.
        for index in 1..=29 {
            machine.live.push(Live {
                job: JobId(format!("b-first-{index}")),
                request: "b".into(),
                threads: 1,
                since_ms: 0,
                until_ms: LIMIT_MS + 1_000 + index * 1_000,
            });
        }
        machine.queue(shard("narrow", "a", 1, 1, 1), vec![], 1_000, 0);
        machine.queue(shard("wide", "a", 2, 8, 8), vec![], 1_000, 0);
        let first_ms = LIMIT_MS + 1_000;
        machine.queue(shard("b-0", "b", 1, 1, 1), vec![], 29_000, first_ms);
        assert_eq!(machine.start(first_ms), [("narrow".into(), 1)]);

        // One more limit after that start, one second to pass it, and eight jobs that end.
        let bound_ms = first_ms + LIMIT_MS + 1_000 + 8_000;
        let mut b_starts = 0;
        for (index, now_ms) in (1..).zip((first_ms + 1_000..=bound_ms).step_by(1_000)) {
            let id = format!("b-{index}");
            machine.queue(shard(&id, "b", 1, 1, 1), vec![], 29_000, now_ms);
            machine.finish(now_ms);
            let started = machine.start(now_ms);
            if started.iter().any(|(id, _)| id == "wide") {
                assert!(
                    b_starts > 0,
                    "nothing else ran while the wide job was young"
                );
                return;
            }
            b_starts += started.len();
        }
        panic!("the wide job had not started after {bound_ms} ms");
    }

    #[test]
    fn an_aged_claim_leaves_no_credit_start() {
        let (mut sched, mut controls) = scheduler("");
        controls.set_enforced(true);
        sched.enqueue(shard("wide", "old", 1, 2, 2), vec![], 0);
        sched.enqueue(shard("new", "new", 1, 1, 1), vec![], AGE_LIMIT_MS);
        let running = [running("old", 30, 30.0, AGE_LIMIT_MS)];

        let young = sched.plan(&snapshot(30), AGE_LIMIT_MS, &controls, &running, &all_free);
        let aged = sched.plan(
            &snapshot(30),
            AGE_LIMIT_MS + 1,
            &controls,
            &running,
            &all_free,
        );

        assert_eq!(started(&young), ["new"]);
        assert_eq!(started(&aged), Vec::<&str>::new());
    }

    #[test]
    fn an_aged_resource_job_just_below_its_share_keeps_its_resource_from_credit() {
        let (mut sched, mut controls) = scheduler("");
        controls.set_enforced(true);
        sched.enqueue(shard("aged", "a", 1, 1, 1), vec![slot("db")], 0);
        sched.enqueue(shard("later", "b", 1, 1, 1), vec![slot("db")], AGE_LIMIT_MS);
        let running = [
            running("a", 10, 9.5, AGE_LIMIT_MS),
            running("c", 21, 20.5, AGE_LIMIT_MS),
        ];

        let pass = sched.plan(
            &snapshot(30),
            AGE_LIMIT_MS + 1,
            &controls,
            &running,
            &all_free,
        );

        assert!(!started(&pass).contains(&"later"), "{:?}", reasons(&pass));
    }

    #[test]
    fn an_aged_job_missing_one_need_holds_all_of_them() {
        let (mut sched, controls) = scheduler("");
        sched.enqueue(shard("aged", "a", 1, 8, 8), vec![slot("db")], 0);
        sched.enqueue(shard("later", "b", 1, 1, 1), vec![slot("db")], 1);
        sched.enqueue(shard("plain", "c", 1, 1, 1), vec![], 2);

        let short_of_threads = plan(&mut sched, 26, AGE_LIMIT_MS + 1, &controls);

        assert_eq!(started(&short_of_threads), Vec::<&str>::new());
        assert_eq!(
            reasons(&short_of_threads),
            [
                ("aged", 1, "cpu".into()),
                ("later", 2, "age_limit".into()),
                ("plain", 3, "age_limit".into()),
            ]
        );
        assert_eq!(holder_of(&short_of_threads, "later"), Some("a"));

        let (mut sched, controls) = scheduler("");
        sched.enqueue(shard("user", "u", 1, 1, 1), vec![slot("db")], 0);
        assert_eq!(started(&plan(&mut sched, 0, 0, &controls)), ["user"]);
        sched.on_started(&JobId("user".into()), 1, 0);
        sched.enqueue(
            shard("aged", "a", 1, 8, 8),
            vec![slot("db"), slot("cache")],
            0,
        );
        sched.enqueue(shard("later", "b", 1, 1, 1), vec![slot("cache")], 1);
        sched.enqueue(shard("spare", "c", 1, 2, 4), vec![], 2);
        sched.enqueue(shard("plain", "d", 1, 1, 1), vec![], 3);

        // Ten threads are free and eight of them are claimed.
        let short_of_a_slot = plan(&mut sched, 20, AGE_LIMIT_MS + 1, &controls);

        assert_eq!(started(&short_of_a_slot), ["spare"]);
        assert_eq!(short_of_a_slot.candidates[0].threads, 2);
        assert_eq!(
            reasons(&short_of_a_slot),
            [
                ("aged", 1, "resource:db".into()),
                ("later", 2, "age_limit".into()),
                ("plain", 4, "age_limit".into()),
            ]
        );
        assert_eq!(holder_of(&short_of_a_slot, "later"), Some("a"));
        assert_eq!(holder_of(&short_of_a_slot, "plain"), Some("a"));

        sched.on_finished(&JobId("user".into()));
        let free = plan(&mut sched, 20, AGE_LIMIT_MS + 1, &controls);
        assert_eq!(started(&free), ["aged", "spare"]);
    }

    #[test]
    fn the_longest_waiting_request_goes_first() {
        let (mut sched, controls) = scheduler("");
        sched.enqueue(shard("x1", "x", 1, 8, 8), vec![], 0);
        sched.enqueue(shard("x2", "x", 2, 8, 8), vec![], 0);
        sched.enqueue(shard("y1", "y", 1, 8, 8), vec![], 50_000);
        sched.on_started(&JobId("x1".into()), 8, 100_000);

        // `x` was queued first, but it got a start after `y` was queued.
        let pass = plan(&mut sched, 22, 100_000 + AGE_LIMIT_MS + 1, &controls);

        assert_eq!(started(&pass), ["y1"]);
        assert_eq!(reasons(&pass), [("x2", 2, "cpu".into())]);
    }

    #[test]
    fn an_aged_low_priority_job_goes_before_a_high_priority_one() {
        let (mut sched, controls) = scheduler("[profiles.desk]\npriority = { dp = \"high\" }\n");
        sched.enqueue(shard("normal", "n", 1, 4, 4), vec![], 0);
        let mut high = shard("high", "h", 1, 4, 4);
        high.client = Some("dp".into());
        sched.enqueue(high, vec![], 1_000);

        // Six threads are free, so only one of them fits.
        let young = plan(&mut sched, 24, AGE_LIMIT_MS, &controls);
        let aged = plan(&mut sched, 24, AGE_LIMIT_MS + 1, &controls);

        assert_eq!(started(&young), ["high"]);
        assert_eq!(started(&aged), ["normal"]);
    }

    #[test]
    fn a_held_request_past_the_limit_holds_nothing() {
        for (name, toml, limit, held_threads, width, reason) in [
            ("gate limit", "", Some(8), 0, 4, "gate_limit"),
            (
                "profile",
                "[profiles.desk]\nnew_work = \"hold-heavy\"\n",
                None,
                0,
                8,
                "profile",
            ),
            // The hold leaves 20 threads at most, so no job that ends makes room for 21.
            ("held threads", "", None, 10, 21, "cpu"),
        ] {
            let (mut sched, mut controls) = scheduler(toml);
            if let Some(limit) = limit {
                controls.gate_limits.insert(RequestId("a".into()), limit);
            }
            if held_threads > 0 {
                controls.holds.threads.insert(
                    "outside work".into(),
                    airspace_model::ThreadsHold {
                        threads: held_threads,
                        until: "2026-12-11T12:01:00Z".parse().unwrap(),
                    },
                );
            }
            // A missing resource would be reported ahead of the missing threads.
            let uses = if held_threads > 0 {
                vec![]
            } else {
                vec![slot("db")]
            };
            sched.enqueue(shard("held", "a", 1, width, width), uses, 0);
            sched.enqueue(shard("other", "b", 1, 1, 1), vec![slot("db")], 1);
            let running = [running("a", 8, 8.0, AGE_LIMIT_MS)];

            // One thread is free beside what is held for a purpose.
            let pass = sched.plan(
                &snapshot(29 - held_threads),
                AGE_LIMIT_MS + 1_000,
                &controls,
                &running,
                &all_free,
            );

            assert_eq!(started(&pass), ["other"], "{name}");
            assert_eq!(reasons(&pass)[0].2, reason, "{name}");
        }
    }

    #[test]
    fn a_hold_neither_earns_nor_loses_a_turn() {
        let (mut sched, mut controls) = scheduler("");
        sched.enqueue(shard("wide", "a", 1, 2, 2), vec![], 0);
        assert_eq!(
            started(&plan(&mut sched, 29, 0, &controls)),
            Vec::<&str>::new()
        );

        controls.holds.starts = Some(airspace_model::StartsHold { until: None });
        plan(&mut sched, 29, 200_000, &controls);
        plan(&mut sched, 29, 5_000_000, &controls);
        controls.holds.starts = None;
        let released_ms = 9_000_000;
        sched.enqueue(shard("b1", "b", 1, 1, 1), vec![], released_ms);

        // 200 s of the limit had passed when the hold began, so 400 s are left.
        let released = plan(&mut sched, 29, released_ms, &controls);
        let last = plan(&mut sched, 29, released_ms + 400_000, &controls);
        let past = plan(&mut sched, 29, released_ms + 400_001, &controls);

        assert_eq!(started(&released), ["b1"]);
        assert_eq!(started(&last), ["b1"]);
        assert_eq!(started(&past), Vec::<&str>::new());
    }

    #[test]
    fn a_job_set_aside_keeps_its_requests_turn_and_clock() {
        let (mut sched, controls) = scheduler("");
        sched.enqueue(shard("a1", "a", 1, 1, 1), vec![], 0);
        sched.enqueue(shard("a2", "a", 2, 1, 1), vec![], 0);
        let first = plan(&mut sched, 0, AGE_LIMIT_MS + 1, &controls);
        assert_eq!(started(&first), ["a1", "a2"]);
        assert!(sched.past_age_limit(&JobId("a1".into())));

        sched.set_aside(&JobId("a1".into()));
        let without = plan(&mut sched, 0, AGE_LIMIT_MS + 1, &controls);
        assert_eq!(started(&without), ["a2"]);
        assert!(!sched.past_age_limit(&JobId("a2".into())));

        sched.restore_set_aside();
        plan(&mut sched, 0, AGE_LIMIT_MS + 2, &controls);
        assert!(sched.past_age_limit(&JobId("a1".into())));
    }

    #[test]
    fn a_start_that_never_ran_gives_the_wait_back() {
        for (undone, expected) in [("a1", true), ("another", false)] {
            let (mut sched, controls) = scheduler("");
            sched.enqueue(shard("a1", "a", 1, 1, 1), vec![], 0);
            sched.enqueue(shard("a2", "a", 2, 1, 1), vec![], 0);
            sched.on_started(&JobId("a1".into()), 1, AGE_LIMIT_MS);

            sched.undo_start(&RequestId("a".into()), &JobId(undone.into()));
            plan(&mut sched, 0, AGE_LIMIT_MS + 1, &controls);

            let past = sched.past_age_limit(&JobId("a2".into()));
            assert_eq!(past, expected, "{undone}");
        }
    }

    #[test]
    fn a_restarted_scheduler_measures_from_the_last_start_it_is_told() {
        let (mut sched, controls) = scheduler("");
        sched.enqueue(shard("a2", "a", 2, 1, 1), vec![], 0);
        sched.restore_start(&RequestId("a".into()), &JobId("a1".into()), 5_000);
        let waiting = JobId("a2".into());

        plan(&mut sched, 0, 5_000 + AGE_LIMIT_MS, &controls);
        assert!(!sched.past_age_limit(&waiting));
        plan(&mut sched, 0, 5_001 + AGE_LIMIT_MS, &controls);
        assert!(sched.past_age_limit(&waiting));
    }

    #[derive(Clone, Debug)]
    struct Planned {
        width: u32,
        lasts_s: u64,
        uses_db: bool,
        arrives_s: u64,
    }

    #[derive(Clone, Debug)]
    struct Mix {
        enforced: bool,
        spare_jobs: usize,
        /// Requests with a fixed list of jobs; the first has a thread limit that much over its
        /// widest job.
        finite: Vec<Vec<Planned>>,
        limit_over: u32,
        /// Requests that always have more jobs of one width waiting.
        endless: Vec<u32>,
        newcomer_s: u64,
    }

    const LONGEST_S: u64 = 3;
    const RANDOM_LIMIT_S: u64 = 30;

    fn mixes() -> impl Strategy<Value = Mix> {
        let job = (1_u32..=30, 1..=LONGEST_S, any::<bool>(), 0_u64..=90).prop_map(
            |(width, lasts_s, uses_db, arrives_s)| Planned {
                width,
                lasts_s,
                uses_db,
                arrives_s,
            },
        );
        (
            any::<bool>(),
            0_usize..=30,
            proptest::collection::vec(proptest::collection::vec(job, 1..=5), 1..=4),
            0_u32..=3,
            proptest::collection::vec(1_u32..=4, 1..=3),
            0_u64..=90,
        )
            .prop_map(
                |(enforced, spare_jobs, finite, limit_over, endless, newcomer_s)| Mix {
                    enforced,
                    spare_jobs,
                    finite,
                    limit_over,
                    endless,
                    newcomer_s,
                },
            )
    }

    fn check_limits(machine: &Machine, mix: &Mix, max_jobs: usize, gate_limit: u32) {
        assert!(machine.live.len() <= max_jobs);
        let gate = machine
            .live
            .iter()
            .filter(|live| live.request == "finite-0");
        assert!(gate.map(|live| live.threads).sum::<u32>() <= gate_limit);
        let db = |live: &&Live| live.job.as_str().ends_with("-db");
        assert!(machine.live.iter().filter(db).count() <= 1);
        if !mix.enforced {
            assert!(machine.threads() <= 30);
        }
    }

    fn run_mix(mix: &Mix) {
        let requests = mix.finite.len() + mix.endless.len() + 1;
        let max_jobs = requests + 1 + mix.spare_jobs;
        let mut machine = Machine::new(
            &format!(
                "[cpu]\nmax_jobs = {max_jobs}\n[queue]\nbackfill_age_limit = \"{RANDOM_LIMIT_S}s\"\n"
            ),
            mix.enforced,
        );
        let widest = mix.finite[0].iter().map(|job| job.width).max().unwrap();
        let gate_limit = widest + mix.limit_over;
        machine
            .controls
            .gate_limits
            .insert(RequestId("finite-0".into()), gate_limit);

        // A request's clock may pause while its own jobs fill its limit, for one job's length. Once
        // past the limit, each request that has waited longer starts once and is then behind it,
        // and whatever a first job holds for is free once the running jobs end.
        let one_start_s = LONGEST_S + RANDOM_LIMIT_S + 1 + requests as u64 * LONGEST_S;
        let mut due = BTreeMap::new();
        for (request, jobs) in mix.finite.iter().enumerate() {
            for (index, job) in jobs.iter().enumerate() {
                let db = if job.uses_db { "-db" } else { "" };
                let id = format!("finite-{request}-{index}{db}");
                // Each start of the request is one of these jobs, so the last start is this late.
                let bound_s = job.arrives_s + jobs.len() as u64 * one_start_s;
                due.insert(id, (request, index, bound_s));
            }
        }
        let mut arrived = 0;
        let mut newcomer_started = None;
        let last_s = due.values().map(|&(.., bound_s)| bound_s).max().unwrap();
        for now_s in 0..=last_s.max(mix.newcomer_s + one_start_s) {
            let now_ms = now_s * 1_000;
            for (id, &(request, index, _)) in &due {
                let job = &mix.finite[request][index];
                if job.arrives_s == now_s {
                    let shard_index = u32::try_from(index).unwrap();
                    let request = format!("finite-{request}");
                    let spec = shard(id, &request, shard_index, job.width, job.width);
                    let uses = if job.uses_db {
                        vec![slot("db")]
                    } else {
                        vec![]
                    };
                    machine.queue(spec, uses, job.lasts_s * 1_000, now_ms);
                }
            }
            for (request, &width) in mix.endless.iter().enumerate() {
                let request = format!("endless-{request}");
                let waiting = |machine: &Machine| {
                    let queued = machine.sched.queued();
                    queued
                        .filter(|spec| spec.request.as_str() == request)
                        .count()
                };
                while waiting(&machine) < 30 {
                    arrived += 1;
                    let spec = shard(&format!("{request}-{arrived}"), &request, 1, width, width);
                    machine.queue(spec, vec![], LONGEST_S * 1_000, now_ms);
                }
            }
            if now_s == mix.newcomer_s {
                machine.queue(shard("newcomer", "new", 1, 1, 1), vec![], 1_000, now_ms);
            }
            machine.finish(now_ms);
            for (id, _) in machine.start(now_ms) {
                if let Some((.., bound_s)) = due.remove(&id) {
                    assert!(
                        now_s <= bound_s,
                        "{id} started at {now_s} s, due {bound_s} s"
                    );
                } else if id == "newcomer" {
                    newcomer_started = Some(now_s);
                }
            }
            check_limits(&machine, mix, max_jobs, gate_limit);
        }
        assert!(due.is_empty(), "never started: {:?}", due.keys());
        let waited_s = newcomer_started.expect("the newcomer started") - mix.newcomer_s;
        assert!(
            waited_s <= RANDOM_LIMIT_S,
            "the newcomer waited {waited_s} s"
        );
    }

    #[test]
    fn every_job_starts_within_its_bound_and_no_limit_is_exceeded() {
        let config = ProptestConfig {
            cases: 100,
            failure_persistence: None,
            ..ProptestConfig::default()
        };
        let seeded = TestRng::deterministic_rng(RngAlgorithm::ChaCha);
        TestRunner::new_with_rng(config, seeded)
            .run(&mixes(), |mix| {
                run_mix(&mix);
                Ok(())
            })
            .unwrap();
    }
}
