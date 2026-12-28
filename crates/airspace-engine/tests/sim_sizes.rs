mod sim_support;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, mpsc::Receiver};

use airspace_decl::repo_key;
use airspace_engine::{Engine, EngineDeps};
use airspace_host::fake::{FakeHost, FakeSpawn};
use airspace_host::{CgroupSupport, CgroupUsage, Clock, Controllers};
use airspace_model::{
    CpuList, HostFacts, HostSnapshot, MachineConfig, PressureLine, PressureSample,
};
use airspace_proto::{Guard, Message, Outcome, QueueEntry, Request};
use airspace_store::Estimates;
use sim_support::{EPOCH, GIB, Sim, outcome};

const TICK_MS: u64 = 250;
const LATE_ARRIVAL_MS: u64 = 1_750;
const SLOW_FILE: &str = "z-slow.case";
const JOB_MEMORY: u64 = 32 * 1024 * 1024;
// `memory.startup_settle` (2 s) and the two memory readings a new job needs before the next starts.
const UNSEEN_START_MS: u64 = 2_750;
const DELEGATED: CgroupSupport = CgroupSupport {
    controllers: Controllers {
        cpu: true,
        memory: true,
        pids: true,
    },
    can_create_child: true,
};

const GATE: &str = r#"
version = 1

[steps.test]
run = "printf '%s\n' {units}"
units = ["*.case"]
shards = "2..64"
threads = 1
mem = "32MiB"

[gates]
default = ["test"]
"#;

struct Machine {
    threads: u32,
    gib: u64,
    profile: &'static str,
    allowed: u32,
    pressure_files: bool,
}

impl Machine {
    fn snapshot(&self, busy: u32, now_ms: u64) -> HostSnapshot {
        let pressure = PressureSample {
            some: self.pressure_files.then_some(PressureLine {
                avg10: 1.0,
                total_us: now_ms * 10,
            }),
            full: self.pressure_files.then_some(PressureLine {
                avg10: 0.0,
                total_us: 0,
            }),
        };
        HostSnapshot {
            sampled_at: EPOCH.parse().unwrap(),
            cpu_busy: (0..self.threads)
                .map(|cpu| (cpu, f64::from(cpu < busy)))
                .collect(),
            mem_available: self.gib * GIB,
            mem_total: self.gib * GIB,
            psi_cpu: pressure,
            psi_memory: pressure,
        }
    }

    fn open(&self, sim: &mut Sim) -> Engine {
        let facts = HostFacts {
            name: "mixed load".into(),
            threads: self.threads,
            mem_total: self.gib * GIB,
            l3_cpu0: CpuList::parse("0").unwrap(),
        };
        sim.host = Arc::new(FakeHost::new(facts.clone(), self.snapshot(0, 0)));
        let mut config = MachineConfig::resolve_with_state_dir(
            Some(&fs::read_to_string(&sim.config).unwrap()),
            &facts,
            &sim.state,
        )
        .unwrap();
        config.enforcement.conflicts.clear();
        Engine::open(EngineDeps {
            config,
            ..sim.deps()
        })
        .unwrap()
    }
}

struct Job {
    ends_ms: u64,
    threads: u32,
}

fn fixture(sim: &Sim) -> BTreeMap<String, u64> {
    let mut files: BTreeMap<_, _> = (0..24)
        .map(|i| {
            (
                format!("short-{i:02}.case"),
                1_000 + u64::from(i % 3_u32) * 1_000,
            )
        })
        .collect();
    files.insert("short-00.case".into(), 9_000);
    files.insert(SLOW_FILE.into(), 60_000);
    sim.declaration(GATE);
    let repo = repo_key(&sim.repo);
    let mut estimates = Estimates::load(&sim.state).unwrap();
    for (file, &ms) in &files {
        fs::write(sim.repo.join(file), "").unwrap();
        estimates.record_unit_duration(&repo, "test", file, ms);
    }
    estimates.save().unwrap();
    files
}

fn submit_gate(sim: &Sim, engine: &mut Engine) -> Receiver<Message> {
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    engine.attach(id, None).unwrap()
}

