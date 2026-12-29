mod sim_support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, SystemTime};

use airspace_engine::{Engine, EngineDeps};
use airspace_host::fake::{FAKE_FIRST_PID, FakeClock, FakeHost};
use airspace_host::{CgroupSupport, CgroupUsage, Clock, Controllers, SessionUsage};
use airspace_model::{CpuList, HostFacts, HostSnapshot, MachineConfig, PressureLine};
use airspace_proto::{Guard, Message, Request};
use sim_support::{GIB, Sim};

const EVERY_SAMPLE: &str = "[sampler]\nhistory_interval = '1ms'\n";
const STEP_MS: u64 = 250;
const STEPS_PER_S: u64 = 4;
/// More readings than any test here takes.
const READINGS: u64 = 400;

/// The fake clock with a wall clock that can be set, as after a suspend or by a time server.
struct SetClock {
    clock: Arc<FakeClock>,
    offset_ms: AtomicI64,
}

impl Clock for SetClock {
    fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    fn wall(&self) -> SystemTime {
        let offset = self.offset_ms.load(Ordering::SeqCst);
        let by = Duration::from_millis(offset.unsigned_abs());
        if offset < 0 {
            self.clock.wall() - by
        } else {
            self.clock.wall() + by
        }
    }
}

/// A host whose busy time is what its jobs use, plus `other`.
struct World {
    sim: Sim,
    facts: HostFacts,
    config: MachineConfig,
    clock: Arc<SetClock>,
    engine: Engine,
    /// Threads that a job started from now on keeps busy.
    rate: f64,
    rates: BTreeMap<u32, f64>,
    other: f64,
    cpu_pressure: f64,
    events: Vec<Receiver<Message>>,
}

impl World {
    fn new(threads: u32, config: &str) -> Self {
        let facts = HostFacts {
            name: "measured".into(),
            threads,
            mem_total: 64 * GIB,
            l3_cpu0: CpuList::parse("0").unwrap(),
        };
        let mut sim = Sim::new("", Some(support()));
        sim.host = Arc::new(FakeHost::new(facts.clone(), snapshot(&facts, 0.0, 0.0)));
        let text = format!("{EVERY_SAMPLE}{config}");
        let mut config =
            MachineConfig::resolve_with_state_dir(Some(&text), &facts, &sim.state).unwrap();
        config.memory.mode = airspace_model::MemoryMode::Shadow;
        let clock = Arc::new(SetClock {
            clock: sim.clock.clone(),
            offset_ms: AtomicI64::new(0),
        });
        let engine = open(&sim, &config, &clock);
        Self {
            sim,
            facts,
            config,
            clock,
            engine,
            rate: 1.0,
            rates: BTreeMap::new(),
            other: 0.0,
            cpu_pressure: 0.0,
            events: Vec::new(),
        }
    }

    fn submit(&mut self, count: usize, min: u32, max: u32) {
        for _ in 0..count {
            let (_, events) = self.sim.submit_run(&mut self.engine, min, max);
            self.events.push(events);
        }
    }

    /// Submits gates of one shard that runs one test file and is granted 4 threads.
    fn submit_gates(&mut self, count: usize) {
        self.sim.declaration(
            "version = 1\n[steps.unit]\nrun = 'test {units}'\nunits = ['*.case']\nthreads = 4\n\
             [gates]\ndefault = ['unit']\n",
        );
        std::fs::write(self.sim.repo.join("a.case"), "").unwrap();
        for _ in 0..count {
            let gate = self.sim.gate(Guard::Off);
            let id = self.engine.submit_gate(gate).unwrap();
            self.events.push(self.engine.attach(id, None).unwrap());
        }
    }

    /// Runs one such gate for 3 s with that many threads busy, and lets the busy time forget it.
    fn learn_gate(&mut self, rate: f64) {
        self.rate = rate;
        self.submit_gates(1);
        self.step();
        assert_eq!(self.running(), 1);
        self.run_for(3);
        self.end(1);
        self.run_for(3);
        assert_eq!(self.running(), 0);
    }

    /// Starts a job as the first of this world, with the readings that its counter gives.
    fn start_reading(&mut self, threads: u32, rate: f64, counters: impl IntoIterator<Item = u64>) {
        self.rates.insert(FAKE_FIRST_PID, rate);
        self.submit(1, threads, threads);
        self.step();
        self.script(FAKE_FIRST_PID, counters);
    }

    /// Ends the daemon and starts the next, with the jobs still running.
    fn restart(self, offset_ms: i64) -> Self {
        let Self {
            sim,
            config,
            clock,
            engine,
            ..
        } = self;
        drop(engine);
        clock.offset_ms.store(offset_ms, Ordering::SeqCst);
        let engine = open(&sim, &config, &clock);
        Self {
            sim,
            config,
            clock,
            engine,
            ..self
        }
    }

