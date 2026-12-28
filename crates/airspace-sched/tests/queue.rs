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
    fn finite_mixed_work_starts_within_the_age_limit_as_jobs_end(
        widths in proptest::collection::vec(1_u32..30, 1..8),
    ) {
        let (mut sched, controls) = scheduler("");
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
        for (i, width) in widths.into_iter().enumerate() {
            let id = format!("finite-{i}");
            sched.enqueue(shard(&id, "gate", 1, width, width), vec![], 0);
            pending.insert(JobId(id));
        }

        let mut arrivals = 0;
        for now_ms in (AGE_LIMIT_MS + 1_000..=2 * AGE_LIMIT_MS).step_by(1_000) {
            if let Some((job, _)) = running_jobs.pop_front() {
                sched.on_finished(&job);
            }
            while sched.queued().filter(|spec| spec.id.0.starts_with("new-")).count() < 2 {
                arrivals += 1;
                sched.enqueue(shard(&format!("new-{arrivals}"), "gate", 1, 1, 1), vec![], now_ms);
            }
            // Another request keeps one thread for good, so the gate stays above its share.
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

    #[test]
    fn an_aged_gate_yields_to_the_new_gate() {
        for width in [1, 2] {
            for (busy, enforced) in [(30, true), (30 - width, false)] {
                let (mut sched, mut controls) = scheduler("");
                controls.set_enforced(enforced);
                for index in 1..=200 {
                    sched.enqueue(
                        shard(&format!("old-{index}"), "old", index, width, width),
                        vec![],
                        0,
                    );
                }
                let initial = plan(&mut sched, 0, 0, &controls);
                assert_eq!(initial.candidates.len(), (30 / width) as usize);
                let mut running_jobs = Vec::new();
                for candidate in initial.candidates {
                    sched.on_started(&candidate.job, candidate.threads, 0);
                    running_jobs.push(RunningJob {
                        job: candidate.job,
                        ..running("old", width, f64::from(width), AGE_LIMIT_MS + 1)
                    });
                }
                if busy < 30 {
                    sched.on_finished(&running_jobs.pop().unwrap().job);
                }
                for index in 1..=20 {
                    sched.enqueue(
                        shard(&format!("new-{index}"), "new", index, width, width),
                        vec![],
                        AGE_LIMIT_MS,
                    );
                }

                let pass = sched.plan(
                    &snapshot(busy),
                    AGE_LIMIT_MS + 1,
                    &controls,
                    &running_jobs,
                    &all_free,
                );

                let context = format!("width {width}, busy {busy}");
                if width == 1 {
                    assert_eq!(started(&pass), ["new-1"], "{context}");
                } else if busy < 30 {
                    // A job needing more than one thread has first claim once it has aged.
                    assert_eq!(started(&pass), ["old-16"], "{context}");
                } else {
                    assert!(pass.candidates.is_empty(), "{context}");
                    let new = pass.waits.iter().find(|wait| wait.job.as_str() == "new-1");
                    assert_eq!(
                        new.map(|wait| &wait.reason),
                        Some(&WaitReason::AgeLimit),
                        "{context}"
                    );
                }
            }
        }
    }

    #[test]
    fn aged_one_thread_port_batches_above_share_yield_the_next_freed_thread() {
        let first_started_after_finish = [true, false].map(|enforced| {
            let (mut sched, mut controls) = scheduler("[ports]\nrange = \"20000-20039\"\n");
            controls.set_enforced(enforced);
            for index in 1..=200 {
                sched.enqueue(
                    shard(&format!("old-{index}"), "old", index, 1, 1),
                    vec![ResourceUse {
                        name: "ports".into(),
                        kind: ResourceKind::Ports(1),
                        exact_base: None,
                    }],
                    0,
                );
            }
            let initial = plan(&mut sched, 0, 0, &controls);
            assert_eq!(initial.candidates.len(), 30);
            let mut running_jobs: Vec<_> = initial
                .candidates
                .into_iter()
                .map(|candidate| {
                    sched.on_started(&candidate.job, candidate.threads, 0);
                    RunningJob {
                        job: candidate.job,
                        ..running("old", 1, 1.0, AGE_LIMIT_MS + 1)
                    }
                })
                .collect();
            sched.on_finished(&running_jobs.pop().unwrap().job);
            for index in 1..=20 {
                sched.enqueue(
                    shard(&format!("new-{index}"), "new", index, 1, 1),
                    vec![],
                    AGE_LIMIT_MS,
                );
            }

            let pass = sched.plan(
                &snapshot(29),
                AGE_LIMIT_MS + 1,
                &controls,
                &running_jobs,
                &all_free,
            );

            pass.candidates.into_iter().next().unwrap().job
        });

        assert_eq!(
            first_started_after_finish.each_ref().map(JobId::as_str),
            ["new-1"; 2]
        );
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
                sched.on_started(&candidate.job, candidate.threads, 0);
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
