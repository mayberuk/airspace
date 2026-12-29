mod sim_support;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc::Receiver};
use std::time::{Duration, Instant};

use airspace_engine::{Engine, EngineDeps, EngineError};
use airspace_host::fake::{FakeCgroups, FakeSpawner, fake_holder_id};
use airspace_host::{
    CgroupLeaf, CgroupSupport, CgroupUsage, Cgroups, Controllers, ExitRecord, GroupLimits,
    HeldRequest, HeldShim, HolderGroups, HolderId, HolderState, HostError, LeafId, LeafSettings,
    LinuxHost, ManagerError, MemoryLimits, ShimProgram, Signal, SpawnRequest, Spawned, Spawner,
    SystemClock, UnitFacts, UnitManager,
};
use airspace_model::RequestId;
use airspace_proto::{
    Amount, AskedLimits, Finish, GateResult, Guard, Message, Outcome, Request, RequestOptions,
    ResourceInterruption, Response, UseSummary,
};
use serde_json::{Value, json};
use sim_support::{GIB, KeptInputs, Sim, control, outcome};

const MIB: u64 = 1 << 20;
const DELEGATED: CgroupSupport = CgroupSupport {
    controllers: Controllers {
        cpu: true,
        memory: true,
        pids: true,
    },
    can_create_child: true,
};
const FREE: &str = "[cpu]\nwindow = '1ms'\nstart_charge = '0s'\nheadroom_threads = 0\n\
                    [enforcement]\nconflicts = []\n";
const TOGETHER: &str = "[cpu]\nwindow = '1ms'\nstart_charge = '0s'\nheadroom_threads = 0\n\
                        [memory]\nmode = 'shadow'\n[enforcement]\nconflicts = []\n";
const CHARGED: &str = "[cpu]\nwindow = '1ms'\nstart_charge = '4s'\nheadroom_threads = 0\n\
                       [memory]\nmode = 'shadow'\n[enforcement]\nconflicts = []\n";
// The unstated ceiling is three fifths of the simulated machine's 16 GiB.
const CEILING: MemoryLimits = MemoryLimits {
    max_bytes: 10_307_921_510,
    swap_max_bytes: 8 * GIB,
};
const OWN_LIMIT_KILL: (u64, u64) = (1, 1);
const OUTSIDE_KILL: (u64, u64) = (0, 1);

fn sim(config: &str) -> Sim {
    Sim::new(config, Some(DELEGATED))
}

fn groups(sim: &Sim) -> &FakeCgroups {
    sim.groups.as_ref().unwrap()
}

fn declare(sim: &Sim, steps: &[(&str, &str)]) {
    use std::fmt::Write as _;
    let mut text = String::from("version = 1\n");
    let mut names = Vec::new();
    for (name, lines) in steps {
        write!(text, "[steps.{name}]\nrun = '{name}'\n{lines}\n").unwrap();
        names.push(format!("'{name}'"));
    }
    write!(text, "[gates]\ndefault = [{}]\n", names.join(", ")).unwrap();
    sim.declaration(&text);
}

fn limits(cpu: Option<f64>, memory: Option<u64>) -> RequestOptions {
    let memory = memory.map(|bytes| Amount::Exact(f64::from(u32::try_from(bytes).unwrap())));
    RequestOptions {
        limits: Some(AskedLimits {
            cpu: cpu.map(Amount::Exact),
            memory,
        }),
        ..RequestOptions::default()
    }
}

fn submit(
    sim: &Sim,
    engine: &mut Engine,
    options: &RequestOptions,
) -> (RequestId, Receiver<Message>) {
    let id = engine
        .submit_gate_with(sim.gate(Guard::Off), options)
        .unwrap();
    let events = engine.attach(id.clone(), None).unwrap();
    (id, events)
}

fn submit_run(
    sim: &Sim,
    engine: &mut Engine,
    threads: (u32, u32),
    mem: Option<u64>,
    options: &RequestOptions,
) -> Result<RequestId, EngineError> {
    let mut request = sim.run(threads.0, threads.1, false, true);
    let Request::SubmitRun { mem_bytes, .. } = &mut request else {
        unreachable!()
    };
    *mem_bytes = mem;
    engine.submit_run_with(request, options, Some(sim.stdio()))
}

fn group_limits(cpus: Option<f64>, memory: Option<u64>, weight: Option<u32>) -> GroupLimits {
    GroupLimits {
        cpus,
        memory: memory.map(|max_bytes| MemoryLimits {
            max_bytes,
            swap_max_bytes: 0,
        }),
        weight,
    }
}

type Seen = (BTreeMap<String, GroupLimits>, BTreeMap<String, GroupLimits>);

struct AtSpawn {
    spawner: Arc<FakeSpawner>,
    groups: Arc<FakeCgroups>,
    seen: Mutex<Vec<Seen>>,
}

impl AtSpawn {
    fn new(sim: &Sim) -> Arc<Self> {
        Arc::new(Self {
            spawner: sim.spawner.clone(),
            groups: sim.groups.clone().unwrap(),
            seen: Mutex::default(),
        })
    }

    fn look(&self) {
        let now = (self.groups.leaf_limits(), self.groups.request_limits());
        self.seen.lock().unwrap().push(now);
    }

    fn only(&self) -> (Vec<GroupLimits>, Vec<GroupLimits>) {
        let seen = self.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "one command was started");
        let (leaves, requests) = seen[0].clone();
        (
            leaves.into_values().collect(),
            requests.into_values().collect(),
        )
    }
}

impl Spawner for AtSpawn {
    fn spawn(&self, request: SpawnRequest) -> Result<Spawned, HostError> {
        self.look();
        self.spawner.spawn(request)
    }

    fn hold(&self, request: HeldRequest) -> Result<HeldShim, HostError> {
        self.look();
        self.spawner.hold(request)
    }

    fn hold_run(&self, request: HeldRequest, argv: &[String]) -> Result<HeldShim, HostError> {
        self.look();
        self.spawner.hold_run(request, argv)
    }

    fn signal_session(&self, sid: u32, signal: Signal) -> Result<usize, HostError> {
        self.spawner.signal_session(sid, signal)
    }

    fn read_exit(&self, exit_file: &Path) -> Result<Option<ExitRecord>, HostError> {
        self.spawner.read_exit(exit_file)
    }
}

#[test]
fn what_a_step_states_is_on_its_group_before_its_command_starts() {
    for (lines, leaf) in [
        (
            "limit = { cpu = 4, memory = '2GiB' }",
            Some(group_limits(Some(4.0), Some(2 * GIB), None)),
        ),
        (
            "request = { cpu = 0.5 }\nlimit = { cpu = 1.5 }",
            Some(group_limits(Some(1.5), None, Some(50))),
        ),
        (
            "request = { cpu = 2, memory = '400MiB' }",
            Some(group_limits(None, None, Some(200))),
        ),
        (
            "request = { cpu = 0.001 }",
            Some(group_limits(None, None, Some(1))),
        ),
        (
            "mem = '1GiB'\nlimit = { memory = '1GiB' }",
            Some(group_limits(None, Some(GIB), None)),
        ),
        ("request = { memory = '400MiB' }", None),
        ("", None),
    ] {
        let sim = sim(FREE);
        declare(&sim, &[("unit", lines)]);
        let at_spawn = AtSpawn::new(&sim);
        let mut engine = sim.open_with_spawner(at_spawn.clone()).unwrap();
        submit(&sim, &mut engine, &RequestOptions::default());
        sim.tick(&mut engine, 1);
        let expected = (leaf.into_iter().collect::<Vec<_>>(), Vec::new());
        assert_eq!(at_spawn.only(), expected, "{lines}");
    }
}

#[test]
fn the_smaller_of_a_request_and_a_step_limit_is_on_each_group() {
    let whole = |cpu, memory| group_limits(cpu, memory, None);
    for (lines, asked, leaf, request) in [
        (
            "limit = { cpu = 4, memory = '2GiB' }",
            limits(Some(2.0), Some(GIB)),
            Some(whole(Some(2.0), Some(GIB))),
            whole(Some(2.0), Some(GIB)),
        ),
        (
            "limit = { cpu = 1, memory = '512MiB' }",
            limits(Some(2.0), Some(GIB)),
            Some(whole(Some(1.0), Some(512 * MIB))),
            whole(Some(2.0), Some(GIB)),
        ),
        (
            "limit = { cpu = 4 }",
            limits(None, Some(GIB)),
            Some(whole(Some(4.0), None)),
            whole(None, Some(GIB)),
        ),
        ("", limits(Some(2.5), None), None, whole(Some(2.5), None)),
    ] {
        let sim = sim(FREE);
        declare(&sim, &[("unit", lines)]);
        let at_spawn = AtSpawn::new(&sim);
        let mut engine = sim.open_with_spawner(at_spawn.clone()).unwrap();
        let (id, _events) = submit(&sim, &mut engine, &asked);
        sim.tick(&mut engine, 1);
        let expected = (leaf.into_iter().collect::<Vec<_>>(), vec![request]);
        assert_eq!(at_spawn.only(), expected, "{lines}");
        let named: Vec<_> = groups(&sim).request_limits().into_keys().collect();
        assert_eq!(named, [id.to_string()]);
    }
}

