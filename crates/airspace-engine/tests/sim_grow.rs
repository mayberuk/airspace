mod sim_support;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use airspace_engine::{Engine, InputError, InputStore};
use airspace_host::fake::FakeSpawn;
use airspace_host::{CgroupSupport, Controllers, ProtectedFile, Signal};
use airspace_model::RequestId;
use airspace_proto::{Guard, Message, Response};
use sim_support::{GIB, Sim};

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

const CONFIG: &str = "[cpu]\nheadroom_threads = 0\nstart_charge = '0s'\nwindow = '1ms'\n";

fn steps(rerunnable: bool, run: &str) -> String {
    format!(
        "version = 1\n[steps.unit]\nrun = \"{run}\"\nthreads = \"1..8\"\ngrow = true\n\
         rerunnable = {rerunnable}\n[gates]\ndefault = [\"unit\"]\n"
    )
}

fn sim(rerunnable: bool) -> Sim {
    let sim = Sim::new(CONFIG, None);
    sim.declaration(&steps(rerunnable, "t {threads}"));
    sim
}

fn folder(spawn: &FakeSpawn) -> PathBuf {
    PathBuf::from(&spawn.env["AIRSPACE_GROW_DIR"])
}

fn says(spawn: &FakeSpawn, text: &str) {
    fs::write(folder(spawn).join("addon"), text).unwrap();
}

fn count(spawn: &FakeSpawn) -> u32 {
    fs::read_to_string(folder(spawn).join("threads"))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn threads(spawn: &FakeSpawn) -> (u32, u32) {
    let number = |name: &str| spawn.env[name].parse().unwrap();
    (number("AIRSPACE_THREADS"), number("AIRSPACE_THREADS_MAX"))
}

fn last(sim: &Sim) -> FakeSpawn {
    sim.spawner.spawns().pop().unwrap()
}

/// Runs the step once with an add-on that reports ready, which is its proof.
fn prove(sim: &Sim, engine: &mut Engine) {
    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(engine, 1);
    let spawn = last(sim);
    assert_eq!(threads(&spawn), (8, 8), "the first run is wide");
    says(&spawn, "ready 8\n");
    sim.tick(engine, 1);
    sim.finish(spawn.pid, 0);
    sim.tick(engine, 1);
}

/// Two more gates at once, which want twice the machine.
fn two_more(sim: &Sim, engine: &mut Engine) -> (RequestId, FakeSpawn, FakeSpawn) {
    let before = sim.spawner.spawns().len();
    let first = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(engine, 1);
    let mut spawns = sim.spawner.spawns().split_off(before);
    assert_eq!(spawns.len(), 2);
    let second = spawns.pop().unwrap();
    (first, spawns.pop().unwrap(), second)
}

#[test]
fn a_step_starts_narrow_only_after_a_run_reported_ready() {
    for report in [true, false] {
        let sim = sim(true);
        let mut engine = sim.open();
        engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        sim.tick(&mut engine, 1);
        let spawn = last(&sim);
        assert_eq!(count(&spawn), 8);
        if report {
            says(&spawn, "ready 8\n");
        }
        sim.tick(&mut engine, 1);
        sim.finish(spawn.pid, 0);
        sim.tick(&mut engine, 1);
        assert!(!folder(&spawn).exists(), "the folder goes with the job");

        engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        sim.tick(&mut engine, 1);
        let spawns = &sim.spawner.spawns()[1..];
        if report {
            assert_eq!(spawns.len(), 2);
            assert_eq!(threads(&spawns[0]), (5, 8));
            assert_eq!(threads(&spawns[1]), (5, 8));
        } else {
            assert_eq!(spawns.len(), 1);
            assert_eq!(threads(&spawns[0]), (8, 8));
        }
    }
}

#[test]
fn a_changed_declaration_drops_the_proof() {
    let sim = sim(true);
    let mut engine = sim.open();
    prove(&sim, &mut engine);
    sim.declaration(&steps(true, "t -x {threads}"));
    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 2);
    assert_eq!(threads(&last(&sim)), (8, 8));
}

