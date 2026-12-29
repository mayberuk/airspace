use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use airspace_model::{
    HostFacts, HostSnapshot, JobId, JobKind, JobSpec, MachineConfig, PressureSample, RequestId,
    ThreadRange, WaitReason,
};
use airspace_sched::{
    Controls, Lag, Need, NeedKind, ResourceKind, ResourceUse, SchedPlan, Scheduler, Wait,
};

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
    sched.plan(
        &snapshot(busy),
        now_ms,
        controls,
        &[],
        Lag::default(),
        &all_free,
    )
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
fn round_robin_interleaves_two_gates_by_shard() {
    let (mut sched, controls) = scheduler("");
    for index in 1..=3 {
        sched.enqueue(shard(&format!("a{index}"), "ga", index, 1, 1), vec![], 0);
    }
    for index in 1..=3 {
        sched.enqueue(shard(&format!("b{index}"), "gb", index, 1, 1), vec![], 5);
    }

    let plan = plan(&mut sched, 0, 10, &controls);

    assert_eq!(started(&plan), ["a1", "b1", "a2", "b2", "a3", "b3"]);
}

#[test]
fn round_robin_positions_show_in_the_waits_when_nothing_fits() {
    let (mut sched, controls) = scheduler("");
    sched.enqueue(shard("a1", "ga", 1, 4, 4), vec![], 0);
    sched.enqueue(shard("a2", "ga", 2, 4, 4), vec![], 0);
    sched.enqueue(shard("b1", "gb", 1, 4, 4), vec![], 5);

    let plan = plan(&mut sched, 32, 10, &controls);

    assert_eq!(
        reasons(&plan),
        [
            ("a1", 1, "cpu".into()),
            ("b1", 2, "cpu".into()),
            ("a2", 3, "cpu".into()),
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
