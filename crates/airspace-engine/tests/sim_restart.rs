mod sim_support;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};

use airspace_engine::{Engine, EngineDeps, InputError, InputStore};
use airspace_host::fake::{FakeCgroups, FakeSpawn, fake_holder_id};
use airspace_host::{
    CgroupLeaf, CgroupSupport, CgroupUsage, Cgroups, Controllers, HolderId, HolderState, HostError,
    LeafId, LeafSettings, MemoryLimits, ProtectedFile, Signal, StartToken,
};
use airspace_model::RequestId;
use airspace_proto::{EnforcementState, Guard, Message, Outcome, Request, Response};
use serde_json::json;
use sim_support::{Sim, control, outcome};

const DELEGATED: CgroupSupport = CgroupSupport {
    controllers: Controllers {
        cpu: true,
        memory: true,
        pids: true,
    },
    can_create_child: true,
};
const ENFORCED: &str = "[enforcement]\nconflicts = []\n";
const ADVISORY: &str = "[enforcement]\nmode = 'advisory'\nconflicts = []\n";
/// A setup, one step and a teardown.
const WITH_HOOKS: &str = "version = 1\n[resources.db]\nsetup = 'make {name}'\n\
     teardown = 'drop {name}'\n[steps.unit]\nrun = 'unit'\nuses = ['db']\nthreads = 2\n[gates]\n\
     default = ['unit']\n";

fn recorded_group() -> serde_json::Value {
    json!({
        "path": "/fake-cgroup/airspace-jobs.service",
        "inode": 4242,
        "invocation": "fake-invocation",
    })
}

/// The command's leaf, after checking that its shim went to the group for shims.
fn placed(sim: &Sim, spawn: &FakeSpawn) -> String {
    let groups = sim.groups.as_ref().unwrap();
    assert!(groups.is_shims_group(spawn.shim_procs.as_ref().unwrap()));
    let leaf = spawn.cgroup_procs.as_ref().unwrap();
    assert!(!groups.is_shims_group(leaf));
    groups.leaf_of(leaf).unwrap()
}

#[derive(Default)]
struct Held(Mutex<BTreeMap<String, Arc<ProtectedFile>>>);

impl InputStore for Held {
    fn put(&self, name: &str, file: ProtectedFile) -> Result<(), InputError> {
        self.0.lock().unwrap().insert(name.into(), Arc::new(file));
        Ok(())
    }

    fn get(&self, name: &str) -> Option<Arc<ProtectedFile>> {
        self.0.lock().unwrap().get(name).cloned()
    }

    fn release(&self, name: &str) {
        assert!(self.0.lock().unwrap().remove(name).is_some(), "{name}");
    }

    fn names(&self) -> Vec<String> {
        self.0.lock().unwrap().keys().cloned().collect()
    }
}

fn start_records(sim: &Sim) -> Vec<serde_json::Value> {
    sim.rows("ledger.jsonl")
        .into_iter()
        .map(|row| row["rec"].clone())
        .filter(|record| record["type"] == "job_started")
        .collect()
}

fn start_record(sim: &Sim) -> serde_json::Value {
    start_records(sim).remove(0)
}

#[test]
fn live_job_is_adopted_and_real_exit_is_delivered_once() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    let (id, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    drop(engine);

    let mut engine = sim.open();
    let events = engine.attach(id.clone(), Some(sim.stdio())).unwrap();
    assert_eq!(engine.status().running[0].id, id.as_str());
    let (waiting, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(
        (
            engine.queue()[0].id.as_str(),
            engine.queue()[0].reason.as_str()
        ),
        (waiting.as_str(), "reconciling")
    );
    sim.finish(1000, 17);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Failed, 17));
    assert!(events.try_iter().next().is_none());
    assert_eq!(sim.spawner.spawns().len(), 2);
    drop(engine);

    let mut engine = sim.open();
    assert_eq!(
        outcome(&engine.attach(id, None).unwrap()),
        (Outcome::Failed, 17)
    );
}

#[test]
fn exit_present_at_open_wins_over_missing_token() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    let (id, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    sim.finish(1000, 23);
    drop(engine);
    let mut engine = sim.open();
    assert_eq!(
        outcome(&engine.attach(id, None).unwrap()),
        (Outcome::Failed, 23)
    );
    assert_eq!(sim.spawner.spawns().len(), 1);
}

