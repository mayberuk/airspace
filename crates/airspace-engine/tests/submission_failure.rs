mod sim_support;

use std::io::{Read as _, pipe};

use airspace_engine::{Engine, Stdio};
use airspace_model::RequestId;
use airspace_proto::{
    AcceptedState, GateResult, Guard, Message, Outcome, Request, ResourceInterruption, Response,
};
use serde_json::Value;
use sim_support::{Sim, control};

const TOKEN: &str = "cut-short";
const RESTARTED: &str = "the daemon stopped before this request's job was recorded";
const THREE_SHARDS: &str = r#"
version = 1
[steps.a]
run = "true"
[steps.b]
run = "true"
[steps.c]
run = "true"
[gates]
default = ["a", "b", "c"]
"#;

fn run(sim: &Sim) -> Request {
    let mut request = sim.run(1, 1, false, false);
    let Request::SubmitRun {
        submission_token, ..
    } = &mut request
    else {
        unreachable!()
    };
    *submission_token = Some(TOKEN.into());
    request
}

fn gate(sim: &Sim) -> Request {
    sim.declaration(THREE_SHARDS);
    let mut request = sim.gate(Guard::Off);
    let Request::SubmitGate {
        submission_token, ..
    } = &mut request
    else {
        unreachable!()
    };
    *submission_token = Some(TOKEN.into());
    request
}

fn records(sim: &Sim, kind: &str) -> Vec<Value> {
    sim.rows("ledger.jsonl")
        .into_iter()
        .map(|row| row["rec"].clone())
        .filter(|record| record["type"] == kind)
        .collect()
}

fn attach(engine: &mut Engine, id: &RequestId) -> Vec<Response> {
    engine
        .attach(id.clone(), None)
        .unwrap()
        .try_iter()
        .map(|message| match message {
            Message::Response(response) => response,
            other @ Message::Request(_) => panic!("unexpected message {other:?}"),
        })
        .collect()
}

fn accepted(id: &RequestId, run: bool) -> Response {
    Response::Accepted {
        id: id.to_string(),
        state: AcceptedState::Finished,
        run,
    }
}

fn run_error(id: &RequestId, reason: &str) -> Vec<Response> {
    vec![
        accepted(id, true),
        Response::RunFinished {
            id: id.to_string(),
            outcome: Outcome::Error,
            exit_code: 70,
            waited_ms: 0,
            wall_ms: 0,
            peak_bytes: 0,
            reason: Some(reason.to_owned()),
        },
    ]
}

fn gate_finish(engine: &mut Engine, id: &RequestId) -> GateResult {
    let mut events = attach(engine, id);
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0], accepted(id, false));
    let Response::GateFinished { result, .. } = events.remove(1) else {
        panic!("expected a gate result");
    };
    *result
}

fn assert_gate_error(result: &GateResult) -> String {
    assert_eq!((result.outcome, result.exit_code), (Outcome::Error, 70));
    let steps: Vec<_> = result.steps.iter().map(|step| step.outcome).collect();
    assert_eq!(steps, [Outcome::Error; 3]);
    let reason = result.resource_interruptions[0].detail.clone();
    assert_eq!(
        result.resource_interruptions,
        [ResourceInterruption {
            step: String::new(),
            shard: 0,
            kind: "submission".into(),
            detail: reason.clone(),
        }]
    );
    reason
}

fn assert_nothing_starts(sim: &Sim, engine: &mut Engine) {
    let Response::Status(status) = control(engine, Request::Status {}) else {
        panic!("expected a status");
    };
    assert_eq!(status.queued, []);
    for _ in 0..3 {
        sim.tick(engine, 1_000);
    }
    assert_eq!(sim.spawner.spawns().len(), 0);
}

#[test]
fn a_run_whose_job_record_fails_ends_with_an_error() {
    let sim = Sim::new("", None);
    let request = run(&sim);
    let mut engine = sim.open();
    engine.ledger_mut().fail_next_append("job_queued");
    let (mut reader, writer) = pipe().unwrap();
    rustix::fs::fcntl_setfl(&reader, rustix::fs::OFlags::NONBLOCK).unwrap();
    let [stdin, _, stderr]: Stdio = sim.stdio();

    let error = engine
        .submit_run(request.clone(), [stdin, writer.into(), stderr])
        .unwrap_err();

    assert_eq!(error.code(), "internal");
    // End of file, not "would block": the engine holds no copy of the descriptor.
    assert_eq!(reader.read(&mut [0]).unwrap(), 0);
    let id = engine.submission_id(TOKEN, None).unwrap();
    let finished = records(&sim, "request_finished");
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0]["result"]["outcome"], "error");
    let reason = finished[0]["result"]["reason"].as_str().unwrap().to_owned();
    assert!(reason.contains("job_queued"), "{reason}");
    assert_eq!(attach(&mut engine, &id), run_error(&id, &reason));
    assert_eq!(engine.submit_run(request, sim.stdio()).unwrap(), id);
    assert_eq!(records(&sim, "request_submitted").len(), 1);
    assert_eq!(records(&sim, "job_queued").len(), 0);
    assert_nothing_starts(&sim, &mut engine);
    drop(engine);
    let mut engine = sim.open();
    assert_eq!(attach(&mut engine, &id), run_error(&id, &reason));
    assert_eq!(records(&sim, "request_finished").len(), 1);
    assert_nothing_starts(&sim, &mut engine);
}

