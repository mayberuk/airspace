mod sim_support;

use std::collections::BTreeSet;
use std::sync::Arc;

use airspace_engine::{Engine, EngineError, InputStore as _};
use airspace_host::{CgroupSupport, Controllers, GroupLimits, MemoryLimits};
use airspace_model::RequestId;
use airspace_proto::{Amount, AskedLimits, Guard, Request, RequestOptions};
use airspace_store::RunManifest;
use sim_support::{KeptInputs, Sim};

/// Eight threads, none of them headroom, so eight is the most a job can ever get.
const CPU: &str = "[cpu]\nwindow = '1ms'\nstart_charge = '0s'\nheadroom_threads = 0\n\
                   [ports]\nrange = '21000-21003'\n";

const STEPS: &str = r#"
version = 1
[resources.db]
capacity = 1
[resources.pair]
capacity = 2
[resources.web]
ports = 2
[resources.wide]
ports = 3
[steps.hold]
run = "hold"
threads = 5
uses = ["db", "pair", "web"]
[steps.one]
run = "one"
[steps.three]
run = "three"
threads = 3
[steps.four]
run = "four"
threads = 4
[steps.seven]
run = "seven"
threads = 7
[steps.db]
run = "db"
uses = ["db"]
[steps.pair]
run = "pair"
uses = ["pair"]
[steps.web]
run = "web"
uses = ["web"]
[steps.wide]
run = "wide"
uses = ["wide"]
[gates]
hold = ["hold"]
one = ["one"]
three = ["three"]
four = ["four"]
seven = ["seven"]
db = ["db"]
pair = ["pair"]
web = ["web"]
wide = ["wide"]
later = ["one", "four"]
"#;

fn sim() -> Sim {
    let sim = Sim::new(CPU, None);
    sim.declaration(STEPS);
    sim
}

fn gate(sim: &Sim, name: &str) -> Request {
    let mut request = sim.gate(Guard::Off);
    let Request::SubmitGate { gate, .. } = &mut request else {
        unreachable!()
    };
    *gate = name.into();
    request
}

fn inside(parent: &str) -> RequestOptions {
    RequestOptions {
        parent_job: Some(parent.into()),
        ..RequestOptions::default()
    }
}

/// Ticks and returns the id of the job that started.
fn started(sim: &Sim, engine: &mut Engine) -> String {
    let jobs = |engine: &Engine| {
        engine
            .status()
            .running
            .into_iter()
            .map(|entry| entry.job)
            .collect::<BTreeSet<_>>()
    };
    let before = jobs(engine);
    sim.tick(engine, 2);
    let new: Vec<_> = jobs(engine).difference(&before).cloned().collect();
    assert_eq!(new.len(), 1, "one job starts: {new:?}");
    new[0].clone()
}

fn start(sim: &Sim, engine: &mut Engine, name: &str, parent: Option<&str>) -> String {
    let options = parent.map_or_else(RequestOptions::default, inside);
    engine.submit_gate_with(gate(sim, name), &options).unwrap();
    started(sim, engine)
}

fn accepts(sim: &Sim, engine: &mut Engine, name: &str, parent: &str) {
    engine
        .submit_gate_with(gate(sim, name), &inside(parent))
        .unwrap_or_else(|error| panic!("gate {name} inside {parent}: {error}"));
}

fn refusal(sim: &Sim, engine: &mut Engine, mut request: Request, parent: &str) -> String {
    let Request::SubmitGate { id, .. } = &mut request else {
        unreachable!()
    };
    let refused = RequestId("g-refused".into());
    *id = Some(refused.to_string());
    let recorded = sim.rows("ledger.jsonl").len();
    let error = engine
        .submit_gate_with(request, &inside(parent))
        .unwrap_err();
    assert_eq!(sim.rows("ledger.jsonl").len(), recorded, "nothing recorded");
    assert!(RunManifest::read(&sim.state, &refused).unwrap().is_none());
    let EngineError::BadRequest(message) = error else {
        panic!("expected bad_request, got {error:?}");
    };
    message
}

fn threads_message(gate: &str, job: &str, need: u32, held: u32) -> String {
    format!(
        "gate {gate} can never start inside job {job}: step {gate} needs {need} threads and the \
         jobs around it hold {held} of 8. Run it outside that job, or start that job with fewer \
         threads."
    )
}

fn resource_message(gate: &str, job: &str, resource: &str, holder: &str) -> String {
    format!(
        "gate {gate} can never start inside job {job}: step {gate} needs {resource}, which job \
         {holder} holds until it ends. Run it outside that job."
    )
}