#[test]
fn foreign_boot_or_recycled_token_reports_lost_and_never_signals() {
    for token in [
        None,
        Some(StartToken {
            boot_id: "other-boot".into(),
            starttime: 1000,
        }),
        Some(StartToken {
            boot_id: "fake-boot".into(),
            starttime: 999,
        }),
    ] {
        let sim = Sim::new("", None);
        let mut engine = sim.open();
        sim.tick(&mut engine, 1);
        let (id, _) = sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, 1);
        sim.host.set_start_token(1000, token);
        drop(engine);
        let mut engine = sim.open();
        assert_eq!(
            outcome(&engine.attach(id, None).unwrap()),
            (Outcome::Error, 70)
        );
        assert_eq!(
            sim.spawner.signals(),
            [] as [(u32, airspace_host::Signal); 0]
        );
        assert_eq!(sim.spawner.spawns().len(), 1);
    }
}

#[test]
fn a_gate_has_the_time_after_a_restart_that_was_left_of_its_deadline() {
    let sim = Sim::new("", None);
    sim.declaration("version = 1\n[steps.unit]\nrun = 'unit'\n[gates]\ndefault = ['unit']\n");
    let mut engine = sim.open();
    let mut request = sim.gate(Guard::Off);
    let Request::SubmitGate { deadline_ms, .. } = &mut request else {
        unreachable!()
    };
    *deadline_ms = Some(20_000);
    let id = engine.submit_gate(request).unwrap();
    sim.tick(&mut engine, 0);
    sim.tick(&mut engine, 4_000);
    drop(engine);
    sim.clock.advance(std::time::Duration::from_secs(9));

    let mut engine = sim.open();
    let events = engine.attach(id, None).unwrap();
    sim.tick(&mut engine, 4_000);
    sim.tick(&mut engine, 2_999);
    assert_eq!(sim.spawner.signals(), []);
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.signals(), [(1000, Signal::TERM)]);
    sim.finish(1000, 143);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Deadline, 124));
}

#[test]
fn reconcile_releases_admission_after_thirty_seconds() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    drop(engine);
    let mut engine = sim.open();
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 29_999);
    assert_eq!(engine.queue()[0].reason, "reconciling");
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 2);
}

#[test]
fn absent_controller_and_disabled_child_creation_each_prevent_prepare() {
    for (controllers, can_create_child, reason) in [
        (
            Controllers {
                cpu: false,
                memory: true,
                pids: true,
            },
            true,
            "cpu",
        ),
        (
            Controllers {
                cpu: true,
                memory: false,
                pids: true,
            },
            true,
            "memory",
        ),
        (
            Controllers {
                cpu: true,
                memory: true,
                pids: false,
            },
            true,
            "pids",
        ),
        (
            Controllers {
                cpu: true,
                memory: true,
                pids: true,
            },
            false,
            "child",
        ),
    ] {
        let sim = Sim::new(
            "[enforcement]\nconflicts = []\n",
            Some(CgroupSupport {
                controllers,
                can_create_child,
            }),
        );
        let engine = sim.open();
        assert_eq!(
            engine.status().enforcement.state,
            EnforcementState::Advisory
        );
        assert!(engine.status().enforcement.reason.contains(reason));
        assert!(!sim.groups.as_ref().unwrap().prepared());
    }
}

#[test]
fn delegated_controllers_create_leaf_without_memory_limits_in_shadow() {
    let sim = Sim::new(
        "[memory]\nunstated_ceiling = 'off'\n[enforcement]\nconflicts = []\n",
        Some(CgroupSupport {
            controllers: Controllers {
                cpu: true,
                memory: true,
                pids: true,
            },
            can_create_child: true,
        }),
    );
    let mut engine = sim.open();
    assert_eq!(engine.status().enforcement.state, EnforcementState::Cgroup);
    sim.tick(&mut engine, 1);
    sim.submit_run(&mut engine, 2, 2);
    sim.tick(&mut engine, 1);
    let groups = sim.groups.as_ref().unwrap();
    assert_eq!(
        groups.leaves().into_values().collect::<Vec<_>>(),
        [airspace_host::LeafSettings {
            threads: 2,
            memory: None
        }]
    );
    sim.finish(1000, 0);
    sim.tick(&mut engine, 1);
    assert!(groups.leaves().is_empty());
    assert_eq!(groups.removed().len(), 1);
}

