//! What a daemon that is killed owes the setup and teardown hooks it had started.

mod sim_support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use airspace_engine::{Engine, EngineDeps, InputError, InputStore};
use airspace_host::fake::{FakeRelease, FakeSpawn, FakeSpawner};
use airspace_host::{
    CgroupSupport, Controllers, ExitRecord, HeldRequest, HeldShim, HostError, ProtectedFile,
    Signal, SpawnRequest, Spawned, Spawner,
};
use airspace_model::RequestId;
use airspace_proto::{Guard, Request, RequestOptions};
use serde_json::{Value, json};
use sim_support::{GIB, Sim};

const MARKER: &str = "private-marker-508";
const UNKNOWN: &str =
    "setup was interrupted and its effect is unknown; it was torn down and not repeated";
const UNSTORED: &str = "setup stdout exceeds 64 KiB or could not be stored";
const IDLE: &str = "[resources]\nidle_teardown = '1s'\n";
/// Whether the CPUs are in use counts from the next tick on.
const SAMPLED_AT_ONCE: &str = "[cpu]\nwindow = '1ms'\nstart_charge = '0s'\n";
const DELEGATED: CgroupSupport = CgroupSupport {
    controllers: Controllers {
        cpu: true,
        memory: true,
        pids: true,
    },
    can_create_child: true,
};

/// Two shards that can run at once, each with an instance of `db`.
fn two_steps(pool: u32) -> String {
    format!(
        "version = 1\n[resources.db]\nsetup = 'make {{name}}'\nteardown = 'drop {{name}}'\n\
         pool = {pool}\n[steps.first]\nrun = 'first'\nuses = ['db']\n\
         [steps.second]\nrun = 'second'\nuses = ['db']\n[gates]\ndefault = ['first', 'second']\n"
    )
}

const ONE_STEP: &str = "version = 1\n[resources.db]\nsetup = 'make {name}'\n\
     teardown = 'drop {name}'\n[steps.unit]\nrun = 'unit'\nuses = ['db']\n\
     [gates]\ndefault = ['unit']\n";
const STEP_AFTER_STEP: &str = "version = 1\n[resources.db]\nsetup = 'make {name}'\n\
     teardown = 'drop {name}'\n[steps.first]\nrun = 'first'\nuses = ['db']\n\
     [steps.second]\nrun = 'second'\nuses = ['db']\nneeds = ['first']\n\
     [gates]\ndefault = ['second']\n";
const TWO_RESOURCES: &str = "version = 1\n[resources.cache]\nsetup = 'warm {name}'\n\
     teardown = 'cool {name}'\n[resources.db]\nsetup = 'make {name}'\nteardown = 'drop {name}'\n\
     [resources.web]\nports = 2\n[steps.unit]\nrun = 'unit'\nuses = ['cache', 'db', 'web']\n\
     threads = '1..3'\n[gates]\ndefault = ['unit']\n";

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

struct World {
    sim: Sim,
    store: Arc<Held>,
    engine: Option<Engine>,
}

impl World {
    fn new(config: &str, declaration: &str) -> Self {
        Self::on(Sim::new(config, None), declaration)
    }

    fn on(sim: Sim, declaration: &str) -> Self {
        sim.declaration(declaration);
        let mut world = Self {
            sim,
            store: Arc::default(),
            engine: None,
        };
        world.start();
        world
    }

    fn start(&mut self) {
        self.start_with(self.sim.deps());
    }

    fn start_with(&mut self, deps: EngineDeps) {
        self.engine = Some(Engine::open_with_inputs(deps, self.store.clone()).unwrap());
        // A hook may have been started already, and a process without a token counts as gone.
        for pid in self.sim.spawner.running() {
            let token = FakeSpawner::start_token_for(pid);
            self.sim.host.set_start_token(pid, Some(token));
        }
    }

    fn kill(&mut self) {
        drop(self.engine.take().expect("a running daemon"));
    }

    fn restart(&mut self) {
        self.kill();
        self.start();
    }

    fn restart_with_busy_ports(&mut self, ports: &[u16]) {
        for port in ports {
            self.sim.ports.occupy(*port);
        }
        self.restart();
    }

    fn engine(&mut self) -> &mut Engine {
        self.engine.as_mut().unwrap()
    }

    fn tick(&mut self) {
        self.pass(1);
    }

    fn pass(&mut self, ms: u64) {
        self.sim.tick(self.engine.as_mut().unwrap(), ms);
    }

    fn submit(&mut self) -> RequestId {
        self.submit_with("/homes/caller")
    }

    fn submit_with(&mut self, home: &str) -> RequestId {
        let mut request = self.sim.gate(Guard::Off);
        let Request::SubmitGate { env, .. } = &mut request else {
            unreachable!()
        };
        env.insert("REQUEST_TOKEN".into(), "request-value-377".into());
        let options = RequestOptions {
            caller_env: teardown_env(home),
            rejoin_ms: Some(30 * 60 * 1000),
            ..RequestOptions::default()
        };
        self.engine().submit_gate_with(request, &options).unwrap()
    }

    fn commands(&self) -> Vec<String> {
        let spawns = self.sim.spawner.spawns().into_iter();
        spawns.map(|spawn| spawn.command).collect()
    }

