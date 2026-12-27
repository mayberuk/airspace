mod sim_support;

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use airspace_host::fake::FakeSpawn;
use airspace_model::RequestId;
use airspace_proto::{Guard, Outcome, Request};
use sim_support::{GIB, KeptInputs, Sim, control, outcome};

const ONE_STEP: &str =
    "version = 1\n[steps.unit]\nrun = 'unit {gatedir}'\n[gates]\ndefault = ['unit']\n";
const TWO_STEPS: &str = "version = 1\n[steps.a]\nrun = 'a {gatedir}'\n[steps.b]\nrun = 'b {gatedir}'\n[gates]\ndefault = ['a', 'b']\n";

fn folder(spawn: &FakeSpawn) -> PathBuf {
    PathBuf::from(&spawn.env["AIRSPACE_GATEDIR"])
}

fn record(sim: &Sim, id: &RequestId) -> PathBuf {
    sim.state
        .join("runs")
        .join(id.as_str())
        .join("gatedir.json")
}

#[test]
fn shards_of_one_gate_share_its_folder_and_every_other_submission_gets_its_own() {
    let sim = Sim::new("", None);
    sim.declaration("version = 1\n[steps.build]\nrun = 'build {gatedir}'\n[steps.unit]\nneeds = ['build']\nrun = 'unit {gatedir}'\nenv = { BUILT = '{gatedir}/built' }\n[gates]\ndefault = ['unit']\n");
    let mut engine = sim.open();
    let first = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    let build = sim.spawner.spawns().pop().unwrap();
    let shared = folder(&build);
    assert_eq!(build.command, format!("build {}", shared.display()));
    assert_eq!(shared.parent(), Some(std::env::temp_dir().as_path()));
    assert_ne!(shared, Path::new(&build.env["TMPDIR"]));
    let mode = fs::metadata(&shared).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o711);
    fs::write(shared.join("built"), "x").unwrap();
    sim.finish(build.pid, 0);
    sim.tick(&mut engine, 1);

    let unit = sim.spawner.spawns().pop().unwrap();
    assert_eq!(folder(&unit), shared);
    assert_eq!(unit.command, format!("unit {}", shared.display()));
    assert_eq!(unit.env["BUILT"], format!("{}/built", shared.display()));
    assert!(Path::new(&unit.env["BUILT"]).exists());

    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    let beside = sim.spawner.spawns().pop().unwrap();
    assert!(beside.command.starts_with("build "), "{}", beside.command);
    assert_ne!(folder(&beside), shared);
    sim.finish(unit.pid, 0);
    sim.finish(beside.pid, 1);
    sim.tick(&mut engine, 1);
    assert!(!shared.exists());
    assert!(!folder(&beside).exists());

    engine
        .submit_repro(Request::SubmitRepro {
            submission_token: None,
            id: first.to_string(),
            step: Some("unit".into()),
            shard: 1,
            label: None,
        })
        .unwrap();
    sim.tick(&mut engine, 1);
    let repro = sim.spawner.spawns().pop().unwrap();
    let own = folder(&repro);
    assert_ne!(own, shared);
    assert!(own.is_dir());
    assert_eq!(repro.command, format!("unit {}", own.display()));
    assert_eq!(repro.env["BUILT"], format!("{}/built", own.display()));
    sim.finish(repro.pid, 0);
    sim.tick(&mut engine, 1);
    assert!(!own.exists());
}

#[test]
fn a_guard_rerun_sees_the_folder_of_the_shards_it_repeats() {
    let sim = Sim::new("[cpu]\nwindow = '1ms'\nstart_charge = '0s'\n", None);
    sim.declaration("version = 1\n[steps.unit]\nrun = \"run {units} {gatedir}\"\nunits = ['*.case']\nshards = 2\n[gates]\ndefault = ['unit']\n");
    for unit in ["fail.case", "pass.case", "serial.case"] {
        fs::write(sim.repo.join(unit), "").unwrap();
    }
    fs::write(
        sim.repo.join("airspace.serial.toml"),
        "version = 1\n[[serial]]\nstep = 'unit'\nunit = 'serial.case'\nreason = 'exclusive'\nsince = 2026-12-10\n",
    )
    .unwrap();
    sim.host.set_snapshot(Sim::snapshot(0, 16 * GIB));
    let mut engine = sim.open();
    engine.submit_gate(sim.gate(Guard::Report)).unwrap();
    sim.tick(&mut engine, 7);
    let [failed, passed] = sim.spawner.spawns().try_into().unwrap();
    let shared = folder(&failed);
    assert_eq!(folder(&passed), shared);
    sim.finish(failed.pid, 7);
    sim.finish(passed.pid, 0);
    sim.tick(&mut engine, 1);
    let serial = sim.spawner.spawns().pop().unwrap();
    assert_eq!(folder(&serial), shared);
    sim.finish(serial.pid, 0);
    sim.tick(&mut engine, 1);
    let rerun = sim.spawner.spawns().pop().unwrap();
    assert_eq!(rerun.command, failed.command);
    assert_eq!(folder(&rerun), shared);
    assert!(shared.is_dir());
    sim.finish(rerun.pid, 0);
    sim.tick(&mut engine, 1);
    assert!(!shared.exists());
}