#[test]
fn a_run_takes_its_memory_limit_as_a_stated_size_and_its_cpu_limit_on_its_group() {
    // The minimum margin for a stated run size is 512 MiB.
    let sized = Some(MemoryLimits {
        max_bytes: 576 * MIB,
        swap_max_bytes: 0,
    });
    for (mem, asked, leaf, memory) in [
        (None, limits(None, Some(64 * MIB)), None, sized),
        (Some(64 * MIB), limits(None, Some(GIB)), None, sized),
        (Some(GIB), limits(None, Some(64 * MIB)), None, sized),
        (None, limits(Some(2.5), None), Some(2.5), Some(CEILING)),
        (None, limits(Some(2.5), Some(64 * MIB)), Some(2.5), sized),
    ] {
        let sim = sim(FREE);
        let at_spawn = AtSpawn::new(&sim);
        let mut engine = sim.open_with_spawner(at_spawn.clone()).unwrap();
        let id = submit_run(&sim, &mut engine, (1, 1), mem, &asked).unwrap();
        let _events = engine.attach(id, None).unwrap();
        sim.tick(&mut engine, 1);
        let leaf: Vec<_> = leaf
            .map(|cpu| group_limits(Some(cpu), None, None))
            .into_iter()
            .collect();
        assert_eq!(at_spawn.only(), (leaf, Vec::new()), "{asked:?}");
        let made: Vec<_> = groups(&sim).leaves().into_values().collect();
        assert_eq!(made[0].memory, memory, "{asked:?}");
    }
}

#[test]
fn a_run_killed_at_its_limit_is_told_which_one() {
    let sim = sim(FREE);
    let mut engine = sim.open();
    let id = submit_run(
        &sim,
        &mut engine,
        (1, 1),
        None,
        &limits(None, Some(64 * MIB)),
    )
    .unwrap();
    let events = engine.attach(id, None).unwrap();
    sim.tick(&mut engine, 1);
    let (pid, leaf) = process(&sim, 0);
    kill(&sim, pid, &leaf, OWN_LIMIT_KILL, 576 * MIB);
    sim.tick(&mut engine, 100);
    let reason = events.try_iter().find_map(|message| match message {
        Message::Response(Response::RunFinished { reason, .. }) => reason,
        _ => None,
    });
    assert_eq!(
        reason.as_deref(),
        Some(
            "memory_cap: the kernel killed this run for memory; its limit was 576MiB (stated \
             limit 64MiB); to allow more, run it again with a larger --mem SIZE"
        )
    );
}

fn granted(engine: &Engine) -> BTreeMap<String, u32> {
    let running = engine.status().running.into_iter();
    running
        .map(|entry| (entry.step.unwrap(), entry.threads))
        .collect()
}

fn by_step(expected: &[(&str, u32)]) -> BTreeMap<String, u32> {
    expected
        .iter()
        .map(|(step, threads)| ((*step).to_owned(), *threads))
        .collect()
}

#[test]
fn a_cpu_limit_caps_the_threads_that_all_jobs_of_a_gate_are_granted_together() {
    let sim = sim(TOGETHER);
    declare(
        &sim,
        &[
            ("a", "threads = 3"),
            ("b", "threads = '1..8'"),
            ("c", "threads = 2"),
        ],
    );
    let mut engine = sim.open();
    let (id, _events) = submit(&sim, &mut engine, &limits(Some(4.9), None));
    for _ in 0..5 {
        sim.tick(&mut engine, 1);
    }
    assert_eq!(granted(&engine), by_step(&[("a", 3), ("b", 1)]));
    let status = engine.status();
    let waiting: Vec<_> = status
        .queued
        .iter()
        .map(|wait| (wait.step.as_deref(), wait.reason.as_str(), &*wait.detail))
        .collect();
    assert_eq!(
        waiting,
        [(
            Some("c"),
            "gate_limit",
            "the request allows 4.9 CPUs, 4 granted"
        )]
    );
    assert_eq!(status.gates[0].id, id.to_string());
    assert_eq!(status.gates[0].limit, None, "`aspc limit` set none");

    sim.finish(sim.spawner.spawns()[0].pid, 0);
    for _ in 0..3 {
        sim.tick(&mut engine, 1);
    }
    assert_eq!(granted(&engine), by_step(&[("b", 1), ("c", 2)]));
}

#[test]
fn eight_cpus_are_shared_by_the_jobs_of_one_gate() {
    let sim = sim(TOGETHER);
    declare(
        &sim,
        &[
            ("a", "threads = 4"),
            ("b", "threads = 4"),
            ("c", "threads = 1"),
        ],
    );
    let mut engine = sim.open();
    let (id, _events) = submit(&sim, &mut engine, &limits(Some(8.0), None));
    for _ in 0..5 {
        sim.tick(&mut engine, 1);
    }
    assert_eq!(
        groups(&sim).request_limits(),
        BTreeMap::from([(id.to_string(), group_limits(Some(8.0), None, None))])
    );
    assert_eq!(granted(&engine), by_step(&[("a", 4), ("b", 4)]));
    let waiting = engine.queue();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].reason, "gate_limit");
    assert_eq!(waiting[0].detail, "the request allows 8 CPUs, 8 granted");
}

#[test]
fn the_smaller_of_a_stated_limit_and_one_set_later_caps_the_threads() {
    for (stated, later, expected) in [(6.0, 3, 3), (3.0, 6, 3)] {
        let sim = sim(FREE);
        declare(&sim, &[("wide", "threads = '1..8'")]);
        let mut engine = sim.open();
        let (id, _events) = submit(&sim, &mut engine, &limits(Some(stated), None));
        control(
            &mut engine,
            Request::Limit {
                id: id.to_string(),
                threads: Some(later),
            },
        );
        sim.tick(&mut engine, 1);
        assert_eq!(granted(&engine), by_step(&[("wide", expected)]));
        assert_eq!(engine.status().gates[0].limit, Some(later));
    }
}

#[test]
fn a_limit_below_one_cpu_still_grants_one_thread() {
    let sim = sim(FREE);
    declare(&sim, &[("wide", "threads = '1..8'")]);
    let mut engine = sim.open();
    submit(&sim, &mut engine, &limits(Some(0.5), None));
    sim.tick(&mut engine, 1);
    assert_eq!(granted(&engine), by_step(&[("wide", 1)]));
}

fn refusal(result: Result<RequestId, EngineError>) -> String {
    match result {
        Err(EngineError::BadRequest(message)) => message,
        other => panic!("expected bad_request, got {other:?}"),
    }
}

#[test]
fn a_submission_that_could_never_start_within_its_limit_is_refused() {
    let sim = sim(FREE);
    declare(&sim, &[("wide", "threads = 4")]);
    let mut engine = sim.open();
    let gate = |engine: &mut Engine, cpu| {
        engine.submit_gate_with(sim.gate(Guard::Off), &limits(Some(cpu), None))
    };
    assert_eq!(
        refusal(gate(&mut engine, 3.5)),
        "step wide needs 4 threads, and the request allows 3.5 CPUs"
    );
    assert_eq!(
        refusal(submit_run(
            &sim,
            &mut engine,
            (3, 4),
            None,
            &limits(Some(2.0), None)
        )),
        "the run needs 3 threads, and the request allows 2 CPUs"
    );
    assert!(gate(&mut engine, 4.0).is_ok());
}

#[test]
fn a_run_or_a_gate_takes_exact_limits_only() {
    let sim = sim(FREE);
    declare(&sim, &[("unit", "")]);
    let mut engine = sim.open();
    for amount in [Amount::Auto, Amount::Percent(0.5)] {
        for (cpu, memory) in [(Some(amount), None), (None, Some(amount))] {
            let options = RequestOptions {
                limits: Some(AskedLimits { cpu, memory }),
                ..RequestOptions::default()
            };
            let expected = "a run or a gate takes exact limits, such as 4 CPUs or 2GiB, not a \
                            percentage or auto";
            let gate = engine.submit_gate_with(sim.gate(Guard::Off), &options);
            assert_eq!(refusal(gate), expected);
            let run = submit_run(&sim, &mut engine, (1, 1), None, &options);
            assert_eq!(refusal(run), expected);
        }
    }
    let prove = Request::SerialProve {
        submission_token: None,
        repo: sim.repo.display().to_string(),
        step: "unit".into(),
        unit: "a".into(),
        runs: 1,
        seed: None,
        label: None,
        client: None,
    };
    assert_eq!(
        refusal(engine.submit_prove_as_with(
            prove,
            &limits(Some(1.0), None),
            airspace_engine::CallerKind::Local
        )),
        "only a run or a gate takes limits"
    );
}