    fn newest(&self) -> FakeSpawn {
        self.sim.spawner.spawns().pop().unwrap()
    }

    /// Ends a command well, after the exports that a setup prints for its instance.
    fn succeed(&self, spawn: &FakeSpawn) {
        if let Some((kind, name)) = setup_of(&spawn.command) {
            let exports = format!("{kind}_DSN={MARKER}-{name}\n");
            assert!(self.sim.spawner.print_to_slot(spawn.pid, &exports));
        }
        self.sim.finish(spawn.pid, 0);
    }

    /// Ends the newest command well and lets the daemon see it.
    fn succeed_newest(&mut self) -> FakeSpawn {
        let newest = self.newest();
        self.succeed(&newest);
        self.tick();
        newest
    }

    fn lose(&self, pid: u32) {
        assert!(self.sim.spawner.lose_shim(pid));
        self.sim.host.set_start_token(pid, None);
    }

    fn records(&self, kind: &str) -> Vec<Value> {
        let rows = self.sim.rows("ledger.jsonl").into_iter();
        rows.map(|row| row["rec"].clone())
            .filter(|record| record["type"] == kind)
            .collect()
    }

    /// The outcome of a finished request and why its shards were interrupted.
    fn ended(&self, id: &RequestId) -> (String, i64, Vec<String>) {
        let finished = self.records("request_finished");
        let mut of_id = finished
            .iter()
            .map(|record| &record["result"])
            .filter(|result| result["id"] == id.as_str());
        let result = of_id.next().expect("a finished request");
        assert!(of_id.next().is_none(), "{id} finished twice");
        let interruptions = result["resource_interruptions"].as_array().unwrap();
        (
            result["outcome"].as_str().unwrap().into(),
            result["exit_code"].as_i64().unwrap(),
            interruptions
                .iter()
                .map(|interruption| interruption["detail"].as_str().unwrap().into())
                .collect(),
        )
    }

    fn side_file(&self, name: &str, of: &str) -> PathBuf {
        self.sim.state.join(format!("instances/{name}.{of}.json"))
    }

    /// What has to hold however the daemon was treated.
    fn check(&mut self) {
        // Join the estimate writer before it can rename a file between listing and reading it.
        self.kill();
        for path in files(&self.sim.state) {
            let Some(bytes) = sim_support::read_listed(&path) else {
                continue;
            };
            for secret in [MARKER, "request-value-377", "/homes/caller"] {
                let found = bytes
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes());
                assert!(!found, "{secret} is in {}", path.display());
            }
        }
        let ledger = fs::read_to_string(self.sim.state.join("ledger.jsonl")).unwrap();
        for line in ledger.lines() {
            let row: installed::Frame = serde_json::from_str(line).unwrap_or_else(|error| {
                panic!("the installed version cannot read {line}: {error}")
            });
            assert_eq!(row.v, 1);
        }
    }

    /// Checks that nothing is left of any instance, and of any file in secret memory.
    fn check_torn_down(&mut self) {
        self.check();
        assert_eq!(
            self.records("instance_created").len(),
            self.records("instance_destroyed").len()
        );
        assert_eq!(files(&self.sim.state.join("instances")), [] as [PathBuf; 0]);
        assert_eq!(self.store.names(), [] as [String; 0]);
    }
}

fn setup_of(command: &str) -> Option<(&'static str, &str)> {
    let (verb, name) = command.split_once(' ')?;
    match verb {
        "make" => Some(("DB", name)),
        "warm" => Some(("CACHE", name)),
        _ => None,
    }
}

fn teardown_env(home: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("HOME".into(), home.into()),
        ("PATH".into(), "/homes/caller/bin".into()),
    ])
}

fn passed() -> (String, i64, Vec<String>) {
    ("passed".into(), 0, Vec::new())
}

fn interrupted(why: &str) -> (String, i64, Vec<String>) {
    ("resource_interrupted".into(), 71, vec![why.into()])
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            found.push(path);
        }
    }
    found
}

fn sorted(mut commands: Vec<String>) -> Vec<String> {
    commands.sort();
    commands
}

/// Runs one gate to the end of its teardowns and kills the daemon at the given moment, of which
/// there are two for each command: while it runs, and once it has ended unseen. False when there
/// is no such moment.
fn run_with_a_restart(declaration: &str, moment: usize, expected: &[&str]) -> bool {
    let mut world = World::new(IDLE, declaration);
    let id = world.submit();
    let mut moments = 0..;
    let mut restarted = false;
    let mut restart_now = |world: &mut World| {
        if moments.next() == Some(moment) {
            world.restart();
            restarted = true;
        }
    };
    let mut quiet = 0;
    while quiet < 3 {
        // Long enough for an idle instance to be torn down once nothing else is left to do.
        world.pass(if quiet == 0 { 1 } else { 1000 });
        let running = world.sim.spawner.running();
        let spawns = world.sim.spawner.spawns();
        let Some(spawn) = spawns
            .iter()
            .find(|spawn| Some(&spawn.pid) == running.first())
        else {
            quiet += 1;
            continue;
        };
        quiet = 0;
        restart_now(&mut world);
        world.succeed(spawn);
        restart_now(&mut world);
    }
    let when = format!("moment {moment}");
    assert_eq!(world.ended(&id), passed(), "{when}");
    let kinds = world.commands().into_iter().map(|command| {
        let (kind, _) = command.split_once(' ').unwrap_or((&command, ""));
        kind.to_owned()
    });
    assert_eq!(sorted(kinds.collect()), expected, "{when}");
    let mut made = Vec::new();
    let mut dropped = Vec::new();
    for spawn in world.sim.spawner.spawns() {
        match spawn.command.split_once(' ') {
            Some(("make" | "warm", name)) => {
                assert_eq!(spawn.env["REQUEST_TOKEN"], "request-value-377");
                made.push(name.to_owned());
            }
            Some((_, name)) => {
                assert_eq!(spawn.env, teardown_env("/homes/caller"), "{when}");
                dropped.push(name.to_owned());
            }
            None => check_exports(&spawn, &when),
        }
    }
    assert_eq!(sorted(made), sorted(dropped), "{when}");
    world.check_torn_down();
    restarted
}

