mod sim_support;

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use airspace_engine::{Engine, EngineDeps, InputStore};
use airspace_host::ProtectedFile;
use airspace_host::fake::FakeHost;
use airspace_model::{
    CpuList, HostFacts, HostSnapshot, MachineConfig, PressureSample, RequestId, ThreadRange,
};
use airspace_proto::{Guard, Outcome, Request};
use airspace_store::RunManifest;
use sim_support::{EPOCH, GIB, KeptInputs, Sim, control, outcome};

/// An idle host of this size.
fn open(sim: &mut Sim, threads: u32, config: &str, inputs: &Arc<KeptInputs>) -> Engine {
    let facts = HostFacts {
        name: "sized".into(),
        threads,
        mem_total: 64 * GIB,
        l3_cpu0: CpuList::parse("0").unwrap(),
    };
    sim.host = Arc::new(FakeHost::new(
        facts.clone(),
        HostSnapshot {
            sampled_at: EPOCH.parse().unwrap(),
            cpu_busy: (0..threads).map(|cpu| (cpu, 0.0)).collect(),
            mem_available: 60 * GIB,
            mem_total: 64 * GIB,
            psi_cpu: PressureSample::default(),
            psi_memory: PressureSample::default(),
        },
    ));
    let config = MachineConfig::resolve_with_state_dir(Some(config), &facts, &sim.state).unwrap();
    let mut engine = Engine::open_with_inputs(
        EngineDeps {
            config,
            ..sim.deps()
        },
        inputs.clone(),
    )
    .unwrap();
    sim.tick(&mut engine, 1);
    engine
}

fn declare(sim: &Sim, file_count: usize) -> Vec<String> {
    sim.declaration(
        "version = 1\n[steps.unit]\nrun = 'run {units}'\nunits = ['*.case']\nthreads = '1..8'\n\
         [gates]\ndefault = ['unit']\n",
    );
    let files: Vec<String> = (0..file_count)
        .map(|index| format!("u{index:02}.case"))
        .collect();
    for file in &files {
        fs::write(sim.repo.join(file), "").unwrap();
    }
    files
}

fn planned_threads(sim: &Sim, id: &RequestId) -> Vec<ThreadRange> {
    let manifest = RunManifest::read(&sim.state, id).unwrap().unwrap();
    manifest.shards.iter().map(|shard| shard.threads).collect()
}

fn up_to(most: &[u32]) -> Vec<ThreadRange> {
    most.iter()
        .map(|&max| ThreadRange { min: 1, max })
        .collect()
}

fn launched_files(command: &str) -> impl Iterator<Item = &str> {
    command
        .split(' ')
        .skip(1)
        .map(|unit| unit.trim_matches('\''))
}

/// Ticks and passes every started batch until none is left, then checks that the batches started
/// cover each file once.
fn run_to_the_end(
    sim: &Sim,
    engine: &mut Engine,
    id: &RequestId,
    files: &[String],
    batches: usize,
) {
    let events = engine.attach(id.clone(), None).unwrap();
    for _ in 0..=batches {
        sim.tick(engine, 100);
        for pid in sim.spawner.running() {
            sim.finish(pid, 0);
        }
    }
    sim.tick(engine, 100);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
    let spawns = sim.spawner.spawns();
    assert_eq!(spawns.len(), batches);
    let mut ran: Vec<&str> = spawns
        .iter()
        .flat_map(|spawn| launched_files(&spawn.command))
        .collect();
    ran.sort_unstable();
    assert_eq!(ran, files);
}

#[test]
fn a_gate_is_split_and_given_threads_by_the_size_of_the_machine() {
    // The profile keeps one thread in sixteen back, at least one.
    for (threads, most) in [
        // 3 usable: three batches of 50 s.
        (4, vec![1; 3]),
        // 7 usable: seven batches, the first two of 25 s and the rest of 20 s.
        (8, vec![2, 2, 1, 1, 1, 1, 1]),
        // 30 usable: the 10 s floor, fifteen batches.
        (32, vec![2; 15]),
        // 120 usable: still fifteen, each with a fifteenth of the threads.
        (128, vec![8; 15]),
    ] {
        let mut sim = Sim::new("", None);
        let files = declare(&sim, 30);
        let mut engine = open(&mut sim, threads, "", &Arc::default());

        let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();

        assert_eq!(planned_threads(&sim, &id), up_to(&most), "{threads}");
        run_to_the_end(&sim, &mut engine, &id, &files, most.len());
    }
}

#[test]
fn a_gate_is_split_for_what_the_active_profile_allows() {
    let mut sim = Sim::new("", None);
    declare(&sim, 30);
    let config = "[profile]\ndefault = 'desk'\n[profiles.night]\nmax_threads = 2\n";
    let mut engine = open(&mut sim, 32, config, &Arc::default());
    assert_eq!(engine.status().profile.name, "desk");

    control(
        &mut engine,
        Request::ProfileUse {
            name: "night".into(),
            for_ms: None,
            until: None,
        },
    );
    assert_eq!(engine.status().profile.name, "night");

    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();

    assert_eq!(planned_threads(&sim, &id), up_to(&[1; 3]));
}