    /// Ends that many jobs with everything they used already read.
    fn end(&self, count: usize) {
        for pid in self.sim.spawner.running().into_iter().take(count) {
            self.groups().lose_leaf(&self.leaf(pid));
            self.sim.finish(pid, 0);
        }
    }

    fn step(&mut self) {
        let running = self.sim.spawner.running();
        let busy: f64 = running.iter().filter_map(|pid| self.rates.get(pid)).sum();
        self.sim
            .host
            .set_snapshot(snapshot(&self.facts, busy + self.other, self.cpu_pressure));
        self.sim.tick(&mut self.engine, STEP_MS);
        for pid in self.sim.spawner.running() {
            if self.rates.contains_key(&pid) {
                continue;
            }
            self.rates.insert(pid, self.rate);
            let rate = self.rate;
            self.script(pid, (1..=READINGS).map(|step| used_us(rate, step)));
        }
    }

    fn run_for(&mut self, seconds: u64) {
        for _ in 0..seconds * STEPS_PER_S {
            self.step();
        }
    }

    fn script(&self, pid: u32, counters: impl IntoIterator<Item = u64>) {
        let readings = counters.into_iter().map(|cpu_usage_usec| CgroupUsage {
            cpu_usage_usec,
            ..CgroupUsage::default()
        });
        self.groups().script_usage(&self.leaf(pid), readings);
    }

    fn groups(&self) -> &airspace_host::fake::FakeCgroups {
        self.sim.groups.as_ref().unwrap()
    }

    fn leaf(&self, pid: u32) -> String {
        let spawns = self.sim.spawner.spawns();
        let spawn = spawns.iter().find(|spawn| spawn.pid == pid).unwrap();
        self.groups()
            .leaf_of(spawn.cgroup_procs.as_ref().unwrap())
            .unwrap()
    }

    fn running(&self) -> usize {
        self.sim.spawner.running().len()
    }

    /// Threads that the jobs were measured to use, and those charged beyond that, at this sample.
    fn figures(&self) -> (f64, f64) {
        last_figures(&self.sim)
    }

    fn assert_figures(&self, used: f64, unseen: f64, when: &str) {
        let figures = self.figures();
        assert!(
            (figures.0 - used).abs() < 1e-6 && (figures.1 - unseen).abs() < 1e-6,
            "{when}: used and unseen are {figures:?}, not {:?}",
            (used, unseen)
        );
    }

    fn waits(&self) -> Vec<(String, String)> {
        let queue = self.engine.queue().into_iter();
        queue.map(|entry| (entry.reason, entry.detail)).collect()
    }
}

fn last_figure(sim: &Sim, name: &str) -> f64 {
    let log = std::fs::read_to_string(sim.state.join("utilisation.jsonl")).unwrap();
    let row: serde_json::Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    row[name].as_f64().unwrap()
}

fn last_figures(sim: &Sim) -> (f64, f64) {
    (
        last_figure(sim, "jobs_used_avg"),
        last_figure(sim, "jobs_unseen_avg"),
    )
}

/// Threads counted as idle at the last sample because the jobs that used them have ended.
fn given_back(sim: &Sim) -> f64 {
    last_figure(sim, "jobs_ended_avg")
}

fn support() -> CgroupSupport {
    CgroupSupport {
        controllers: Controllers {
            cpu: true,
            memory: true,
            pids: true,
        },
        can_create_child: true,
    }
}

fn open(sim: &Sim, config: &MachineConfig, clock: &Arc<SetClock>) -> Engine {
    Engine::open(EngineDeps {
        config: config.clone(),
        clock: clock.clone(),
        ..sim.deps()
    })
    .unwrap()
}

fn snapshot(facts: &HostFacts, busy: f64, cpu_pressure: f64) -> HostSnapshot {
    let mut snapshot = Sim::snapshot(0, 60 * GIB);
    snapshot.mem_total = facts.mem_total;
    snapshot.cpu_busy = (0..facts.threads)
        .map(|cpu| (cpu, (busy - f64::from(cpu)).clamp(0.0, 1.0)))
        .collect();
    snapshot.psi_cpu.some = Some(PressureLine {
        avg10: cpu_pressure,
        total_us: 0,
    });
    snapshot
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "a few hundred short steps"
)]
fn used_us(rate: f64, steps: u64) -> u64 {
    (rate * (steps * STEP_MS * 1_000) as f64).round() as u64
}