#[test]
fn adopted_shard_finishes_but_next_step_requires_resubmission() {
    for stored in [false, true] {
        next_step_after_an_adopted_shard(stored);
    }
}

fn next_step_after_an_adopted_shard(stored: bool) {
    let sim = Sim::new("", None);
    let store = Arc::new(Held::default());
    let open = || {
        if stored {
            Engine::open_with_inputs(sim.deps(), store.clone()).unwrap()
        } else {
            sim.open()
        }
    };
    sim.declaration("version = 1\n[steps.first]\nrun = 'first'\n[steps.next]\nrun = 'original-next'\nneeds = ['first']\n[gates]\ndefault = ['next']\n");
    let mut engine = open();
    let id = engine
        .submit_gate(sim.gate(airspace_proto::Guard::Off))
        .unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns()[0].command, "first");
    drop(engine);

    sim.declaration(
        "version = 1\n[steps.current]\nrun = 'changed'\n[gates]\ndefault = ['current']\n",
    );
    let mut engine = open();
    let events = engine.attach(id, None).unwrap();
    sim.finish(1000, 0);
    sim.tick(&mut engine, 1);
    if stored {
        assert_eq!(sim.spawner.spawns()[1].command, "original-next");
        sim.finish(1001, 0);
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events), (Outcome::Passed, 0));
        assert_eq!(sim.spawner.spawns().len(), 2);
        return;
    }
    assert_eq!(sim.spawner.spawns().len(), 1);
    assert_eq!(outcome(&events), (Outcome::ResourceInterrupted, 71));
    assert!(
        sim.rows("ledger.jsonl")
            .iter()
            .any(|row| row["rec"]["result"].to_string().contains("resubmit"))
    );
}

#[test]
fn lost_shard_is_never_relaunched_from_disk() {
    for rerunnable in [false, true] {
        let sim = Sim::new("", None);
        sim.declaration(&format!("version = 1\n[steps.unit]\nrun = 'unit'\nrerunnable = {rerunnable}\n[gates]\ndefault = ['unit']\n"));
        let mut engine = sim.open();
        let id = engine
            .submit_gate(sim.gate(airspace_proto::Guard::Off))
            .unwrap();
        sim.tick(&mut engine, 1);
        drop(engine);
        sim.host.set_start_token(1000, None);
        let mut engine = sim.open();
        let events = engine.attach(id, None).unwrap();
        sim.tick(&mut engine, 1);
        assert_eq!(
            sim.spawner.signals(),
            [] as [(u32, airspace_host::Signal); 0]
        );
        assert_eq!(sim.spawner.spawns().len(), 1);
        assert_eq!(outcome(&events), (Outcome::ResourceInterrupted, 71));
    }
}