const RC1_LEDGER: &str = r#"{"rec":{"pid":1,"ts":"2026-12-11T00:00:00Z","type":"daemon_started"},"v":1}
{"rec":{"boot":{"boot_id":"fake-boot","ms":0},"id":"g-0001","inputs":"aq-00000000000000000000","request":{"base":null,"client":null,"deadline_ms":null,"env":{},"fail_fast":false,"fallback_argv":null,"gate":"default","guard":"off","label":null,"repo":"REPO","steps":[],"type":"submit_gate"},"ts":"2026-12-11T00:00:00Z","type":"request_submitted"},"v":1}
{"rec":{"boot":{"boot_id":"fake-boot","ms":0},"job":{"argv":[],"client":null,"cwd":"REPO/.","env":{},"gate":"default","id":"j-0002","kind":"shard","label":null,"mem_bytes":null,"preemptible":false,"repo":"REPO","repo_name":"repo","request":"g-0001","rerunnable":false,"seed":16582234528351240428,"shard":1,"step":"unit","threads":{"max":8,"min":1}},"ts":"2026-12-11T00:00:00Z","type":"job_queued"},"v":1}
{"rec":{"boot":{"boot_id":"fake-boot","ms":0},"job":{"argv":[],"client":null,"cwd":"REPO/.","env":{},"gate":"default","id":"j-0003","kind":"shard","label":null,"mem_bytes":null,"preemptible":false,"repo":"REPO","repo_name":"repo","request":"g-0001","rerunnable":false,"seed":16582234528351240428,"shard":2,"step":"unit","threads":{"max":8,"min":1}},"ts":"2026-12-11T00:00:00Z","type":"job_queued"},"v":1}
"#;
const RC1_INPUTS: &str = r#"{"format":1,"boot_id":"fake-boot","state_dir":"STATE","submission_token":null,"fingerprint":"","request":{"type":"submit_gate","repo":"REPO","gate":"default","steps":[],"base":null,"env":{},"fallback_argv":null,"fail_fast":false,"deadline_ms":null,"guard":"off","label":null,"client":null},"options":{},"repro_env":null,"templates":[{"step":"unit","id":0,"env":{},"recorded":false},{"step":"unit","id":1,"env":{},"recorded":false}],"hooks":[],"prove":null}"#;
const RC1_PLAN: &str = r#"{"lint":[],"lint_complete":true,"lint_failed":false,"max_requeues":3,"plan":{"gate":"default","guard":"off","guard_max_units":32,"guard_reruns":32,"seed":16582234528351240428,"steps":[{"id":"unit","needs":[],"shards":[{"attempt":0,"dir":".","id":0,"kind":"Parallel","mem_prior":null,"of":2,"ports":"Any","program":{"Shell":"run {units}"},"raise_memory":false,"rerunnable":false,"seed":16582234528351240428,"shard":1,"step":"unit","threads":{"max":8,"min":1},"timeout":{"nanos":0,"secs":1800},"units":["u00.case","u02.case","u04.case"],"uses":[]},{"attempt":0,"dir":".","id":1,"kind":"Parallel","mem_prior":null,"of":2,"ports":"Any","program":{"Shell":"run {units}"},"raise_memory":false,"rerunnable":false,"seed":16582234528351240428,"shard":2,"step":"unit","threads":{"max":8,"min":1},"timeout":{"nanos":0,"secs":1800},"units":["u01.case","u03.case","u05.case"],"uses":[]}]}]},"prove":null,"resources":{}}"#;
const RC1_MANIFEST: &str = r#"{"gate":"default","id":"g-0001","repo":"REPO","seed":16582234528351240428,"shards":[{"env":{},"of":2,"port_blocks":{},"seed":16582234528351240428,"shard":1,"step":"unit","threads":{"max":8,"min":1},"units":["u00.case","u02.case","u04.case"]},{"env":{},"of":2,"port_blocks":{},"seed":16582234528351240428,"shard":2,"step":"unit","threads":{"max":8,"min":1},"units":["u01.case","u03.case","u05.case"]}]}"#;

#[test]
fn a_restart_keeps_the_batches_a_gate_was_stored_with() {
    let mut sim = Sim::new("", None);
    let files = declare(&sim, 6);
    let id = RequestId("g-0001".into());
    let run = sim.state.join("runs").join(id.as_str());
    fs::create_dir_all(&run).unwrap();
    let fill_repo = |text: &str| text.replace("REPO", sim.repo.to_str().unwrap());
    fs::write(sim.state.join("ledger.jsonl"), fill_repo(RC1_LEDGER)).unwrap();
    fs::write(run.join("manifest.json"), fill_repo(RC1_MANIFEST)).unwrap();
    fs::write(run.join("plan.json"), RC1_PLAN).unwrap();

    let payload = fill_repo(RC1_INPUTS).replace("STATE", sim.state.to_str().unwrap());
    let inputs = Arc::new(KeptInputs::default());
    inputs
        .put(
            "aq-00000000000000000000",
            ProtectedFile::create(payload.as_bytes(), 0).unwrap(),
        )
        .unwrap();

    // A fresh plan for these files uses the 10 s floor and creates three batches.
    let config = "[gate]\nshard_target = '15s'\n";
    let mut engine = open(&mut sim, 128, config, &inputs);

    assert_eq!(planned_threads(&sim, &id), up_to(&[8; 2]));
    run_to_the_end(&sim, &mut engine, &id, &files, 2);

    let spawns = sim.spawner.spawns();
    let launched: BTreeMap<_, Vec<_>> = spawns
        .iter()
        .map(|spawn| {
            (
                spawn.env["AIRSPACE_SHARD"].as_str(),
                launched_files(&spawn.command).collect(),
            )
        })
        .collect();
    assert_eq!(
        launched,
        BTreeMap::from([
            ("1", vec!["u00.case", "u02.case", "u04.case"]),
            ("2", vec!["u01.case", "u03.case", "u05.case"]),
        ])
    );
}