#[test]
fn a_run_whose_finish_record_also_fails_is_closed_at_the_next_start() {
    let sim = Sim::new("", None);
    let request = run(&sim);
    let mut engine = sim.open();
    engine.ledger_mut().fail_next_append("job_queued");
    engine.ledger_mut().fail_next_append("request_finished");

    let error = engine.submit_run(request.clone(), sim.stdio()).unwrap_err();

    assert_eq!(error.code(), "internal");
    let id = engine.submission_id(TOKEN, None).unwrap();
    assert_eq!(records(&sim, "request_finished").len(), 0);
    let events = attach(&mut engine, &id);
    let Response::RunFinished {
        reason: Some(reason),
        ..
    } = &events[1]
    else {
        panic!("expected a reason: {events:?}");
    };
    assert_eq!(events, run_error(&id, reason));
    assert_eq!(engine.submit_run(request.clone(), sim.stdio()).unwrap(), id);
    assert_nothing_starts(&sim, &mut engine);
    drop(engine);

    let mut engine = sim.open();

    assert_eq!(attach(&mut engine, &id), run_error(&id, RESTARTED));
    let finished = records(&sim, "request_finished");
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0]["result"]["outcome"], "error");
    assert_eq!(finished[0]["result"]["reason"], RESTARTED);
    assert_eq!(records(&sim, "job_queued").len(), 0);
    assert_eq!(engine.submit_run(request, sim.stdio()).unwrap(), id);
    assert_nothing_starts(&sim, &mut engine);
}

#[test]
fn a_gate_whose_second_shard_fails_starts_none_of_its_shards() {
    let sim = Sim::new("", None);
    let request = gate(&sim);
    let mut engine = sim.open();
    engine.ledger_mut().fail_append_after("job_queued", 1);

    let error = engine.submit_gate(request.clone()).unwrap_err();

    assert_eq!(error.code(), "internal");
    let id = engine.submission_id(TOKEN, None).unwrap();
    assert_eq!(records(&sim, "job_queued").len(), 1);
    let finished = records(&sim, "request_finished");
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0]["result"]["outcome"], "error");
    let result = gate_finish(&mut engine, &id);
    let reason = assert_gate_error(&result);
    assert!(reason.contains("job_queued"), "{reason}");
    assert_eq!(engine.submit_gate(request).unwrap(), id);
    assert_eq!(records(&sim, "request_submitted").len(), 1);
    assert_nothing_starts(&sim, &mut engine);
    drop(engine);
    let mut engine = sim.open();
    assert_eq!(assert_gate_error(&gate_finish(&mut engine, &id)), reason);
    assert_eq!(records(&sim, "request_finished").len(), 1);
    assert_nothing_starts(&sim, &mut engine);
}

#[test]
fn a_gate_with_no_job_and_no_finish_record_is_closed_at_the_next_start() {
    let sim = Sim::new("", None);
    let request = gate(&sim);
    let mut engine = sim.open();
    engine.ledger_mut().fail_next_append("job_queued");
    engine.ledger_mut().fail_next_append("request_finished");
    engine.submit_gate(request.clone()).unwrap_err();
    let id = engine.submission_id(TOKEN, None).unwrap();
    assert_gate_error(&gate_finish(&mut engine, &id));
    assert_eq!(engine.submit_gate(request.clone()).unwrap(), id);
    assert_nothing_starts(&sim, &mut engine);
    drop(engine);

    let mut engine = sim.open();

    assert_eq!(assert_gate_error(&gate_finish(&mut engine, &id)), RESTARTED);
    assert_eq!(records(&sim, "request_finished").len(), 1);
    assert_eq!(records(&sim, "job_queued").len(), 0);
    assert_eq!(engine.submit_gate(request).unwrap(), id);
    assert_nothing_starts(&sim, &mut engine);
}

#[test]
fn a_part_queued_gate_with_no_finish_record_still_starts_nothing_after_a_restart() {
    let sim = Sim::new("", None);
    let request = gate(&sim);
    let mut engine = sim.open();
    engine.ledger_mut().fail_append_after("job_queued", 1);
    engine.ledger_mut().fail_next_append("request_finished");
    engine.submit_gate(request.clone()).unwrap_err();
    let id = engine.submission_id(TOKEN, None).unwrap();
    assert_gate_error(&gate_finish(&mut engine, &id));
    assert_nothing_starts(&sim, &mut engine);
    drop(engine);

    let mut engine = sim.open();

    let result = gate_finish(&mut engine, &id);
    assert_eq!(
        (result.outcome, result.exit_code),
        (Outcome::ResourceInterrupted, 71)
    );
    assert_eq!(engine.submit_gate(request).unwrap(), id);
    assert_nothing_starts(&sim, &mut engine);
}

#[test]
fn a_token_whose_request_record_failed_can_be_submitted_again() {
    let sim = Sim::new("", None);
    let request = run(&sim);
    let mut engine = sim.open();
    engine.ledger_mut().fail_next_append("request_submitted");

    let error = engine.submit_run(request.clone(), sim.stdio()).unwrap_err();

    assert_eq!(error.code(), "internal");
    assert_eq!(
        engine.submission_id(TOKEN, None).unwrap_err().code(),
        "unknown_id"
    );
    assert_eq!(records(&sim, "request_submitted").len(), 0);
    let id = engine.submit_run(request, sim.stdio()).unwrap();
    assert_eq!(engine.submission_id(TOKEN, None).unwrap(), id);
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 1);

    let sim = Sim::new("", None);
    let request = gate(&sim);
    let mut engine = sim.open();
    engine.ledger_mut().fail_next_append("request_submitted");
    assert_eq!(
        engine.submit_gate(request.clone()).unwrap_err().code(),
        "internal"
    );
    drop(engine);
    let mut engine = sim.open();
    engine.submit_gate(request).unwrap();
    assert_eq!(records(&sim, "request_submitted").len(), 1);
    assert_eq!(records(&sim, "job_queued").len(), 3);
}