/// Each instance has its own exports, so a shard that got those of another one is found out.
fn check_exports(shard: &FakeSpawn, when: &str) {
    let first = &shard.env["AIRSPACE_NAME"];
    let own = |name: &str| format!("{MARKER}-{name}");
    if first.ends_with("_cache_0") {
        assert_eq!(shard.env["CACHE_DSN"], own(first), "{when}");
        assert_eq!(
            shard.env["DB_DSN"],
            own(&first.replace("_cache_", "_db_")),
            "{when}"
        );
        assert_eq!(shard.env["AIRSPACE_PORT_COUNT"], "2", "{when}");
        assert_eq!(shard.env["AIRSPACE_THREADS"], "3", "{when}");
    } else {
        assert_eq!(shard.env["DB_DSN"], own(first), "{when}");
    }
}

#[test]
fn a_restart_at_any_moment_repeats_no_hook_and_no_shard() {
    let one = two_steps(1);
    let two = two_steps(2);
    for (declaration, expected) in [
        (one.as_str(), &["drop", "first", "make", "second"][..]),
        (
            two.as_str(),
            &["drop", "drop", "first", "make", "make", "second"],
        ),
        (TWO_RESOURCES, &["cool", "drop", "make", "unit", "warm"]),
    ] {
        let mut moments = 0;
        while run_with_a_restart(declaration, moments, expected) {
            moments += 1;
        }
        assert_eq!(moments, expected.len() * 2, "{declaration}");
    }
}

/// Looks at the side file of each hook at the moment the hook is let go.
struct Watching {
    inner: Arc<FakeSpawner>,
    instances: PathBuf,
    seen: Arc<Mutex<Vec<(String, u64)>>>,
}

impl Spawner for Watching {
    fn spawn(&self, request: SpawnRequest) -> Result<Spawned, HostError> {
        panic!("started without being held: {request:?}")
    }

    fn hold(&self, request: HeldRequest) -> Result<HeldShim, HostError> {
        let command = request.spawn.command.clone();
        let Some((verb, name)) = command.split_once(' ') else {
            return self.inner.hold(request);
        };
        let kind = if verb == "make" { "setup" } else { "teardown" };
        let path = self.instances.join(format!("{name}.{kind}.json"));
        let exit = request.spawn.exit_file.clone();
        assert!(!path.exists(), "{command} has a record before its shim");
        let held = self.inner.hold(request)?;
        let spawned = held.spawned.clone();
        let seen = Arc::clone(&self.seen);
        Ok(HeldShim::new(spawned.clone(), move |deadline| {
            let record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(record["pid"], json!(spawned.pid));
            assert_eq!(
                record["token"],
                json!({
                    "boot_id": spawned.start_token.boot_id,
                    "starttime": spawned.start_token.starttime,
                })
            );
            assert_eq!(record["group"]["invocation"], "fake-invocation");
            assert_eq!(record["exit"], json!(exit));
            let kind = kind.to_owned();
            seen.lock().unwrap().push((kind, u64::from(spawned.pid)));
            held.release(deadline)
        }))
    }

    fn signal_session(&self, sid: u32, signal: Signal) -> Result<usize, HostError> {
        self.inner.signal_session(sid, signal)
    }

    fn read_exit(&self, exit_file: &Path) -> Result<Option<ExitRecord>, HostError> {
        self.inner.read_exit(exit_file)
    }
}

#[test]
fn both_hooks_have_their_side_file_before_they_are_released() {
    let mut world = World::on(Sim::new(IDLE, Some(DELEGATED)), ONE_STEP);
    world.kill();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let deps = EngineDeps {
        spawner: Arc::new(Watching {
            inner: world.sim.spawner.clone(),
            instances: world.sim.state.join("instances"),
            seen: seen.clone(),
        }),
        ..world.sim.deps()
    };
    world.start_with(deps);
    world.tick();
    world.submit();
    world.tick();
    let setup = world.succeed_newest();
    let shard = world.succeed_newest();
    world.pass(1000);
    let teardown = world.newest();
    assert_eq!(
        *seen.lock().unwrap(),
        [
            ("setup".to_owned(), u64::from(setup.pid)),
            ("teardown".to_owned(), u64::from(teardown.pid)),
        ]
    );
    let released: Vec<u32> = world
        .sim
        .spawner
        .releases()
        .iter()
        .map(|(pid, _)| *pid)
        .collect();
    assert_eq!(released, [setup.pid, shard.pid, teardown.pid]);
    world.succeed_newest();
    world.check_torn_down();
}