fn submit_run(sim: &Sim, engine: &mut Engine, max: u32) -> Receiver<Message> {
    let mut request = sim.run(1, max, false, true);
    let Request::SubmitRun { mem_bytes, .. } = &mut request else {
        unreachable!();
    };
    *mem_bytes = Some(JOB_MEMORY);
    let id = engine.submit_run(request, sim.stdio()).unwrap();
    engine.attach(id, None).unwrap()
}

fn batch_files(spawn: &FakeSpawn) -> Vec<&str> {
    spawn
        .command
        .split_ascii_whitespace()
        .map(|word| word.trim_matches('\''))
        .filter(|word| Path::new(word).extension().is_some_and(|ext| ext == "case"))
        .collect()
}

fn start_jobs(
    sim: &Sim,
    spawns: &[FakeSpawn],
    files: &BTreeMap<String, u64>,
    now: u64,
    active: &mut BTreeMap<u32, Job>,
) {
    let groups = sim.groups.as_ref().unwrap();
    for spawn in spawns {
        let threads: u32 = spawn.env["AIRSPACE_THREADS"].parse().unwrap();
        let ms: u64 = if spawn.env.contains_key("AIRSPACE_GATE_ID") {
            batch_files(spawn).iter().map(|unit| files[*unit]).sum()
        } else {
            3_000
        };
        let leaf = groups
            .leaf_of(spawn.cgroup_procs.as_ref().unwrap())
            .unwrap();
        groups.script_usage(
            &leaf,
            (1..=ms.div_ceil(TICK_MS)).map(|tick| CgroupUsage {
                cpu_usage_usec: u64::from(threads) * tick * TICK_MS * 1_000,
                memory_current: JOB_MEMORY,
                ..CgroupUsage::default()
            }),
        );
        active.insert(
            spawn.pid,
            Job {
                ends_ms: now + ms,
                threads,
            },
        );
    }
}

/// How long threads have been free beside waiting work. Every job needs one thread and has memory
/// to spare, with no dependencies or leases.
#[derive(Default)]
struct Waits {
    idle: u64,
    paced: u64,
}

impl Waits {
    fn check(&mut self, free: u32, queued: &[QueueEntry], at: &str) {
        // A job with no history starts alone, so its wait is bounded by its own rule.
        let behind_a_start = |job: &QueueEntry| job.reason == "start_burst";
        if free > 0 && queued.iter().any(behind_a_start) {
            self.paced += TICK_MS;
            assert!(
                self.paced <= UNSEEN_START_MS,
                "{at}: no start for {} ms behind an unobserved one",
                self.paced
            );
        } else {
            self.paced = 0;
        }
        if free > 0 && queued.iter().any(|job| !behind_a_start(job)) {
            self.idle += TICK_MS;
            assert!(
                self.idle <= 2_000,
                "{at}: {free} threads were free for {} ms while work fit",
                self.idle
            );
        } else {
            self.idle = 0;
        }
    }
}