#[test]
fn no_ready_within_two_seconds_restarts_a_narrow_part_wide_once() {
    let sim = sim(true);
    let mut engine = sim.open();
    prove(&sim, &mut engine);
    let (_, first, second) = two_more(&sim, &mut engine);
    says(&second, "ready 5\n");
    sim.tick(&mut engine, 1_998);
    assert_eq!(sim.spawner.signals(), []);
    sim.tick(&mut engine, 2);
    assert_eq!(sim.spawner.signals(), [(first.pid, Signal::TERM)]);
    sim.finish(first.pid, 143);
    sim.tick(&mut engine, 1);
    sim.finish(second.pid, 0);
    sim.tick(&mut engine, 1);
    let again = last(&sim);
    assert_ne!(again.pid, second.pid);
    assert_eq!(threads(&again), (8, 8));
    sim.tick(&mut engine, 2_000);
    sim.tick(&mut engine, 2_000);
    assert_eq!(sim.spawner.signals(), [(first.pid, Signal::TERM)]);
}

#[test]
fn a_step_that_may_not_run_again_is_not_restarted() {
    let sim = sim(false);
    let mut engine = sim.open();
    prove(&sim, &mut engine);
    let (_, first, second) = two_more(&sim, &mut engine);
    sim.tick(&mut engine, 2_000);
    sim.tick(&mut engine, 2_000);
    assert_eq!(sim.spawner.signals(), []);
    for pid in [first.pid, second.pid] {
        sim.finish(pid, 0);
    }
    sim.tick(&mut engine, 1);
    assert_stays_wide(&sim, &mut engine);
}

fn assert_stays_wide(sim: &Sim, engine: &mut Engine) {
    let before = sim.spawner.spawns().len();
    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(engine, 1);
    let spawns = sim.spawner.spawns().split_off(before);
    assert_eq!(spawns.len(), 1);
    assert_eq!(threads(&spawns[0]), (8, 8));
}

#[test]
fn cannot_grow_and_a_short_count_drop_the_proof_and_say_why() {
    let cases = [
        ("cannot no xdist\n", "cannot grow: no xdist;", 1),
        ("ready 2\n", "it kept fewer workers", 5_000),
    ];
    for (report, why, after_ms) in cases {
        let sim = sim(true);
        let mut engine = sim.open();
        prove(&sim, &mut engine);
        let (request, first, second) = two_more(&sim, &mut engine);
        let events = engine.attach(request, None).unwrap();
        says(&first, report);
        says(&second, report);
        sim.tick(&mut engine, 1);
        sim.tick(&mut engine, after_ms);
        let lines: Vec<String> = events
            .try_iter()
            .filter_map(|message| match message {
                Message::Response(Response::Shard { reason, .. }) => reason,
                _ => None,
            })
            .collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains(why), "{}", lines[0]);
        for pid in [first.pid, second.pid] {
            sim.finish(pid, 0);
        }
        sim.tick(&mut engine, 1);
        assert_stays_wide(&sim, &mut engine);
    }
}

#[test]
fn full_is_not_a_short_count() {
    let sim = sim(true);
    let mut engine = sim.open();
    prove(&sim, &mut engine);
    let (_, first, second) = two_more(&sim, &mut engine);
    says(&first, "full 2\n");
    says(&second, "ready 5\n");
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 6_000);
    for pid in [first.pid, second.pid] {
        sim.finish(pid, 0);
    }
    sim.tick(&mut engine, 1);
    let before = sim.spawner.spawns().len();
    two_more(&sim, &mut engine);
    assert_eq!(threads(&sim.spawner.spawns()[before]), (5, 8));
}

/// The narrow parts after one of them ends, when the other is given the freed threads.
fn grown(sim: &Sim, engine: &mut Engine) -> (RequestId, FakeSpawn) {
    let (_, first, second) = two_more(sim, engine);
    says(&first, "ready 5\n");
    says(&second, "ready 5\n");
    sim.tick(engine, 1);
    sim.finish(first.pid, 0);
    sim.tick(engine, 1);
    sim.tick(engine, 250);
    let request = RequestId(second.env["AIRSPACE_GATE_ID"].clone());
    (request, second)
}