#[test]
fn a_setup_that_was_never_released_runs_once_after_the_restart() {
    for recorded in [true, false] {
        let mut world = World::new(IDLE, ONE_STEP);
        let id = world.submit();
        world.sim.spawner.set_next_release(FakeRelease::Never);
        world.tick();
        let held = world.newest();
        let (_, name) = setup_of(&held.command).unwrap();
        world.kill();
        if !recorded {
            // As if the daemon had died just before it wrote the record.
            fs::remove_file(world.side_file(name, "setup")).unwrap();
        }
        world.start();
        world.tick();
        world.tick();
        assert_eq!(world.sim.spawner.releases().len(), 1, "{recorded}");
        world.succeed_newest();
        world.succeed_newest();
        assert_eq!(world.ended(&id), passed(), "{recorded}");
        let make = format!("make {name}");
        assert_eq!(world.commands(), [&make, &make, "unit"], "{recorded}");
        world.pass(1000);
        world.succeed_newest();
        world.check_torn_down();
    }
}

#[test]
fn a_setup_with_an_unknown_effect_is_torn_down_and_not_repeated() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Case {
        LostWhileDown,
        LostWhileUp,
        ExportsIncomplete,
    }
    for case in [
        Case::LostWhileDown,
        Case::LostWhileUp,
        Case::ExportsIncomplete,
    ] {
        let mut world = World::new(IDLE, ONE_STEP);
        let id = world.submit();
        world.tick();
        let setup = world.newest();
        let (_, name) = setup_of(&setup.command).unwrap();
        if case == Case::LostWhileUp {
            world.lose(setup.pid);
        } else {
            world.kill();
            if case == Case::LostWhileDown {
                world.lose(setup.pid);
            } else {
                world.succeed(&setup);
                let entry = world.store.names().pop().unwrap();
                world.store.get(&entry).unwrap().clear_slot(0).unwrap();
            }
            world.start();
        }
        world.tick();
        assert_eq!(world.ended(&id), interrupted(UNKNOWN), "{case:?}");
        let teardown = world.newest();
        assert_eq!(teardown.command, format!("drop {name}"), "{case:?}");
        assert_eq!(teardown.env, teardown_env("/homes/caller"), "{case:?}");
        world.succeed_newest();
        world.pass(1000);
        assert_eq!(world.commands(), [setup.command, teardown.command]);
        world.check_torn_down();
    }
}

#[test]
fn a_setup_whose_failure_could_not_be_recorded_is_not_repeated_by_the_next_daemon() {
    let mut world = World::new(IDLE, ONE_STEP);
    let id = world.submit();
    world.tick();
    let setup = world.newest();
    world.lose(setup.pid);
    world.engine().ledger_mut().fail_next_append("job_finished");
    assert!(world.engine().tick().is_err());
    world.restart();
    world.tick();
    assert_eq!(world.ended(&id), interrupted(UNKNOWN));
    world.succeed_newest();
    let teardown = setup.command.replace("make", "drop");
    assert_eq!(world.commands(), [setup.command, teardown]);
    world.check_torn_down();
}

#[test]
fn a_setup_that_failed_unseen_is_a_failed_setup() {
    let mut world = World::new(IDLE, ONE_STEP);
    let id = world.submit();
    world.tick();
    let setup = world.newest();
    world.kill();
    world.sim.finish(setup.pid, 6);
    world.start();
    world.tick();
    assert_eq!(world.ended(&id), interrupted("setup hook exited 6"));
    world.succeed_newest();
    let teardown = setup.command.replace("make", "drop");
    assert_eq!(world.commands(), [setup.command, teardown]);
    world.check_torn_down();
}

#[test]
fn what_is_left_of_a_setup_without_its_shim_is_waited_for() {
    let mut world = World::on(Sim::new(IDLE, Some(DELEGATED)), ONE_STEP);
    world.tick();
    let id = world.submit();
    world.tick();
    let setup = world.newest();
    let groups = world.sim.groups.clone().unwrap();
    let leaf = groups
        .leaf_of(setup.cgroup_procs.as_ref().unwrap())
        .unwrap();
    world.kill();
    world.lose(setup.pid);
    groups.set_leaf_populated(&leaf, Some(true));
    world.start();
    for _ in 0..3 {
        world.tick();
    }
    assert_eq!(world.commands().len(), 1, "torn down under its setup");
    assert_eq!(world.records("request_finished"), [] as [Value; 0]);
    groups.set_leaf_populated(&leaf, Some(false));
    world.tick();
    assert_eq!(world.ended(&id), interrupted(UNKNOWN));
    assert_eq!(
        world.newest().command,
        setup.command.replace("make", "drop")
    );
    world.succeed_newest();
    world.check_torn_down();
}