#[test]
fn a_machine_fills_with_one_thread_jobs_in_seconds_and_never_past_its_free_threads() {
    let mut world = World::new(32, "");
    world.submit(15, 1, 1);
    world.run_for(2);
    assert_eq!(world.running(), 15);

    // Two more than fit beside the 2 threads kept free.
    world.submit(17, 1, 1);
    world.run_for(4);
    assert_eq!(world.running(), 30, "6 s after the first");
    for _ in 0..10 * STEPS_PER_S {
        world.step();
        assert_eq!(world.running(), 30);
    }
    assert_eq!(
        world.waits(),
        [
            ("cpu".into(), "need 1, 0 free".into()),
            ("cpu".into(), "need 1, 0 free".into())
        ]
    );
    world.assert_figures(30.0, 0.0, "settled");
}

#[test]
fn waiting_jobs_take_the_threads_of_ended_ones_within_half_a_second() {
    let mut world = World::new(32, "");
    world.submit(30, 1, 1);
    world.run_for(10);
    assert_eq!(world.running(), 30);

    world.submit(10, 1, 1);
    world.end(10);
    world.step();
    world.step();
    assert_eq!(world.running(), 30, "500 ms after ten ended");

    world.submit(2, 1, 1);
    for _ in 0..10 * STEPS_PER_S {
        world.step();
        assert_eq!(world.running(), 30);
    }
}

/// Thread-milliseconds idle while jobs waited, as averaged and as corrected, from that row on.
fn missed(sim: &Sim, from: usize) -> (u64, u64) {
    let rows = sim.rows("utilisation.jsonl");
    rows[from..].iter().fold((0, 0), |total, row| {
        let figure = |row: &serde_json::Value| row["idle_waiting_thread_ms"].as_u64().unwrap();
        (total.0 + figure(row), total.1 + figure(&row["corrected"]))
    })
}

#[test]
fn threads_that_new_jobs_keep_busy_are_not_counted_as_idle() {
    let mut world = World::new(32, "");
    world.run_for(2);
    world.submit(35, 1, 1);
    world.step();
    assert_eq!(world.running(), 30);

    let from = world.sim.rows("utilisation.jsonl").len();
    world.run_for(3);
    assert_eq!(world.engine.queue().len(), 5);
    let (averaged, corrected) = missed(&world.sim, from);
    assert_eq!(corrected, 0);
    assert!(averaged > 20_000, "{averaged}");
}

#[test]
fn granted_threads_that_a_job_does_not_use_are_counted_as_idle() {
    let mut world = World::new(32, "");
    world.run_for(2);
    world.submit(8, 4, 4);
    world.step();
    assert_eq!(world.running(), 7);

    let from = world.sim.rows("utilisation.jsonl").len();
    world.run_for(3);
    assert_eq!(world.running(), 7);
    // 3 of the 4 threads of each job, and 2 that are too few for the job that waits.
    assert_eq!(missed(&world.sim, from).1, (7 * 3 + 2) * 3_000);
}

#[test]
fn idle_time_before_a_start_counts_and_the_start_itself_does_not() {
    let mut world = World::new(32, "");
    world.submit(35, 1, 1);
    world.run_for(10);
    assert_eq!(world.running(), 30);

    let from = world.sim.rows("utilisation.jsonl").len();
    world.end(10);
    let mut idle = 0;
    for _ in 0..3 * STEPS_PER_S {
        if !world.waits().is_empty() {
            idle += STEP_MS * u64::try_from(30 - world.running()).unwrap();
        }
        world.step();
    }
    assert_eq!(world.running(), 25);
    assert!(idle >= 10 * STEP_MS, "{idle}");
    assert_eq!(missed(&world.sim, from).1, idle);
}

#[test]
fn a_shard_with_a_record_is_charged_what_it_used_before() {
    let mut world = World::new(32, "");
    world.learn_gate(2.0);

    world.submit_gates(20);
    world.step();
    // 30 threads at 2 each, as long as the 4 of the next grant are free.
    assert_eq!(world.running(), 14);
    world.assert_figures(0.0, 28.0, "at the start");
    for _ in 0..8 * STEPS_PER_S {
        world.step();
        assert_eq!(world.running(), 14);
    }
    world.assert_figures(28.0, 0.0, "settled");
}

#[test]
fn a_step_that_only_ever_used_one_thread_is_charged_in_full_when_it_widens() {
    let mut world = World::new(32, "");
    world.learn_gate(1.0);
    world.learn_gate(1.0);

    world.rate = 4.0;
    world.submit_gates(20);
    world.step();
    assert_eq!(world.running(), 7);
    world.assert_figures(0.0, 28.0, "at the start");
    for _ in 0..8 * STEPS_PER_S {
        world.step();
        assert_eq!(world.running(), 7);
    }
    world.assert_figures(28.0, 0.0, "settled");
}