#[derive(Clone, Copy, Debug)]
enum End {
    Pass,
    Fail,
    Cancel,
    Deadline,
}

#[test]
fn the_folder_is_removed_after_the_last_job_of_a_finished_gate_ended() {
    for (end, expected) in [
        (End::Pass, Outcome::Passed),
        (End::Fail, Outcome::Failed),
        (End::Cancel, Outcome::Cancelled),
        (End::Deadline, Outcome::Deadline),
    ] {
        let sim = Sim::new("", None);
        sim.declaration(TWO_STEPS);
        let mut engine = sim.open();
        let mut request = sim.gate(Guard::Off);
        if let (End::Deadline, Request::SubmitGate { deadline_ms, .. }) = (end, &mut request) {
            *deadline_ms = Some(1_000);
        }
        let id = engine.submit_gate(request).unwrap();
        let events = engine.attach(id.clone(), None).unwrap();
        sim.tick(&mut engine, 1);
        let [a, b]: [FakeSpawn; 2] = sim.spawner.spawns().try_into().unwrap();
        let shared = folder(&a);
        assert_eq!(folder(&b), shared, "{end:?}");

        match end {
            End::Pass => sim.finish(a.pid, 0),
            End::Fail => sim.finish(a.pid, 1),
            End::Cancel => {
                control(&mut engine, Request::Cancel { id: id.to_string() });
            }
            End::Deadline => sim.tick(&mut engine, 2_000),
        }
        sim.tick(&mut engine, 1);
        assert!(shared.is_dir(), "{end:?}: removed under a running job");
        for pid in sim.spawner.running() {
            sim.finish(pid, 0);
        }
        sim.tick(&mut engine, 1);
        assert_eq!(outcome(&events).0, expected, "{end:?}");
        assert!(!shared.exists(), "{end:?}");
        assert!(!record(&sim, &id).exists(), "{end:?}");
    }
}

#[test]
fn a_restart_keeps_the_folder_of_a_running_gate_and_removes_it_once_the_gate_ended() {
    let sim = Sim::new("", None);
    let inputs = Arc::new(KeptInputs::default());
    sim.declaration(ONE_STEP);
    let mut engine = sim.open_keeping(&inputs);
    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    let spawn = sim.spawner.spawns().pop().unwrap();
    let shared = folder(&spawn);
    drop(engine);

    let mut engine = sim.open_keeping(&inputs);
    sim.tick(&mut engine, 1);
    assert!(shared.is_dir());
    drop(engine);

    sim.finish(spawn.pid, 0);
    let mut engine = sim.open_keeping(&inputs);
    sim.tick(&mut engine, 1);
    assert!(!shared.exists());
}

#[test]
fn a_restart_removes_leftovers_of_ended_gates_and_nothing_outside_them() {
    let sim = Sim::new("", None);
    sim.declaration(ONE_STEP);
    let mut engine = sim.open();
    let mut ended = || {
        let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        sim.tick(&mut engine, 1);
        let spawn = sim.spawner.spawns().pop().unwrap();
        sim.finish(spawn.pid, 0);
        sim.tick(&mut engine, 1);
        (id, folder(&spawn))
    };
    let (own, left) = ended();
    let (outside, _) = ended();
    let (linked, link) = ended();
    drop(engine);

    let kept = sim.dir.path().join("kept");
    fs::create_dir(&kept).unwrap();
    fs::write(kept.join("file"), "x").unwrap();
    // The folders and records an earlier daemon would have left had it died before removing them.
    let leave = |id: &RequestId, path: &Path| {
        fs::write(record(&sim, id), serde_json::to_vec(path).unwrap()).unwrap();
    };
    fs::create_dir(&left).unwrap();
    symlink(&kept, left.join("into-kept")).unwrap();
    leave(&own, &left);
    leave(&outside, &kept);
    symlink(&kept, &link).unwrap();
    leave(&linked, &link);

    let mut engine = sim.open();
    sim.tick(&mut engine, 1);

    assert!(!left.exists());
    assert_eq!(fs::read_to_string(kept.join("file")).unwrap(), "x");
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    fs::remove_file(link).unwrap();
}

#[test]
fn a_shard_whose_gate_folder_cannot_be_recorded_does_not_start() {
    let sim = Sim::new("", None);
    sim.declaration(ONE_STEP);
    let mut engine = sim.open();
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let events = engine.attach(id.clone(), None).unwrap();
    fs::create_dir_all(record(&sim, &id)).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 0);
    let seen = events.try_iter().collect::<Vec<_>>();
    let text = format!("{seen:?}");
    assert!(text.contains("Is a directory"), "{text}");
    assert!(text.contains("exit_code: Some(125)"), "{text}");
}
