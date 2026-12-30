use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use airspace_model::{
    CpuList, HostFacts, HostSnapshot, JobId, JobKind, JobSpec, MachineConfig, PressureSample,
    RequestId, StartsHold, ThreadRange, ThreadsHold,
};
use airspace_sched::{Controls, Growing, Lag, RunningJob, SchedPlan, Scheduler};

fn host() -> HostFacts {
    HostFacts {
        name: "test".into(),
        threads: 32,
        mem_total: 60 << 30,
        l3_cpu0: CpuList::default(),
    }
}

fn scheduler() -> (Scheduler, Controls) {
    let toml = "[cpu]\nheadroom_threads = 0\n";
    let config =
        MachineConfig::resolve_with_state_dir(Some(toml), &host(), Path::new("/state")).unwrap();
    let mut controls = Controls::new(&config);
    controls.profile.cpu = 32.0;
    controls.profile.keep_free_cpu = 0;
    controls.profile.keep_cpus = CpuList::default();
    (Scheduler::new(config, host()), controls)
}

fn snapshot(busy: u32) -> HostSnapshot {
    HostSnapshot {
        sampled_at: "2026-12-11T12:00:00Z".parse().unwrap(),
        cpu_busy: (0..32).map(|cpu| (cpu, f64::from(cpu < busy))).collect(),
        mem_total: 60 << 30,
        mem_available: 40 << 30,
        psi_memory: PressureSample::default(),
        psi_cpu: PressureSample::default(),
    }
}