fn granted(engine: &Engine, request: &RequestId) -> u32 {
    let status = engine.status();
    status
        .running
        .iter()
        .find(|job| job.id == request.0)
        .unwrap()
        .threads
}

#[test]
fn a_grown_part_is_counted_shown_weighed_and_read_back_after_a_restart() {
    let support = CgroupSupport {
        controllers: Controllers {
            cpu: true,
            memory: true,
            pids: true,
        },
        can_create_child: true,
    };
    let sim = Sim::new(CONFIG, Some(support));
    sim.declaration(&steps(true, "t {threads}"));
    let mut engine = sim.open();
    prove(&sim, &mut engine);
    let (request, spawn) = grown(&sim, &mut engine);
    assert_eq!(count(&spawn), 8);
    assert_eq!(granted(&engine, &request), 8);
    let groups = sim.groups.as_ref().unwrap();
    let leaf = groups
        .leaf_of(spawn.cgroup_procs.as_ref().unwrap())
        .unwrap();
    assert_eq!(groups.leaf_limits()[&leaf].weight, Some(800));

    drop(engine);
    fs::remove_file(folder(&spawn).join("threads")).unwrap();
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    assert_eq!(granted(&engine, &request), 8);
    assert_eq!(count(&spawn), 8);
    sim.finish(spawn.pid, 0);
    sim.tick(&mut engine, 1);
    assert!(!folder(&spawn).exists());
}

#[test]
fn workers_added_while_no_daemon_answered_are_counted() {
    let sim = sim(true);
    let mut engine = sim.open();
    prove(&sim, &mut engine);
    let (_, first, _second) = two_more(&sim, &mut engine);
    let request = RequestId(first.env["AIRSPACE_GATE_ID"].clone());
    says(&first, "ready 8\n");
    sim.tick(&mut engine, 1);
    assert_eq!(granted(&engine, &request), 8);
    assert_eq!(count(&first), 8);
}

#[test]
fn the_folder_is_gone_after_a_kill_and_after_the_daemon_dies() {
    let sim = sim(true);
    let mut engine = sim.open();
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    let spawn = last(&sim);
    assert!(folder(&spawn).exists());
    engine.cancel(id).unwrap();
    sim.finish(spawn.pid, 137);
    sim.tick(&mut engine, 1);
    assert!(!folder(&spawn).exists(), "after a kill");

    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    let spawn = last(&sim);
    drop(engine);
    sim.finish(spawn.pid, 0);
    let mut engine = sim.open();
    sim.tick(&mut engine, 1);
    assert!(!folder(&spawn).exists(), "after the daemon died");
}

#[test]
fn an_admission_sample_grows_parts_and_leaves_memory_and_disk_alone() {
    let sim = sim(true);
    let mut engine = sim.open();
    prove(&sim, &mut engine);
    let (_, first, second) = two_more(&sim, &mut engine);
    says(&first, "ready 5\n");
    says(&second, "ready 5\n");
    sim.tick(&mut engine, 1);
    sim.finish(first.pid, 0);
    sim.tick(&mut engine, 1);
    let decisions = sim.rows("decisions.jsonl").len();
    // Memory that the next full sample would act on.
    sim.host.set_snapshot(Sim::snapshot(0, GIB / 4));
    for _ in 0..3 {
        sim.clock.advance(std::time::Duration::from_millis(100));
        engine.tick_admission().unwrap();
    }
    assert_eq!(count(&second), 8);
    assert_eq!(sim.rows("decisions.jsonl").len(), decisions);
}

#[test]
fn a_step_that_is_ready_too_late_for_a_narrow_start_stays_wide() {
    let sim = sim(true);
    let mut engine = sim.open();
    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    let spawn = last(&sim);
    sim.tick(&mut engine, 3_000);
    says(&spawn, "ready 8\n");
    sim.tick(&mut engine, 1);
    sim.finish(spawn.pid, 0);
    sim.tick(&mut engine, 1);
    assert_stays_wide(&sim, &mut engine);
}