#[test]
fn a_nested_gate_that_needs_more_threads_than_are_left_is_refused() {
    let sim = sim();
    let mut engine = sim.open();
    let parent = start(&sim, &mut engine, "hold", None);
    assert_eq!(
        refusal(&sim, &mut engine, gate(&sim, "four"), &parent),
        threads_message("four", &parent, 4, 5)
    );
    accepts(&sim, &mut engine, "three", &parent);
}

#[test]
fn a_nested_gate_is_refused_when_only_a_later_step_cannot_start() {
    let sim = sim();
    let mut engine = sim.open();
    let parent = start(&sim, &mut engine, "hold", None);
    assert_eq!(
        refusal(&sim, &mut engine, gate(&sim, "later"), &parent),
        format!(
            "gate later can never start inside job {parent}: step four needs 4 threads and the \
             jobs around it hold 5 of 8. Run it outside that job, or start that job with fewer \
             threads."
        )
    );
}

#[test]
fn a_nested_gate_that_needs_a_resource_the_parent_fills_is_refused() {
    let sim = sim();
    let mut engine = sim.open();
    let parent = start(&sim, &mut engine, "hold", None);
    for (name, resource) in [("db", "db"), ("wide", "wide")] {
        assert_eq!(
            refusal(&sim, &mut engine, gate(&sim, name), &parent),
            resource_message(name, &parent, resource, &parent)
        );
    }
    // One of two slots and two of four ports are still free.
    for name in ["pair", "web"] {
        accepts(&sim, &mut engine, name, &parent);
    }
}

#[test]
fn a_nested_repro_names_the_ancestor_holding_the_requested_port_block() {
    let sim = sim();
    let mut engine = sim.open();
    let outer_run = engine.submit_gate(gate(&sim, "web")).unwrap();
    let outer = started(&sim, &mut engine);
    let inner_run = engine
        .submit_gate_with(gate(&sim, "web"), &inside(&outer))
        .unwrap();
    let inner = started(&sim, &mut engine);
    for (original, parent, holder) in [
        (&outer_run, &outer, &outer),
        (&outer_run, &inner, &outer),
        (&inner_run, &inner, &inner),
    ] {
        let repro = Request::SubmitRepro {
            submission_token: None,
            id: original.to_string(),
            step: Some("web".into()),
            shard: 1,
            label: None,
        };
        let recorded = sim.rows("ledger.jsonl").len();
        let error = engine
            .submit_repro_with(repro, &inside(parent))
            .unwrap_err();
        assert_eq!(sim.rows("ledger.jsonl").len(), recorded, "nothing recorded");
        assert_eq!(error.code(), "bad_request");
        assert_eq!(
            error.to_string(),
            resource_message("web", parent, "web", holder)
        );
    }
}

#[test]
fn the_jobs_two_levels_up_count_too() {
    let sim = sim();
    let mut engine = sim.open();
    let outer = start(&sim, &mut engine, "hold", None);
    let inner = start(&sim, &mut engine, "one", Some(&outer));
    assert_eq!(
        refusal(&sim, &mut engine, gate(&sim, "three"), &inner),
        threads_message("three", &inner, 3, 6)
    );
    assert_eq!(
        refusal(&sim, &mut engine, gate(&sim, "db"), &inner),
        resource_message("db", &inner, "db", &outer)
    );
    accepts(&sim, &mut engine, "one", &inner);
}

#[test]
fn a_run_counts_as_a_job_around_the_gate() {
    let sim = sim();
    let mut engine = sim.open();
    engine
        .submit_run(sim.run(5, 5, false, true), sim.stdio())
        .unwrap();
    let parent = started(&sim, &mut engine);
    assert_eq!(
        refusal(&sim, &mut engine, gate(&sim, "four"), &parent),
        threads_message("four", &parent, 4, 5)
    );
}

const LIMITED: &str = r#"
version = 1
[steps.wide]
run = "wide"
threads = "1..8"
[steps.outer]
run = "outer"
limit = { cpu = 3, memory = "1GiB" }
[steps.four]
run = "four"
threads = 4
[gates]
wide = ["wide"]
outer = ["outer"]
four = ["four"]
"#;

fn limits(cpu: Option<f64>, memory: Option<f64>) -> RequestOptions {
    RequestOptions {
        limits: Some(AskedLimits {
            cpu: cpu.map(Amount::Exact),
            memory: memory.map(Amount::Exact),
        }),
        ..RequestOptions::default()
    }
}