fn job(id: &str, min: u32, max: u32, shard: u32) -> JobSpec {
    JobSpec {
        id: JobId(id.into()),
        request: RequestId(format!("g-{id}")),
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

fn running(id: &str, threads: u32, used: f64, age_ms: u64) -> RunningJob {
    RunningJob {
        job: JobId(id.into()),
        request: RequestId(format!("g-{id}")),
        threads,
        used: Some(used),
        age_ms,
    }
}

fn plan(
    sched: &mut Scheduler,
    busy: u32,
    controls: &Controls,
    running: &[RunningJob],
    growing: &[Growing],
) -> SchedPlan {
    sched.plan_growing(
        &snapshot(busy),
        0,
        controls,
        running,
        Lag::default(),
        &|_| true,
        growing,
    )
}

fn granted(plan: &SchedPlan) -> Vec<(&str, u32)> {
    plan.candidates
        .iter()
        .map(|candidate| (candidate.job.as_str(), candidate.threads))
        .collect()
}

fn grown(plan: &SchedPlan) -> Vec<(&str, u32)> {
    plan.growth
        .iter()
        .map(|(job, threads)| (job.as_str(), *threads))
        .collect()
}

fn queue(sched: &mut Scheduler, spec: JobSpec, growable: bool) {
    let id = spec.id.clone();
    sched.enqueue(spec, Vec::new(), 0);
    sched.set_growable(&id, growable);
}

#[test]
fn only_steps_with_proof_start_narrow() {
    for growable in [false, true] {
        let (mut sched, controls) = scheduler();
        for id in ["a", "b", "c", "d"] {
            queue(&mut sched, job(id, 1, 32, 1), growable);
        }
        let plan = plan(&mut sched, 0, &controls, &[], &[]);
        if growable {
            assert_eq!(granted(&plan), [("a", 8), ("b", 8), ("c", 8), ("d", 8)]);
            assert_eq!(sched.most(&JobId("a".into())), Some(32));
        } else {
            assert_eq!(granted(&plan), [("a", 32)]);
        }
    }
}

#[test]
fn a_job_without_proof_keeps_its_width_beside_narrow_ones() {
    let (mut sched, controls) = scheduler();
    queue(&mut sched, job("a", 1, 16, 1), false);
    queue(&mut sched, job("b", 1, 32, 1), true);
    queue(&mut sched, job("c", 1, 32, 1), true);
    let plan = plan(&mut sched, 0, &controls, &[], &[]);
    // 80 threads wanted of 32: a growable part is 32 * 32 / 80, rounded up. The third job gets the
    // 3 threads left and the 5 the loading second one lends.
    assert_eq!(granted(&plan), [("a", 16), ("b", 13), ("c", 8)]);
}

#[test]
fn the_longest_part_starts_with_five_and_no_minimum_is_cut() {
    let (mut sched, controls) = scheduler();
    queue(&mut sched, job("long", 1, 32, 1), true);
    queue(&mut sched, job("short", 1, 32, 2), true);
    queue(&mut sched, job("wide", 7, 32, 2), true);
    for other in 0..13 {
        queue(&mut sched, job(&format!("o{other}"), 1, 32, 2), true);
    }
    let plan = plan(&mut sched, 0, &controls, &[], &[]);
    // 16 requests want 32 each, so the even part is 2 threads.
    assert_eq!(
        &granted(&plan)[..3],
        [("long", 5), ("short", 2), ("wide", 7)]
    );
}

#[test]
fn loading_jobs_lend_at_most_five_threads_for_280_ms() {
    let (mut sched, controls) = scheduler();
    let jobs = |age| [running("a", 8, 0.0, age), running("b", 8, 0.0, age)];
    let free = |sched: &Scheduler, age| {
        sched
            .available(&snapshot(0), &controls, &jobs(age), Lag::default())
            .threads
    };
    assert!((free(&sched, 0) - 16.0).abs() < 1e-6, "without proof");
    sched.set_growable(&JobId("a".into()), true);
    sched.set_growable(&JobId("b".into()), true);
    assert!((free(&sched, 279) - 21.0).abs() < 1e-6);
    assert!((free(&sched, 280) - 16.0).abs() < 1e-6);
}

fn growing(id: &str, threads: u32, most: u32, overdue_ms: Option<u64>, left_ms: u64) -> Growing {
    Growing {
        spec: job(id, 1, most, 1),
        threads,
        most,
        overdue_ms,
        left_ms,
    }
}

#[test]
fn an_overdue_part_grows_before_a_waiting_job_and_others_after_it() {
    for overdue in [Some(1), None] {
        let (mut sched, controls) = scheduler();
        queue(&mut sched, job("waits", 20, 20, 1), false);
        let old = [running("a", 8, 8.0, 60_000)];
        let plan = plan(
            &mut sched,
            8,
            &controls,
            &old,
            &[growing("a", 8, 32, overdue, 1)],
        );
        if overdue.is_some() {
            assert_eq!(grown(&plan), [("a", 32)]);
            assert_eq!(granted(&plan), []);
        } else {
            assert_eq!(granted(&plan), [("waits", 20)]);
            assert_eq!(grown(&plan), [("a", 12)]);
        }
    }
}

#[test]
fn a_part_on_time_does_not_grow_while_a_job_waits_for_a_processor() {
    let (mut sched, controls) = scheduler();
    queue(&mut sched, job("waits", 30, 30, 1), false);
    let old = [running("a", 8, 8.0, 60_000)];
    let plan = plan(
        &mut sched,
        8,
        &controls,
        &old,
        &[growing("a", 8, 32, None, 1)],
    );
    assert_eq!((granted(&plan), grown(&plan)), (vec![], vec![]));
}

#[test]
fn free_threads_go_to_the_most_planned_work_left_first() {
    let (mut sched, controls) = scheduler();
    let old = [
        running("little", 14, 14.0, 60_000),
        running("much", 14, 14.0, 60_000),
    ];
    let plan = plan(
        &mut sched,
        28,
        &controls,
        &old,
        &[
            growing("little", 14, 32, None, 10),
            growing("much", 14, 32, None, 99),
        ],
    );
    assert_eq!(grown(&plan), [("much", 18)]);
}

#[test]
fn growth_stays_within_every_limit_and_hold() {
    let check =
        |name: &str, most: u32, change: &dyn Fn(&mut Controls), expected: &[(&str, u32)]| {
            let (mut sched, mut controls) = scheduler();
            change(&mut controls);
            let old = [running("a", 4, 4.0, 60_000)];
            let plan = plan(
                &mut sched,
                4,
                &controls,
                &old,
                &[growing("a", 4, most, Some(1), 1)],
            );
            assert_eq!(grown(&plan), expected, "{name}");
        };
    check("today's number", 10, &|_| {}, &[("a", 10)]);
    check(
        "gate limit",
        32,
        &|controls| {
            controls.gate_limits.insert(RequestId("g-a".into()), 6);
        },
        &[("a", 6)],
    );
    check(
        "own thread cap",
        32,
        &|controls| {
            controls
                .own_limits
                .threads_left
                .insert(RequestId("g-a".into()), 3);
        },
        &[("a", 7)],
    );
    check(
        "starts held",
        32,
        &|controls| {
            controls.holds.starts = Some(StartsHold { until: None });
        },
        &[],
    );
    check(
        "threads held for a purpose",
        32,
        &|controls| {
            controls.holds.threads.insert(
                "video".into(),
                ThreadsHold {
                    threads: 20,
                    until: "2026-12-11T16:00:00Z".parse().unwrap(),
                },
            );
        },
        &[("a", 12)],
    );
    check(
        "kept processors",
        32,
        &|controls| controls.profile.keep_cpus = CpuList::parse("16-31").unwrap(),
        &[("a", 16)],
    );
    check(
        "profile",
        32,
        &|controls| controls.profile.cpu = 8.0,
        &[("a", 8)],
    );
}

#[test]
fn added_threads_count_against_what_starts_next() {
    let (mut sched, controls) = scheduler();
    queue(&mut sched, job("next", 1, 32, 1), false);
    let old = [running("a", 8, 8.0, 60_000)];
    let plan_one = plan(
        &mut sched,
        8,
        &controls,
        &old,
        &[growing("a", 8, 20, Some(1), 1)],
    );
    assert_eq!(grown(&plan_one), [("a", 20)]);
    assert_eq!(granted(&plan_one), [("next", 12)]);
    sched.set_fresh(12.0);
    let plan_two = plan(&mut sched, 8, &controls, &old, &[]);
    assert_eq!(granted(&plan_two), [("next", 12)]);
}