#[test]
fn ended_jobs_give_back_only_what_they_used_themselves() {
    let mut world = World::new(32, "");
    world.other = 6.0;
    world.rate = 0.5;
    world.run_for(2);
    world.submit(12, 1, 1);
    world.run_for(10);
    world.assert_figures(6.0, 0.0, "settled");

    // 32 threads less 2 kept free, 6 of other work and 1 for the two jobs still running.
    world.rate = 1.0;
    world.submit(40, 1, 1);
    world.end(10);
    world.step();
    assert_eq!(world.running(), 25);
    for _ in 0..5 * STEPS_PER_S {
        world.step();
        assert_eq!(world.running(), 25);
    }
}

#[test]
fn a_job_gives_nothing_back_while_processes_of_it_are_left() {
    let mut world = World::new(32, "");
    world.submit(30, 1, 1);
    world.run_for(10);
    let pid = world.sim.spawner.running()[0];
    let leaf = world.leaf(pid);
    world.groups().set_leaf_populated(&leaf, Some(true));
    world.sim.finish(pid, 0);
    world.other = 1.0;
    world.submit(1, 1, 1);
    for _ in 0..2 {
        world.step();
        assert_eq!(world.running(), 29);
        assert!(given_back(&world.sim).abs() < 1e-6);
    }

    world.other = 0.0;
    world.groups().set_leaf_populated(&leaf, Some(false));
    world.step();
    let back = given_back(&world.sim);
    assert!((0.5..=1.0).contains(&back), "{back}");
}

#[test]
fn a_job_is_charged_for_what_it_has_not_shown_until_it_is_six_seconds_old() {
    let mut world = World::new(32, "");
    world.run_for(2);
    world.rate = 0.4;
    world.submit(1, 1, 1);
    world.step();
    world.assert_figures(0.0, 1.0, "at the start");
    // Half of the 2 s window lies before the start, as it does in the host's busy time.
    world.run_for(1);
    world.assert_figures(0.2, 0.8, "at 1 s");
    world.run_for(1);
    world.assert_figures(0.4, 0.6, "at 2 s");
    for _ in 2 * STEPS_PER_S + 1..4 * STEPS_PER_S {
        world.step();
        world.assert_figures(0.4, 0.6, "before 4 s");
    }
    world.step();
    world.run_for(1);
    world.assert_figures(0.4, 0.3, "at 5 s");
    for _ in 0..10 {
        world.run_for(1);
        world.assert_figures(0.4, 0.0, "from 6 s on");
    }
}

#[test]
fn jobs_that_use_little_of_their_grant_make_room_under_the_profile_cap() {
    let mut world = World::new(32, "[profiles.desk]\nmax_threads = 8\n");
    world.rate = 0.1;
    world.submit(30, 1, 1);
    world.step();
    for _ in 0..4 * STEPS_PER_S {
        assert_eq!(world.running(), 8);
        world.step();
    }
    assert_eq!(world.running(), 8, "at 4 s");
    assert_eq!(world.waits()[0].0, "profile");
    world.run_for(2);
    // The first eight use 0.8 of the 8 threads, and each new one is charged in full.
    assert_eq!(world.running(), 15, "at 6 s");
}

#[test]
fn a_job_that_cannot_be_read_is_charged_for_two_seconds_then_starts_go_one_at_a_time() {
    let mut world = World::new(32, "");
    world.submit(1, 4, 4);
    world.step();
    let pid = world.sim.spawner.running()[0];
    world.groups().lose_leaf(&world.leaf(pid));

    world.run_for(1);
    world.rate = 0.0;
    world.submit(3, 1, 1);
    world.step();
    assert_eq!(world.running(), 4, "all three start together");
    world.step();
    world.step();
    world.step();
    world.assert_figures(0.0, 7.0, "at 2 s, with the three others charged too");

    world.step();
    world.assert_figures(0.0, 3.0, "after 2 s");
    world.submit(3, 1, 1);
    for running in [5, 6] {
        world.step();
        assert_eq!(world.running(), running);
        let (reason, detail) = world.waits().remove(0);
        assert_eq!(reason, "cpu");
        assert_eq!(
            detail,
            "the processor use of job j-0002 cannot be read, so jobs start one at a time"
        );
    }
    world.step();
    assert_eq!(world.running(), 7);
}