#[test]
fn the_rerun_of_a_lost_shard_survives_a_restart() {
    let sim = Sim::new(ENFORCED, Some(DELEGATED));
    sim.declaration(
        "version = 1\n[steps.unit]\nrun = 'unit'\nrerunnable = true\n[gates]\ndefault = ['unit']\n",
    );
    let mut engine = sim.open();
    let id = engine
        .submit_gate(sim.gate(airspace_proto::Guard::Off))
        .unwrap();
    sim.tick(&mut engine, 1);
    let leaf = placed(&sim, &sim.spawner.spawns()[0]);
    assert!(sim.spawner.lose_shim(1000));
    sim.host.set_start_token(1000, None);
    sim.tick(&mut engine, 100);
    sim.tick(&mut engine, 100);
    assert_eq!(sim.spawner.spawns().len(), 1);
    let groups = sim.groups.as_ref().unwrap();
    groups.set_leaf_populated(&leaf, Some(false));
    sim.tick(&mut engine, 100);
    sim.tick(&mut engine, 100);
    assert_eq!(sim.spawner.spawns().len(), 2);
    drop(engine);

    let mut engine = sim.open();
    let events = engine.attach(id, None).unwrap();
    sim.finish(sim.spawner.spawns()[1].pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
}

#[test]
fn restart_waits_for_running_setup_before_tearing_down_its_instance() {
    for stored in [false, true] {
        a_running_setup_across_a_restart(stored);
    }
}

/// With its inputs stored the shard goes on; without them there is only the teardown to wait for.
fn a_running_setup_across_a_restart(stored: bool) {
    let sim = Sim::new("", None);
    let store = Arc::new(Held::default());
    let open = || {
        if stored {
            Engine::open_with_inputs(sim.deps(), store.clone()).unwrap()
        } else {
            sim.open()
        }
    };
    sim.declaration(WITH_HOOKS);
    let mut engine = open();
    let id = engine
        .submit_gate(sim.gate(airspace_proto::Guard::Off))
        .unwrap();
    sim.spawner.set_next_stdout("RESOURCE_DSN=lease\n");
    sim.tick(&mut engine, 1);
    let setup = &sim.spawner.spawns()[0];
    let name = setup.command.strip_prefix("make ").unwrap();
    drop(engine);

    let mut engine = open();
    let events = engine.attach(id, None).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 1);
    assert_eq!(engine.queue().len(), 0);
    if stored {
        sim.finish(setup.pid, 0);
        sim.tick(&mut engine, 1);
        let shard = &sim.spawner.spawns()[1];
        assert_eq!(shard.command, "unit");
        assert_eq!(shard.env["RESOURCE_DSN"], "lease");
        assert_eq!(shard.env["AIRSPACE_THREADS"], "2");
        sim.finish(shard.pid, 0);
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events), (Outcome::Passed, 0));
        assert_eq!(sim.spawner.spawns().len(), 2);
        return;
    }
    assert_eq!(outcome(&events), (Outcome::ResourceInterrupted, 71));
    sim.finish(setup.pid, 0);
    sim.tick(&mut engine, 1);
    let spawns = sim.spawner.spawns();
    assert_eq!(spawns.len(), 2);
    assert_eq!(spawns[1].command, format!("drop {name}"));
    sim.finish(spawns[1].pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 2);
}

#[test]
fn a_start_record_names_the_leaf_and_the_group_it_belongs_to() {
    let sim = Sim::new(ENFORCED, Some(DELEGATED));
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    let (request, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    let spawn = &sim.spawner.spawns()[0];
    let leaf = placed(&sim, spawn);
    let job = &spawn.env["AIRSPACE_JOB_ID"];
    assert_eq!(leaf, format!("req-{request}/{job}"));
    let record = start_record(&sim);
    assert_eq!(record["leaf"], json!(leaf));
    assert_eq!(record["group"], recorded_group());
}

#[test]
fn without_a_ready_holder_a_job_has_no_group_and_its_record_names_none() {
    for holder in [
        HolderState::Absent,
        HolderState::NotActive,
        HolderState::Unknown,
        HolderState::Refused("another daemon already uses it".into()),
    ] {
        let sim = Sim::new(ENFORCED, Some(DELEGATED));
        let groups = sim.groups.as_ref().unwrap();
        groups.set_holder(holder.clone());
        let mut engine = sim.open();
        assert_eq!(
            engine.status().enforcement.state,
            EnforcementState::Advisory
        );
        sim.tick(&mut engine, 1);
        let (_, events) = sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, 1);
        let spawn = &sim.spawner.spawns()[0];
        assert_eq!(
            (&spawn.cgroup_procs, &spawn.shim_procs),
            (&None, &None),
            "{holder:?}"
        );
        assert!(groups.leaves().is_empty() && !groups.prepared());
        let record = start_record(&sim);
        assert_eq!(record["leaf"], json!(null));
        assert_eq!(record.get("group"), None);
        sim.finish(1000, 0);
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events), (Outcome::Passed, 0));
    }
}