#[test]
fn a_setup_may_print_64_kib_and_not_a_byte_more() {
    for (length, fits) in [(65536, true), (65537, false)] {
        for restart in [false, true] {
            let mut world = World::new(IDLE, ONE_STEP);
            let id = world.submit();
            world.tick();
            let setup = world.newest();
            let value = "x".repeat(length - "DB_DSN=\n".len());
            let exports = format!("DB_DSN={value}\n");
            assert_eq!(exports.len(), length);
            assert!(world.sim.spawner.print_to_slot(setup.pid, &exports));
            world.sim.finish(setup.pid, 0);
            if restart {
                world.restart();
            }
            world.tick();
            let next = world.newest();
            if fits {
                assert_eq!(next.command, "unit");
                assert_eq!(next.env["DB_DSN"], value);
                continue;
            }
            assert_eq!(next.command, setup.command.replace("make", "drop"));
            assert_eq!(world.ended(&id), interrupted(UNSTORED));
            world.succeed_newest();
            world.check_torn_down();
        }
    }
}

#[test]
fn a_setup_without_a_place_for_its_exports_is_not_started() {
    let mut world = World::new(IDLE, ONE_STEP);
    let id = world.submit();
    let entry = world.store.names().pop().unwrap();
    let payload = world.store.get(&entry).unwrap().payload().unwrap();
    let without_slots = ProtectedFile::create(&payload, 0).unwrap();
    world.store.put(&entry, without_slots).unwrap();
    world.tick();
    let (outcome, code, why) = world.ended(&id);
    assert_eq!((outcome.as_str(), code), ("resource_interrupted", 71));
    assert!(why[0].starts_with("no place for its exports: "), "{why:?}");
    let teardown = world.succeed_newest();
    assert!(teardown.command.starts_with("drop "));
    assert_eq!(world.commands(), [teardown.command]);
    world.check_torn_down();
}

#[test]
fn a_setup_stopped_at_its_time_limit_stays_failed_even_if_it_then_exits_0() {
    let limit = "[resources]\nidle_teardown = '1s'\nsetup_timeout = '10s'\n";
    let mut world = World::new(limit, ONE_STEP);
    let id = world.submit();
    world.tick();
    let setup = world.newest();
    world.pass(10_000);
    assert_eq!(
        world.sim.spawner.signals(),
        [(setup.pid, Signal::TERM)],
        "at its limit"
    );
    world.kill();
    world.succeed(&setup);
    world.start();
    world.tick();
    assert_eq!(
        world.newest().command,
        setup.command.replace("make", "drop")
    );
    let finished = world.records("job_finished");
    assert_eq!(finished[0]["reason"], "timeout");
    assert_eq!(world.ended(&id).1, 71);
    world.succeed_newest();
    world.check_torn_down();
}

#[test]
fn a_request_cancelled_around_the_restart_stops_its_setup_and_tears_it_down() {
    for before in [true, false] {
        let mut world = World::new(IDLE, ONE_STEP);
        let id = world.submit();
        world.tick();
        let setup = world.newest();
        if before {
            world.engine().cancel(&id).unwrap();
        }
        world.restart();
        if !before {
            assert_eq!(world.sim.spawner.signals(), []);
            world.engine().cancel(&id).unwrap();
        }
        let stopped = world.sim.spawner.signals();
        assert!(
            !stopped.is_empty()
                && stopped
                    .iter()
                    .all(|sent| *sent == (setup.pid, Signal::TERM))
        );
        // Its shell can trap the signal and still exit well.
        world.succeed(&setup);
        world.tick();
        assert_eq!(world.ended(&id).0, "cancelled");
        world.succeed_newest();
        let teardown = setup.command.replace("make", "drop");
        assert_eq!(world.commands(), [setup.command, teardown]);
        world.check_torn_down();
    }
}

#[test]
fn a_shard_taken_over_gets_a_free_port_block_and_goes_on_without_one() {
    // Four ports, of which the shard gets two next to each other.
    let ports = "[ports]\nrange = '21000-21003'\n";
    for (busy, expected) in [
        (&[][..], "21000"),
        (&[21000][..], "21001"),
        (&[21000, 21002][..], "21000"),
    ] {
        let mut world = World::new(ports, TWO_RESOURCES);
        let id = world.submit();
        world.tick();
        world.succeed_newest();
        world.restart_with_busy_ports(busy);
        world.tick();
        world.succeed_newest();
        let unit = world.succeed_newest();
        assert_eq!(unit.command, "unit", "{busy:?}");
        assert_eq!(unit.env["AIRSPACE_PORT_BASE"], expected, "{busy:?}");
        assert_eq!(world.ended(&id), passed(), "{busy:?}");
    }
}