#[test]
fn a_counter_that_goes_backwards_counts_as_no_reading_once() {
    // The reading at 10 s starts again from nothing.
    let before = (1..10 * STEPS_PER_S).map(|step| used_us(3.0, step));
    let after = (0..READINGS).map(|step| used_us(3.0, step));
    let mut world = World::new(32, "");
    world.start_reading(8, 3.0, before.chain(after));

    for _ in 1..10 * STEPS_PER_S {
        world.step();
    }
    world.assert_figures(3.0, 0.0, "before 10 s");
    world.step();
    world.assert_figures(0.0, 8.0, "at the step back");
    world.step();
    let (used, unseen) = world.figures();
    // At most the one step that could not be measured is missing from the window's eight.
    assert!((2.6..=3.0).contains(&used), "{used}");
    assert!(unseen.abs() < 1e-6, "{unseen}");
    world.run_for(2);
    world.assert_figures(3.0, 0.0, "a window later");
}

#[test]
fn an_adopted_job_counts_with_its_grant_until_its_second_reading() {
    // What is charged from then on depends on the job's own age, not on the daemon's.
    for (seconds, unseen) in [(10, 0.0), (1, 3.0)] {
        let mut world = World::new(32, "");
        world.rate = 2.0;
        world.submit(1, 5, 5);
        world.step();
        world.run_for(seconds);

        let mut world = world.restart(0);
        world.step();
        world.assert_figures(0.0, 5.0, "at the first reading");
        world.step();
        world.assert_figures(2.0, unseen, "at the second reading");
    }
}

#[test]
fn an_adopted_job_that_cannot_be_read_is_charged_for_two_seconds() {
    let mut world = World::new(32, "");
    world.submit(1, 5, 5);
    world.step();
    world.run_for(10);
    let pid = world.sim.spawner.running()[0];
    let mut world = world.restart(0);
    world.groups().lose_leaf(&world.leaf(pid));

    world.step();
    world.run_for(2);
    world.assert_figures(0.0, 5.0, "2 s after the first try");
    world.step();
    world.assert_figures(0.0, 0.0, "after that");
}

#[test]
fn setting_the_wall_clock_or_suspending_does_not_change_a_jobs_age() {
    const HOUR_MS: i64 = 3_600_000;
    for offset_ms in [HOUR_MS, -HOUR_MS] {
        let mut world = World::new(32, "");
        world.rate = 0.4;
        world.submit(1, 1, 1);
        world.step();
        world.run_for(1);
        world.clock.offset_ms.store(offset_ms, Ordering::SeqCst);
        world.run_for(2);
        world.assert_figures(0.4, 0.6, "at 3 s");
        world.run_for(3);
        world.assert_figures(0.4, 0.0, "at 6 s");
    }
}

#[test]
fn a_wall_clock_set_back_across_a_restart_makes_an_adopted_job_count_as_new() {
    let mut world = World::new(32, "");
    world.rate = 2.0;
    world.submit(1, 5, 5);
    world.step();
    world.run_for(10);

    let mut world = world.restart(-3_600_000);
    world.step();
    world.step();
    world.assert_figures(2.0, 3.0, "at the second reading");
    world.run_for(6);
    world.assert_figures(2.0, 0.0, "6 s later");
}

#[test]
fn a_gap_between_samples_spreads_the_use_over_the_whole_gap() {
    // A second at one thread, then an hour in which the job used 1,800 s of processor time.
    let hour_us = 1_800_000_000;
    let first = (1..=STEPS_PER_S).map(|step| used_us(1.0, step));
    let later = (0..READINGS).map(|step| 1_000_000 + hour_us + used_us(1.0, step));
    let mut world = World::new(32, "");
    world.run_for(2);
    world.start_reading(4, 1.0, first.chain(later));
    world.run_for(1);
    world.assert_figures(0.5, 3.5, "before the gap");

    world.sim.tick(&mut world.engine, 3_600_000);
    let (used, unseen) = world.figures();
    assert!((used - 0.5).abs() < 0.001, "{used}");
    assert!(unseen.abs() < 1e-6, "{unseen}");
    world.submit(3, 1, 1);
    world.step();
    assert_eq!(world.running(), 4);
}

#[test]
fn starts_go_one_at_a_time_while_the_processors_are_crowded() {
    let mut world = World::new(32, "");
    world.rate = 0.0;
    world.cpu_pressure = 25.5;
    world.submit(8, 1, 1);
    for running in 1..=3 {
        world.step();
        assert_eq!(world.running(), running);
    }
    assert_eq!(
        world.waits()[0],
        (
            "cpu".into(),
            "processor pressure is 25.5%, over the 25% that counts as crowded, so jobs start one \
             at a time"
                .into()
        )
    );
    world.cpu_pressure = 25.0;
    world.step();
    assert_eq!(world.running(), 8);
}