/// Every command of a gate has its own leaf with a weight and without limits, although the machine
/// has a memory ceiling for enforced jobs.
fn assert_advisory_leaves(sim: &Sim, engine: &mut airspace_engine::Engine, reason: &str) {
    let groups = sim.groups.as_ref().unwrap();
    let earlier = sim.spawner.spawns().len();
    sim.declaration(WITH_HOOKS);
    let request = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let events = engine.attach(request.clone(), None).unwrap();
    let mut leaves = Vec::new();
    // An idle instance is torn down after ten minutes.
    for (command, wait, threads) in [("make ", 1, 1), ("unit", 1, 2), ("drop ", 600_001, 1)] {
        sim.tick(engine, 1);
        sim.tick(engine, wait);
        let enforcement = engine.status().enforcement;
        assert_eq!(enforcement.state, EnforcementState::Advisory);
        assert!(enforcement.reason.contains(reason), "{enforcement:?}");
        let spawn = sim.spawner.spawns()[earlier + leaves.len()].clone();
        assert!(spawn.command.starts_with(command), "{}", spawn.command);
        let leaf = placed(sim, &spawn);
        assert_eq!(
            groups.leaves().get(&leaf),
            Some(&LeafSettings {
                threads,
                memory: None
            }),
            "{command}"
        );
        leaves.push(leaf);
        sim.finish(spawn.pid, 0);
    }
    sim.tick(engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
    let own = format!("req-{request}/");
    assert!(leaves[..2].iter().all(|leaf| leaf.starts_with(&own)));
    assert!(leaves[0] != leaves[1] && !leaves[2].starts_with(&own));
    assert!(groups.leaves().is_empty());
}

#[test]
fn with_a_ready_holder_an_advisory_job_set_in_the_config_has_a_leaf_without_limits() {
    let sim = Sim::new(ADVISORY, Some(DELEGATED));
    let groups = sim.groups.as_ref().unwrap();
    groups.set_holder(HolderState::Ready(fake_holder_id()));
    let mut engine = sim.open();
    assert_advisory_leaves(&sim, &mut engine, "configured advisory");
}

#[test]
fn with_a_ready_holder_a_job_beside_another_scheduler_has_a_leaf_without_limits() {
    let folder = tempfile::tempdir().unwrap();
    let (_open, socket) = sim_support::socket_path(&folder.path().join("other.sock"));
    let _listener = UnixListener::bind(&socket).unwrap();
    let config = format!(
        "[enforcement]\nconflicts = [{{name = 'other', socket = '{}'}}]\n",
        socket.display()
    );
    let sim = Sim::new(&config, Some(DELEGATED));
    let groups = sim.groups.as_ref().unwrap();
    groups.set_holder(HolderState::Ready(fake_holder_id()));
    let mut engine = sim.open();
    assert_advisory_leaves(&sim, &mut engine, "conflicting scheduler other answers");
}

#[test]
fn once_the_holder_is_ready_a_job_beside_an_older_advisory_one_has_limits() {
    let config = "[enforcement]\nrecheck = '1ms'\nconflicts = []\n";
    let sim = Sim::new(config, Some(DELEGATED));
    let groups = sim.groups.as_ref().unwrap();
    groups.set_holder(HolderState::NotActive);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns()[0].cgroup_procs, None);
    groups.set_holder(HolderState::Ready(fake_holder_id()));
    sim.tick(&mut engine, 1);
    let mut request = sim.run(2, 2, false, true);
    let Request::SubmitRun { mem_bytes, .. } = &mut request else {
        unreachable!()
    };
    *mem_bytes = Some(64 << 20);
    engine.submit_run(request, sim.stdio()).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(engine.status().running.len(), 2);
    let leaf = placed(&sim, &sim.spawner.spawns()[1]);
    let memory = Some(MemoryLimits {
        max_bytes: 576 << 20,
        swap_max_bytes: 0,
    });
    assert_eq!(
        groups.leaves().get(&leaf),
        Some(&LeafSettings { threads: 2, memory })
    );
}