#[test]
fn a_gate_inside_a_limited_job_stays_within_the_limits_of_that_job() {
    const GIB: u64 = 1 << 30;
    let support = CgroupSupport {
        controllers: Controllers {
            cpu: true,
            memory: true,
            pids: true,
        },
        can_create_child: true,
    };
    let two = 2.0 * 1_073_741_824.0;
    let own = |cpu, memory| limits(cpu, memory);
    for (outer_step, asked, cpus, memory, threads) in [
        (false, own(None, None), 3.0, 2 * GIB, 3),
        (false, own(Some(2.0), None), 2.0, 2 * GIB, 2),
        (false, own(Some(6.0), Some(4.0 * two)), 3.0, 2 * GIB, 3),
        (true, own(None, None), 3.0, GIB, 3),
        (true, own(Some(2.0), Some(two)), 2.0, GIB, 2),
    ] {
        let sim = Sim::new(
            &format!("{CPU}[memory]\nmode = 'shadow'\n[enforcement]\nconflicts = []\n"),
            Some(support),
        );
        sim.declaration(LIMITED);
        let mut engine = sim.open();
        let parent = if outer_step {
            start(&sim, &mut engine, "outer", None)
        } else {
            let options = limits(Some(3.0), Some(two));
            engine
                .submit_run_with(sim.run(1, 1, false, true), &options, Some(sim.stdio()))
                .unwrap();
            started(&sim, &mut engine)
        };
        let options = RequestOptions {
            parent_job: Some(parent.clone()),
            ..asked
        };
        let id = engine
            .submit_gate_with(gate(&sim, "wide"), &options)
            .unwrap();
        let inner = started(&sim, &mut engine);
        let running = engine.status().running;
        let entry = running.iter().find(|entry| entry.job == inner).unwrap();
        assert_eq!(entry.threads, threads);
        assert_eq!(
            sim.groups.as_ref().unwrap().request_limits()[id.as_str()],
            GroupLimits {
                cpus: Some(cpus),
                memory: Some(MemoryLimits {
                    max_bytes: memory,
                    swap_max_bytes: 0,
                }),
                weight: None,
            }
        );
        assert_eq!(
            refusal(&sim, &mut engine, gate(&sim, "four"), &parent),
            format!("step four needs 4 threads, and job {parent} around it allows 3 CPUs")
        );
    }
}

#[test]
fn a_finished_or_unknown_parent_makes_the_gate_not_nested() {
    let sim = sim();
    let mut engine = sim.open();
    let parent = start(&sim, &mut engine, "hold", None);
    accepts(&sim, &mut engine, "seven", "s-unknown");
    sim.finish(sim.spawner.running()[0], 0);
    sim.tick(&mut engine, 2);
    accepts(&sim, &mut engine, "seven", &parent);
    accepts(&sim, &mut engine, "db", &parent);
}

#[test]
fn a_restart_between_levels_ends_the_walk_without_a_wrong_refusal() {
    let sim = sim();
    let inputs = Arc::new(KeptInputs::default());
    let mut engine = sim.open_keeping(&inputs);
    let outer = start(&sim, &mut engine, "hold", None);
    let inner = start(&sim, &mut engine, "one", Some(&outer));
    let names = inputs.names();
    assert_ne!(names.len(), 0);
    for name in names {
        let stored = inputs.get(&name).unwrap().payload().unwrap();
        assert!(
            !String::from_utf8_lossy(&stored).contains("parent_job"),
            "an installed daemon cannot read the field"
        );
    }
    drop(engine);
    let mut engine = sim.open_keeping(&inputs);
    // Seven fits beside the inner job alone, and the restart forgot the outer one around it.
    accepts(&sim, &mut engine, "seven", &inner);
    assert_eq!(
        refusal(&sim, &mut engine, gate(&sim, "four"), &outer),
        threads_message("four", &outer, 4, 5)
    );
}

#[test]
fn a_run_is_refused_only_for_threads_no_profile_can_give() {
    let sim = Sim::new(
        &format!(
            "{CPU}[profiles.desk]\nmax_threads = 4\n[profiles.night]\nmax_threads = 6\n\
             [profiles.gaming]\nmax_threads = 2\n[profiles.server]\nmax_threads = 6\n"
        ),
        None,
    );
    let mut engine = sim.open();
    let recorded = sim.rows("ledger.jsonl").len();
    let error = engine
        .submit_run(sim.run(7, 8, false, true), sim.stdio())
        .unwrap_err();
    assert_eq!(error.code(), "bad_request");
    assert_eq!(
        error.to_string(),
        "7 threads can never be free here: this machine gives a job at most 6"
    );
    assert_eq!(sim.rows("ledger.jsonl").len(), recorded, "nothing recorded");
    engine
        .submit_run(sim.run(6, 8, false, true), sim.stdio())
        .unwrap();
    sim.tick(&mut engine, 2);
    let status = engine.status();
    assert_eq!(
        status.queued.len(),
        1,
        "waits for a profile that allows six"
    );
    assert_eq!(sim.spawner.spawns().len(), 0);
}
