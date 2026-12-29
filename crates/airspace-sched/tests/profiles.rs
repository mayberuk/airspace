use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use airspace_model::{
    ActiveProfile, CpuList, HostFacts, HostSnapshot, JobId, JobKind, JobSpec, MachineConfig,
    PressureSample, ProfileSource, RequestId, ThreadRange,
};
use airspace_sched::{Controls, Lag, NeedKind, RunningJob, SchedPlan, Scheduler};

const GAMING: &str =
    "[profiles.gaming]\nkeep_cpus = \"0-7,16-23\"\nmax_threads = 12\nnew_work = \"hold-heavy\"\n";

fn all_free(_: u16) -> bool {
    true
}

fn scheduler(toml: &str, profile: &str) -> (Scheduler, Controls) {
    let host = HostFacts {
        name: "test".into(),
        threads: 32,
        mem_total: 60 << 30,
        l3_cpu0: CpuList::default(),
    };
    let config =
        MachineConfig::resolve_with_state_dir(Some(toml), &host, Path::new("/state")).unwrap();
    let mut controls = Controls::new(&config);
    controls
        .use_profile(
            &config,
            ActiveProfile {
                name: profile.into(),
                source: ProfileSource::Set,
                until: None,
            },
        )
        .unwrap();
    (Scheduler::new(config, host), controls)
}

fn snapshot(busy: impl Fn(u32) -> f64) -> HostSnapshot {
    HostSnapshot {
        sampled_at: "2026-12-11T12:00:00Z".parse().unwrap(),
        cpu_busy: (0..32).map(|cpu| (cpu, busy(cpu))).collect(),
        mem_total: 60 << 30,
        mem_available: 40 << 30,
        psi_memory: PressureSample::default(),
        psi_cpu: PressureSample::default(),
    }
}

fn job(id: &str, min: u32, max: u32) -> JobSpec {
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
        shard: Some(1),
        seed: 0,
    }
}