#[test]
fn a_repeated_submission_with_other_limits_is_a_conflict() {
    let sim = sim(FREE);
    declare(&sim, &[("unit", "")]);
    let mut engine = sim.open();
    let mut request = sim.gate(Guard::Off);
    let Request::SubmitGate {
        submission_token, ..
    } = &mut request
    else {
        unreachable!()
    };
    *submission_token = Some("t-1".into());
    let mut again = |options: &RequestOptions| engine.submit_gate_with(request.clone(), options);
    let id = again(&RequestOptions::default()).unwrap();
    let with_env = RequestOptions {
        caller_env: BTreeMap::from([("HOME".into(), "/home/u".into())]),
        ..RequestOptions::default()
    };
    assert_eq!(again(&with_env).unwrap(), id, "limits did not change");
    for cpu in [2.0, 4.0] {
        assert!(matches!(
            again(&limits(Some(cpu), None)),
            Err(EngineError::SubmissionConflict)
        ));
    }
}

#[test]
fn waiting_status_preserves_run_details_and_minimum_threads_for_runs_and_shards() {
    let sim = sim(FREE);
    groups(&sim).set_holder(HolderState::NotActive);
    declare(&sim, &[("unit", "threads = '3..6'")]);
    let mut engine = sim.open();
    let options = limits(Some(4.0), None);
    let mut request = sim.run(2, 5, false, true);
    let Request::SubmitRun { label, argv, .. } = &mut request else {
        unreachable!()
    };
    *label = Some("report".into());
    let command = argv.clone();
    let run = engine
        .submit_run_with(request, &options, Some(sim.stdio()))
        .unwrap();
    let _events = engine.attach(run.clone(), None).unwrap();
    let (gate, _gate_events) = submit(&sim, &mut engine, &options);
    sim.tick(&mut engine, 1);

    let queued = engine.status().queued;
    assert_eq!(queued.len(), 2);
    let waiting = |id: &RequestId| queued.iter().find(|row| row.id == id.as_str()).unwrap();
    let run = waiting(&run);
    assert_eq!(run.label.as_deref(), Some("report"));
    assert_eq!(run.command, command);
    assert_eq!(run.threads, Some(2));
    let shard = waiting(&gate);
    assert_eq!(shard.step.as_deref(), Some("unit"));
    assert_eq!(shard.threads, Some(3));
}

#[test]
fn a_limit_that_can_never_be_set_is_refused_with_the_cause() {
    let without_memory = CgroupSupport {
        controllers: Controllers {
            memory: false,
            ..DELEGATED.controllers
        },
        ..DELEGATED
    };
    let advisory = "[enforcement]\nmode = 'advisory'\n";
    let on = Some(DELEGATED);
    for (config, support, holder, in_process, cause) in [
        (advisory, on, None, false, "configured advisory"),
        (
            FREE,
            Some(without_memory),
            None,
            false,
            "missing cgroup controllers: memory",
        ),
        (FREE, None, None, false, "no delegated cgroup subtree"),
        (FREE, on, None, true, "in-process engine"),
        (FREE, on, Some(HolderState::Absent), false, "Absent"),
    ] {
        for (name, step, asked) in [
            ("CPU", "limit = { cpu = 2 }", RequestOptions::default()),
            (
                "memory",
                "limit = { memory = '1GiB' }",
                RequestOptions::default(),
            ),
            ("CPU", "", limits(Some(2.0), None)),
            ("memory", "", limits(None, Some(GIB))),
        ] {
            let sim = Sim::new(config, support);
            if let Some(holder) = holder.clone() {
                groups(&sim).set_holder(holder);
            }
            declare(&sim, &[("unit", step)]);
            let mut engine = Engine::open(EngineDeps {
                in_process,
                ..sim.deps()
            })
            .unwrap();
            let check = |message: &str| {
                let start = format!("this machine cannot enforce a {name} limit: ");
                assert!(
                    message
                        .strip_prefix(&start)
                        .is_some_and(|rest| rest.contains(cause)),
                    "{cause}: {message}"
                );
            };
            check(&refusal(
                engine.submit_gate_with(sim.gate(Guard::Off), &asked),
            ));
            if asked.limits.is_some() {
                let run = submit_run(&sim, &mut engine, (1, 1), None, &asked);
                check(&refusal(run));
            }
            assert_eq!(engine.status().queued.len(), 0);
            // What a step requests is no limit, so it needs no control group.
            declare(&sim, &[("unit", "request = { cpu = 1, memory = '1GiB' }")]);
            engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        }
    }
}

struct Refusing {
    groups: Arc<FakeCgroups>,
    requests: Mutex<usize>,
    leaves: Mutex<usize>,
}

impl Refusing {
    fn take(left: &Mutex<usize>) -> Result<(), HostError> {
        let mut left = left.lock().unwrap();
        if *left == 0 {
            return Ok(());
        }
        *left -= 1;
        Err(HostError::InvalidRequest("read back \"max\"".into()))
    }
}

impl Cgroups for Refusing {
    fn support(&self) -> Result<CgroupSupport, HostError> {
        self.groups.support()
    }

    fn prepare(&self) -> Result<(), HostError> {
        self.groups.prepare()
    }

    fn create_leaf(&self, leaf: &LeafId, settings: &LeafSettings) -> Result<CgroupLeaf, HostError> {
        self.groups.create_leaf(leaf, settings)
    }

    fn usage(&self, name: &str) -> Result<CgroupUsage, HostError> {
        self.groups.usage(name)
    }

    fn kill(&self, name: &str) -> Result<(), HostError> {
        self.groups.kill(name)
    }

    fn remove(&self, name: &str) -> Result<(), HostError> {
        self.groups.remove(name)
    }

    fn holder(&self) -> HolderState {
        self.groups.holder()
    }

    fn refresh(&self) {
        self.groups.refresh();
    }

    fn start_holder(&self) {
        self.groups.start_holder();
    }

    fn populated(&self) -> Option<bool> {
        self.groups.populated()
    }

    fn leaf_populated(&self, name: &str) -> Option<bool> {
        self.groups.leaf_populated(name)
    }

    fn adopt(&self, name: &str, group: &HolderId) -> bool {
        self.groups.adopt(name, group)
    }

    fn sweep(&self, keep: &BTreeSet<String>) -> Result<Vec<String>, HostError> {
        self.groups.sweep(keep)
    }

    fn shim_procs(&self) -> Option<Arc<OwnedFd>> {
        self.groups.shim_procs()
    }

    fn leftovers(&self) -> Vec<(u32, String)> {
        self.groups.leftovers()
    }

    fn unit_limits(&self) -> Vec<(String, String)> {
        self.groups.unit_limits()
    }

    fn limit_jobs(&self, cpus: Option<f64>) -> Result<(), HostError> {
        self.groups.limit_jobs(cpus)
    }

    fn limit_request(&self, request: &str, limits: &GroupLimits) -> Result<(), HostError> {
        Self::take(&self.requests)?;
        self.groups.limit_request(request, limits)
    }

    fn limit_leaf(&self, name: &str, limits: &GroupLimits) -> Result<(), HostError> {
        Self::take(&self.leaves)?;
        self.groups.limit_leaf(name, limits)
    }

    fn prefer_for_oom(&self, name: &str, adj: i32) -> Result<(), HostError> {
        self.groups.prefer_for_oom(name, adj)
    }
}

fn open_refusing(sim: &Sim, requests: usize, leaves: usize) -> Engine {
    let refusing = Refusing {
        groups: sim.groups.clone().unwrap(),
        requests: Mutex::new(requests),
        leaves: Mutex::new(leaves),
    };
    Engine::open(EngineDeps {
        cgroups: Some(Arc::new(refusing)),
        ..sim.deps()
    })
    .unwrap()
}