#[test]
fn an_advisory_job_with_a_leaf_is_still_stopped_by_term_and_then_kill() {
    let sim = Sim::new(
        &format!("{ADVISORY}[stop]\ngrace = '10ms'\n"),
        Some(DELEGATED),
    );
    let groups = sim.groups.as_ref().unwrap();
    groups.set_holder(HolderState::Ready(fake_holder_id()));
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    let (id, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(groups.leaves().len(), 1);
    drop(engine);

    let mut engine = sim.open();
    engine.cancel(id).unwrap();
    assert_eq!(sim.spawner.signals(), [(1000, Signal::TERM)]);
    sim.tick(&mut engine, 10);
    assert_eq!(
        sim.spawner.signals(),
        [(1000, Signal::TERM), (1000, Signal::KILL)]
    );
    assert_eq!(groups.kills(), [] as [String; 0]);
}

#[test]
fn an_adopted_job_is_stopped_through_its_leaf_only_while_its_group_is_the_recorded_one() {
    for (inode, same) in [(4242, true), (4243, false)] {
        let sim = Sim::new(ENFORCED, Some(DELEGATED));
        let groups = sim.groups.as_ref().unwrap();
        let mut engine = sim.open();
        sim.tick(&mut engine, 1);
        let (id, _) = sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, 1);
        let leaf = placed(&sim, &sim.spawner.spawns()[0]);
        drop(engine);

        groups.set_holder(HolderState::Ready(HolderId {
            inode,
            ..fake_holder_id()
        }));
        let mut engine = sim.open();
        engine.cancel(id).unwrap();
        if same {
            assert_eq!(groups.kills(), [leaf]);
            assert_eq!(sim.spawner.signals(), [] as [(u32, Signal); 0]);
        } else {
            assert_eq!(groups.kills(), [] as [String; 0]);
            assert_eq!(sim.spawner.signals(), [(1000, Signal::TERM)]);
        }
    }
}

#[test]
fn a_running_setup_keeps_its_group_across_a_restart() {
    let sim = Sim::new(ENFORCED, Some(DELEGATED));
    sim.declaration(WITH_HOOKS);
    let groups = sim.groups.as_ref().unwrap();
    let mut engine = sim.open();
    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    let setup = sim.spawner.spawns()[0].clone();
    let leaf = placed(&sim, &setup);
    let name = setup.command.strip_prefix("make ").unwrap();
    let mut records = Vec::new();
    let mut folders = vec![sim.state.clone()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else if let Ok(text) = fs::read_to_string(&path)
                && let Ok(record) = serde_json::from_str::<serde_json::Value>(&text)
                && record["leaf"] == json!(leaf)
            {
                records.push(record["group"].clone());
            }
        }
    }
    assert_eq!(records, [recorded_group()]);
    drop(engine);

    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    assert_eq!(groups.leaves().into_keys().collect::<Vec<_>>(), [leaf]);
    sim.finish(setup.pid, 0);
    sim.tick(&mut engine, 1);
    let teardown = &sim.spawner.spawns()[1];
    assert_eq!(teardown.command, format!("drop {name}"));
    assert_eq!(
        groups.leaves().into_keys().collect::<Vec<_>>(),
        [placed(&sim, teardown)]
    );
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PlaceFault {
    NoLeaf,
    NoShimsGroup,
    /// The holder stops once the job's group exists.
    HolderStops,
}

struct Unplaceable {
    groups: FakeCgroups,
    fault: PlaceFault,
}

impl Cgroups for Unplaceable {
    fn support(&self) -> Result<CgroupSupport, HostError> {
        self.groups.support()
    }

    fn prepare(&self) -> Result<(), HostError> {
        self.groups.prepare()
    }

    fn create_leaf(&self, leaf: &LeafId, settings: &LeafSettings) -> Result<CgroupLeaf, HostError> {
        if self.fault == PlaceFault::NoLeaf {
            return Err(HostError::NoHolder("no leaf".into()));
        }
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
        let adopted = self.groups.adopt(name, group);
        if self.fault == PlaceFault::HolderStops {
            self.groups.set_holder(HolderState::NotActive);
        }
        adopted
    }

    fn sweep(&self, keep: &BTreeSet<String>) -> Result<Vec<String>, HostError> {
        self.groups.sweep(keep)
    }

    fn shim_procs(&self) -> Option<Arc<OwnedFd>> {
        self.groups
            .shim_procs()
            .filter(|_| self.fault != PlaceFault::NoShimsGroup)
    }

    fn leftovers(&self) -> Vec<(u32, String)> {
        self.groups.leftovers()
    }

    fn unit_limits(&self) -> Vec<(String, String)> {
        self.groups.unit_limits()
    }
}

