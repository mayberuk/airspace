use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use airspace_model::{
    HostFacts, HostSnapshot, JobId, JobKind, JobSpec, MachineConfig, PressureLine, PressureSample,
    RequestId, StartsHold, ThreadRange, ThreadsHold, WaitReason,
};
use airspace_sched::{
    Controls, Lag, Need, NeedKind, RunningJob, SchedPlan, Scheduler, Wait, available_threads,
    unseen,
};
use proptest::prelude::*;

fn all_free(_: u16) -> bool {
    true
}

fn host(threads: u32) -> HostFacts {
    HostFacts {
        name: "test".into(),
        threads,
        mem_total: 60 << 30,
        l3_cpu0: airspace_model::CpuList::default(),
    }
}

fn config(host: &HostFacts, toml: &str) -> MachineConfig {
    MachineConfig::resolve_with_state_dir(Some(toml), host, Path::new("/state")).unwrap()
}

fn snapshot(busy: &[f64]) -> HostSnapshot {
    HostSnapshot {
        sampled_at: "2026-12-11T12:00:00Z".parse().unwrap(),
        cpu_busy: (0..).zip(busy.iter().copied()).collect(),
        mem_total: 60 << 30,
        mem_available: 40 << 30,
        psi_memory: PressureSample::default(),
        psi_cpu: PressureSample::default(),
    }
}