#[test]
fn nothing_starts_past_the_most_jobs_at_once() {
    let mut world = World::new(32, "");
    world.rate = 0.0;
    world.submit(50, 1, 1);
    for _ in 0..15 * STEPS_PER_S {
        world.step();
        assert!(world.running() <= 48);
    }
    assert_eq!(world.running(), 48);
    let wait = (
        String::from("cpu"),
        String::from("48 jobs is the most at once here"),
    );
    assert_eq!(world.waits(), [wait.clone(), wait.clone()]);

    world.sim.finish(world.sim.spawner.running()[0], 0);
    world.step();
    assert_eq!(world.running(), 48);
    assert_eq!(world.waits(), [wait]);
}

#[test]
fn a_job_without_a_group_is_measured_by_its_session() {
    let sim = Sim::new(EVERY_SAMPLE, None);
    let mut engine = sim.open();
    sim.host.set_snapshot(Sim::snapshot(1, 16 * GIB));
    sim.submit_run(&mut engine, 2, 2);
    sim.tick(&mut engine, STEP_MS);
    let pid = sim.spawner.running()[0];
    for step in 1..=2 * STEPS_PER_S {
        sim.host.set_session_usage(
            pid,
            SessionUsage {
                processes: 1,
                rss_bytes: 0,
                cpu_usec: used_us(0.5, step),
            },
        );
        sim.tick(&mut engine, STEP_MS);
    }
    let (used, unseen) = last_figures(&sim);
    assert!((used - 0.5).abs() < 1e-6, "{used}");
    assert!((unseen - 1.5).abs() < 1e-6, "{unseen}");

    let session = |processes| SessionUsage {
        processes,
        ..SessionUsage::default()
    };
    sim.finish(pid, 0);
    // The job's last 6 of the 8 quarter seconds, once its last process has gone.
    for (processes, expected) in [(1, 0.0), (0, 0.375)] {
        sim.host.set_session_usage(pid, session(processes));
        sim.tick(&mut engine, STEP_MS);
        let back = given_back(&sim);
        assert!((back - expected).abs() < 1e-6, "{back}");
    }
}

#[test]
fn a_job_is_charged_anew_when_its_setup_ends_and_its_command_starts() {
    let mut world = World::new(32, "");
    world.sim.declaration(
        "version = 1\n[resources.db]\nsetup = 'make'\nteardown = 'drop'\n[steps.unit]\nrun = 'unit'\n\
         threads = 4\nuses = ['db']\n[gates]\ndefault = ['unit']\n",
    );
    let id = world
        .engine
        .submit_gate(world.sim.gate(Guard::Off))
        .unwrap();
    world.events.push(world.engine.attach(id, None).unwrap());
    let tick = |world: &mut World| world.sim.tick(&mut world.engine, STEP_MS);
    tick(&mut world);
    let setup = world.sim.spawner.spawns().remove(0);
    assert_eq!(setup.command, "make");
    for _ in 0..4 * STEPS_PER_S {
        tick(&mut world);
        world.assert_figures(0.0, 4.0, "while its setup is young");
    }
    for _ in 0..2 * STEPS_PER_S {
        tick(&mut world);
    }
    world.assert_figures(0.0, 0.0, "once its setup is 6 s old");

    world.sim.finish(setup.pid, 0);
    tick(&mut world);
    assert_eq!(world.sim.spawner.spawns()[1].command, "unit");
    world.assert_figures(0.0, 4.0, "when its command starts");
}

#[test]
fn seeded_jobs_never_overcommit_the_machine_and_never_wait_beside_a_free_thread() {
    const THREADS: u32 = 16;
    let mut seed = 347_u32;
    let mut random = |below: u32| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 16) % below
    };
    for other in 0..4 {
        let mut world = World::new(THREADS, "[cpu]\nmax_jobs = 1000\n");
        world.other = f64::from(other);
        world.run_for(2);
        // One of the 16 threads is kept free.
        let usable = f64::from(THREADS - 1 - other);
        let mut started = 0;
        for _ in 0..30 {
            while world.engine.queue().len() < 3 {
                let threads = 1 + random(4);
                world.submit(1, 1, threads);
                world.step();
            }
            // At most what the least grant allows, so that no job uses more than it was given.
            world.rate = f64::from(random(11)) / 10.0;
            for pid in world.sim.spawner.running() {
                if random(24) == 0 {
                    world.sim.finish(pid, 0);
                }
            }
            world.step();
            started = started.max(world.running());

            let (used, unseen) = world.figures();
            let room = (f64::from(world.engine.status().free_threads) - unseen).max(0.0);
            assert!(
                used + unseen + room <= usable + 1e-6,
                "{used} used, {unseen} unseen and {room} free of {usable}"
            );
            assert!(
                room < 1.0,
                "{} jobs wait beside {room} free threads",
                world.engine.queue().len()
            );
        }
        assert!(started > 4, "only {started} jobs ran at once");
    }
}