#[test]
fn a_command_whose_limit_was_not_taken_is_not_started_until_it_is() {
    const HOOKED: &str = "version = 1\n[resources.db]\nsetup = 'make {name}'\n[steps.unit]\n\
                          run = 'unit'\nuses = ['db']\n[gates]\ndefault = ['unit']\n";
    let its = "it could not enter its group and is tried again: its limits could not be set: ";
    let shared = "it could not enter its group and is tried again: the limits of its request \
                  could not be set: ";
    let step = "version = 1\n[steps.unit]\nrun = 'unit'\nlimit = { memory = '1GiB' }\n\
                [gates]\ndefault = ['unit']\n";
    let plain = "version = 1\n[steps.unit]\nrun = 'unit'\n[gates]\ndefault = ['unit']\n";
    let own = RequestOptions::default();
    for (text, asked, fails, why, first) in [
        (step, own, (0, 2), its, "unit"),
        (plain, limits(Some(2.0), None), (2, 0), shared, "unit"),
        // The setup of a resource runs under the request's limits too.
        (HOOKED, limits(Some(2.0), None), (2, 0), shared, "make"),
    ] {
        let sim = sim(FREE);
        sim.declaration(text);
        let mut engine = open_refusing(&sim, fails.0, fails.1);
        submit(&sim, &mut engine, &asked);
        sim.tick(&mut engine, 1);
        // The pause doubles from 100 ms after each try.
        for wait in [100, 200] {
            assert_eq!(sim.spawner.spawns(), [], "{why}");
            assert!(groups(&sim).leaves().is_empty(), "nothing is left behind");
            let status = engine.status();
            assert_eq!(
                status.queued[0].detail,
                format!("{why}read back \"max\""),
                "{first}"
            );
            sim.tick(&mut engine, wait);
        }
        let commands: Vec<_> = sim.spawner.spawns();
        assert_eq!(commands.len(), 1, "{why}");
        assert!(commands[0].command.starts_with(first));
        assert!(commands[0].cgroup_procs.is_some());
    }
}

#[test]
fn a_share_of_the_processor_that_was_not_taken_does_not_keep_a_job_waiting() {
    let sim = sim(FREE);
    declare(&sim, &[("unit", "request = { cpu = 2 }")]);
    let mut engine = open_refusing(&sim, 0, 1);
    submit(&sim, &mut engine, &RequestOptions::default());
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 1);
}

fn rewrite(path: &Path, change: impl FnOnce(String) -> String) {
    let text = fs::read_to_string(path).unwrap();
    fs::write(path, change(text)).unwrap();
}

#[test]
fn a_daemon_that_died_between_the_limit_and_the_start_starts_the_command_with_the_limit() {
    let sim = sim(FREE);
    declare(&sim, &[("unit", "limit = { cpu = 1, memory = '1GiB' }")]);
    let inputs = Arc::new(KeptInputs::default());
    let mut engine = sim.open_keeping(&inputs);
    let (id, _events) = submit(&sim, &mut engine, &limits(Some(2.0), None));
    sim.tick(&mut engine, 1);
    let (pid, leaf) = process(&sim, 0);
    drop(engine);
    // Removing the start record simulates a crash before the command ran.
    rewrite(&sim.state.join("ledger.jsonl"), |text| {
        let kept = text
            .lines()
            .take_while(|line| !line.contains("job_started"));
        kept.flat_map(|line| [line, "\n"]).collect()
    });
    sim.host.set_start_token(pid, None);
    groups(&sim).set_leaf_populated(&leaf, Some(false));
    groups(&sim).remove(&leaf).unwrap();
    let mut engine = sim.open_keeping(&inputs);
    for _ in 0..3 {
        sim.tick(&mut engine, 100);
    }
    let spawns = sim.spawner.spawns();
    assert_eq!(spawns.len(), 2);
    assert_eq!(groups(&sim).leaves().len(), 1);
    assert_eq!(
        groups(&sim).leaf_limits()[&leaf],
        group_limits(Some(1.0), Some(GIB), None)
    );
    assert_eq!(
        groups(&sim).request_limits(),
        BTreeMap::from([(id.to_string(), group_limits(Some(2.0), None, None))])
    );
}

#[test]
fn a_restarted_daemon_keeps_the_limits_of_what_still_waits() {
    let sim = sim(FREE);
    declare(
        &sim,
        &[
            ("first", ""),
            (
                "second",
                "needs = ['first']\nthreads = '1..8'\nrequest = { cpu = 0.5 }\n\
                 limit = { cpu = 6, memory = '1GiB' }",
            ),
        ],
    );
    let inputs = Arc::new(KeptInputs::default());
    let mut engine = sim.open_keeping(&inputs);
    submit(&sim, &mut engine, &limits(Some(3.0), Some(2 * GIB)));
    sim.tick(&mut engine, 1);
    drop(engine);
    let mut engine = sim.open_keeping(&inputs);
    sim.finish(sim.spawner.spawns()[0].pid, 0);
    for _ in 0..3 {
        sim.tick(&mut engine, 100);
    }
    let second = sim
        .spawner
        .spawns()
        .into_iter()
        .find(|spawn| spawn.command == "second")
        .expect("the second step started");
    let leaf = groups(&sim).leaf_of(&second.cgroup_procs.unwrap()).unwrap();
    assert_eq!(
        groups(&sim).leaf_limits()[&leaf],
        group_limits(Some(3.0), Some(GIB), Some(50))
    );
    assert_eq!(granted(&engine), by_step(&[("second", 3)]));
}

#[test]
fn a_restarted_daemon_keeps_the_limits_of_a_run_that_waits() {
    let sim = sim(FREE);
    let inputs = Arc::new(KeptInputs::default());
    let mut engine = sim.open_keeping(&inputs);
    let asked = limits(Some(1.5), Some(64 * MIB));
    submit_run(&sim, &mut engine, (1, 1), None, &asked).unwrap();
    assert_eq!(sim.spawner.spawns(), []);
    drop(engine);
    let mut engine = sim.open_keeping(&inputs);
    sim.tick(&mut engine, 1);
    let (_, leaf) = process(&sim, 0);
    assert_eq!(
        groups(&sim).leaf_limits()[&leaf],
        group_limits(Some(1.5), None, None)
    );
    assert_eq!(
        groups(&sim).leaves()[&leaf].memory,
        Some(MemoryLimits {
            max_bytes: 576 * MIB,
            swap_max_bytes: 0
        })
    );
}

#[test]
fn a_gate_and_its_repro_apply_the_declared_request_and_limits() {
    let sim = sim(FREE);
    declare(
        &sim,
        &[(
            "unit",
            "request = { cpu = 0.5, memory = '2GiB' }\nlimit = { cpu = 4, memory = '3GiB' }",
        )],
    );
    let mut engine = sim.open();
    let (id, events) = submit(&sim, &mut engine, &RequestOptions::default());
    let expected = group_limits(Some(4.0), Some(3 * GIB), Some(50));
    sim.tick(&mut engine, 1);
    let (pid, leaf) = process(&sim, 0);
    assert_eq!(groups(&sim).leaf_limits()[&leaf], expected);
    sim.finish(pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));

    engine
        .submit_repro(Request::SubmitRepro {
            submission_token: None,
            id: id.to_string(),
            step: Some("unit".into()),
            shard: 1,
            label: None,
        })
        .unwrap();
    sim.tick(&mut engine, 1);
    let (_, leaf) = process(&sim, 1);
    assert_eq!(groups(&sim).leaf_limits()[&leaf], expected);
    groups(&sim).script_usage(&leaf, [holding(2 * GIB), holding(2 * GIB + 1)]);
    sim.tick(&mut engine, 1);
    assert_eq!(groups(&sim).oom_preferences(), []);
    sim.tick(&mut engine, 1);
    assert_eq!(groups(&sim).oom_preferences(), [(leaf, 600)]);
}

