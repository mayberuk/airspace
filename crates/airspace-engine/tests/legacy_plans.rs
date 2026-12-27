mod sim_support;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Mutex;

use airspace_proto::{Guard, Outcome, Request};
use sim_support::{Sim, outcome};

// A forked `git` inherits the ledger lock of any engine another test has open, so the tests
// that run it must not overlap with the others.
static SERIAL: Mutex<()> = Mutex::new(());

struct ReadOnly<'a>(&'a Path);

impl<'a> ReadOnly<'a> {
    fn new(dir: &'a Path) -> Self {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        Self(dir)
    }
}

impl Drop for ReadOnly<'_> {
    fn drop(&mut self) {
        fs::set_permissions(self.0, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn make_legacy(plan_path: &Path, declaration: &str) {
    let mut plan: serde_json::Value =
        serde_json::from_slice(&fs::read(plan_path).unwrap()).unwrap();
    plan.as_object_mut().unwrap().remove("resources");
    plan["declaration"] = serde_json::json!(declaration);
    fs::write(plan_path, serde_json::to_vec(&plan).unwrap()).unwrap();
}

#[test]
fn unmigrated_legacy_plan_still_holds_its_resource_lease_after_restart() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let sim = Sim::new("", None);
    let declaration = "version = 1\n[resources.db]\ncapacity = 1\n[steps.unit]\nrun = 'true'\nuses = ['db']\n[gates]\ndefault = ['unit']\n";
    sim.declaration(declaration);
    let mut engine = sim.open();
    let first = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 1);
    drop(engine);

    let run = sim.state.join("runs").join(first.as_str());
    let plan_path = run.join("plan.json");
    make_legacy(&plan_path, declaration);
    let mut engine = {
        let _locked = ReadOnly::new(&run);
        sim.open()
    };
    assert!(
        fs::read_to_string(&plan_path)
            .unwrap()
            .contains("declaration")
    );

    let second = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 31_000);
    assert_eq!(sim.spawner.spawns().len(), 1);
    assert!(
        engine
            .queue()
            .iter()
            .any(|entry| entry.id == second.as_str())
    );
}

#[test]
fn finished_base_gate_keeps_its_result_when_the_legacy_plan_cannot_be_rewritten() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let sim = Sim::new("", None);
    let declaration = "version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n";
    sim.declaration(declaration);
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(&sim.repo)
            .status()
            .unwrap();
        assert!(status.success());
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "base"]);
    let Request::SubmitGate { repo, .. } = sim.gate(Guard::Off) else {
        unreachable!()
    };
    let mut request = sim.gate(Guard::Off);
    let Request::SubmitGate { base, .. } = &mut request else {
        unreachable!()
    };
    *base = Some("HEAD".into());
    let lint = airspace_engine::GateLint::scan(Path::new(&repo), "HEAD").unwrap();
    let mut engine = sim.open();
    let id = engine.submit_linted_gate(request, lint).unwrap();
    sim.tick(&mut engine, 1);
    sim.finish(sim.spawner.spawns()[0].pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(
        outcome(&engine.attach(id.clone(), None).unwrap()),
        (Outcome::Passed, 0)
    );
    drop(engine);

    let run = sim.state.join("runs").join(id.as_str());
    make_legacy(&run.join("plan.json"), declaration);
    let mut engine = {
        let _locked = ReadOnly::new(&run);
        sim.open()
    };
    assert_eq!(
        outcome(&engine.attach(id, None).unwrap()),
        (Outcome::Passed, 0)
    );
}

/// The oldest plans hold the declaration too, but as text to read resources from, and with the
/// guard limit beside it.
#[test]
fn a_rewritten_legacy_plan_stays_one_of_an_older_version_and_a_closed_one_is_left_as_it_is() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let sim = Sim::new("", None);
    let declaration = "version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n";
    sim.declaration(declaration);
    let mut engine = sim.open();
    let ids = [(); 3].map(|()| {
        let id = engine.submit_gate(sim.gate(Guard::Report)).unwrap();
        sim.tick(&mut engine, 1);
        sim.finish(sim.spawner.spawns().pop().unwrap().pid, 0);
        sim.tick(&mut engine, 1);
        id
    });
    drop(engine);
    let [legacy, closed, current] =
        ids.map(|id| sim.state.join("runs").join(id.as_str()).join("plan.json"));
    let read = |path: &Path| -> serde_json::Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    };
    let edit = |path: &Path, field: &str, text: &str| {
        let mut plan = read(path);
        plan["declaration"] = serde_json::json!(text);
        let guard = plan["plan"].as_object_mut().unwrap();
        guard.remove(field).unwrap();
        fs::write(path, serde_json::to_vec(&plan).unwrap()).unwrap();
    };
    edit(&legacy, "guard_reruns", declaration);
    edit(&closed, "guard_max_units", "not a declaration");
    let stored = [&closed, &current].map(|path| fs::read(path).unwrap());

    drop(sim.open());

    let rewritten = read(&legacy);
    assert_eq!(rewritten.get("declaration"), None);
    assert_eq!(rewritten["plan"]["guard_max_units"], 32);
    assert_eq!(rewritten["plan"].get("guard_reruns"), None);
    assert_eq!(
        [&closed, &current].map(|path| fs::read(path).unwrap()),
        stored
    );
}

/// Neither rule could replay it, so starting would risk a wrong result.
#[test]
fn an_unfinished_plan_without_any_guard_limit_is_refused() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let sim = Sim::new("", None);
    sim.declaration("version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n");
    let mut engine = sim.open();
    let id = engine.submit_gate(sim.gate(Guard::Report)).unwrap();
    sim.tick(&mut engine, 1);
    drop(engine);
    let path = sim.state.join("runs").join(id.as_str()).join("plan.json");
    let mut plan: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let fields = plan["plan"].as_object_mut().unwrap();
    fields.remove("guard_max_units").unwrap();
    fields.remove("guard_reruns").unwrap();
    fs::write(&path, serde_json::to_vec(&plan).unwrap()).unwrap();

    let error = sim.try_open().err().expect("the plan is refused");

    assert!(
        error
            .to_string()
            .contains("a stored plan has no guard limit"),
        "{error}"
    );
}