fn plan(
    sched: &mut Scheduler,
    busy: impl Fn(u32) -> f64,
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

fn reasons(plan: &SchedPlan) -> Vec<(&str, String)> {
    plan.waits
        .iter()
        .map(|wait| (wait.job.as_str(), wait.reason.code().into_owned()))
        .collect()
}

fn idle(_: u32) -> f64 {
    0.0
}

#[test]
fn kept_cpus_leave_idle_and_come_back_as_the_affinity() {
    let (mut sched, controls) = scheduler("[profiles.kept]\nkeep_cpus = \"0-7,16-23\"\n", "kept");
    sched.enqueue(job("j1", 4, 30), vec![], 0);

    let plan = plan(&mut sched, idle, &controls, &[]);

    // 16 allowed CPUs, all idle, minus 2 headroom.
    assert_eq!(granted(&plan), [("j1", 14)]);
    assert_eq!(
        plan.candidates[0].affinity,
        Some(CpuList::parse("8-15,24-31").unwrap())
    );
    assert_eq!(plan.available.kept_threads, 16);
    assert_eq!(plan.available.free_threads, 14);
}

#[test]
fn load_on_kept_cpus_does_not_reduce_idle() {
    let (mut sched, controls) = scheduler("[profiles.kept]\nkeep_cpus = \"0-7,16-23\"\n", "kept");
    sched.enqueue(job("j1", 4, 30), vec![], 0);

    let plan = plan(
        &mut sched,
        |cpu| if (0..8).contains(&cpu) { 1.0 } else { 0.0 },
        &controls,
        &[],
    );

    assert_eq!(granted(&plan), [("j1", 14)]);
}

#[test]
fn a_profile_without_kept_cpus_pins_nothing() {
    let (mut sched, controls) = scheduler("", "desk");
    sched.enqueue(job("j1", 1, 1), vec![], 0);

    let plan = plan(&mut sched, idle, &controls, &[]);

    assert_eq!(plan.candidates[0].affinity, None);
}

#[test]
fn a_thread_cap_of_twelve_bounds_the_sum_of_granted_threads() {
    let (mut sched, controls) = scheduler("[profiles.capped]\nmax_threads = 12\n", "capped");
    sched.enqueue(job("j1", 4, 8), vec![], 0);
    sched.enqueue(job("j2", 4, 8), vec![], 1);
    sched.enqueue(job("j3", 4, 8), vec![], 2);

    let plan = plan(&mut sched, idle, &controls, &[]);

    assert_eq!(granted(&plan), [("j1", 8), ("j2", 4)]);
    assert_eq!(reasons(&plan), [("j3", "profile".into())]);
    assert_eq!(plan.waits[0].need.kind, NeedKind::Profile);
    assert_eq!(plan.waits[0].need.name.as_deref(), Some("capped"));
}

#[test]
fn the_thread_cap_counts_running_work() {
    let (mut sched, controls) = scheduler("[profiles.capped]\nmax_threads = 12\n", "capped");
    sched.enqueue(job("j2", 1, 8), vec![], 0);
    let running = [RunningJob {
        job: JobId("j1".into()),
        request: RequestId("g-j1".into()),
        threads: 12,
        used: Some(12.0),
        age_ms: 60_000,
    }];

    let plan = plan(&mut sched, idle, &controls, &running);

    assert_eq!(plan.candidates, Vec::<airspace_sched::Candidate>::new());
    assert_eq!(reasons(&plan), [("j2", "profile".into())]);
}

#[test]
fn a_job_held_only_by_kept_cpus_waits_with_profile() {
    let (mut sched, controls) = scheduler("[profiles.kept]\nkeep_cpus = \"0-23\"\n", "kept");
    sched.enqueue(job("j1", 4, 4), vec![], 0);

    let plan = plan(
        &mut sched,
        |cpu| if cpu >= 24 { 1.0 } else { 0.0 },
        &controls,
        &[],
    );

    assert_eq!(plan.candidates, Vec::<airspace_sched::Candidate>::new());
    assert_eq!(reasons(&plan), [("j1", "profile".into())]);
}

#[test]
fn a_job_the_host_cannot_fit_even_without_the_profile_waits_with_cpu() {
    let (mut sched, controls) = scheduler("[profiles.kept]\nkeep_cpus = \"0-23\"\n", "kept");
    sched.enqueue(job("j1", 4, 4), vec![], 0);

    let plan = plan(&mut sched, |_| 1.0, &controls, &[]);

    assert_eq!(reasons(&plan), [("j1", "cpu".into())]);
}

#[test]
fn gaming_starts_a_plain_one_thread_run_on_small_hosts() {
    for threads in 1..=4 {
        let host = HostFacts {
            name: "test".into(),
            threads,
            mem_total: 60 << 30,
            l3_cpu0: CpuList::default(),
        };
        let config = MachineConfig::resolve(Some("[profile]\ndefault='gaming'"), &host).unwrap();
        let controls = Controls::new(&config);
        let mut sched = Scheduler::new(config, host);
        let mut run = job("plain", 1, 1);
        run.kind = JobKind::Run;
        sched.enqueue(run, vec![], 0);
        let mut snapshot = snapshot(idle);
        snapshot.cpu_busy.retain(|&cpu, _| cpu < threads);

        let plan = sched.plan(&snapshot, 0, &controls, &[], Lag::default(), &all_free);
        assert_eq!(granted(&plan), [("plain", 1)], "{threads} host threads");
    }
}

#[test]
fn hold_heavy_holds_a_quarter_of_the_host_and_starts_less() {
    let (mut sched, controls) = scheduler(GAMING, "gaming");
    sched.enqueue(job("heavy", 8, 8), vec![], 0);
    sched.enqueue(job("light", 7, 32), vec![], 1);

    let plan = plan(&mut sched, idle, &controls, &[]);

    assert_eq!(granted(&plan), [("light", 12)]);
    assert_eq!(reasons(&plan), [("heavy", "profile".into())]);
}

#[test]
fn hold_heavy_holds_a_memory_prior_at_the_large_cutoff_and_starts_one_byte_less() {
    let (mut sched, controls) =
        scheduler("[memory]\nheavy = '4GiB'\nlarge_cutoff = '4GiB'", "gaming");
    let cutoff = sched.config().memory.large_cutoff;
    let mut at_cutoff = job("at", 1, 1);
    at_cutoff.mem_bytes = Some(cutoff);
    let mut below = job("below", 1, 1);
    below.mem_bytes = Some(cutoff - 1);
    sched.enqueue(at_cutoff, vec![], 0);
    sched.enqueue(below, vec![], 1);

    let plan = plan(&mut sched, idle, &controls, &[]);

    assert_eq!(granted(&plan), [("below", 1)]);
    assert_eq!(reasons(&plan), [("at", "profile".into())]);
}

#[test]
fn hold_heavy_holds_at_one_sixty_fourth_and_starts_one_byte_less() {
    let (mut sched, controls) = scheduler("", "gaming");
    let cutoff = 960 << 20;
    let mut at_cutoff = job("at", 1, 1);
    at_cutoff.mem_bytes = Some(cutoff);
    let mut below = job("below", 1, 1);
    below.mem_bytes = Some(cutoff - 1);
    sched.enqueue(at_cutoff, vec![], 0);
    sched.enqueue(below, vec![], 1);

    sched.enqueue(job("peak", 1, 1), vec![], 2);
    sched.set_memory(&JobId("peak".into()), cutoff);
    sched.set_memory(&JobId("at".into()), cutoff - 1);
    assert_eq!(
        sched.queued().map(|j| j.mem_bytes).collect::<Vec<_>>(),
        [Some(cutoff), Some(cutoff - 1), None]
    );

    let plan = plan(&mut sched, idle, &controls, &[]);

    assert_eq!(granted(&plan), [("below", 1)]);
    assert_eq!(
        reasons(&plan),
        [("at", "profile".into()), ("peak", "profile".into())]
    );
}

#[test]
fn the_first_profile_that_can_fit_the_minimum_is_named() {
    for (raw, fits) in [
        ("[profiles.abc]\ncpu = 20", "desk"),
        (
            "[profiles.desk]\ncpu = 10\n[profiles.abc]\ncpu = 20",
            "server",
        ),
        (
            "[profiles.desk]\ncpu = 10\n[profiles.server]\ncpu = 11\n[profiles.abc]\ncpu = 12",
            "abc",
        ),
    ] {
        let (mut sched, controls) = scheduler(raw, "gaming");
        sched.enqueue(job("big", 12, 12), vec![], 0);
        let p = plan(&mut sched, idle, &controls, &[]);
        assert_eq!(reasons(&p), [("big", "profile".into())]);
        assert_eq!(
            p.waits[0].detail,
            Some(format!(
                "needs 12 CPUs; the gaming profile allows 8; fits in {fits}"
            ))
        );
        assert!(p.waits[0].never_fits);
    }
}

#[test]
fn memory_heavy_changes_the_threshold_independently_of_large_cutoff() {
    let (mut sched, controls) =
        scheduler("[memory]\nheavy = '2GiB'\nlarge_cutoff = '3GiB'", "gaming");
    for (id, bytes) in [("small", (2 << 30) - 1), ("large", 2 << 30)] {
        let mut spec = job(id, 1, 1);
        spec.mem_bytes = Some(bytes);
        sched.enqueue(spec, vec![], 0);
    }
    let p = plan(&mut sched, idle, &controls, &[]);
    assert_eq!(granted(&p), [("small", 1)]);
    assert_eq!(reasons(&p), [("large", "profile".into())]);
}

#[test]
fn hold_all_holds_every_new_start() {
    let (mut sched, controls) = scheduler("[profiles.away]\nnew_work = \"hold-all\"\n", "away");
    sched.enqueue(job("j1", 1, 1), vec![], 0);
    sched.enqueue(job("j2", 1, 1), vec![], 1);

    let plan = plan(&mut sched, idle, &controls, &[]);

    assert_eq!(plan.candidates, Vec::<airspace_sched::Candidate>::new());
    assert_eq!(
        reasons(&plan),
        [("j1", "profile".into()), ("j2", "profile".into())]
    );
}

#[test]
fn an_aged_job_held_by_new_work_policy_claims_nothing_from_later_entries() {
    let (mut sched, controls) = scheduler(GAMING, "gaming");
    sched.enqueue(job("heavy", 8, 8), vec![], 0);
    sched.enqueue(job("light", 1, 1), vec![], 1);

    let plan = sched.plan(
        &snapshot(|cpu| if (8..16).contains(&cpu) { 1.0 } else { 0.0 }),
        600_001,
        &controls,
        &[],
        Lag::default(),
        &all_free,
    );

    assert_eq!(granted(&plan), [("light", 1)]);
    assert_eq!(reasons(&plan), [("heavy", "profile".into())]);
}

#[test]
fn a_need_larger_than_the_profile_ceiling_can_never_fit() {
    let (mut sched, controls) = scheduler("[profiles.capped]\nmax_threads = 12\n", "capped");
    sched.enqueue(job("j1", 13, 13), vec![], 0);
    sched.enqueue(job("j2", 1, 1), vec![], 1);

    let plan = sched.plan(
        &snapshot(idle),
        600_001,
        &controls,
        &[],
        Lag::default(),
        &all_free,
    );

    assert_eq!(granted(&plan), [("j2", 1)]);
    assert_eq!(reasons(&plan), [("j1", "profile".into())]);
    assert!(plan.waits[0].never_fits);
}
