use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use airspace_model::{
    HostFacts, HostSnapshot, JobId, JobKind, JobSpec, MachineConfig, PressureSample, RequestId,
    ThreadRange, WaitReason,
};
use airspace_sched::{
    Controls, Grant, Holder, Lag, Lease, Need, NeedKind, PortProbe, ResourceBook, ResourceKey,
    ResourceKind, ResourceUse, SchedPlan, Scheduler,
};

fn all_free(_: u16) -> bool {
    true
}

fn host() -> HostFacts {
    HostFacts {
        name: "test".into(),
        threads: 32,
        mem_total: 60 << 30,
        l3_cpu0: airspace_model::CpuList::default(),
    }
}

fn scheduler(toml: &str) -> (Scheduler, Controls) {
    let host = host();
    let config =
        MachineConfig::resolve_with_state_dir(Some(toml), &host, Path::new("/state")).unwrap();
    let controls = Controls::new(&config);
    (Scheduler::new(config, host), controls)
}

fn idle_snapshot() -> HostSnapshot {
    HostSnapshot {
        sampled_at: "2026-12-11T12:00:00Z".parse().unwrap(),
        cpu_busy: (0..32).map(|cpu| (cpu, 0.0)).collect(),
        mem_total: 60 << 30,
        mem_available: 40 << 30,
        psi_memory: PressureSample::default(),
        psi_cpu: PressureSample::default(),
    }
}

fn job(id: &str, request: &str, repo: &str) -> JobSpec {
    JobSpec {
        id: JobId(id.into()),
        request: RequestId(request.into()),
        kind: JobKind::Shard,
        argv: vec!["true".into()],
        cwd: PathBuf::from(repo),
        env: BTreeMap::new(),
        threads: ThreadRange::new(1, 1).unwrap(),
        mem_bytes: None,
        preemptible: true,
        rerunnable: true,
        label: None,
        client: None,
        repo: Some(PathBuf::from(repo)),
        repo_name: Path::new(repo)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned()),
        gate: Some("unit".into()),
        step: Some("unit".into()),
        shard: Some(1),
        seed: 0,
    }
}

fn uses(name: &str, kind: ResourceKind) -> Vec<ResourceUse> {
    vec![ResourceUse {
        name: name.into(),
        kind,
        exact_base: None,
    }]
}

fn plan(sched: &mut Scheduler, controls: &Controls, probe: &dyn PortProbe) -> SchedPlan {
    sched.plan(&idle_snapshot(), 0, controls, &[], Lag::default(), probe)
}

fn started(plan: &SchedPlan) -> Vec<&str> {
    plan.candidates
        .iter()
        .map(|candidate| candidate.job.as_str())
        .collect()
}

fn port_block(lease: &Lease) -> (u16, u16) {
    match lease.grant {
        Grant::Ports { base, count } => (base, count),
        other => panic!("expected a port block, got {other:?}"),
    }
}

fn holder(job: &str, request: &str) -> Holder {
    Holder {
        job: JobId(job.into()),
        request: RequestId(request.into()),
    }
}

fn key(name: &str) -> ResourceKey {
    ResourceKey {
        repo: Some(PathBuf::from("/repo")),
        name: name.into(),
    }
}

#[test]
fn two_gates_with_disjoint_resources_both_start() {
    let (mut sched, controls) = scheduler("");
    sched.enqueue(
        job("a1", "ga", "/repo-a"),
        uses("mysql", ResourceKind::Capacity(1)),
        0,
    );
    sched.enqueue(
        job("b1", "gb", "/repo-b"),
        uses("postgres", ResourceKind::Capacity(1)),
        1,
    );

    let plan = plan(&mut sched, &controls, &all_free);

    assert_eq!(started(&plan), ["a1", "b1"]);
    assert_eq!(
        plan.candidates[0].leases,
        [Lease {
            resource: "mysql".into(),
            grant: Grant::Capacity,
        }]
    );
}

#[test]
fn the_same_resource_name_in_two_repos_is_two_resources() {
    let (mut sched, controls) = scheduler("");
    sched.enqueue(
        job("a1", "ga", "/repo-a"),
        uses("db", ResourceKind::Capacity(1)),
        0,
    );
    sched.enqueue(
        job("b1", "gb", "/repo-b"),
        uses("db", ResourceKind::Capacity(1)),
        1,
    );

    let plan = plan(&mut sched, &controls, &all_free);

    assert_eq!(started(&plan), ["a1", "b1"]);
}