fn mixed_load(machine: &Machine) {
    let case = format!(
        "{} threads, {} GiB, {}, pressure files: {}",
        machine.threads, machine.gib, machine.profile, machine.pressure_files
    );
    let mut sim = Sim::new(
        &format!("[profile]\ndefault = '{}'", machine.profile),
        Some(DELEGATED),
    );
    let files = fixture(&sim);
    let mut engine = machine.open(&mut sim);
    sim.tick(&mut engine, TICK_MS);
    let status = engine.status();
    assert_eq!(status.profile.name, machine.profile, "{case}");
    let limit = f64::from(machine.allowed);
    let reported_limit = status.facts.cpu.expect("active CPU budget").limit;
    assert!(
        (reported_limit - limit).abs() < f64::EPSILON,
        "{case}: limit {reported_limit}, expected {limit}"
    );
    let mut gates = vec![submit_gate(&sim, &mut engine)];
    let wide = submit_run(&sim, &mut engine, machine.threads);
    let runs: Vec<_> = (0..machine.threads / 2 + 2)
        .map(|_| submit_run(&sim, &mut engine, 1))
        .collect();

    let groups = sim.groups.as_ref().unwrap();
    let mut active: BTreeMap<u32, Job> = BTreeMap::new();
    let mut seen = 0;
    let mut waits = Waits::default();
    let mut measured_busy = false;
    let mut saw_queue = false;
    let mut finished = false;

    for _ in 0..(300_000 / TICK_MS) {
        let now = sim.clock.now_ms() + TICK_MS;
        if now == LATE_ARRIVAL_MS {
            assert!(
                !sim.spawner.running().is_empty(),
                "{case}: the late gate must overlap"
            );
            gates.push(submit_gate(&sim, &mut engine));
        }
        let busy = active.values().map(|job| job.threads).sum();
        sim.host.set_snapshot(machine.snapshot(busy, now));
        active.retain(|&pid, job| {
            if job.ends_ms <= now {
                sim.finish(pid, 0);
                return false;
            }
            true
        });

        sim.tick(&mut engine, TICK_MS);
        let status = engine.status();
        let used = status.facts.cpu_used.expect("measured CPU use");
        assert!(
            used <= limit + 1.0,
            "{case} at {now} ms: measured {used}, limit {limit}"
        );
        measured_busy |= used >= 1.0;

        if sim.spawner.running().len() > active.len() {
            let spawns = sim.spawner.spawns();
            start_jobs(&sim, &spawns[seen..], &files, now, &mut active);
            seen = spawns.len();
            waits.paced = 0;
        }
        let busy = active.values().map(|job| job.threads).sum::<u32>();
        assert!(
            busy <= machine.allowed,
            "{case} at {now} ms: running jobs use {busy} threads"
        );
        let free = machine.allowed - busy;
        saw_queue |= !status.queued.is_empty();
        waits.check(free, &status.queued, &format!("{case} at {now} ms"));
        if gates.len() == 2 && active.is_empty() && status.queued.is_empty() {
            finished = true;
            break;
        }
    }
    assert!(
        saw_queue && measured_busy,
        "{case}: must observe both waiting and measured work"
    );
    assert!(
        finished,
        "{case}: the mixed load did not finish in 300 simulated seconds"
    );
    assert_eq!(groups.kills(), [] as [String; 0], "{case}");
    assert_eq!(sim.spawner.signals(), [], "{case}");
    for events in gates.into_iter().chain(runs).chain([wide]) {
        assert_eq!(outcome(&events), (Outcome::Passed, 0), "{case}");
    }

    check_gate_batches(&sim.spawner.spawns(), &files, &case);
}

fn check_gate_batches(spawns: &[FakeSpawn], files: &BTreeMap<String, u64>, case: &str) {
    let mut gate_batches: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for spawn in spawns {
        if let Some(id) = spawn.env.get("AIRSPACE_GATE_ID") {
            gate_batches.entry(id).or_default().push(batch_files(spawn));
        }
    }
    assert_eq!(gate_batches.len(), 2, "{case}");
    let expected: Vec<_> = files.keys().map(String::as_str).collect();
    for batches in gate_batches.values() {
        assert!(
            batches.len() > 1,
            "{case}: gate must exercise competing batches"
        );
        assert_eq!(batches[0], [SLOW_FILE], "{case}: first batch");
        assert!(
            batches.iter().all(|batch| !batch.is_empty()),
            "{case}: empty batch"
        );
        let mut ran: Vec<_> = batches.iter().flatten().copied().collect();
        ran.sort_unstable();
        assert_eq!(ran, expected, "{case}");
    }
}

#[test]
fn mixed_load_respects_limits_and_fills_idle_threads_at_every_size() {
    for (threads, gib, desk_limit) in [(4, 8, 3), (8, 16, 7), (32, 64, 30), (128, 512, 120)] {
        for (profile, allowed) in [
            ("desk", desk_limit),
            ("gaming", threads / 4),
            ("server", threads),
        ] {
            for pressure_files in [true, false] {
                mixed_load(&Machine {
                    threads,
                    gib,
                    profile,
                    allowed,
                    pressure_files,
                });
            }
        }
    }
}