#[test]
fn an_idle_instance_is_reused_only_while_the_request_that_set_it_up_is_unfinished() {
    for finished in [false, true] {
        let declaration = if finished { ONE_STEP } else { STEP_AFTER_STEP };
        let mut world = World::new(SAMPLED_AT_ONCE, declaration);
        let first = world.submit();
        world.tick();
        let setup = world.succeed_newest();
        let (_, name) = setup_of(&setup.command).unwrap();
        // Nothing starts while every CPU is in use, so the instance is idle at the restart.
        world.sim.host.set_snapshot(Sim::snapshot(8, 16 * GIB));
        world.tick();
        world.succeed_newest();
        let waiting = if finished { world.submit() } else { first };
        world.tick();
        assert_eq!(world.commands().len(), 2);
        world.restart();
        world.tick();
        world.sim.host.set_snapshot(Sim::snapshot(0, 16 * GIB));
        world.tick();
        world.tick();
        let next = world.newest();
        if finished {
            assert_eq!(next.command, format!("drop {name}"));
            assert_eq!(next.env, teardown_env("/homes/caller"));
            assert_eq!(world.commands().len(), 3, "the name is still in use");
            world.succeed_newest();
            world.tick();
            assert_eq!(world.newest().command, setup.command);
            world.succeed_newest();
            assert_eq!(world.newest().command, "unit");
        } else {
            assert_eq!(next.command, "second");
            assert_eq!(next.env["DB_DSN"], format!("{MARKER}-{name}"));
        }
        world.succeed_newest();
        assert_eq!(world.ended(&waiting), passed());
        world.check();
    }
}

#[test]
fn a_shard_whose_first_instance_is_gone_after_the_restart_waits_for_a_new_one() {
    let only_cache = "version = 1\n[resources.cache]\nsetup = 'warm {name}'\n\
         teardown = 'cool {name}'\n[steps.unit]\nrun = 'unit'\nuses = ['cache']\n\
         [gates]\ndefault = ['unit']\n";
    let mut world = World::new("", only_cache);
    let first = world.submit();
    world.tick();
    let warm = world.succeed_newest().command;
    world.succeed_newest();
    assert_eq!(world.ended(&first), passed());
    world.sim.declaration(TWO_RESOURCES);
    let second = world.submit();
    world.tick();
    let make = world.newest();
    assert!(make.command.starts_with("make "), "{}", make.command);

    world.restart();
    world.tick();
    let cool = world.newest();
    assert_eq!(cool.command, warm.replace("warm", "cool"));
    world.succeed(&make);
    world.tick();
    world.tick();
    assert_eq!(world.newest().pid, cool.pid, "the pool of one is in use");
    world.succeed_newest();
    world.tick();
    assert_eq!(world.succeed_newest().command, warm);
    let unit = world.succeed_newest();
    check_exports(&unit, "after the new setup");
    assert_eq!(world.ended(&second), passed());
    let commands = world.commands().into_iter();
    let repeats = commands.filter(|command| *command == make.command);
    assert_eq!(repeats.count(), 1);
    world.check();
}

#[test]
fn a_teardown_that_ran_across_a_restart_keeps_its_name_until_it_has_ended() {
    let mut world = World::new(IDLE, ONE_STEP);
    world.submit();
    world.tick();
    let setup = world.succeed_newest();
    world.succeed_newest();
    world.pass(1000);
    let teardown = world.newest();
    assert_eq!(teardown.command, setup.command.replace("make", "drop"));

    world.restart();
    let next = world.submit();
    for _ in 0..3 {
        world.tick();
    }
    assert_eq!(world.newest().pid, teardown.pid, "the name is still in use");
    world.succeed(&teardown);
    world.tick();
    world.tick();
    let again = world.succeed_newest();
    assert_eq!(again.command, setup.command);
    world.succeed_newest();
    assert_eq!(world.ended(&next), passed());
    world.pass(1000);
    world.succeed_newest();
    world.check_torn_down();
}

#[test]
fn a_teardown_that_was_never_released_runs_after_the_restart_and_an_unknown_one_does_not() {
    for released in [false, true] {
        let mut world = World::new(IDLE, ONE_STEP);
        world.submit();
        world.tick();
        world.succeed_newest();
        world.succeed_newest();
        if !released {
            world.sim.spawner.set_next_release(FakeRelease::Never);
        }
        world.pass(1000);
        let teardown = world.newest();
        world.kill();
        if released {
            world.lose(teardown.pid);
        }
        world.start();
        world.tick();
        if released {
            assert_eq!(world.commands().len(), 3, "the teardown was repeated");
        } else {
            let again = world.newest();
            assert_ne!(again.pid, teardown.pid);
            assert_eq!(again.command, teardown.command);
            assert_eq!(again.env, teardown_env("/homes/caller"));
            world.succeed_newest();
        }
        world.tick();
        world.check_torn_down();
    }
}

#[test]
fn a_teardown_record_of_an_earlier_instance_does_not_answer_for_a_new_one() {
    let mut world = World::new(IDLE, ONE_STEP);
    world.submit();
    world.tick();
    let setup = world.succeed_newest();
    let (_, name) = setup_of(&setup.command).unwrap();
    world.succeed_newest();
    world.pass(1000);
    let path = world.side_file(name, "teardown");
    let left_over = fs::read(&path).unwrap();
    world.succeed_newest();
    assert!(!path.exists());
    // As if the daemon had died between the row and the removal.
    fs::write(&path, left_over).unwrap();

    let id = world.submit();
    world.tick();
    assert!(!path.exists());
    assert_eq!(world.newest().command, setup.command);
    world.restart();
    world.tick();
    world.succeed_newest();
    world.succeed_newest();
    assert_eq!(world.ended(&id), passed());
    assert_eq!(world.commands().len(), 5);
}