#[test]
fn a_command_that_cannot_be_placed_is_not_run_and_waits_for_another_try() {
    for (fault, why) in [
        (PlaceFault::NoLeaf, "no leaf"),
        (
            PlaceFault::NoShimsGroup,
            "the job group changed while the job was placed",
        ),
        (
            PlaceFault::HolderStops,
            "the job group is not ready any more",
        ),
    ] {
        let sim = Sim::new(ENFORCED, Some(DELEGATED));
        let groups = Arc::new(Unplaceable {
            groups: FakeCgroups::new(DELEGATED),
            fault,
        });
        groups
            .groups
            .set_holder(HolderState::Ready(fake_holder_id()));
        let mut engine = Engine::open(EngineDeps {
            cgroups: Some(groups.clone()),
            ..sim.deps()
        })
        .unwrap();
        sim.tick(&mut engine, 1);
        let (_, events) = sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, 1);
        let queue = engine.queue();
        assert_eq!(queue.len(), 1, "{fault:?}");
        assert!(queue[0].detail.ends_with(why), "{}", queue[0].detail);
        let finished = |message| {
            matches!(
                message,
                Message::Response(Response::RunFinished { .. } | Response::Started { .. })
            )
        };
        assert!(!events.try_iter().any(finished), "{fault:?}");
        assert!(sim.spawner.spawns().is_empty(), "{fault:?}");
        assert!(start_records(&sim).is_empty(), "{fault:?}");
        if fault != PlaceFault::HolderStops {
            assert!(groups.groups.leaves().is_empty(), "{fault:?}");
            continue;
        }
        // Without its holder the next try starts the job outside any group.
        sim.tick(&mut engine, 100);
        assert_eq!(sim.spawner.running(), [1000]);
        assert_eq!(start_records(&sim).len(), 1);
        sim.finish(1000, 0);
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events), (Outcome::Passed, 0));
    }
}

/// Three gates of one step, of which the first ended two days ago, the second just now, and the last
/// waits.
#[test]
fn a_restart_loads_the_waits_of_unfinished_requests_and_the_steps_of_recent_results_only() {
    let sim = Sim::new("", None);
    let store = Arc::new(Held::default());
    let open = || Engine::open_with_inputs(sim.deps(), store.clone()).unwrap();
    sim.declaration("version = 1\n[steps.unit]\nrun = 'unit'\n[gates]\ndefault = ['unit']\n");
    let mut engine = open();
    let held_gate = |engine: &mut Engine| {
        let hold = Request::HoldStarts {
            for_ms: None,
            until: None,
        };
        control(engine, hold);
        let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        engine.attach(id.clone(), None).unwrap();
        sim.tick(engine, 1);
        id
    };
    let ended_gate = |engine: &mut Engine| {
        let id = held_gate(engine);
        control(engine, Request::ReleaseStarts {});
        sim.tick(engine, 1);
        sim.finish(sim.spawner.spawns().last().unwrap().pid, 5);
        sim.tick(engine, 1);
        id
    };
    let why =
        |engine: &mut Engine, id: &RequestId| control(engine, Request::Why { id: id.to_string() });
    let old = ended_gate(&mut engine);
    sim.tick(&mut engine, 2 * 24 * 60 * 60 * 1000);
    let recent = ended_gate(&mut engine);
    let waiting = held_gate(&mut engine);
    let ids = [&old, &recent, &waiting];
    let before = ids.map(|id| why(&mut engine, id));
    let causes = before.each_ref().map(|reply| match reply {
        Response::Why { waits, finish, .. } => {
            let shard = finish.as_ref().map(|finish| &finish.shards[0]);
            (waits.len(), shard.map(|shard| shard.cause.as_str()))
        }
        reply => panic!("{reply:?}"),
    });
    let failed = Some("the command exited with code 5");
    assert_eq!(causes, [(2, failed), (2, failed), (1, None)]);
    drop(engine);

    let mut engine = open();
    assert_eq!(engine.held_history(), (1, 1));
    let held = engine.held_gate_result(&old).unwrap();
    assert_eq!((held.outcome, held.exit_code), (Outcome::Failed, 1));
    assert_eq!(held.steps, [] as [airspace_proto::StepResult; 0]);
    assert_eq!(engine.held_gate_result(&recent).unwrap().steps.len(), 1);
    assert_eq!(ids.map(|id| why(&mut engine, id)), before);
}
