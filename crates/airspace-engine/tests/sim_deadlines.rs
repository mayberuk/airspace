mod sim_support;

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, SystemTime};

use airspace_engine::{Engine, EngineDeps, MaintenanceMark, write_mark};
use airspace_host::fake::FakeClock;
use airspace_host::{CgroupSupport, Clock, Controllers, Signal};
use airspace_model::RequestId;
use airspace_proto::{
    BlockLevel, GateResult, Guard, Message, Outcome, Request, ResourceInterruption, Response,
    ShardState,
};
use serde_json::json;
use sim_support::{GIB, KeptInputs, Sim, control};

const SECOND: u64 = 1_000;
const MINUTE: u64 = 60 * SECOND;
const HOUR: u64 = 60 * MINUTE;
/// The most that one sample may add to a clock.
const GAP: u64 = 5 * SECOND;

const CONFIG: &str = "[cpu]\nwindow = '1ms'\nstart_charge = '0s'\n[profiles.desk]\ncpu = 8\n\
     [profiles.gaming]\ncpu = 2\n[profiles.half]\ncpu = 4\n";
const ONE_STEP: &str = "version = 1\n[steps.unit]\nrun = 'unit'\n[gates]\ndefault = ['unit']\n";
const TWO_STEPS: &str = "version = 1\n[steps.first]\nrun = 'first'\n[steps.unit]\nrun = 'unit'\n\
     needs = ['first']\n[gates]\ndefault = ['unit']\n";
const TIMED: &str = "version = 1\n[steps.unit]\nrun = 'unit'\ntimeout = '10m'\n[gates]\n\
     default = ['unit']\n";

/// The simulated clock with a wall clock that somebody sets.
struct SetWall {
    clock: Arc<FakeClock>,
    ahead_ms: AtomicI64,
}

impl Clock for SetWall {
    fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    fn wall(&self) -> SystemTime {
        let ahead = self.ahead_ms.load(Ordering::SeqCst);
        let by = Duration::from_millis(ahead.unsigned_abs());
        if ahead < 0 {
            self.clock.wall() - by
        } else {
            self.clock.wall() + by
        }
    }
}

struct World {
    sim: Sim,
    clock: Arc<SetWall>,
    /// `None` for a daemon that can hold no launch inputs, so that its own clock starts again.
    inputs: Option<Arc<KeptInputs>>,
    engine: Option<Engine>,
}

impl World {
    fn new(declaration: &str, keeping: bool) -> Self {
        Self::on(Sim::new(CONFIG, None), declaration, keeping)
    }

    fn on(sim: Sim, declaration: &str, keeping: bool) -> Self {
        sim.declaration(declaration);
        let clock = Arc::new(SetWall {
            clock: sim.clock.clone(),
            ahead_ms: AtomicI64::new(0),
        });
        let mut world = Self {
            sim,
            clock,
            inputs: keeping.then(Arc::default),
            engine: None,
        };
        world.open();
        world
    }

    fn open(&mut self) {
        let deps = EngineDeps {
            clock: self.clock.clone(),
            ..self.sim.deps()
        };
        self.engine = Some(match &self.inputs {
            Some(inputs) => Engine::open_with_inputs(deps, inputs.clone()).unwrap(),
            None => Engine::open(deps).unwrap(),
        });
    }

    fn engine(&mut self) -> &mut Engine {
        self.engine.as_mut().unwrap()
    }

    fn gate(&mut self, deadline: Option<u64>) -> (RequestId, Receiver<Message>) {
        let mut request = self.sim.gate(Guard::Off);
        let Request::SubmitGate { deadline_ms, .. } = &mut request else {
            unreachable!()
        };
        *deadline_ms = deadline;
        let id = self.engine().submit_gate(request).unwrap();
        let events = self.engine().attach(id.clone(), None).unwrap();
        (id, events)
    }

    /// Lets time pass in samples that no clock cuts short.
    fn pass(&mut self, mut ms: u64) {
        while ms > 0 {
            let step = ms.min(GAP);
            self.sim.tick(self.engine.as_mut().unwrap(), step);
            ms -= step;
        }
    }