#[test]
fn a_file_is_kept_while_an_instance_without_a_teardown_uses_its_slot() {
    let declaration = ONE_STEP.replace("teardown = 'drop {name}'\n", "");
    let mut world = World::new(IDLE, &declaration);
    let first = world.submit();
    world.tick();
    let setup = world.succeed_newest();
    world.succeed_newest();
    assert_eq!(world.ended(&first), passed());
    world.tick();
    assert_eq!(world.store.names().len(), 1);
    assert_eq!(world.records("instance_destroyed"), [] as [Value; 0]);

    world.pass(1000);
    assert_eq!(world.commands(), [setup.command.as_str(), "unit"]);
    world.check_torn_down();
}

/// How commit b2f00cc reads the ledger. It must never follow a change of the current types.
#[allow(dead_code)]
mod installed {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use jiff::Timestamp;
    use serde::Deserialize;

    type JobId = String;
    type RequestId = String;

    #[derive(Deserialize)]
    pub struct Frame {
        pub v: u32,
        pub rec: LedgerRecord,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum LedgerRecord {
        DaemonStarted {
            ts: Timestamp,
            pid: u32,
        },
        RequestSubmitted {
            ts: Timestamp,
            id: RequestId,
            request: Box<Request>,
            #[serde(default)]
            fingerprint: Option<String>,
        },
        JobQueued {
            ts: Timestamp,
            job: Box<JobSpec>,
        },
        JobStarted {
            ts: Timestamp,
            job: JobId,
            pid: u32,
            start_token: JobStartToken,
            leaf: Option<PathBuf>,
        },
        JobFinished {
            ts: Timestamp,
            #[serde(default)]
            reason: Option<String>,
            job: JobId,
            outcome: Outcome,
            exit_code: i32,
            duration_ms: u64,
            peak_bytes: u64,
        },
        JobRequeued {
            ts: Timestamp,
            job: JobId,
            reason: String,
        },
        RequestFinished {
            ts: Timestamp,
            result: RequestResult,
        },
        ProfileSet {
            ts: Timestamp,
            name: String,
            source: ProfileSource,
            until: Option<Timestamp>,
        },
        HoldSet {
            ts: Timestamp,
            purpose: String,
            threads: u32,
            until: Option<Timestamp>,
        },
        HoldReleased {
            ts: Timestamp,
            purpose: String,
        },
        LimitSet {
            ts: Timestamp,
            id: RequestId,
            threads: Option<u32>,
        },
        ConfigSet {
            ts: Timestamp,
            key: String,
            value: String,
        },
        ProposalPending {
            ts: Timestamp,
            repo: PathBuf,
            proposal: PendingProposal,
        },
        ProposalResolved {
            ts: Timestamp,
            repo: PathBuf,
            step: String,
            unit: String,
        },
        Control {
            ts: Timestamp,
            op: String,
            caller: String,
        },
        InstanceCreated {
            ts: Timestamp,
            repo: PathBuf,
            resource: String,
            name: String,
        },
        InstanceDestroyed {
            ts: Timestamp,
            repo: PathBuf,
            resource: String,
            name: String,
        },
        Attached {
            ts: Timestamp,
            id: RequestId,
        },
        Detached {
            ts: Timestamp,
            id: RequestId,
        },
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    pub enum RequestResult {
        Gate(GateResult),
        Run(RunResult),
    }

    #[derive(Deserialize)]
    pub struct JobStartToken {
        pub boot_id: String,
        pub starttime: u64,
    }

    #[derive(Deserialize)]
    pub struct JobSpec {
        pub id: JobId,
        pub request: RequestId,
        pub kind: JobKind,
        pub argv: Vec<String>,
        pub cwd: PathBuf,
        pub env: BTreeMap<String, String>,
        pub threads: ThreadRange,
        pub mem_bytes: Option<u64>,
        pub preemptible: bool,
        pub rerunnable: bool,
        pub label: Option<String>,
        pub client: Option<String>,
        pub repo: Option<PathBuf>,
        pub repo_name: Option<String>,
        pub gate: Option<String>,
        pub step: Option<String>,
        pub shard: Option<u32>,
        pub seed: u64,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum JobKind {
        Run,
        Shard,
    }

    #[derive(Deserialize)]
    pub struct ThreadRange {
        pub min: u32,
        pub max: u32,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "kebab-case")]
    pub enum ProfileSource {
        Default,
        Set,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
    pub enum Request {
        Hello {
            proto: u32,
            client: String,
            client_version: String,
        },
        SubmitRun {
            #[serde(default)]
            submission_token: Option<String>,
            argv: Vec<String>,
            cwd: String,
            env: BTreeMap<String, String>,
            threads: Threads,
            mem_bytes: Option<u64>,
            label: Option<String>,
            fail_fast: bool,
            preemptible: bool,
            id: Option<String>,
        },
        SubmitGate {
            #[serde(default)]
            submission_token: Option<String>,
            #[serde(default)]
            id: Option<String>,
            repo: String,
            gate: String,
            steps: Vec<String>,
            base: Option<String>,
            env: BTreeMap<String, String>,
            fallback_argv: Option<Vec<String>>,
            fail_fast: bool,
            deadline_ms: Option<u64>,
            guard: Guard,
            label: Option<String>,
            client: Option<String>,
        },
        AttachSubmission {
            submission_token: String,
            #[serde(default)]
            fingerprint: Option<String>,
        },
        CancelSubmission {
            submission_token: String,
            fingerprint: String,
        },
        Attach {
            id: String,
        },
        Cancel {
            id: String,
        },
        Status {},
        Queue {},
        Why {
            id: String,
        },
        Doctor {},
        ProfileList {},
        ProfileUse {
            name: String,
            for_ms: Option<u64>,
            until: Option<String>,
        },
        HoldStarts {
            for_ms: Option<u64>,
            until: Option<String>,
        },
        ReleaseStarts {},
        HoldThreads {
            purpose: String,
            threads: u32,
            for_ms: Option<u64>,
            until: Option<String>,
        },
        ReleaseThreads {
            purpose: String,
        },
        Limit {
            id: String,
            threads: Option<u32>,
        },
        SerialList {
            repo: String,
        },
        SerialAdd {
            repo: String,
            step: String,
            unit: String,
            reason: String,
            evidence: Option<String>,
            note: Option<String>,
        },
        SerialRemove {
            repo: String,
            step: String,
            unit: String,
        },
        SerialDismiss {
            repo: String,
            step: String,
            unit: String,
        },
        SerialProve {
            #[serde(default)]
            submission_token: Option<String>,
            repo: String,
            step: String,
            unit: String,
            runs: u32,
            seed: Option<u64>,
            label: Option<String>,
            client: Option<String>,
        },
        SubmitRepro {
            #[serde(default)]
            submission_token: Option<String>,
            id: String,
            step: Option<String>,
            shard: u32,
            label: Option<String>,
        },
        ConfigSet {
            key: String,
            value: String,
        },
        DashboardToken {
            rotate: bool,
        },
        GateDetail {
            id: String,
        },
        Log {
            id: String,
            step: String,
            shard: u32,
            offset: u64,
            max_bytes: u32,
        },
        History {
            days: u32,
        },
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Guard {
        Write,
        Report,
        Off,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Threads {
        pub min: u32,
        pub max: u32,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Outcome {
        Passed,
        Failed,
        Queued,
        Preempted,
        ResourceInterrupted,
        Cancelled,
        Deadline,
        Skipped,
        Error,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename = "gate_result")]
    pub struct GateResult {
        pub proto: u32,
        pub id: String,
        pub repo: String,
        pub gate: String,
        pub outcome: Outcome,
        pub exit_code: i32,
        pub submitted_at: String,
        pub finished_at: String,
        pub wall_ms: u64,
        pub waited_ms: u64,
        pub steps: Vec<StepResult>,
        pub serial_proposals: Vec<SerialProposal>,
        pub serial_written: bool,
        pub lint: Vec<LintFinding>,
        pub resource_interruptions: Vec<ResourceInterruption>,
    }

    #[derive(Deserialize)]
    pub struct StepResult {
        pub step: String,
        pub outcome: Outcome,
        pub needs: Vec<String>,
        pub wall_ms: u64,
        pub shards: Vec<ShardResult>,
        pub guard: Vec<GuardResult>,
    }

    #[derive(Deserialize)]
    pub struct ShardResult {
        pub shard: u32,
        pub of: u32,
        pub serial: bool,
        pub units: Vec<String>,
        pub threads: u32,
        pub attempts: u32,
        pub outcome: Outcome,
        pub exit_code: Option<i32>,
        pub duration_ms: u64,
        pub log: String,
        pub peak_bytes: u64,
        pub waits: Vec<ShardWait>,
    }

    #[derive(Deserialize)]
    pub struct GuardResult {
        pub unit: String,
        pub failed_in_parallel: bool,
        pub passed_alone: bool,
    }

    #[derive(Deserialize)]
    pub struct ResourceInterruption {
        pub step: String,
        pub shard: u32,
        pub kind: String,
        pub detail: String,
    }

    #[derive(Deserialize)]
    pub struct SerialProposal {
        pub step: String,
        pub unit: String,
        pub reason: String,
        pub evidence: String,
        pub since: String,
        pub note: Option<String>,
    }

    #[derive(Deserialize)]
    pub struct LintFinding {
        pub path: String,
        pub line: u32,
        pub col: u32,
        pub rule: String,
        pub severity: Severity,
        pub message: String,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Severity {
        Error,
        Warning,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename = "run_result")]
    pub struct RunResult {
        #[serde(default)]
        pub reason: Option<String>,
        pub proto: u32,
        pub id: String,
        pub outcome: Outcome,
        pub exit_code: i32,
        pub waited_ms: u64,
        pub wall_ms: u64,
        pub peak_bytes: u64,
    }

    #[derive(Deserialize)]
    pub struct ShardWait {
        pub reason: String,
        pub ms: u64,
    }

    #[derive(Deserialize)]
    pub struct PendingProposal {
        pub step: String,
        pub unit: String,
        pub gate: String,
        pub observed_at: String,
        pub failed_in_parallel: bool,
        pub passed_alone: bool,
    }
}