/// The most threads, tenths of a second, and hundredths of a thread used on average.
type Shard = (u32, u64, u32);

/// One gate's shards in each measured round of four gates, in the order they were queued.
const MEASURED_ROUNDS: [&str; 8] = [
    "1/12/96 1/392/29 1/5/90 1/236/53 1/208/71 1/216/62 1/247/47 1/307/56 1/88/66 1/289/66 \
     1/113/51 1/237/40 1/231/40 1/198/61 1/249/52",
    "2/11/162 2/214/68 2/8/130 2/55/197 2/35/178 2/141/91 2/35/184 2/58/183 2/106/89 2/51/179 \
     2/108/83 2/60/182 2/151/81 2/172/92 2/97/138 2/66/92 2/220/88",
    "1/75/106 1/64/97 1/89/93 1/6/87 1/62/95 1/111/95 1/127/104 1/66/91 1/62/91 1/62/91 \
     1/26/96 1/83/98 1/7/270 1/4/53 1/4/95 1/41/93 1/6/97 1/29/95 1/36/94 1/4/65 1/38/109 \
     1/42/93 1/4/69 1/3/91 1/17/96 1/23/96 1/5/93 1/27/95 1/24/74 1/6/95 1/30/94 1/4/68 \
     1/14/335 1/8/82 1/18/94 1/5/48 1/4/63 1/16/92 1/4/67 1/11/92 1/9/96 1/3/73 1/3/92 \
     1/10/93 1/6/87 1/2/88 1/3/79 1/4/93 1/13/93 1/9/92 1/5/87 1/4/93 1/6/84 1/4/89 1/4/90 \
     1/3/85 1/3/82 1/3/64 1/3/87 1/3/83 1/3/71 1/4/84 1/360/26 1/107/88",
    "1/106/97 1/29/98 1/37/98 1/29/97 1/7/88 4/141/107 2/51/201 2/173/88 2/76/103 2/147/89 \
     2/50/72 2/107/96 2/55/92 2/143/94 2/36/96 2/64/92 2/120/88 2/101/85 2/43/89 2/78/103 \
     2/117/101",
    "1/383/30 1/128/103 1/114/94 1/90/91 1/105/96 1/81/105 1/66/95 1/74/91 1/91/85 1/88/95 \
     1/86/123 1/84/94 1/68/90 1/117/77 1/78/89 1/64/89 1/91/74 1/56/81 1/88/82",
    "2/59/192 2/48/181 1/50/97 1/47/96 1/18/94 1/7/97 1/7/97 1/9/97 6/377/29 2/58/166 \
     2/71/113 2/137/105 2/19/94 2/101/98 2/55/98 2/68/96 2/113/100 2/69/81 2/30/79 2/36/178 \
     2/57/156 2/73/181 2/60/121 2/27/175 2/21/101",
    "1/384/30 1/131/104 1/116/95 1/110/97 1/88/92 1/83/105 1/64/94 1/76/90 1/70/92 1/93/91 \
     1/67/95 1/68/95 1/56/91 1/66/140 1/87/89 1/66/91 1/59/94 1/79/75 1/62/109 1/71/91",
    "7/125/116 2/101/95 2/142/89 2/114/90 2/125/85 2/39/185 2/105/74 2/64/177 2/51/169 \
     2/63/161 2/41/172 2/118/74 2/76/88 2/42/71 2/78/105 2/137/74 2/132/76 2/121/87",
];
/// What the rest of the machine used on average during those rounds.
const OTHER_THREADS: f64 = 2.3;
const GATES: usize = 4;
/// How far the median job's busiest 2 s was above its average, as a part of the average.
const SWING: f64 = 0.27;

/// Thread-milliseconds idle while a job waited for a thread, and all of them in that time.
#[derive(Default)]
struct Missed {
    averaged: u64,
    corrected: Option<u64>,
    really: f64,
    of: u64,
}

/// Processor time a job uses in each step of its life, as threads over that step.
fn steps_of(shard: Shard, swing: f64, odd: bool) -> Vec<f64> {
    let (_, tenths, use_pct) = shard;
    let ms = tenths * 100;
    let average = f64::from(use_pct) / 100.0;
    (0..ms.div_ceil(STEP_MS))
        .map(|step| {
            let part = (ms - step * STEP_MS).min(STEP_MS);
            let up = (step / 8 % 2 == 0) == odd;
            let level = if up { 1.0 + swing } else { 1.0 - swing };
            average * level * f64::from(u32::try_from(part).unwrap()) / 250.0
        })
        .collect()
}