    fn sample(&mut self) {
        self.sim.tick(self.engine.as_mut().unwrap(), 0);
    }

    fn busy(&self) {
        self.sim.host.set_snapshot(Sim::snapshot(8, 16 * GIB));
    }

    fn idle(&self) {
        self.sim.host.set_snapshot(Sim::snapshot(0, 16 * GIB));
    }

    fn profile(&mut self, name: &str, for_ms: Option<u64>) {
        let request = Request::ProfileUse {
            name: name.into(),
            for_ms,
            until: None,
        };
        control(self.engine(), request);
    }

    /// No daemon runs for `ms`.
    fn restart(&mut self, ms: u64) {
        self.engine = None;
        self.sim.clock.advance(Duration::from_millis(ms));
        self.open();
    }

    fn pid(&self, command: &str) -> u32 {
        let spawns = self.sim.spawner.spawns();
        let spawn = spawns.iter().rev().find(|spawn| spawn.command == command);
        spawn
            .unwrap_or_else(|| panic!("{command} did not start"))
            .pid
    }

    fn end(&mut self, command: &str, code: i32) {
        self.sim.finish(self.pid(command), code);
        self.sample();
    }

    fn signalled(&self) -> Vec<(u32, Signal)> {
        self.sim.spawner.signals()
    }

    fn records(&self, kind: &str) -> Vec<serde_json::Value> {
        let rows = self.sim.rows("ledger.jsonl").into_iter();
        rows.map(|row| row["rec"].clone())
            .filter(|record| record["type"] == kind)
            .collect()
    }

    fn result(&self) -> GateResult {
        let mut ended = self.records("request_finished");
        assert_eq!(ended.len(), 1, "{ended:?}");
        serde_json::from_value(ended.remove(0)["result"].take()).unwrap()
    }

    /// Checks the end of a gate that `command` was stopped for.
    fn assert_past_deadline(&mut self, command: &str, figures: &str) {
        let pid = self.pid(command);
        assert_eq!(self.signalled(), [(pid, Signal::TERM)]);
        self.end(command, 143);
        let result = self.result();
        assert_eq!((result.outcome, result.exit_code), (Outcome::Deadline, 124));
        assert_eq!(result.resource_interruptions, [past_deadline(figures)]);
    }
}

fn past_deadline(figures: &str) -> ResourceInterruption {
    ResourceInterruption {
        step: String::new(),
        shard: 0,
        kind: "deadline".into(),
        detail: figures.into(),
    }
}

fn changed_profile(note: &str) -> ResourceInterruption {
    ResourceInterruption {
        step: "unit".into(),
        shard: 1,
        kind: "profile".into(),
        detail: note.into(),
    }
}

#[test]
fn a_gate_may_wait_longer_than_its_deadline() {
    let mut world = World::new(ONE_STEP, false);
    world.busy();
    world.gate(Some(10 * MINUTE));
    world.pass(40 * MINUTE);
    assert_eq!(world.sim.spawner.spawns().len(), 0);
    world.idle();
    world.sample();
    world.pass(5 * MINUTE);
    world.end("unit", 0);
    let result = world.result();
    assert_eq!(result.outcome, Outcome::Passed);
    assert_eq!(result.resource_interruptions, []);
}

#[test]
fn a_gate_that_ran_for_its_whole_deadline_ends_and_says_how_long_it_ran_and_waited() {
    let mut world = World::new(ONE_STEP, false);
    world.busy();
    world.gate(Some(10 * MINUTE));
    world.pass(42 * MINUTE);
    world.idle();
    world.sample();
    world.pass(10 * MINUTE - 1);
    assert_eq!(world.signalled(), []);
    world.pass(1);
    // The command takes a while to stop, which counts for neither figure.
    world.pass(3 * SECOND);
    world.assert_past_deadline("unit", "ran 10 m of the 10 m allowed; waited 42 m");
}