#[test]
fn a_capacity_one_resource_serializes_its_holders_and_names_the_holder() {
    let (mut sched, controls) = scheduler("");
    sched.enqueue(
        job("a1", "ga", "/repo"),
        uses("db", ResourceKind::Capacity(1)),
        0,
    );
    sched.enqueue(
        job("b1", "gb", "/repo"),
        uses("db", ResourceKind::Capacity(1)),
        1,
    );

    let first = plan(&mut sched, &controls, &all_free);
    assert_eq!(started(&first), ["a1"]);
    assert_eq!(first.waits.len(), 1);
    assert_eq!(first.waits[0].reason, WaitReason::Resource("db".into()));

    sched.on_started(&JobId("a1".into()), 1, 0);
    let held = plan(&mut sched, &controls, &all_free);
    assert_eq!(held.candidates, Vec::<airspace_sched::Candidate>::new());
    assert_eq!(held.waits.len(), 1);
    assert_eq!(held.waits[0].job.as_str(), "b1");
    assert_eq!(held.waits[0].reason.code(), "resource:db");
    assert_eq!(
        held.waits[0].need,
        Need {
            kind: NeedKind::Resource,
            name: Some("db".into()),
            need: 1,
            free: 0,
            total: 1,
            holder: Some(RequestId("ga".into())),
        }
    );

    assert_eq!(
        sched.on_finished(&JobId("a1".into())),
        [Lease {
            resource: "db".into(),
            grant: Grant::Capacity,
        }]
    );
    let freed = plan(&mut sched, &controls, &all_free);
    assert_eq!(started(&freed), ["b1"]);
}

#[test]
fn capacity_two_admits_two_holders_and_holds_the_third() {
    let (mut sched, controls) = scheduler("");
    for (index, id) in ["a1", "a2", "a3"].into_iter().enumerate() {
        sched.enqueue(
            job(id, id, "/repo"),
            uses("shared-db", ResourceKind::Capacity(2)),
            u64::try_from(index).unwrap(),
        );
    }

    let plan = plan(&mut sched, &controls, &all_free);

    assert_eq!(started(&plan), ["a1", "a2"]);
    assert_eq!(plan.waits[0].job.as_str(), "a3");
    assert_eq!(plan.waits[0].need.total, 2);
    assert_eq!(plan.waits[0].need.free, 0);
}

#[test]
fn a_hooked_resource_leases_up_to_its_pool() {
    let (mut sched, controls) = scheduler("");
    for (index, id) in ["a1", "a2", "a3"].into_iter().enumerate() {
        sched.enqueue(
            job(id, id, "/repo"),
            uses("mysql", ResourceKind::Pool(2)),
            u64::try_from(index).unwrap(),
        );
    }

    let plan = plan(&mut sched, &controls, &all_free);

    assert_eq!(started(&plan), ["a1", "a2"]);
    assert_eq!(plan.candidates[0].leases[0].grant, Grant::Pool);
    assert_eq!(plan.waits[0].reason, WaitReason::Resource("mysql".into()));
}

#[test]
fn port_blocks_never_overlap_and_skip_a_probed_busy_port() {
    let (mut sched, controls) = scheduler("[ports]\nrange = \"20000-20029\"\n");
    for (index, id) in ["a1", "a2", "a3"].into_iter().enumerate() {
        sched.enqueue(
            job(id, id, "/repo"),
            uses("e2e-ports", ResourceKind::Ports(10)),
            u64::try_from(index).unwrap(),
        );
    }
    let busy_20003 = |port: u16| port != 20_003;

    let plan = plan(&mut sched, &controls, &busy_20003);

    let blocks: Vec<(u16, u16)> = plan
        .candidates
        .iter()
        .map(|candidate| port_block(&candidate.leases[0]))
        .collect();
    assert_eq!(blocks, [(20_004, 10), (20_014, 10)]);
    assert_eq!(plan.waits.len(), 1);
    assert_eq!(plan.waits[0].job.as_str(), "a3");
    assert_eq!(
        plan.waits[0].reason,
        WaitReason::Resource("e2e-ports".into())
    );
    assert!(!plan.waits[0].never_fits);
}