fn shards_of(round: &str) -> Vec<Shard> {
    round
        .split_whitespace()
        .map(|shard| {
            let mut parts = shard.split('/').map(|part| part.parse::<u32>().unwrap());
            let mut next = || parts.next().unwrap();
            (next(), next().into(), next())
        })
        .collect()
}

fn replay(shards: &[Shard], config: &str, swing: f64) -> Missed {
    let mut world = World::new(32, config);
    world.other = OTHER_THREADS;
    world.run_for(2);
    let queue: Vec<Shard> = shards
        .iter()
        .flat_map(|shard| std::iter::repeat_n(*shard, GATES))
        .collect();
    for (index, (most, ..)) in queue.iter().enumerate() {
        let mut request = world.sim.run(1, *most, false, true);
        let Request::SubmitRun { env, .. } = &mut request else {
            unreachable!("a run")
        };
        env.insert("SHARD".into(), index.to_string());
        let id = world.engine.submit_run(request, world.sim.stdio()).unwrap();
        world.events.push(world.engine.attach(id, None).unwrap());
    }

    let from = world.sim.rows("utilisation.jsonl").len();
    let mut alive: BTreeMap<u32, (Vec<f64>, usize)> = BTreeMap::new();
    let mut seen = 0;
    let mut missed = Missed::default();
    while seen < queue.len() || !alive.is_empty() {
        let used: f64 = alive.values().map(|(steps, at)| steps[*at]).sum();
        if world.waits().iter().any(|(reason, _)| reason == "cpu") {
            missed.of += 32 * STEP_MS;
            missed.really += (30.0 - world.other - used).max(0.0) * 250.0;
        }
        let sample = snapshot(&world.facts, used + world.other, 0.0);
        world.sim.host.set_snapshot(sample);
        alive.retain(|pid, (steps, at)| {
            *at += 1;
            if *at == steps.len() {
                world.sim.finish(*pid, 0);
            }
            *at < steps.len()
        });
        world.sim.tick(&mut world.engine, STEP_MS);

        let spawns = world.sim.spawner.spawns();
        for spawn in &spawns[seen..] {
            let index: usize = spawn.env["SHARD"].parse().unwrap();
            let steps = steps_of(queue[index], swing, index % 2 == 0);
            let mut total = 0.0;
            let counters: Vec<u64> = steps
                .iter()
                .map(|step| {
                    total += step;
                    used_us(total, 1)
                })
                .collect();
            world.script(spawn.pid, counters);
            alive.insert(spawn.pid, (steps, 0));
        }
        seen = spawns.len();
    }

    for row in &world.sim.rows("utilisation.jsonl")[from..] {
        missed.averaged += row["idle_waiting_thread_ms"].as_u64().unwrap();
        let corrected = row["corrected"]["idle_waiting_thread_ms"].as_u64();
        missed.corrected = corrected.map(|ms| ms + missed.corrected.unwrap_or(0));
    }
    missed
}

/// Prints what share of the machine's threads would be missed in the measured rounds. Assumes that
/// each of the four gates has the same shards, that a shard takes as long and uses as much as it
/// did then, that planned times are exact, and that neither memory, the disk nor processor
/// pressure holds a start. The jobs have no record, so each is charged its whole grant.
#[test]
#[ignore = "prints a projection and checks nothing"]
#[expect(clippy::cast_precision_loss, reason = "a few minutes in milliseconds")]
fn project_the_missed_share_of_the_measured_rounds() {
    println!("charge  order          use     averaged  corrected  real");
    for charge in ["2s", "4s"] {
        for longest_first in [false, true] {
            for swing in [0.0, SWING] {
                let config = format!("[cpu]\nstart_charge = '{charge}'\n");
                let mut total = Missed::default();
                for round in MEASURED_ROUNDS {
                    let mut shards = shards_of(round);
                    if longest_first {
                        shards.sort_by_key(|(_, tenths, _)| std::cmp::Reverse(*tenths));
                    }
                    let missed = replay(&shards, &config, swing);
                    total.averaged += missed.averaged;
                    total.corrected = missed.corrected.map(|ms| ms + total.corrected.unwrap_or(0));
                    total.really += missed.really;
                    total.of += missed.of;
                }
                let share = |ms: f64| 100.0 * ms / total.of as f64;
                let corrected = total.corrected.map_or(f64::NAN, |ms| share(ms as f64));
                println!(
                    "{charge:6}  {:13}  {:6}  {:7.2}%  {corrected:8.2}%  {:5.2}%",
                    if longest_first {
                        "longest first"
                    } else {
                        "as measured"
                    },
                    if swing > 0.0 { "swings" } else { "steady" },
                    share(total.averaged as f64),
                    share(total.really),
                );
            }
        }
    }
}