#[test]
fn the_deadline_counts_only_the_stretches_in_which_a_gate_runs() {
    let mut world = World::new(TWO_STEPS, false);
    world.gate(Some(10 * MINUTE));
    world.sample();
    world.pass(4 * MINUTE - SECOND);
    world.busy();
    world.pass(SECOND);
    world.end("first", 0);
    world.pass(20 * MINUTE);
    assert_eq!(world.sim.spawner.spawns().len(), 1);
    world.idle();
    world.sample();
    world.pass(6 * MINUTE - 1);
    assert_eq!(world.signalled(), []);
    world.pass(1);
    world.assert_past_deadline("unit", "ran 10 m of the 10 m allowed; waited 20 m");
}

#[test]
fn a_gate_waits_only_from_its_submission_on() {
    let mut world = World::new(ONE_STEP, false);
    world.busy();
    world.sample();
    world.sim.clock.advance(Duration::from_millis(3 * SECOND));
    world.gate(Some(MINUTE));
    world.pass(2 * SECOND);
    world.idle();
    world.sample();
    world.pass(MINUTE);
    world.assert_past_deadline("unit", "ran 1 m of the 1 m allowed; waited 2 s");
}

#[test]
fn steps_that_run_side_by_side_count_once() {
    let mut world = World::new(
        "version = 1\n[steps.a]\nrun = 'a'\n[steps.b]\nrun = 'b'\n[gates]\ndefault = ['a', 'b']\n",
        false,
    );
    world.gate(Some(10 * MINUTE));
    world.sample();
    assert_eq!(world.sim.spawner.running().len(), 2);
    world.pass(10 * MINUTE - 1);
    assert_eq!(world.signalled(), []);
    world.pass(1);
    assert_eq!(world.signalled().len(), 2);
}

#[test]
fn a_setup_hook_runs_the_deadline_down_as_a_job_does() {
    for restarted in [false, true] {
        let mut world = World::new(
            "version = 1\n[resources.db]\nsetup = 'make'\n[steps.unit]\nrun = 'unit'\n\
             uses = ['db']\n[gates]\ndefault = ['unit']\n",
            true,
        );
        let (id, _events) = world.gate(Some(10 * MINUTE));
        world.sample();
        world.pass(3 * MINUTE);
        if restarted {
            world.restart(MINUTE);
            world.engine().attach(id, None).unwrap();
        } else {
            world.pass(MINUTE);
        }
        world.end("make", 0);
        world.pass(6 * MINUTE - 1);
        assert_eq!(world.signalled(), [], "{restarted}");
        world.pass(1);
        world.assert_past_deadline("unit", "ran 10 m of the 10 m allowed; waited 0 ms");
    }
}

#[test]
fn a_step_gets_four_times_as_long_while_a_quarter_of_its_cpus_is_left() {
    let mut world = World::new(TIMED, false);
    let (_, events) = world.gate(None);
    world.sample();
    world.pass(2 * MINUTE);
    world.profile("gaming", None);
    world.pass(4 * MINUTE);
    world.profile("desk", None);
    // 2 and 1 of the 10 minutes are used.
    world.pass(7 * MINUTE - 1);
    assert_eq!(world.signalled(), []);
    world.pass(1);
    let pid = world.pid("unit");
    assert_eq!(world.signalled(), [(pid, Signal::TERM)]);
    world.end("unit", 0);

    let note = "the profile changed to gaming for 4 m while this ran";
    let finished = &world.records("job_finished")[0];
    assert_eq!(finished["reason"], "timeout");
    assert_eq!(finished["exit_code"], 124);
    let result = world.result();
    assert_eq!(result.outcome, Outcome::Failed);
    assert_eq!(result.resource_interruptions, [changed_profile(note)]);
    let told = events.try_iter().find_map(|event| match event {
        Message::Response(Response::Shard {
            state: ShardState::Failed,
            reason,
            ..
        }) => Some(reason),
        _ => None,
    });
    assert_eq!(told, Some(Some(format!("timeout; {note}"))));
}