#[test]
fn a_started_port_block_stays_leased_across_plans() {
    let (mut sched, controls) = scheduler("[ports]\nrange = \"20000-20029\"\n");
    sched.enqueue(
        job("a1", "ga", "/repo"),
        uses("ports", ResourceKind::Ports(10)),
        0,
    );
    let first = plan(&mut sched, &controls, &all_free);
    assert_eq!(port_block(&first.candidates[0].leases[0]), (20_000, 10));
    sched.on_started(&JobId("a1".into()), 1, 0);

    sched.enqueue(
        job("b1", "gb", "/other"),
        uses("ports", ResourceKind::Ports(10)),
        1,
    );
    let second = plan(&mut sched, &controls, &all_free);

    assert_eq!(port_block(&second.candidates[0].leases[0]), (20_010, 10));
}

#[test]
fn a_port_block_wider_than_the_range_can_never_fit() {
    let (mut sched, controls) = scheduler("[ports]\nrange = \"20000-20009\"\n");
    sched.enqueue(
        job("a1", "ga", "/repo"),
        uses("ports", ResourceKind::Ports(11)),
        0,
    );

    let plan = plan(&mut sched, &controls, &all_free);

    assert_eq!(plan.candidates, Vec::<airspace_sched::Candidate>::new());
    assert!(plan.waits[0].never_fits);
    assert_eq!(plan.waits[0].need.need, 11);
    assert_eq!(plan.waits[0].need.total, 10);
}

#[test]
fn a_repro_gets_the_exact_block_it_asks_for() {
    let (mut sched, controls) = scheduler("[ports]\nrange = \"20000-20029\"\n");
    sched.enqueue(
        job("r1", "gr", "/repo"),
        vec![ResourceUse {
            name: "ports".into(),
            kind: ResourceKind::Ports(5),
            exact_base: Some(20_017),
        }],
        0,
    );

    let plan = plan(&mut sched, &controls, &all_free);

    assert_eq!(port_block(&plan.candidates[0].leases[0]), (20_017, 5));
}

#[test]
fn lease_exact_grants_a_free_block_and_refuses_an_overlapping_or_out_of_range_one() {
    let mut book = ResourceBook::new(20_000..=20_029);
    let first = book
        .lease_exact(&holder("a1", "ga"), &key("ports"), 10, 20_005, &all_free)
        .unwrap();
    assert_eq!(port_block(&first), (20_005, 10));

    let overlap = book
        .lease_exact(&holder("b1", "gb"), &key("ports"), 10, 20_014, &all_free)
        .unwrap_err();
    assert!(!overlap.never_fits);
    assert_eq!(overlap.need.free, 20);

    let adjacent = book
        .lease_exact(&holder("b1", "gb"), &key("ports"), 10, 20_015, &all_free)
        .unwrap();
    assert_eq!(port_block(&adjacent), (20_015, 10));

    let past_end = book
        .lease_exact(&holder("c1", "gc"), &key("ports"), 5, 20_026, &all_free)
        .unwrap_err();
    assert!(past_end.never_fits);
    let below_start = book
        .lease_exact(&holder("c1", "gc"), &key("ports"), 5, 19_999, &all_free)
        .unwrap_err();
    assert!(below_start.never_fits);
}

#[test]
fn lease_exact_refuses_a_block_containing_a_probed_busy_port() {
    let mut book = ResourceBook::new(20_000..=20_029);
    let busy_20009 = |port: u16| port != 20_009;

    let refused = book
        .lease_exact(&holder("a1", "ga"), &key("ports"), 10, 20_000, &busy_20009)
        .unwrap_err();

    assert!(!refused.never_fits);
    assert_eq!(book.leases_of(&JobId("a1".into())), Vec::<Lease>::new());
}

#[test]
fn release_frees_only_the_finished_jobs_leases() {
    let mut book = ResourceBook::new(20_000..=20_029);
    book.lease(
        &holder("a1", "ga"),
        &key("db"),
        ResourceKind::Capacity(2),
        &all_free,
    )
    .unwrap();
    book.lease(
        &holder("b1", "gb"),
        &key("db"),
        ResourceKind::Capacity(2),
        &all_free,
    )
    .unwrap();

    let released = book.release(&JobId("a1".into()));

    assert_eq!(
        released,
        [Lease {
            resource: "db".into(),
            grant: Grant::Capacity,
        }]
    );
    assert_eq!(book.holders(&key("db")), [&holder("b1", "gb")]);
}

#[test]
fn a_capacity_of_zero_can_never_fit() {
    let mut book = ResourceBook::new(20_000..=20_029);

    let refused = book
        .lease(
            &holder("a1", "ga"),
            &key("db"),
            ResourceKind::Capacity(0),
            &all_free,
        )
        .unwrap_err();

    assert!(refused.never_fits);
}