#[test]
fn a_part_that_waits_for_its_setup_can_still_grow() {
    for restart in [false, true] {
        let sim = Sim::new(CONFIG, None);
        let declaration = steps(true, "t {threads}")
            .replace("grow = true", "grow = true\nuses = [\"db\"]")
            + "[resources.db]\nsetup = \"make {name}\"\npool = 2\n";
        sim.declaration(&declaration);
        let inputs = Arc::new(Held::default());
        let mut engine = Engine::open_with_inputs(sim.deps(), inputs.clone()).unwrap();
        engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        sim.tick(&mut engine, 1);
        sim.finish(last(&sim).pid, 0);
        sim.tick(&mut engine, 1);
        let spawn = last(&sim);
        says(&spawn, "ready 8\n");
        sim.tick(&mut engine, 1);
        sim.finish(spawn.pid, 0);
        sim.tick(&mut engine, 1);

        let mut requests = Vec::new();
        // A new environment gets an instance of its own, so its setup runs again.
        for token in ["one", "two"] {
            let mut request = sim.gate(Guard::Off);
            let airspace_proto::Request::SubmitGate { env, .. } = &mut request else {
                unreachable!()
            };
            env.insert("GATE_TOKEN".into(), token.into());
            requests.push(engine.submit_gate(request).unwrap());
        }
        sim.tick(&mut engine, 1);
        let setup = sim
            .spawner
            .spawns()
            .into_iter()
            .rev()
            .find(|spawn| spawn.command.starts_with("make "))
            .unwrap();
        sim.tick(&mut engine, 250);
        if restart {
            drop(engine);
            engine = Engine::open_with_inputs(sim.deps(), inputs).unwrap();
        }
        // After a restart a part waits for its client.
        let _events: Vec<_> = requests
            .into_iter()
            .map(|request| engine.attach(request, None).unwrap())
            .collect();
        sim.finish(setup.pid, 0);
        sim.tick(&mut engine, 250);
        sim.tick(&mut engine, 250);
        let narrow = sim
            .spawner
            .spawns()
            .into_iter()
            .rev()
            .find(|spawn| spawn.command.starts_with("t "))
            .unwrap();
        assert_eq!(threads(&narrow), (5, 8), "restart: {restart}");
    }
}

#[test]
fn a_restarted_daemon_keeps_the_proof_and_what_could_not_grow() {
    let sim = sim(true);
    let inputs = Arc::new(Held::default());
    let open = || Engine::open_with_inputs(sim.deps(), inputs.clone()).unwrap();
    let mut engine = open();
    sim.declaration(&steps(true, "t -x {threads}"));
    prove(&sim, &mut engine);
    sim.declaration(&steps(true, "t {threads}"));
    prove(&sim, &mut engine);
    sim.tick(&mut engine, 5_000);
    drop(engine);
    let mut engine = open();
    let (request, first, second) = two_more(&sim, &mut engine);
    assert_eq!(
        threads(&first),
        (5, 8),
        "an older declaration in the ledger drops nothing"
    );

    says(&second, "ready 5\n");
    let estimates = sim.state.join("estimates.json");
    let proved = fs::read(&estimates).unwrap();
    sim.tick(&mut engine, 2_000);
    assert_eq!(sim.spawner.signals(), [(first.pid, Signal::TERM)]);
    sim.finish(first.pid, 143);
    drop(engine);
    // A daemon that dies has not always saved that the proof was dropped.
    fs::write(&estimates, proved).unwrap();
    let mut engine = open();
    let _events = engine.attach(request, None).unwrap();
    sim.tick(&mut engine, 1);
    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.finish(second.pid, 0);
    sim.tick(&mut engine, 1);
    sim.tick(&mut engine, 250);
    let again = sim
        .spawner
        .spawns()
        .into_iter()
        .find(|spawn| spawn.pid > second.pid);
    assert_eq!(threads(&again.unwrap()), (8, 8));
}