#[test]
fn a_step_never_counts_faster_than_real_time() {
    // The limit at the start and then: more, less than that but no less than at the start, and none
    // at all, which stops no running job.
    for (start, later) in [("gaming", ["desk", "half"]), ("half", ["none", "desk"])] {
        let mut world = World::new(TIMED, false);
        let path = world.sim.config.clone();
        fs::write(path, format!("{CONFIG}[profiles.none]\nmax_threads = 0\n")).unwrap();
        world.restart(0);
        world.profile(start, None);
        world.gate(None);
        world.sample();
        world.pass(2 * MINUTE);
        for profile in later {
            world.profile(profile, None);
            world.pass(3 * MINUTE);
        }
        world.pass(2 * MINUTE - 1);
        assert_eq!(world.signalled(), [], "{start}");
        world.pass(1);
        let pid = world.pid("unit");
        assert_eq!(world.signalled(), [(pid, Signal::TERM)], "{start}");
    }
}

#[test]
fn a_changed_limit_counts_although_the_profile_keeps_its_name() {
    let mut world = World::new(TIMED, false);
    world.gate(None);
    world.sample();
    world.pass(MINUTE);
    let request = Request::ConfigSet {
        key: "profiles.desk.cpu".into(),
        value: "4".into(),
    };
    control(world.engine(), request);
    world.pass(18 * MINUTE - 2);
    assert_eq!(world.signalled(), []);
    world.pass(2);
    assert_eq!(world.signalled().len(), 1);
    world.end("unit", 0);
    assert_eq!(world.result().resource_interruptions, []);
}

#[test]
fn a_run_that_fails_names_each_profile_that_came_into_force_and_for_how_long() {
    for (code, reason) in [
        (
            3,
            json!("the profile changed to gaming for 4 m and half for 1 m 30 s while this ran"),
        ),
        (0, json!(null)),
    ] {
        let mut world = World::new(ONE_STEP, false);
        let sim = &world.sim;
        let request = sim.run(1, 1, false, true);
        let stdio = sim.stdio();
        world.engine().submit_run(request, stdio).unwrap();
        world.sample();
        world.pass(MINUTE);
        // Ends by itself after 3 minutes, and is then set again for one.
        world.profile("gaming", Some(3 * MINUTE));
        world.pass(3 * MINUTE);
        world.pass(MINUTE);
        world.profile("half", None);
        world.pass(90 * SECOND);
        world.profile("gaming", None);
        world.pass(MINUTE);
        world.sim.finish(1000, code);
        // What comes into force once the job has ended did not change while it ran.
        world.sim.clock.advance(Duration::from_secs(1));
        world.profile("gaming", None);
        world.profile("server", None);
        world.pass(SECOND);
        let ended = world.records("request_finished");
        let given = ended[0]["result"].get("reason").cloned();
        assert_eq!(given.unwrap_or_default(), reason, "{code}");
    }
}

#[test]
fn an_hour_between_the_end_of_a_job_and_the_next_sample_takes_nothing_from_its_note() {
    let mut world = World::new(ONE_STEP, false);
    world.gate(None);
    world.sample();
    world.profile("gaming", None);
    world.pass(4 * MINUTE);
    world.sim.finish(world.pid("unit"), 1);
    world.sim.clock.advance(Duration::from_millis(HOUR));
    world.sample();
    let note = "the profile changed to gaming for 4 m while this ran";
    assert_eq!(
        world.result().resource_interruptions,
        [changed_profile(note)]
    );
}

#[test]
fn a_failed_step_keeps_its_note_when_the_gate_ends_after_a_restart() {
    let mut world = World::new(
        "version = 1\n[steps.unit]\nrun = 'unit'\n[steps.other]\nrun = 'other'\n[gates]\n\
         default = ['unit', 'other']\n",
        true,
    );
    world.gate(None);
    world.sample();
    world.profile("gaming", None);
    world.pass(4 * MINUTE);
    world.end("unit", 1);
    world.restart(MINUTE);
    world.end("other", 0);
    let note = "the profile changed to gaming for 4 m while this ran";
    let result = world.result();
    assert_eq!(result.outcome, Outcome::Failed);
    assert_eq!(result.resource_interruptions, [changed_profile(note)]);
}

