mod sim_support;

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use airspace_engine::{Engine, EngineDeps};
use airspace_host::fake::{FAKE_CGROUP_ROOT, FakeCgroups};
use airspace_host::{
    CgroupLeaf, CgroupSupport, CgroupUsage, Cgroups, Controllers, HolderId, HolderState, HostError,
    LeafId, LeafSettings,
};
use airspace_proto::{EnforcementState, Request, WaitEvent};
use sim_support::{Sim, control};

const DELEGATED: CgroupSupport = CgroupSupport {
    controllers: Controllers {
        cpu: true,
        memory: true,
        pids: true,
    },
    can_create_child: true,
};

struct ObservedCgroups {
    groups: FakeCgroups,
    support_calls: AtomicUsize,
    removals: Mutex<Vec<String>>,
}

impl ObservedCgroups {
    fn new() -> Self {
        Self {
            groups: FakeCgroups::new(DELEGATED),
            support_calls: AtomicUsize::new(0),
            removals: Mutex::new(Vec::new()),
        }
    }
}

impl Cgroups for ObservedCgroups {
    fn support(&self) -> Result<CgroupSupport, HostError> {
        self.support_calls.fetch_add(1, Ordering::Relaxed);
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
        self.removals.lock().unwrap().push(name.to_owned());
        if !self.groups.prepared() {
            return Err(HostError::Io {
                path: Path::new(FAKE_CGROUP_ROOT).join("jobs"),
                source: io::ErrorKind::NotFound.into(),
            });
        }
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
}

#[test]
fn configured_advisory_and_in_process_engines_skip_delegation_probes() {
    let observations = [
        ("advisory", false, "configured advisory"),
        ("auto", true, "in-process engine"),
    ]
    .map(|(mode, in_process, reason)| {
        let sim = Sim::new(
            &format!("[enforcement]\nmode = '{mode}'\nrecheck = '5ms'\nconflicts = []\n"),
            None,
        );
        let groups = Arc::new(ObservedCgroups::new());
        let mut engine = Engine::open(EngineDeps {
            cgroups: Some(groups.clone()),
            in_process,
            ..sim.deps()
        })
        .unwrap();
        let observe = |engine: &Engine| {
            let enforcement = engine.status().enforcement;
            assert_eq!(enforcement.state, EnforcementState::Advisory);
            assert_eq!(enforcement.reason, reason);
            let delegation = engine
                .doctor_facts()
                .checks
                .into_iter()
                .find(|check| check.name == "delegation")
                .unwrap();
            (groups.support_calls.load(Ordering::Relaxed), delegation.ok)
        };
        let at_open = observe(&engine);
        sim.tick(&mut engine, 5);
        [at_open, observe(&engine)]
    });

    assert_eq!(observations, [[(0, false); 2]; 2]);
}

#[test]
fn restart_retires_a_stale_leaf_when_the_jobs_group_is_missing() {
    let sim = Sim::new("[enforcement]\nconflicts = []\n", Some(DELEGATED));
    let mut engine = sim.open();
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    let [leaf]: [String; 1] = sim
        .groups
        .as_ref()
        .unwrap()
        .leaves()
        .into_keys()
        .collect::<Vec<_>>()
        .try_into()
        .expect("the running job owns a cgroup leaf");
    drop(engine);

    sim.host.set_start_token(sim.spawner.spawns()[0].pid, None);
    fs::write(
        &sim.config,
        "[enforcement]\nmode = 'advisory'\nconflicts = []\n",
    )
    .unwrap();
    let groups = Arc::new(ObservedCgroups::new());
    let mut engine = Engine::open(EngineDeps {
        cgroups: Some(groups.clone()),
        ..sim.deps()
    })
    .unwrap();
    assert_eq!(
        engine.status().enforcement.state,
        EnforcementState::Advisory
    );
    assert!(!groups.groups.prepared());

    let first_tick = engine.tick();
    assert_eq!(
        groups.removals.lock().unwrap().as_slice(),
        std::slice::from_ref(&leaf)
    );
    first_tick.expect("an absent jobs group should count as a removed leaf");
    engine.tick().unwrap();
    assert_eq!(groups.removals.lock().unwrap().len(), 1);
}

#[test]
fn serial_prove_accepts_100_runs_and_rejects_101_before_planning() {
    let sim = Sim::new("", None);
    sim.declaration(
        "version = 1\n[steps.unit]\nrun = 'test {units}'\nunits = ['*.case']\n[gates]\ndefault = ['unit']\n",
    );
    let repo = sim.repo.display().to_string();
    let unit = "one.case";
    let mut engine = sim.open();
    control(
        &mut engine,
        Request::SerialAdd {
            repo: repo.clone(),
            step: "unit".into(),
            unit: unit.into(),
            reason: "interference".into(),
            evidence: None,
            note: None,
        },
    );
    let prove = |runs| Request::SerialProve {
        submission_token: None,
        repo: repo.clone(),
        step: "unit".into(),
        unit: unit.into(),
        runs,
        seed: Some(12),
        label: None,
        client: None,
    };
    // The missing unit makes any attempt to plan fail before the run limit can be checked.
    let missing_unit = engine.submit_prove(prove(101));
    fs::write(sim.repo.join(unit), "").unwrap();
    engine.submit_prove(prove(100)).unwrap();
    let valid_unit = engine.submit_prove(prove(101));

    for result in [missing_unit, valid_unit] {
        let error = result.expect_err("101 prove runs should be rejected");
        assert_eq!(error.code(), "bad_request");
        let message = error.to_string();
        assert!(
            message
                .split(|character: char| !character.is_ascii_digit())
                .any(|number| number == "100"),
            "the error should name the 100-run limit: {message}"
        );
    }
}

#[test]
fn restart_replays_wait_rows_on_both_sides_of_a_corrupt_line() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    control(
        &mut engine,
        Request::HoldStarts {
            for_ms: None,
            until: None,
        },
    );
    let (id, _events) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    control(&mut engine, Request::ReleaseStarts {});
    sim.tick(&mut engine, 1);
    let expected = engine.why(id.clone()).unwrap();
    assert_eq!(
        expected.iter().map(|row| row.event).collect::<Vec<_>>(),
        [WaitEvent::Wait, WaitEvent::Admit]
    );
    drop(engine);

    let path = sim.state.join("waits.jsonl");
    let contents = fs::read_to_string(&path).unwrap();
    let rows = contents.lines().collect::<Vec<_>>();
    let [wait, admit] = rows.as_slice() else {
        panic!("expected two wait log rows");
    };
    fs::write(path, format!("{wait}\ncorrupt row\n{admit}\n")).unwrap();

    let engine = sim
        .try_open()
        .expect("a corrupt wait row should not prevent startup");
    assert_eq!(engine.why(id).unwrap(), expected);
}