/// Fills CPUs in order: `total` 2.5 on four CPUs is busy 1, 1, 0.5, 0.
fn spread(threads: u32, total: f64) -> Vec<f64> {
    (0..threads)
        .map(|cpu| (total - f64::from(cpu)).clamp(0.0, 1.0))
        .collect()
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

fn scheduler(threads: u32, toml: &str) -> (Scheduler, Controls) {
    let host = host(threads);
    let config = config(&host, toml);
    let controls = Controls::new(&config);
    (Scheduler::new(config, host), controls)
}

fn plan_at(
    sched: &mut Scheduler,
    busy: &[f64],
    now_ms: u64,
    controls: &Controls,
    running: &[RunningJob],
) -> SchedPlan {
    sched.plan(
        &snapshot(busy),
        now_ms,
        controls,
        running,
        Lag::default(),
        &all_free,
    )
}

fn running(id: &str, threads: u32, used: Option<f64>, age_ms: u64) -> RunningJob {
    RunningJob {
        job: JobId(id.into()),
        request: RequestId(format!("g-{id}")),
        threads,
        used,
        age_ms,
    }
}

fn granted(plan: &SchedPlan) -> Vec<(&str, u32)> {
    plan.candidates
        .iter()
        .map(|candidate| (candidate.job.as_str(), candidate.threads))
        .collect()
}

fn threads_need(need: u64, free: u64, total: u64) -> Need {
    Need {
        kind: NeedKind::Threads,
        name: None,
        need,
        free,
        total,
        holder: None,
    }
}

#[test]
fn admits_a_shard_at_its_maximum_when_idle_covers_it() {
    let (mut sched, controls) = scheduler(32, "");
    sched.enqueue(job("j1", "g1", 4, 8), vec![], 0);

    let plan = plan_at(&mut sched, &spread(32, 2.5), 0, &controls, &[]);

    assert_eq!(granted(&plan), [("j1", 8)]);
    assert_eq!(plan.waits, Vec::<airspace_sched::Wait>::new());
    assert_eq!(plan.candidates[0].affinity, None);
}

#[test]
fn grants_the_whole_idle_threads_when_idle_sits_between_minimum_and_maximum() {
    let (mut sched, controls) = scheduler(32, "");
    sched.enqueue(job("j1", "g1", 2, 8), vec![], 0);

    let plan = plan_at(&mut sched, &spread(32, 25.5), 0, &controls, &[]);

    assert_eq!(granted(&plan), [("j1", 4)]);
}

#[test]
fn admits_when_idle_after_headroom_equals_the_minimum() {
    let (mut sched, controls) = scheduler(32, "");
    sched.enqueue(job("j1", "g1", 4, 8), vec![], 0);

    let plan = plan_at(&mut sched, &spread(32, 26.0), 0, &controls, &[]);

    assert_eq!(granted(&plan), [("j1", 4)]);
}

#[test]
fn waits_with_cpu_when_idle_is_half_a_thread_short_of_the_minimum() {
    let (mut sched, controls) = scheduler(32, "");
    sched.enqueue(job("j1", "g1", 4, 8), vec![], 0);

    let plan = plan_at(&mut sched, &spread(32, 26.5), 0, &controls, &[]);

    assert_eq!(plan.candidates, Vec::<airspace_sched::Candidate>::new());
    assert_eq!(
        plan.waits,
        [Wait {
            job: JobId("j1".into()),
            reason: WaitReason::Cpu,
            position: 1,
            need: threads_need(4, 3, 32),
            never_fits: false,
            detail: None,
        }]
    );
}

#[test]
fn waits_with_cpu_and_its_minimum_when_thirty_threads_are_busy() {
    let (mut sched, controls) = scheduler(32, "");
    sched.enqueue(job("j1", "g1", 4, 8), vec![], 0);

    let plan = plan_at(&mut sched, &spread(32, 30.0), 0, &controls, &[]);

    assert_eq!(plan.candidates, Vec::<airspace_sched::Candidate>::new());
    assert_eq!(
        plan.waits,
        [Wait {
            job: JobId("j1".into()),
            reason: WaitReason::Cpu,
            position: 1,
            need: threads_need(4, 0, 32),
            never_fits: false,
            detail: None,
        }]
    );
}

#[test]
fn threads_granted_earlier_in_a_plan_leave_later_entries_waiting_at_their_position() {
    let (mut sched, controls) = scheduler(32, "");
    for (index, id) in ["j1", "j2", "j3", "j4"].into_iter().enumerate() {
        sched.enqueue(job(id, id, 4, 8), vec![], u64::try_from(index).unwrap());
    }

    let plan = plan_at(&mut sched, &spread(32, 2.5), 0, &controls, &[]);

    assert_eq!(granted(&plan), [("j1", 8), ("j2", 8), ("j3", 8)]);
    assert_eq!(plan.waits.len(), 1);
    assert_eq!(plan.waits[0].job.as_str(), "j4");
    assert_eq!(plan.waits[0].reason, WaitReason::Cpu);
    assert_eq!(plan.waits[0].position, 4);
    assert_eq!(plan.waits[0].need, threads_need(4, 3, 32));
}

#[test]
fn headroom_threads_stay_out_of_reach() {
    let (mut sched, controls) = scheduler(32, "");
    sched.enqueue(job("j1", "g1", 31, 31), vec![], 0);
    let plan = plan_at(&mut sched, &spread(32, 0.0), 0, &controls, &[]);
    assert_eq!(plan.waits[0].reason, WaitReason::Cpu);

    let (mut sched, controls) = scheduler(32, "[cpu]\nheadroom_threads = 0\n");
    sched.enqueue(job("j1", "g1", 31, 31), vec![], 0);
    let plan = plan_at(&mut sched, &spread(32, 0.0), 0, &controls, &[]);
    assert_eq!(granted(&plan), [("j1", 31)]);
}

#[test]
fn a_cpu_reported_over_fully_busy_counts_as_no_idle_rather_than_negative() {
    let (mut sched, controls) = scheduler(2, "[cpu]\nheadroom_threads = 0\n");
    sched.enqueue(job("j1", "g1", 1, 1), vec![], 0);

    let plan = plan_at(&mut sched, &[1.5, 0.0], 0, &controls, &[]);

    assert_eq!(granted(&plan), [("j1", 1)]);
}

#[test]
fn a_job_is_charged_for_the_use_it_has_not_shown_until_its_charge_fades() {
    for (threads, used, age_ms, start_charge_ms, charge) in [
        (1, Some(0.4), 0, 4_000, 0.6),
        (1, Some(0.4), 3_999, 4_000, 0.6),
        (1, Some(0.4), 4_000, 4_000, 0.6),
        (1, Some(0.4), 5_000, 4_000, 0.3),
        (4, Some(0.0), 4_500, 4_000, 3.0),
        (1, Some(0.4), 6_000, 4_000, 0.0),
        (1, Some(0.4), 3_600_000, 4_000, 0.0),
        (2, Some(3.0), 0, 4_000, 0.0),
        (4, None, 0, 4_000, 4.0),
        (4, None, 2_000, 4_000, 4.0),
        (4, None, 2_001, 4_000, 0.0),
        (1, Some(0.4), 10_000, 10_000, 0.6),
        (1, Some(0.4), 12_500, 10_000, 0.3),
        (1, Some(0.4), 15_000, 10_000, 0.0),
        (1, Some(0.4), 0, 0, 0.6),
        (1, Some(0.4), 1, 0, 0.0),
    ] {
        let job = running("j1", threads, used, age_ms);
        let charged = unseen(&job, start_charge_ms);
        assert!(
            (charged - charge).abs() < 1e-9,
            "{job:?} with {start_charge_ms} ms is charged {charged}, not {charge}"
        );
    }
}

#[test]
fn fractional_use_counts_against_a_fractional_limit() {
    for (used, room) in [(0.5, 7), (0.51, 6)] {
        let (mut sched, controls) = scheduler(32, "[profiles.desk]\ncpu = 7.5\n");
        sched.enqueue(job("next", "g2", 1, 32), vec![], 0);
        let active = running("first", 1, Some(used), 6001);
        let p = plan_at(&mut sched, &spread(32, used), 0, &controls, &[active]);
        assert_eq!(granted(&p), [("next", room)]);
    }
}

#[test]
fn a_young_job_leaves_room_only_beyond_its_whole_grant() {
    // 32 CPUs - 2 headroom - 0.5 in use by j1, less what it has not shown of its 8 threads.
    for (age_ms, room) in [(4_000, 22), (5_000, 25), (6_000, 29)] {
        let (mut sched, controls) = scheduler(32, "[profiles.desk]\nmax_threads = 32\n");
        sched.enqueue(job("j2", "g2", 4, 32), vec![], 0);
        let j1 = running("j1", 8, Some(0.5), age_ms);

        let plan = plan_at(&mut sched, &spread(32, 0.5), 0, &controls, &[j1]);

        assert_eq!(granted(&plan), [("j2", room)], "at {age_ms} ms");
    }
}

#[test]
fn a_finished_job_stops_being_charged() {
    let (mut sched, controls) = scheduler(32, "");
    sched.enqueue(job("j2", "g2", 4, 30), vec![], 0);
    sched.on_started(&JobId("j1".into()), 8, 0);
    sched.on_finished(&JobId("j1".into()));

    let plan = plan_at(&mut sched, &spread(32, 2.5), 1, &controls, &[]);

    assert_eq!(granted(&plan), [("j2", 27)]);
}

#[test]
fn available_threads_reports_free_threads_without_start_charges() {
    let host = host(32);
    let config = config(&host, "[profiles.desk]\nkeep_cpus = \"0-3\"\n");
    let mut controls = Controls::new(&config);
    controls.holds.threads.insert(
        "build".into(),
        ThreadsHold {
            threads: 5,
            until: "2026-12-11T15:40:00Z".parse().unwrap(),
        },
    );

    let jobs = [
        running("young", 6, Some(1.5), 1_000),
        running("old", 8, Some(1.0), 60_000),
        running("unread", 2, None, 500),
        running("never read", 3, None, 9_000),
    ];

    let available = available_threads(
        &snapshot(&spread(32, 2.5)),
        &config.cpu,
        &controls,
        &jobs,
        Lag::default(),
    );

    // 32 CPUs, 4 kept, 2.5 busy on CPUs 0-2 (all kept): 28 idle - 2 headroom - 5 held. The jobs
    // use 1.5 + 1, and 5 for the two that cannot be read, of the 30 threads the profile allows.
    assert_eq!(available.free_threads, 21);
    assert_eq!(available.kept_threads, 4);
    assert_eq!(available.held_threads, 5);
    // 4.5 of "young" and all 2 of "unread" are charged.
    for (name, figure, expected) in [
        ("used", available.jobs_used, 2.5),
        ("unseen", available.jobs_unseen, 6.5),
        ("threads", available.threads, 14.5),
        ("without_profile", available.without_profile, 16.0),
        ("without_held", available.without_held, 18.0),
        ("unrestricted", available.unrestricted, 21.0),
    ] {
        assert!((figure - expected).abs() < 1e-9, "{name}: {figure}");
    }
}

#[test]
fn ended_jobs_give_back_at_most_what_running_jobs_leave_of_the_busy_time() {
    let host = host(32);
    let config = config(&host, "");
    let controls = Controls::new(&config);
    let jobs = [running("old", 8, Some(6.0), 60_000)];
    // 32 CPUs - 2 headroom - 20 busy, of which the running job uses 6.
    for (ended, back) in [(0.0, 0.0), (4.5, 4.5), (14.0, 14.0), (17.0, 14.0)] {
        let busy = snapshot(&spread(32, 20.0));
        let lag = Lag { ended };
        let available = available_threads(&busy, &config.cpu, &controls, &jobs, lag);

        assert!((available.jobs_ended - back).abs() < 1e-9, "{ended}");
        assert!((available.threads - (10.0 + back)).abs() < 1e-9, "{ended}");
        assert_eq!(available.free_threads, 10, "{ended}");
    }
}

#[test]
fn a_plan_charges_each_start_what_the_job_is_known_to_use_and_never_more_than_its_grant() {
    // 30 threads free, and each job is granted 4. The last one starts with at least 4 left.
    for (expected, started) in [(None, 7), (Some(1.5), 18), (Some(9.0), 7)] {
        let (mut sched, controls) = scheduler(32, "");
        for index in 0..40 {
            let id = format!("j{index}");
            sched.enqueue(job(&id, &id, 4, 4), vec![], 0);
            sched.set_expected_use(&JobId(id), expected);
        }

        let plan = plan_at(&mut sched, &spread(32, 0.0), 0, &controls, &[]);

        assert_eq!(plan.candidates.len(), started, "{expected:?}");
        assert!(plan.candidates.iter().all(|start| start.threads == 4));
    }
}

#[test]
fn the_thread_cap_counts_measured_use_and_the_charge_of_running_work() {
    for (used, age_ms, busy, room) in [
        (Some(5.5), 4_000, 5.5, 10),
        (Some(5.5), 6_000, 5.5, 24),
        (Some(20.0), 60_000, 0.0, 10),
        (None, 1_000, 0.0, 10),
        (None, 9_000, 0.0, 10),
    ] {
        let (mut sched, controls) = scheduler(32, "");
        sched.enqueue(job("j2", "g2", 4, 30), vec![], 0);
        let j1 = running("j1", 20, used, age_ms);

        let plan = plan_at(&mut sched, &spread(32, busy), 0, &controls, &[j1]);

        assert_eq!(
            granted(&plan),
            [("j2", room)],
            "{used:?} used at {age_ms} ms"
        );
    }
}

#[test]
fn nothing_starts_past_the_most_jobs_at_once() {
    let (mut sched, controls) = scheduler(32, "[cpu]\nmax_jobs = 5\n");
    for id in ["j1", "j2", "j3"] {
        sched.enqueue(job(id, id, 1, 1), vec![], 0);
    }
    let jobs = ["r1", "r2", "r3", "r4"].map(|id| running(id, 1, Some(0.0), 60_000));

    let plan = plan_at(&mut sched, &spread(32, 0.0), 0, &controls, &jobs);

    assert_eq!(granted(&plan), [("j1", 1)]);
    let waits: Vec<_> = plan
        .waits
        .iter()
        .map(|wait| (wait.job.as_str(), &wait.reason, wait.detail.as_deref()))
        .collect();
    let detail = Some("5 jobs is the most at once here");
    assert_eq!(
        waits,
        [
            ("j2", &WaitReason::Cpu, detail),
            ("j3", &WaitReason::Cpu, detail)
        ]
    );
}

#[test]
fn a_hold_is_named_before_the_most_jobs_at_once() {
    let (mut sched, mut controls) = scheduler(32, "[cpu]\nmax_jobs = 1\n");
    controls.holds.starts = Some(StartsHold { until: None });
    sched.enqueue(job("j1", "g1", 1, 1), vec![], 0);

    let plan = plan_at(
        &mut sched,
        &spread(32, 0.0),
        0,
        &controls,
        &[running("r1", 1, Some(0.0), 60_000)],
    );

    assert_eq!(plan.waits[0].reason, WaitReason::Hold);
    assert_eq!(plan.waits[0].detail, None);
}

#[test]
fn one_job_starts_per_sample_while_the_figures_cannot_be_trusted() {
    let unread = |age_ms| vec![running("r1", 1, None, age_ms)];
    let crowded = "processor pressure is 25.1%, over the 25% that counts as crowded, so jobs start \
                   one at a time";
    let stated = "processor pressure is 7.5%, over the 7% that counts as crowded, so jobs start one \
                  at a time";
    let unknown = "the processor use of job r1 cannot be read, so jobs start one at a time";
    for (toml, pressure, jobs, paced) in [
        ("", None, vec![], None),
        ("", Some(25.0), vec![], None),
        ("", Some(25.1), vec![], Some(crowded)),
        ("[cpu]\ncrowded = \"7%\"\n", Some(7.5), vec![], Some(stated)),
        ("", None, unread(2_000), None),
        ("", None, unread(2_001), Some(unknown)),
    ] {
        let (mut sched, controls) = scheduler(32, toml);
        for id in ["j1", "j2", "j3"] {
            sched.enqueue(job(id, id, 1, 1), vec![], 0);
        }
        let mut sample = snapshot(&spread(32, 0.0));
        sample.psi_cpu.some = pressure.map(|avg10| PressureLine { avg10, total_us: 0 });
        let plan = |sched: &mut Scheduler, now_ms| {
            let plan = sched.plan(&sample, now_ms, &controls, &jobs, Lag::default(), &all_free);
            let details = plan.waits.iter().map(|wait| {
                assert_eq!(wait.reason, WaitReason::Cpu);
                wait.detail.clone().unwrap()
            });
            let ids = plan.candidates.iter().map(|job| job.job.to_string());
            (ids.collect::<Vec<_>>(), details.collect::<Vec<_>>())
        };

        let Some(detail) = paced else {
            assert_eq!(
                plan(&mut sched, 0),
                (vec!["j1".into(), "j2".into(), "j3".into()], vec![])
            );
            continue;
        };
        let detail = String::from(detail);
        assert_eq!(
            plan(&mut sched, 0),
            (vec!["j1".into()], vec![detail.clone(); 2])
        );
        sched.on_started(&JobId("j1".into()), 1, 0);
        assert_eq!(plan(&mut sched, 0), (vec![], vec![detail.clone(); 2]));
        assert_eq!(plan(&mut sched, 250), (vec!["j2".into()], vec![detail]));
    }
}

/// The busy threads of other work, those counted for ended jobs, held threads, and each running
/// job's grant, the share of it in use (`None` when unread) and age, for a host with the given
/// threads.
type Load = (u32, f64, f64, u32, Vec<(u32, Option<f64>, u64)>);

fn arbitrary_load() -> impl Strategy<Value = Load> {
    let share = prop::option::weighted(0.9, 0.0_f64..=1.0);
    (
        1_u32..=48,
        0.0_f64..=8.0,
        0.0_f64..=8.0,
        0_u32..=8,
        prop::collection::vec((1_u32..=8, share, 0_u64..=8_000), 0..=12),
    )
}

proptest! {
    #[test]
    fn room_with_what_jobs_use_and_have_not_shown_stays_within_the_usable_threads(
        (threads, other, ended, held, jobs) in arbitrary_load()
    ) {
        let (mut sched, mut controls) = scheduler(threads, "[cpu]\nmax_jobs = 1000\n");
        if held > 0 {
            controls.holds.threads.insert(
                "build".into(),
                ThreadsHold { threads: held, until: "2026-12-11T15:40:00Z".parse().unwrap() },
            );
        }
        let jobs: Vec<RunningJob> = jobs
            .iter()
            .enumerate()
            .map(|(index, &(threads, share, age_ms))| {
                let used = share.map(|share| share * f64::from(threads));
                running(&format!("r{index}"), threads, used, age_ms)
            })
            .collect();
        for index in 0..60 {
            let id = format!("j{index}");
            sched.enqueue(job(&id, &id, 1, 1), vec![], 0);
        }
        let used: f64 = jobs.iter().filter_map(|job| job.used).sum();
        let busy = other + used;

        let sample = snapshot(&spread(threads, busy));
        let lag = Lag { ended };
        let plan = sched.plan(&sample, 0, &controls, &jobs, lag, &all_free);

        let shown = plan.available.jobs_used + plan.available.jobs_unseen;
        let usable = f64::from(threads - sched.config().cpu.headroom_threads) - f64::from(held);
        prop_assert!((plan.available.jobs_used - used).abs() < 1e-6);
        if plan.available.threads > 0.0 {
            prop_assert!(plan.available.threads + shown <= usable + 1e-6);
        }
        let started = f64::from(u32::try_from(plan.candidates.len()).unwrap());
        prop_assert!(started == 0.0 || started + shown <= usable + 1e-6);
    }
}

/// Per-CPU busy fractions, which CPUs the profile keeps, `max_threads`, held threads, and each
/// job's minimum with the extra its maximum allows.
type Case = (Vec<f64>, Vec<bool>, u32, u32, Vec<(u32, u32)>);

fn arbitrary_case() -> impl Strategy<Value = Case> {
    (1_u32..=48).prop_flat_map(|threads| {
        let cpus = usize::try_from(threads).unwrap();
        (
            prop::collection::vec(0.0_f64..=1.0, cpus),
            prop::collection::vec(any::<bool>(), cpus),
            0_u32..=64,
            0_u32..=16,
            prop::collection::vec((1_u32..=16, 0_u32..=8), 1..=6),
        )
    })
}

proptest! {
    #[test]
    fn no_job_waits_with_cpu_while_idle_with_every_control_lifted_covers_it(
        (busy, kept, max_threads, held, jobs) in arbitrary_case()
    ) {
        let threads = u32::try_from(busy.len()).unwrap();
        let keep: Vec<String> = (0..threads)
            .filter(|&cpu| kept[usize::try_from(cpu).unwrap()])
            .map(|cpu| cpu.to_string())
            .collect();
        let toml = format!("[profiles.desk]\nkeep_cpus = \"{}\"\n", keep.join(","));
        let (mut sched, mut controls) = scheduler(threads, &toml);
        controls.profile.cpu = f64::from(max_threads);
        controls.profile.cpu_stated = true;
        if held > 0 {
            controls.holds.threads.insert(
                "build".into(),
                ThreadsHold { threads: held, until: "2026-12-11T15:40:00Z".parse().unwrap() },
            );
        }
        for (index, (min, extra)) in jobs.iter().enumerate() {
            let id = format!("j{index}");
            sched.enqueue(job(&id, &id, *min, min + extra), vec![], 0);
        }
        let headroom = f64::from(sched.config().cpu.headroom_threads);

        let plan = plan_at(&mut sched, &busy, 0, &controls, &[]);

        let granted_total: u32 = plan.candidates.iter().map(|candidate| candidate.threads).sum();
        let idle_all: f64 = busy.iter().map(|busy| 1.0 - busy).sum();
        let idle_allowed: f64 = busy
            .iter()
            .zip(&kept)
            .filter(|(_, kept)| !**kept)
            .map(|(busy, _)| 1.0 - busy)
            .sum();
        let controlled =
            (idle_allowed - headroom - f64::from(held)).min(f64::from(max_threads));
        prop_assert!(granted_total <= max_threads);
        prop_assert!(f64::from(granted_total) <= controlled.max(0.0) + 1e-6);
        for candidate in &plan.candidates {
            let index: usize = candidate.job.as_str()[1..].parse().unwrap();
            let (min, extra) = jobs[index];
            prop_assert!(candidate.threads >= min && candidate.threads <= min + extra);
        }
        for wait in plan.waits.iter().filter(|wait| wait.reason == WaitReason::Cpu) {
            let min = f64::from(u32::try_from(wait.need.need).unwrap());
            prop_assert!(idle_all - headroom - f64::from(granted_total) < min + 1e-6);
            prop_assert!(controlled - f64::from(granted_total) < min + 1e-6);
        }
        for wait in &plan.waits {
            prop_assert!(matches!(
                wait.reason,
                WaitReason::Cpu | WaitReason::Profile | WaitReason::Held
            ));
        }
    }

    #[test]
    fn a_lone_job_whose_minimum_the_controlled_idle_covers_is_admitted(
        (busy, kept, max_threads, held, jobs) in arbitrary_case()
    ) {
        let threads = u32::try_from(busy.len()).unwrap();
        let keep: Vec<String> = (0..threads)
            .filter(|&cpu| kept[usize::try_from(cpu).unwrap()])
            .map(|cpu| cpu.to_string())
            .collect();
        let toml = format!("[profiles.desk]\nkeep_cpus = \"{}\"\n", keep.join(","));
        let (mut sched, mut controls) = scheduler(threads, &toml);
        controls.profile.cpu = f64::from(max_threads);
        controls.profile.cpu_stated = true;
        if held > 0 {
            controls.holds.threads.insert(
                "build".into(),
                ThreadsHold { threads: held, until: "2026-12-11T15:40:00Z".parse().unwrap() },
            );
        }
        let (min, extra) = jobs[0];
        sched.enqueue(job("j0", "g0", min, min + extra), vec![], 0);
        let headroom = f64::from(sched.config().cpu.headroom_threads);

        let plan = plan_at(&mut sched, &busy, 0, &controls, &[]);

        let idle_allowed: f64 = busy
            .iter()
            .zip(&kept)
            .filter(|(_, kept)| !**kept)
            .map(|(busy, _)| 1.0 - busy)
            .sum();
        let controlled =
            (idle_allowed - headroom - f64::from(held)).min(f64::from(max_threads));
        if controlled >= f64::from(min) + 1e-3 {
            prop_assert_eq!(plan.candidates.len(), 1);
            let whole = (0..=max_threads)
                .rev()
                .find(|threads| f64::from(*threads) <= controlled + 1e-9)
                .unwrap();
            let expected = (min + extra).min(whole);
            prop_assert_eq!(plan.candidates[0].threads, expected);
        } else if controlled < f64::from(min) - 1e-3 {
            prop_assert_eq!(plan.candidates, Vec::<airspace_sched::Candidate>::new());
        }
    }
}