#[test]
fn a_step_that_fails_while_no_daemon_runs_held_the_profile_up_to_its_end() {
    let mut world = World::new(ONE_STEP, true);
    world.gate(None);
    world.sample();
    world.profile("gaming", None);
    world.pass(MINUTE);
    world.engine = None;
    world.sim.clock.advance(Duration::from_millis(3 * MINUTE));
    world.sim.finish(world.pid("unit"), 1);
    world.restart(2 * MINUTE);
    let finished = &world.records("job_finished")[0];
    assert_eq!(finished["spent"]["job"]["counted_ms"], MINUTE);
    let note = "the profile changed to gaming for 4 m while this ran";
    assert_eq!(
        world.result().resource_interruptions,
        [changed_profile(note)]
    );
}

#[test]
fn both_clocks_go_on_after_a_restart_and_through_it() {
    for keeping in [false, true] {
        // The step: 2 minutes, 4 and 8 at a quarter and 4 more, of 10. The gate: all 19 of them.
        for (deadline, last, figures) in [
            (None, 5 * MINUTE, None),
            (
                Some(18 * MINUTE),
                4 * MINUTE,
                Some("ran 18 m of the 18 m allowed; waited 7 m"),
            ),
        ] {
            let mut world = World::new(TIMED, keeping);
            world.busy();
            let (id, _events) = world.gate(deadline);
            world.pass(7 * MINUTE);
            world.idle();
            world.sample();
            world.pass(2 * MINUTE);
            world.profile("gaming", None);
            world.pass(4 * MINUTE);
            world.restart(8 * MINUTE);
            world.engine().attach(id.clone(), None).unwrap();
            world.profile("desk", None);
            world.pass(last - 1);
            assert_eq!(world.signalled(), [], "{keeping} {deadline:?}");
            // A second one finds the same time as the first.
            world.restart(0);
            assert_eq!(world.signalled(), [], "{keeping} {deadline:?}");
            world.engine().attach(id, None).unwrap();
            world.pass(1);
            if let Some(figures) = figures {
                world.assert_past_deadline("unit", figures);
                continue;
            }
            assert_eq!(world.signalled().len(), 1, "{keeping}");
            world.end("unit", 0);
            let note = "the profile changed to gaming for 12 m while this ran";
            let result = world.result();
            assert_eq!(result.outcome, Outcome::Failed);
            assert_eq!(result.resource_interruptions, [changed_profile(note)]);
        }
    }
}

#[test]
fn a_switch_that_no_row_of_the_job_shows_yet_sets_the_rate_of_the_downtime() {
    let mut world = World::new(TIMED, true);
    let (id, _events) = world.gate(None);
    world.sample();
    world.profile("gaming", None);
    world.restart(36 * MINUTE);
    world.engine().attach(id, None).unwrap();
    world.profile("desk", None);
    world.pass(MINUTE - 1);
    assert_eq!(world.signalled(), []);
    world.pass(1);
    assert_eq!(world.signalled().len(), 1);
}

#[test]
fn a_changed_default_profile_leaves_the_time_before_the_restart_as_it_was() {
    let mut world = World::new(TIMED, true);
    let (id, _events) = world.gate(None);
    world.pass(5 * MINUTE);
    let config = std::fs::read_to_string(&world.sim.config).unwrap();
    let changed = format!("{config}[profile]\ndefault = 'gaming'\n");
    std::fs::write(&world.sim.config, changed).unwrap();
    world.restart(SECOND);
    world.engine().attach(id, None).unwrap();
    // Five of the ten minutes are left, and `gaming` has a quarter of the processors of `desk`.
    world.pass(19 * MINUTE);
    assert_eq!(world.signalled(), []);
    world.pass(2 * MINUTE);
    assert_ne!(world.signalled(), []);
}