#[test]
fn a_plan_stored_without_amounts_still_runs_and_sets_no_limit() {
    let sim = sim(FREE);
    declare(
        &sim,
        &[(
            "unit",
            "request = { cpu = 0.5, memory = '400MiB' }\nlimit = { cpu = 1 }",
        )],
    );
    let inputs = Arc::new(KeptInputs::default());
    let mut engine = sim.open_keeping(&inputs);
    let (id, _events) = submit(&sim, &mut engine, &RequestOptions::default());
    drop(engine);
    let run_dir = sim.state.join("runs").join(id.as_str());
    let plan: Value =
        serde_json::from_slice(&fs::read(run_dir.join("plan.json")).unwrap()).unwrap();
    let steps = plan["plan"]["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0]["id"], "unit");
    let shards = steps[0]["shards"].as_array().unwrap();
    assert_eq!(shards.len(), 1);
    assert_eq!(shards[0]["mem_prior"], 400 * MIB);
    let path = run_dir.join("limits.json");
    let stored: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        stored,
        json!({"amounts": {}, "steps": {"unit": {"cpu": 0.5, "limit": {"cpu": 1.0}}}})
    );
    fs::remove_file(path).unwrap();
    let mut engine = sim.open_keeping(&inputs);
    let events = engine.attach(id, None).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(groups(&sim).leaf_limits(), BTreeMap::new());
    sim.finish(sim.spawner.spawns()[0].pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
}

fn process(sim: &Sim, index: usize) -> (u32, String) {
    let spawn = sim.spawner.spawns().swap_remove(index);
    let leaf = groups(sim).leaf_of(&spawn.cgroup_procs.unwrap()).unwrap();
    (spawn.pid, leaf)
}

fn kill(sim: &Sim, pid: u32, leaf: &str, events: (u64, u64), peak: u64) {
    groups(sim).script_usage(
        leaf,
        [CgroupUsage {
            memory_peak: Some(peak),
            events_oom: events.0,
            events_oom_kill: events.1,
            ..CgroupUsage::default()
        }],
    );
    let record = ExitRecord {
        exit_code: None,
        signal: Some(Signal::KILL.as_raw()),
        ended_at: sim_support::EPOCH.parse().unwrap(),
        max_rss_kib: 128,
        launch_error: None,
        not_launched: false,
        output_lost: false,
    };
    assert!(sim.spawner.finish(pid, record));
    sim.host.set_start_token(pid, None);
}

fn gate_result(events: &Receiver<Message>) -> GateResult {
    events
        .try_iter()
        .find_map(|message| match message {
            Message::Response(Response::GateFinished { result, .. }) => Some(*result),
            _ => None,
        })
        .expect("gate result")
}

const REACHED: &str = "memory_cap: the kernel killed this step for memory; it reached its limit \
                       of 2 GiB, which `limit` under [steps.unit] in airspace.toml sets";

#[test]
fn a_step_killed_at_a_stated_memory_limit_fails_with_the_limit_and_runs_once() {
    let shared = "memory_cap: the kernel killed this step for memory below any limit of its own; \
                  the jobs of its request may use 1 GiB together (set by the request), and either \
                  they reached that or the machine ran out";
    let cut = "memory_cap: the kernel killed this step for memory; it reached its limit of 1 GiB, \
               which its request sets; [steps.unit] allows 2 GiB";
    let step = "limit = { memory = '2GiB' }";
    let none = RequestOptions::default();
    let one = limits(None, Some(GIB));
    for (lines, asked, events, peak, expected) in [
        (step, none, OWN_LIMIT_KILL, 2 * GIB, REACHED),
        (step, one.clone(), OWN_LIMIT_KILL, GIB, cut),
        ("", one, OUTSIDE_KILL, 600 * MIB, shared),
    ] {
        for restart in [false, true] {
            let sim = sim(FREE);
            declare(&sim, &[("unit", lines), ("other", "")]);
            let inputs = Arc::new(KeptInputs::default());
            let mut engine = sim.open_keeping(&inputs);
            let (id, mut follower) = submit(&sim, &mut engine, &asked);
            for _ in 0..3 {
                sim.tick(&mut engine, 1);
            }
            let started = |command: &str| {
                let spawns = sim.spawner.spawns();
                let index = spawns.iter().position(|spawn| spawn.command == command);
                process(&sim, index.unwrap())
            };
            let (pid, leaf) = started("unit");
            if events == OUTSIDE_KILL {
                groups(&sim).script_usage(&started("other").1, [holding(GIB - peak)]);
                sim.tick(&mut engine, 1);
            }
            kill(&sim, pid, &leaf, events, peak);
            for _ in 0..3 {
                sim.tick(&mut engine, 100);
            }
            if restart {
                drop(engine);
                engine = sim.open_keeping(&inputs);
                follower = engine.attach(id.clone(), None).unwrap();
            }
            sim.finish(started("other").0, 0);
            for _ in 0..3 {
                sim.tick(&mut engine, 100);
            }
            assert_eq!(sim.spawner.spawns().len(), 2, "not run again");
            let result = gate_result(&follower);
            assert_eq!(
                (result.outcome, result.exit_code),
                (Outcome::ResourceInterrupted, 71)
            );
            assert_eq!(
                result.resource_interruptions,
                [ResourceInterruption {
                    step: "unit".into(),
                    shard: 1,
                    kind: "memory_cap".into(),
                    detail: expected.into(),
                }],
                "restart: {restart}"
            );
        }
    }
}

#[test]
fn requested_resources_do_not_make_a_machine_wide_kill_final() {
    let sim = sim(&format!("{FREE}[memory]\nmode = 'enforce'\n"));
    declare(&sim, &[("unit", "request = { memory = '256MiB' }")]);
    let mut engine = sim.open();
    let (_, events) = submit(&sim, &mut engine, &limits(None, Some(3 * GIB)));
    sim.tick(&mut engine, 1);
    for attempt in 0..2 {
        let (pid, leaf) = process(&sim, attempt);
        assert!(groups(&sim).leaves()[&leaf].memory.is_some());
        kill(&sim, pid, &leaf, OUTSIDE_KILL, 8 * MIB);
        for _ in 0..3 {
            sim.tick(&mut engine, 100);
        }
        assert_eq!(sim.spawner.spawns().len(), 2, "exactly one retry");
    }
    assert_eq!(gate_result(&events).outcome, Outcome::ResourceInterrupted);
}

#[test]
fn requested_resources_at_an_earlier_peak_do_not_explain_a_later_kill() {
    let sim = sim(&format!("{FREE}[memory]\nmode = 'enforce'\n"));
    declare(&sim, &[("unit", "request = { memory = '1GiB' }")]);
    let mut engine = sim.open();
    submit(&sim, &mut engine, &limits(None, Some(GIB)));
    sim.tick(&mut engine, 1);
    let (pid, leaf) = process(&sim, 0);
    let low = CgroupUsage {
        memory_peak: Some(GIB),
        ..holding(8 * MIB)
    };
    groups(&sim).script_usage(&leaf, [holding(GIB), low]);
    sim.tick(&mut engine, 100);
    sim.tick(&mut engine, 100);
    kill(&sim, pid, &leaf, OUTSIDE_KILL, GIB);
    for _ in 0..3 {
        sim.tick(&mut engine, 100);
    }
    assert_eq!(sim.spawner.spawns().len(), 2);
}

#[test]
fn a_step_killed_below_its_limit_by_something_else_is_run_again() {
    let sim = sim(FREE);
    declare(&sim, &[("unit", "limit = { memory = '2GiB' }")]);
    let mut engine = sim.open();
    submit(&sim, &mut engine, &RequestOptions::default());
    sim.tick(&mut engine, 1);
    let (pid, leaf) = process(&sim, 0);
    kill(&sim, pid, &leaf, OUTSIDE_KILL, 8 * MIB);
    for _ in 0..3 {
        sim.tick(&mut engine, 100);
    }
    assert_eq!(sim.spawner.spawns().len(), 2);
    let again = process(&sim, 1).1;
    assert_eq!(
        groups(&sim).leaf_limits()[&again],
        group_limits(None, Some(2 * GIB), None),
        "with the same limit"
    );
}

fn holding(anon: u64) -> CgroupUsage {
    CgroupUsage {
        memory_current: anon,
        memory_peak: Some(anon),
        anon,
        ..CgroupUsage::default()
    }
}

#[test]
fn a_job_above_its_request_becomes_the_kernels_first_choice_once() {
    let sim = sim(FREE);
    declare(&sim, &[("unit", "request = { memory = '400MiB' }")]);
    let mut engine = sim.open();
    submit(&sim, &mut engine, &RequestOptions::default());
    sim.tick(&mut engine, 1);
    let (_, leaf) = process(&sim, 0);
    groups(&sim).script_usage(&leaf, [holding(400 * MIB), holding(400 * MIB + 1)]);
    sim.tick(&mut engine, 1);
    assert_eq!(groups(&sim).oom_preferences(), [], "at its request");
    for _ in 0..3 {
        sim.tick(&mut engine, 1);
        assert_eq!(groups(&sim).oom_preferences(), [(leaf.clone(), 600)]);
    }
    assert_eq!(groups(&sim).kills(), [] as [String; 0]);
    assert_eq!(groups(&sim).leaf_limits(), BTreeMap::new());
}

fn learn(sim: &Sim, engine: &mut Engine, peak: u64) {
    let before = sim.spawner.spawns().len();
    let (_, events) = submit(sim, engine, &RequestOptions::default());
    sim.tick(engine, 1);
    let (pid, leaf) = process(sim, before);
    groups(sim).script_usage(&leaf, [holding(peak)]);
    sim.tick(engine, 1);
    sim.finish(pid, 0);
    sim.tick(engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
}

#[test]
fn a_job_that_states_nothing_is_measured_against_its_learned_peak() {
    let sim = sim(FREE);
    declare(&sim, &[("unit", "")]);
    let mut engine = sim.open();
    learn(&sim, &mut engine, 300 * MIB);
    assert_eq!(groups(&sim).oom_preferences(), [], "nothing was known yet");
    submit(&sim, &mut engine, &RequestOptions::default());
    sim.tick(&mut engine, 1);
    let (_, leaf) = process(&sim, 1);
    groups(&sim).script_usage(&leaf, [holding(300 * MIB), holding(300 * MIB + 1)]);
    sim.tick(&mut engine, 1);
    assert_eq!(groups(&sim).oom_preferences(), []);
    sim.tick(&mut engine, 1);
    assert_eq!(groups(&sim).oom_preferences(), [(leaf, 600)]);
}

#[test]
fn gaming_holds_a_job_that_was_heavy_before_and_states_no_memory() {
    const HEAVY: u64 = 16 * GIB / 64;
    for (peak, held) in [(HEAVY, true), (HEAVY - 1, false)] {
        let sim = sim(FREE);
        declare(&sim, &[("unit", "")]);
        let mut engine = sim.open();
        learn(&sim, &mut engine, peak);
        control(
            &mut engine,
            Request::ProfileUse {
                name: "gaming".into(),
                for_ms: None,
                until: None,
            },
        );
        submit(&sim, &mut engine, &RequestOptions::default());
        for _ in 0..3 {
            sim.tick(&mut engine, 100);
        }
        let started = sim.spawner.spawns().len() - 1;
        assert_eq!(started, usize::from(!held), "a peak of {peak}");
        let reasons: Vec<_> = engine.queue().into_iter().map(|wait| wait.reason).collect();
        assert_eq!(reasons, if held { vec!["profile"] } else { vec![] });
    }
}

#[test]
fn a_gate_thread_limit_counts_grants_while_the_host_charges_cpu_requests() {
    let config = format!("{CHARGED}[profiles.desk]\ncpu = 20\n");
    let mut sim = sim(&config);
    let mut facts = Sim::facts();
    facts.threads = 20;
    let mut snapshot = Sim::snapshot(0, 16 * GIB);
    snapshot.cpu_busy = (0..20).map(|cpu| (cpu, 0.0)).collect();
    sim.host = Arc::new(airspace_host::fake::FakeHost::new(facts.clone(), snapshot));
    let mut engine = Engine::open(EngineDeps {
        config: airspace_model::MachineConfig::resolve_with_state_dir(
            Some(&config),
            &facts,
            &sim.state,
        )
        .unwrap(),
        ..sim.deps()
    })
    .unwrap();
    let step = "threads = 1\nrequest = { cpu = 4 }";
    declare(
        &sim,
        &[
            ("a", step),
            ("b", step),
            ("c", step),
            ("d", step),
            ("e", step),
        ],
    );
    let (id, _events) = submit(&sim, &mut engine, &RequestOptions::default());
    control(
        &mut engine,
        Request::Limit {
            id: id.to_string(),
            threads: Some(4),
        },
    );
    for _ in 0..5 {
        sim.tick(&mut engine, 250);
    }
    let status = engine.status();
    assert_eq!(status.queued[0].reason, "gate_limit");
    assert_eq!(status.running.len(), 4);
    assert!(status.running.iter().all(|job| job.threads == 1));
    assert_eq!(status.gates[0].limit, Some(4));

    let (run, _events) = sim.submit_run(&mut engine, 5, 5);
    sim.tick(&mut engine, 250);
    assert!(
        engine
            .queue()
            .iter()
            .any(|job| job.id == run.as_str() && job.reason == "cpu")
    );
    sim.tick(&mut engine, 6_000);
    assert!(
        engine
            .status()
            .running
            .iter()
            .any(|job| job.id == run.as_str())
    );
}

#[test]
fn requested_resources_above_the_default_grant_charge_each_shard_until_the_charge_fades() {
    let sim = sim(CHARGED);
    let step = "request = { cpu = 4 }\nlimit = { cpu = 5, memory = '2GiB' }";
    declare(&sim, &[("a", step), ("b", step), ("c", step)]);
    let mut engine = sim.open();
    let (id, _) = submit(&sim, &mut engine, &RequestOptions::default());
    for _ in 0..5 {
        sim.tick(&mut engine, 1);
    }
    assert_eq!(
        engine.status().running.len(),
        2,
        "two charges fill eight CPUs"
    );
    control(
        &mut engine,
        Request::Limit {
            id: id.to_string(),
            threads: Some(3),
        },
    );
    sim.tick(&mut engine, 6_000);
    assert_eq!(engine.status().running.len(), 3);
    for index in 0..3 {
        let (_, leaf) = process(&sim, index);
        assert_eq!(groups(&sim).leaves()[&leaf].threads, 1);
        assert_eq!(
            groups(&sim).leaf_limits()[&leaf],
            group_limits(Some(5.0), Some(2 * GIB), Some(400))
        );
    }
}

#[test]
fn a_new_shard_is_charged_what_its_step_requests_and_not_its_grant() {
    // Eight threads are free and every step needs four of them to start, so another one starts
    // while eight less the charges is at least four.
    for (request, started) in [
        ("", 2),
        ("request = { cpu = 4 }", 2),
        ("request = { cpu = 2.5 }", 2),
        ("request = { cpu = 2 }", 3),
        ("request = { cpu = 1 }", 5),
        ("request = { cpu = 0.5 }", 9),
    ] {
        let sim = sim(CHARGED);
        let names: Vec<_> = (0..12).map(|index| format!("s{index:02}")).collect();
        let lines = format!("threads = 4\n{request}");
        let steps: Vec<_> = names
            .iter()
            .map(|name| (name.as_str(), lines.as_str()))
            .collect();
        declare(&sim, &steps);
        let mut engine = sim.open();
        submit(&sim, &mut engine, &RequestOptions::default());
        for _ in 0..20 {
            sim.tick(&mut engine, 1);
        }
        assert_eq!(engine.status().running.len(), started, "{request}");
        assert!(engine.status().running.iter().all(|job| job.threads == 4));
        // The charge is gone after one and a half times the start charge, and nothing is used.
        sim.tick(&mut engine, 6_000);
        for _ in 0..20 {
            sim.tick(&mut engine, 1);
        }
        assert!(engine.status().running.len() > started, "{request}");
    }
}

#[test]
fn a_shard_whose_resource_is_being_set_up_is_charged_its_request_too() {
    let sim = sim(CHARGED);
    sim.declaration(
        "version = 1\n[resources.db]\nsetup = 'make {name}'\n\
         [steps.a]\nrun = 'a'\nthreads = 8\nuses = ['db']\nrequest = { cpu = 2 }\n\
         [steps.b]\nrun = 'b'\nthreads = 6\n[gates]\ndefault = ['a', 'b']\n",
    );
    let mut engine = sim.open();
    // Long enough after the engine's start for the charge to be told as an age.
    sim.tick(&mut engine, 60_000);
    submit(&sim, &mut engine, &RequestOptions::default());
    for _ in 0..5 {
        sim.tick(&mut engine, 1);
    }
    let commands: Vec<_> = sim
        .spawner
        .spawns()
        .into_iter()
        .map(|spawn| spawn.command)
        .collect();
    assert_eq!(commands.len(), 2, "{commands:?}");
    assert!(commands[0].starts_with("make "), "{commands:?}");
    assert_eq!(commands[1], "b");
}

fn reading(cpu_ms: u64, memory: u64) -> CgroupUsage {
    CgroupUsage {
        cpu_usage_usec: cpu_ms * 1_000,
        ..holding(memory)
    }
}

const BY_SECOND: &str = "[cpu]\nwindow = '1s'\nstart_charge = '0s'\nheadroom_threads = 0\n\
                         [memory]\nmode = 'shadow'\n[enforcement]\nconflicts = []\n";

fn why(engine: &mut Engine, id: &RequestId) -> Finish {
    let Response::Why { finish, .. } = control(engine, Request::Why { id: id.to_string() }) else {
        panic!("expected why");
    };
    *finish.expect("it finished")
}

#[test]
fn a_run_says_what_it_used() {
    let sim = sim(BY_SECOND);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    let id = submit_run(&sim, &mut engine, (1, 1), None, &limits(Some(4.0), None)).unwrap();
    let _events = engine.attach(id.clone(), None).unwrap();
    sim.tick(&mut engine, 1);
    let (pid, leaf) = process(&sim, 0);
    let readings = [
        reading(1_000, 100 * MIB),
        reading(4_000, 700 * MIB),
        reading(4_500, 50 * MIB),
    ];
    groups(&sim).script_usage(&leaf, readings);
    for _ in 0..3 {
        sim.tick(&mut engine, 1_000);
    }
    sim.finish(pid, 0);
    // The last reading, taken after the end, still counts what came since.
    groups(&sim).script_usage(&leaf, [reading(4_750, 50 * MIB)]);
    sim.tick(&mut engine, 1_000);
    let waited = sim.rows("waits.jsonl");
    let waited_ms = waited
        .iter()
        .filter_map(|row| row["waited_ms"].as_u64())
        .sum();
    let used = UseSummary {
        cpu_seconds: 4.75,
        cpu_peak: 3.0,
        cpu_limit: Some(4.0),
        memory_peak: 700 * MIB,
        waited_ms,
    };
    let recorded = sim
        .rows("ledger.jsonl")
        .into_iter()
        .find(|row| row["rec"]["type"] == "request_finished")
        .unwrap();
    assert_eq!(
        recorded["rec"]["result"]["used"],
        serde_json::to_value(used).unwrap()
    );
    assert_eq!(why(&mut engine, &id).used, Some(used));
    drop(engine);
    assert_eq!(
        why(&mut sim.open(), &id).used,
        Some(used),
        "after a restart"
    );
}

#[test]
fn a_gate_says_what_each_shard_and_all_together_used() {
    for restart in [false, true] {
        let sim = sim(BY_SECOND);
        declare(&sim, &[("a", "limit = { cpu = 2 }"), ("b", "")]);
        let inputs = Arc::new(KeptInputs::default());
        let mut engine = sim.open_keeping(&inputs);
        sim.tick(&mut engine, 1);
        let (id, mut events) = submit(&sim, &mut engine, &limits(Some(6.0), None));
        sim.tick(&mut engine, 1);
        sim.tick(&mut engine, 1);
        let [a, b] = [process(&sim, 0), process(&sim, 1)];
        // Each uses two CPUs at its busiest, in different seconds, and three together.
        let of_a = [reading(2_000, 100 * MIB), reading(3_000, 200 * MIB)];
        let of_b = [reading(500, 300 * MIB), reading(2_500, 400 * MIB)];
        groups(&sim).script_usage(&a.1, of_a);
        groups(&sim).script_usage(&b.1, of_b);
        for _ in 0..2 {
            sim.tick(&mut engine, 1_000);
        }
        for process in [&a, &b] {
            sim.finish(process.0, 1);
            sim.tick(&mut engine, 1_000);
            if restart && process.0 == a.0 {
                drop(engine);
                engine = sim.open_keeping(&inputs);
                events = engine.attach(id.clone(), None).unwrap();
            }
        }
        sim.tick(&mut engine, 1_000);
        let result = gate_result(&events);
        let used: Vec<_> = result
            .steps
            .iter()
            .map(|step| (step.shards[0].used.unwrap(), step.shards[0].waits.clone()))
            .collect();
        // A daemon that took over after the busiest second knows only the average: 2.5 seconds of
        // processor time in the 3 seconds that the command took.
        let peak_of_b = if restart { 2.5 / 3.0 } else { 2.0 };
        for ((used, waits), (cpu_seconds, cpu_peak, cpu_limit, memory_peak)) in used
            .iter()
            .zip([(3.0, 2.0, 2.0, 200 * MIB), (2.5, peak_of_b, 6.0, 400 * MIB)])
        {
            assert!((used.cpu_peak - cpu_peak).abs() < 0.01, "{used:?}");
            assert_eq!(
                *used,
                UseSummary {
                    cpu_seconds,
                    cpu_peak: used.cpu_peak,
                    cpu_limit: Some(cpu_limit),
                    memory_peak,
                    waited_ms: waits.iter().map(|wait| wait.ms).sum(),
                },
                "restart: {restart}"
            );
        }
        let finish = why(&mut engine, &id);
        let of_shards: Vec<_> = finish.shards.iter().map(|shard| shard.used).collect();
        assert_eq!(of_shards, [Some(used[0].0), Some(used[1].0)]);
        if restart {
            continue;
        }
        let all = finish.used.unwrap();
        assert!((all.cpu_peak - 3.0).abs() < 0.01, "{all:?}");
        assert_eq!(
            all,
            UseSummary {
                cpu_seconds: 5.5,
                cpu_peak: all.cpu_peak,
                cpu_limit: Some(6.0),
                memory_peak: 600 * MIB,
                waited_ms: result.waited_ms,
            }
        );
    }
}

#[test]
fn a_job_that_never_ran_says_nothing_of_its_use() {
    let sim = sim(FREE);
    let mut engine = sim.open();
    let id = submit_run(&sim, &mut engine, (1, 1), None, &limits(Some(1.0), None)).unwrap();
    control(&mut engine, Request::Cancel { id: id.to_string() });
    sim.tick(&mut engine, 1);
    let finish = why(&mut engine, &id);
    assert_eq!((finish.outcome, finish.used), (Outcome::Cancelled, None));
}

#[test]
fn shim_entry() {
    let args: Vec<OsString> = std::env::args_os().collect();
    if let Some(marker) = args.iter().position(|arg| arg == "__shim") {
        std::process::exit(airspace_host::shim_main(args.into_iter().skip(marker + 1)));
    }
}

const PRIVATE_UNIT: &str = "aspc-step-limits-test.service";
const PRIVATE_HOLDER: &str = "aspc-step-limits-test-jobs.service";

struct OwnGroup {
    holder: UnitFacts,
}

impl UnitManager for OwnGroup {
    fn show(&self, unit: &str) -> Result<UnitFacts, ManagerError> {
        Ok(match unit {
            PRIVATE_HOLDER => self.holder.clone(),
            PRIVATE_UNIT => UnitFacts {
                load: "loaded".into(),
                active: "active".into(),
                main_pid: std::process::id(),
                invocation: "daemon".into(),
                ..UnitFacts::default()
            },
            other => panic!("asked about {other}"),
        })
    }

    fn start(&self, unit: &str) -> Result<(), ManagerError> {
        panic!("started {unit}");
    }
}

fn delegated_group() -> Result<String, String> {
    use std::os::unix::fs::MetadataExt as _;
    let own = fs::read_to_string("/proc/self/cgroup").map_err(|error| error.to_string())?;
    let own = own.lines().find_map(|line| line.strip_prefix("0::"));
    let own = own.ok_or("no control group of version 2")?.to_owned();
    let folder = Path::new("/sys/fs/cgroup").join(own.trim_start_matches('/'));
    // A job's group ends in the job's name, so this leaves the groups of a running airspace alone.
    let unit = own.rsplit('/').next().unwrap_or_default();
    if !matches!(unit.rsplit_once('.'), Some((_, "scope" | "service"))) {
        return Err(format!("{own} is not the group of a unit"));
    }
    rustix::fs::access(&folder, rustix::fs::Access::WRITE_OK)
        .map_err(|error| format!("{own} is not writable: {error}"))?;
    let shown = std::process::Command::new("/usr/bin/systemctl")
        .args(["--user", "show", "-p", "Delegate", "--value", "--", unit])
        .output()
        .map_err(|error| error.to_string())?;
    if shown.stdout.trim_ascii() != b"yes" {
        return Err(format!("{own} does not have Delegate=yes"));
    }
    let pid = std::process::id().to_string();
    let inside = fs::read_to_string(folder.join("cgroup.procs")).unwrap_or_default();
    if inside.trim() != pid {
        return Err(format!("{own} holds other processes too"));
    }
    let uid = fs::metadata(&folder)
        .map_err(|error| error.to_string())?
        .uid();
    if uid != airspace_host::user_id() {
        return Err(format!("{own} belongs to another user"));
    }
    let write = |path: &str, text: &str| {
        fs::write(folder.join(path), text).map_err(|error| format!("{own}/{path}: {error}"))
    };
    for name in ["test", PRIVATE_HOLDER] {
        fs::create_dir_all(folder.join(name)).map_err(|error| error.to_string())?;
    }
    write("test/cgroup.procs", &pid)?;
    write("cgroup.subtree_control", "+cpu +memory +pids")?;
    Ok(format!("{own}/{PRIVATE_HOLDER}"))
}

fn real_engine(sim: &Sim, group: String) -> Engine {
    use std::os::unix::fs::MetadataExt as _;
    let inode = fs::metadata(format!("/sys/fs/cgroup{group}"))
        .unwrap()
        .ino();
    let holder = UnitFacts {
        load: "loaded".into(),
        active: "active".into(),
        delegate: true,
        control_group: Some(group),
        inode: Some(inode),
        invocation: "holder".into(),
        main_pid: 0,
        limits: Vec::new(),
    };
    let groups = HolderGroups::for_service(
        PRIVATE_UNIT,
        std::process::id(),
        sim.dir.path(),
        Arc::new(OwnGroup { holder }),
    );
    let entry = [
        "shim_entry",
        "--exact",
        "--quiet",
        "--nocapture",
        "--test-threads=1",
        "--",
        "__shim",
    ];
    let host = Arc::new(LinuxHost::with_roots(
        "/proc",
        "/sys",
        ShimProgram {
            program: std::env::current_exe().unwrap(),
            args: entry.map(OsString::from).to_vec(),
        },
    ));
    Engine::open(EngineDeps {
        cgroups: Some(Arc::new(groups)),
        spawner: host.clone(),
        host,
        clock: Arc::new(SystemClock::new()),
        ..sim.deps()
    })
    .unwrap()
}

#[test]
fn a_real_step_reads_its_own_limits_from_the_kernel() {
    let group = match delegated_group() {
        Ok(group) => group,
        Err(why) => {
            eprintln!("skipped: no delegated control group to work in: {why}");
            return;
        }
    };
    let sim = Sim::new(FREE, None);
    sim.declaration(
        "version = 1\n[steps.unit]\nrun = 'cat /proc/self/cgroup > group; \
         cd /sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup) && \
         cat cpu.max memory.max memory.swap.max cpu.weight ../cpu.max ../memory.max'\n\
         request = { cpu = 0.5 }\nlimit = { cpu = 1.5, memory = \"64MiB\" }\n\
         [gates]\ndefault = ['unit']\n",
    );
    let mut engine = real_engine(&sim, group);
    let mut request = sim.gate(Guard::Off);
    let Request::SubmitGate { env, .. } = &mut request else {
        unreachable!()
    };
    env.insert("PATH".into(), "/usr/bin:/bin".into());
    for (key, path) in [
        ("AIRSPACE_STATE_DIR", sim.state.clone()),
        ("AIRSPACE_SOCKET", sim.dir.path().join("aspc.sock")),
        ("AIRSPACE_CONFIG", sim.config.clone()),
    ] {
        env.insert(key.into(), path.display().to_string());
    }
    let id = engine
        .submit_gate_with(request, &limits(Some(2.0), Some(GIB)))
        .unwrap();
    let events = engine.attach(id, None).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let result = loop {
        engine.tick().unwrap();
        let result = events.try_iter().find_map(|message| match message {
            Message::Response(Response::GateFinished { result, .. }) => Some(*result),
            _ => None,
        });
        if let Some(result) = result {
            break result;
        }
        let waits = engine.queue();
        assert!(
            Instant::now() < deadline,
            "the step did not finish: {waits:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    let shard = &result.steps[0].shards[0];
    let log = fs::read_to_string(&shard.log).unwrap();
    assert_eq!(result.outcome, Outcome::Passed, "{log}");
    let shown: Vec<_> = log
        .lines()
        .filter(|line| !line.is_empty() && *line != "running 1 test")
        .collect();
    assert_eq!(
        shown,
        [
            "150000 100000",
            "67108864",
            "0",
            "50",
            "200000 100000",
            "1073741824"
        ]
    );
    assert_eq!(shard.used.unwrap().cpu_limit, Some(1.5));
}

#[test]
fn a_limited_job_waits_while_its_group_is_another_ones() {
    let sim = sim(FREE);
    declare(&sim, &[("unit", "limit = { cpu = 1 }")]);
    let state = HolderState::Refused("another daemon already uses it".into());
    groups(&sim).set_holder(state);
    let mut engine = sim.open();
    submit(&sim, &mut engine, &RequestOptions::default());
    sim.tick(&mut engine, 1);
    let wait = &engine.queue()[0];
    assert_eq!(wait.reason, "cpu");
    assert!(
        wait.detail.starts_with("no CPU limit can be set: ")
            && wait.detail.contains("another daemon already uses it"),
        "{}",
        wait.detail
    );
    groups(&sim).set_holder(HolderState::Ready(fake_holder_id()));
    for _ in 0..3 {
        sim.tick(&mut engine, 30_000);
    }
    assert_eq!(sim.spawner.spawns().len(), 1);
}

#[test]
fn a_limit_that_cannot_be_set_is_no_missed_start() {
    let sim = sim(&format!("{FREE}[sampler]\nhistory_interval = '1ms'\n"));
    declare(&sim, &[("unit", "limit = { cpu = 1 }")]);
    let state = HolderState::Refused("another daemon already uses it".into());
    groups(&sim).set_holder(state);
    let mut engine = sim.open();
    submit(&sim, &mut engine, &RequestOptions::default());
    sim.tick(&mut engine, 1_000);
    sim.tick(&mut engine, 1_000);
    assert!(
        engine.queue()[0]
            .detail
            .starts_with("no CPU limit can be set")
    );
    let rows = sim.rows("utilisation.jsonl");
    assert_ne!(rows.len(), 0);
    for row in rows {
        assert_eq!(row["idle_waiting_ms"], 0);
        assert_eq!(row["missed_starts"], serde_json::json!({}));
    }
}

#[test]
fn an_older_plan_without_limits_keeps_its_original_resources() {
    let sim = sim(FREE);
    declare(&sim, &[("unit", "mem = '400MiB'")]);
    let inputs = Arc::new(KeptInputs::default());
    let mut engine = sim.open_keeping(&inputs);
    let (id, _events) = submit(&sim, &mut engine, &RequestOptions::default());
    drop(engine);
    assert!(
        !sim.state
            .join("runs")
            .join(id.as_str())
            .join("limits.json")
            .exists()
    );
    declare(&sim, &[("unit", "limit = { cpu = 1 }")]);
    let mut engine = sim.open_keeping(&inputs);
    let events = engine.attach(id, None).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(groups(&sim).leaf_limits(), BTreeMap::new());
    sim.finish(sim.spawner.spawns()[0].pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
}

#[test]
fn a_gate_cannot_raise_the_limits_of_its_parent_run() {
    let sim = sim(TOGETHER);
    declare(&sim, &[("unit", "threads = '1..6'")]);
    let mut engine = sim.open();
    let parent = submit_run(
        &sim,
        &mut engine,
        (1, 1),
        None,
        &limits(Some(2.0), Some(GIB)),
    )
    .unwrap();
    sim.tick(&mut engine, 1);
    let job = engine
        .status()
        .running
        .into_iter()
        .find(|entry| entry.id == parent.as_str())
        .unwrap()
        .job;
    let mut options = limits(Some(6.0), Some(2 * GIB));
    options.parent_job = Some(job);
    let (id, _events) = submit(&sim, &mut engine, &options);
    sim.tick(&mut engine, 1);
    assert_eq!(
        groups(&sim).request_limits()[id.as_str()],
        group_limits(Some(2.0), Some(GIB), None)
    );
    assert_eq!(
        engine
            .status()
            .running
            .iter()
            .find(|entry| entry.id == id.as_str())
            .unwrap()
            .threads,
        2
    );
}

#[test]
fn a_short_status_counts_measured_use_across_all_running_jobs() {
    let sim = sim(CHARGED);
    declare(&sim, &[("a", "threads = 3"), ("b", "threads = 3")]);
    let mut engine = sim.open();
    let (_, _events) = submit(&sim, &mut engine, &RequestOptions::default());
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(engine.status().running.len(), 2);
    for (index, cpu_ms, anon) in [(0, 250, 100 * MIB), (1, 500, 200 * MIB)] {
        let (_, leaf) = process(&sim, index);
        groups(&sim).script_usage(
            &leaf,
            [CgroupUsage {
                shmem: 10 * MIB,
                memory_current: GIB,
                ..reading(cpu_ms, anon)
            }],
        );
    }
    sim.tick(&mut engine, 1_000);
    let Response::Status(doc) = control(
        &mut engine,
        Request::StatusPage {
            section: None,
            after: None,
            limit: 1,
        },
    ) else {
        panic!("expected status")
    };
    assert_eq!(doc.running.len(), 1);
    assert_eq!(doc.facts.cpu_used, Some(0.75));
    assert_eq!(doc.facts.memory_used, Some(320 * MIB));
}

#[test]
fn a_limited_job_waits_for_the_jobs_service() {
    let sim = sim(FREE);
    groups(&sim).set_holder(HolderState::NotActive);
    declare(&sim, &[("unit", "limit = { cpu = 4 }")]);
    let mut engine = sim.open();
    submit(&sim, &mut engine, &RequestOptions::default());
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns(), []);
    assert!(engine.queue()[0].detail.contains("NotActive"));
    groups(&sim).set_holder(HolderState::Ready(fake_holder_id()));
    sim.tick(&mut engine, 5_000);
    assert_eq!(sim.spawner.spawns().len(), 1);
}

#[test]
fn eight_cpus_are_shared_across_the_gate() {
    let sim = sim(TOGETHER);
    declare(
        &sim,
        &[
            ("a", "threads = 5"),
            ("b", "threads = '1..8'"),
            ("c", "threads = 1"),
        ],
    );
    let mut engine = sim.open();
    let (id, _events) = submit(&sim, &mut engine, &limits(Some(8.0), None));
    for _ in 0..5 {
        sim.tick(&mut engine, 1);
    }
    assert_eq!(groups(&sim).request_limits()[id.as_str()].cpus, Some(8.0));
    assert_eq!(granted(&engine), by_step(&[("a", 5), ("b", 3)]));
    assert_eq!(engine.queue()[0].reason, "gate_limit");
}