#[test]
fn a_gate_that_waits_through_a_restart_uses_none_of_its_deadline() {
    let mut world = World::new(TWO_STEPS, true);
    let (id, _events) = world.gate(Some(10 * MINUTE));
    world.sample();
    world.pass(4 * MINUTE - SECOND);
    world.busy();
    world.pass(SECOND);
    world.end("first", 0);
    world.pass(MINUTE);
    world.restart(HOUR);
    world.engine().attach(id, None).unwrap();
    world.idle();
    world.sample();
    world.pass(6 * MINUTE - 1);
    assert_eq!(world.signalled(), []);
    world.pass(1);
    world.assert_past_deadline("unit", "ran 10 m of the 10 m allowed; waited 1 h 1 m");
}

#[test]
fn a_job_that_ends_while_no_daemon_runs_counts_up_to_its_end() {
    for (ran, outcome) in [
        (10 * MINUTE - 1, Outcome::Passed),
        (10 * MINUTE, Outcome::Deadline),
    ] {
        let mut world = World::new(ONE_STEP, true);
        world.busy();
        world.gate(Some(10 * MINUTE));
        world.pass(MINUTE);
        world.idle();
        world.sample();
        world.engine = None;
        world.sim.clock.advance(Duration::from_millis(ran));
        world.sim.finish(world.pid("unit"), 0);
        world.restart(HOUR);
        assert_eq!(world.result().outcome, outcome, "{ran}");
    }
}

#[test]
fn a_job_that_ended_unseen_uses_up_at_most_one_sample() {
    let config = format!("{CONFIG}[enforcement]\nconflicts = []\n");
    let groups = CgroupSupport {
        controllers: Controllers {
            cpu: true,
            memory: true,
            pids: true,
        },
        can_create_child: true,
    };
    let rerunnable = ONE_STEP.replace("run = 'unit'\n", "run = 'unit'\nrerunnable = true\n");
    let mut world = World::on(Sim::new(&config, Some(groups)), &rerunnable, true);
    let (id, _events) = world.gate(Some(10 * MINUTE));
    world.sample();
    let lost = world.pid("unit");
    let groups = world.sim.groups.clone().unwrap();
    for leaf in groups.leaves().keys() {
        groups.set_leaf_populated(leaf, Some(false));
    }
    assert!(world.sim.spawner.lose_shim(lost));
    world.sim.host.set_start_token(lost, None);
    world.restart(HOUR);
    world.engine().attach(id, None).unwrap();
    world.sample();
    assert_ne!(world.pid("unit"), lost);
    world.pass(10 * MINUTE - GAP - 1);
    assert_eq!(groups.kills().len(), 0);
    world.pass(1);
    assert_eq!(groups.kills().len(), 1);
    world.end("unit", 137);
    assert_eq!(
        world.result().resource_interruptions,
        [past_deadline(
            "ran 10 m of the 10 m allowed; waited 59 m 55 s"
        )]
    );
}

#[test]
fn an_hour_that_a_clock_jumps_adds_at_most_one_sample_to_either_clock() {
    enum Jump {
        Wall(i64),
        /// The clock that goes on while the machine sleeps.
        Both,
    }
    let hour = i64::try_from(HOUR).unwrap();
    for keeping in [false, true] {
        for restarted in [false, true] {
            for (jump, added) in [
                (Jump::Wall(hour), 0),
                (Jump::Wall(-hour), 0),
                (Jump::Both, GAP),
            ] {
                for deadline in [None, Some(10 * MINUTE)] {
                    let mut world = World::new(TIMED, keeping);
                    let (id, _events) = world.gate(deadline);
                    world.sample();
                    world.pass(4 * MINUTE);
                    match jump {
                        Jump::Wall(by) => {
                            world.clock.ahead_ms.store(by, Ordering::SeqCst);
                        }
                        Jump::Both => world.sim.clock.advance(Duration::from_millis(HOUR)),
                    }
                    world.sample();
                    if restarted {
                        world.restart(0);
                        world.engine().attach(id, None).unwrap();
                    }
                    world.pass(6 * MINUTE - added - 1);
                    let case = format!("{keeping} {restarted} {added} {deadline:?}");
                    assert_eq!(world.signalled(), [], "{case}");
                    world.pass(1);
                    assert_eq!(world.signalled().len(), 1, "{case}");
                }
            }
        }
    }
}

#[test]
fn a_setup_that_ended_during_an_upgrade_runs_no_deadline_down() {
    let mut world = World::new(
        "version = 1\n[resources.db]\nsetup = 'make'\n[steps.unit]\nrun = 'unit'\n\
         uses = ['db']\n[gates]\ndefault = ['unit']\n",
        true,
    );
    world.gate(Some(10 * MINUTE));
    world.sample();
    world.pass(2 * MINUTE);
    let mark = MaintenanceMark {
        owner: "upgrade".into(),
        reason: "upgrade".into(),
        boot_id: "fake-boot".into(),
        until: "2026-12-11T00:07:00Z".parse().unwrap(),
        level: BlockLevel::Stop,
    };
    write_mark(&world.sim.state, Some(&mark)).unwrap();
    world.end("make", 0);
    world.pass(5 * MINUTE);
    world.pass(8 * MINUTE - 1);
    assert_eq!(world.signalled(), []);
    world.pass(1);
    world.assert_past_deadline("unit", "ran 10 m of the 10 m allowed; waited 5 m");
}

#[test]
fn a_wall_clock_set_during_a_setup_does_not_count_after_a_restart() {
    let mut world = World::new(
        "version = 1\n[resources.db]\nsetup = 'make'\n[steps.unit]\nrun = 'unit'\n\
         uses = ['db']\n[gates]\ndefault = ['unit']\n",
        true,
    );
    let (id, _events) = world.gate(Some(10 * MINUTE));
    world.sample();
    world.pass(MINUTE);
    // Less than the time that a setup has.
    world.clock.ahead_ms.store(180_000, Ordering::SeqCst);
    world.restart(0);
    world.engine().attach(id, None).unwrap();
    world.end("make", 0);
    world.pass(9 * MINUTE - 1);
    assert_eq!(world.signalled(), []);
    world.pass(1);
    world.assert_past_deadline("unit", "ran 10 m of the 10 m allowed; waited 0 ms");
}

#[test]
fn a_gate_that_an_older_version_accepted_keeps_a_deadline_from_its_submission() {
    let mut world = World::new(ONE_STEP, true);
    world.busy();
    let (id, _events) = world.gate(Some(10 * MINUTE));
    let path = world.sim.state.join(format!("runs/{id}/timing.json"));
    let mut timing: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let marked = timing.as_object_mut().unwrap();
    assert_eq!(marked.remove("deadline_counts_running"), Some(json!(true)));
    fs::write(&path, timing.to_string()).unwrap();
    world.restart(MINUTE);
    world.engine().attach(id, None).unwrap();
    world.pass(9 * MINUTE - 1);
    assert_eq!(world.records("request_finished").len(), 0);
    world.pass(1);
    let result = world.result();
    assert_eq!(result.outcome, Outcome::Deadline);
    assert_eq!(result.resource_interruptions, []);
}

#[test]
fn a_gate_stopped_at_its_deadline_gives_the_figures_after_a_restart_too() {
    let mut world = World::new(ONE_STEP, true);
    world.gate(Some(10 * MINUTE));
    world.sample();
    world.pass(10 * MINUTE);
    let pid = world.pid("unit");
    assert_eq!(world.signalled(), [(pid, Signal::TERM)]);
    world.engine = None;
    world.sim.finish(pid, 143);
    world.restart(HOUR);
    let result = world.result();
    assert_eq!(result.outcome, Outcome::Deadline);
    assert_eq!(
        result.resource_interruptions,
        [past_deadline("ran 10 m of the 10 m allowed; waited 0 ms")]
    );
}
