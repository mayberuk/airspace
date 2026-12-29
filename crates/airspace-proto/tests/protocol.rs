use std::collections::BTreeMap;
use std::io::{BufReader, Cursor, ErrorKind};

use airspace_proto::{
    AcceptedState, Amount, AskedLimits, EnforcementState, ExitCode, Finish, GateState, Guard,
    JobKind, MAX_LINE_BYTES, MemoryMode, Message, NeedKind, NewWork, Outcome, PressureState,
    Priority, ProfileSource, Request, RequestOptions, Response, RunResult, ServerFacts, Severity,
    ShardResult, ShardState, StepState, UseSummary, WaitEvent, check_reason, is_write, read_frame,
    read_line, remote_allowed, server_hello, server_hello_with, write_line, write_request,
};
use serde_json::{Value, json};

struct RequestCase {
    wire: &'static str,
    matches_variant: fn(&Request) -> bool,
    write: bool,
    remote: bool,
}

macro_rules! request_cases {
    ($(($variant:ident, $wire:literal, $write:literal, $remote:literal $(,)?)),+ $(,)?) => {
        &[$(RequestCase {
            wire: $wire,
            matches_variant: |request| matches!(request, Request::$variant { .. }),
            write: $write,
            remote: $remote,
        }),+]
    };
}

const REQUESTS: &[RequestCase] = request_cases![
    (
        Hello,
        r#"{"type":"hello","proto":1,"client":"aspc","client_version":"0.9.0"}"#,
        false,
        false,
    ),
    (
        SubmitRun,
        r#"{"type":"submit_run","argv":["cargo","test"],"cwd":"/abs","env":{"K":"V"},"threads":{"min":1,"max":8},"mem_bytes":null,"label":null,"fail_fast":false,"preemptible":true,"id":null}"#,
        true,
        false,
    ),
    (
        SubmitGate,
        r#"{"type":"submit_gate","repo":"/abs","gate":"unit","steps":[],"base":null,"env":{},"fallback_argv":null,"fail_fast":false,"deadline_ms":null,"guard":"write","label":null,"client":"dp"}"#,
        true,
        false,
    ),
    (
        AttachSubmission,
        r#"{"type":"attach_submission","submission_token":"abc"}"#,
        false,
        false
    ),
    (
        CancelSubmission,
        r#"{"type":"cancel_submission","submission_token":"abc","fingerprint":"abc"}"#,
        true,
        false
    ),
    (Attach, r#"{"type":"attach","id":"r-1"}"#, false, false),
    (Cancel, r#"{"type":"cancel","id":"r-1"}"#, true, true),
    (Status, r#"{"type":"status"}"#, false, true),
    (Queue, r#"{"type":"queue"}"#, false, true),
    (Why, r#"{"type":"why","id":"r-1"}"#, false, true),
    (
        WhyPage,
        r#"{"type":"why_page","id":"r-1","after":"20","limit":20}"#,
        false,
        true,
    ),
    (
        StatusPage,
        r#"{"type":"status_page","section":"queued","after":"j-1","limit":20}"#,
        false,
        true,
    ),
    (Doctor, r#"{"type":"doctor"}"#, false, true),
    (ProfileList, r#"{"type":"profile_list"}"#, false, true),
    (
        ProfileUse,
        r#"{"type":"profile_use","name":"gaming","for_ms":null,"until":null}"#,
        true,
        true,
    ),
    (
        HoldStarts,
        r#"{"type":"hold_starts","for_ms":null,"until":null}"#,
        true,
        true,
    ),
    (ReleaseStarts, r#"{"type":"release_starts"}"#, true, true),
    (
        HoldThreads,
        r#"{"type":"hold_threads","purpose":"build","threads":8,"for_ms":null,"until":"2026-12-11T15:40:00-06:00"}"#,
        true,
        true,
    ),
    (
        ReleaseThreads,
        r#"{"type":"release_threads","purpose":"build"}"#,
        true,
        true,
    ),
    (
        Limit,
        r#"{"type":"limit","id":"g-1","threads":4}"#,
        true,
        true
    ),
    (
        Limit,
        r#"{"type":"limit","id":"g-1","threads":null}"#,
        true,
        true
    ),
    (
        SerialList,
        r#"{"type":"serial_list","repo":"/abs"}"#,
        false,
        true
    ),
    (
        SerialAdd,
        r#"{"type":"serial_add","repo":"/abs","step":"unit","unit":"x","reason":"race","evidence":null,"note":null}"#,
        true,
        true,
    ),
    (
        SerialRemove,
        r#"{"type":"serial_remove","repo":"/abs","step":"unit","unit":"x"}"#,
        true,
        true,
    ),
    (
        SerialDismiss,
        r#"{"type":"serial_dismiss","repo":"/abs","step":"unit","unit":"x"}"#,
        true,
        true,
    ),
    (
        SerialProve,
        r#"{"type":"serial_prove","repo":"/abs","step":"unit","unit":"x","runs":3,"seed":null,"label":null,"client":null}"#,
        true,
        true,
    ),
    (
        SubmitRepro,
        r#"{"type":"submit_repro","id":"g-1","step":null,"shard":6,"label":null}"#,
        true,
        false,
    ),
    (
        ConfigSet,
        r#"{"type":"config_set","key":"profiles.gaming.max_threads","value":"12"}"#,
        true,
        true,
    ),
    (
        ConfigSet,
        r#"{"type":"config_set","key":"dashboard.listen","value":"other"}"#,
        true,
        false,
    ),
    (
        ConfigSet,
        r#"{"type":"config_set","key":"dashboard","value":"{}"}"#,
        true,
        false,
    ),
    (
        ConfigSet,
        r#"{"type":"config_set","key":"route.dashboard","value":"true"}"#,
        true,
        true,
    ),
    (
        DashboardToken,
        r#"{"type":"dashboard_token","rotate":false}"#,
        true,
        false
    ),
    (
        DashboardToken,
        r#"{"type":"dashboard_token","rotate":true}"#,
        true,
        false
    ),
    (
        GateDetail,
        r#"{"type":"gate_detail","id":"g-1"}"#,
        false,
        true
    ),
    (
        Log,
        r#"{"type":"log","id":"g-1","step":"unit","shard":6,"offset":0,"max_bytes":524288}"#,
        false,
        true,
    ),
    (History, r#"{"type":"history","days":7}"#, false, true),
    (
        Log,
        r#"{"type":"log","id":"g-1","step":"unit","shard":6,"offset":0,"max_bytes":0}"#,
        false,
        true,
    ),
    (
        ConfigSet,
        r#"{"type":"config_set","key":" dashboard . listen","value":"other"}"#,
        true,
        false,
    ),
    (
        ConfigSet,
        r#"{"type":"config_set","key":"'dashboard'.listen","value":"other"}"#,
        true,
        false,
    ),
    (
        Maintenance,
        r#"{"type":"maintenance","action":"block","level":"drain","owner":"upgrade-1","reason":"aspc upgrade","for_ms":1200000}"#,
        true,
        false,
    ),
    (
        Maintenance,
        r#"{"type":"maintenance","action":"block","level":"stop","owner":"upgrade-1"}"#,
        true,
        false,
    ),
    (
        Maintenance,
        r#"{"type":"maintenance","action":"open","owner":"upgrade-1"}"#,
        true,
        false,
    ),
    (
        Maintenance,
        r#"{"type":"maintenance","action":"show","owner":""}"#,
        false,
        false,
    ),
];

#[test]
fn requests_round_trip_with_their_token_rules() {
    for case in REQUESTS {
        let document = serde_json::from_str(case.wire).unwrap();
        let message = round_trip(&document);
        let Message::Request(request) = &message else {
            panic!("expected request for {document}, got {message:?}");
        };
        assert!(
            (case.matches_variant)(request),
            "{document} decoded as {request:?}"
        );
        assert_eq!(is_write(&message), case.write, "{document}");
        assert_eq!(remote_allowed(&message), case.remote, "{document}");
        let mut extra_field = document.clone();
        extra_field["extra_field"] = json!(1);
        assert!(decode(&extra_field).is_err(), "{extra_field}");
    }
}

#[test]
fn requests_accept_each_valid_timing_form_and_guard_mode() {
    const UNTIL: &str = "2026-12-11T15:40:00-06:00";
    for tag in ["profile_use", "hold_starts", "hold_threads"] {
        for (for_ms, until) in [(Some(1234), None), (None, Some(UNTIL))] {
            let mut document = json!({"type":tag,"for_ms":for_ms,"until":until});
            match tag {
                "profile_use" => document["name"] = json!("gaming"),
                "hold_threads" => {
                    document["purpose"] = json!("build");
                    document["threads"] = json!(8);
                }
                _ => {}
            }
            match round_trip(&document) {
                Message::Request(
                    Request::ProfileUse {
                        for_ms: actual_ms,
                        until: actual_until,
                        ..
                    }
                    | Request::HoldStarts {
                        for_ms: actual_ms,
                        until: actual_until,
                    }
                    | Request::HoldThreads {
                        for_ms: actual_ms,
                        until: actual_until,
                        ..
                    },
                ) => assert_eq!((actual_ms, actual_until.as_deref()), (for_ms, until)),
                message => panic!("expected a timed request for {document}, got {message:?}"),
            }
        }
    }

    for (wire, guard) in [
        ("write", Guard::Write),
        ("report", Guard::Report),
        ("off", Guard::Off),
    ] {
        let document = json!({
            "type":"submit_gate","repo":"/abs","gate":"unit","steps":[],"base":null,"env":{},
            "fallback_argv":null,"fail_fast":false,"deadline_ms":null,"guard":wire,"label":null,"client":"dp"
        });
        assert!(matches!(
            round_trip(&document),
            Message::Request(Request::SubmitGate { guard: decoded, .. }) if decoded == guard
        ));
    }
}

#[test]
fn submit_run_requires_a_strict_threads_object() {
    let mut run = json!({
        "type":"submit_run","argv":["cargo","test"],"cwd":"/abs","env":{},"threads":{"min":1,"max":8},
        "mem_bytes":null,"label":null,"fail_fast":false,"preemptible":true,"id":null
    });
    let Message::Request(Request::SubmitRun { threads, .. }) = round_trip(&run) else {
        panic!("expected submit_run");
    };
    assert_eq!((threads.min, threads.max), (1, 8));
    run["threads"]["future"] = json!(9);
    assert!(decode(&run).is_err(), "{run}");
}

#[test]
fn rejects_malformed_requests() {
    for document in [
        json!({}),
        json!({"type":"mode_get"}),
        json!({"type":"hello","proto":-1,"client":"aspc","client_version":"0.1.0"}),
        json!({"type":"cancel"}),
        json!({"type":"cancel","id":2}),
        json!({"type":"log","id":"g-1","step":"unit","shard":6,"offset":0,"max_bytes":524_289}),
        json!({"type":"log","id":"g-1","step":"unit","shard":6,"offset":-1,"max_bytes":1}),
        json!({"type":"profile_use","name":"desk","for_ms":10,"until":"2026-12-11T15:40:00Z"}),
        json!({"type":"hold_starts","for_ms":10,"until":"2026-12-11T15:40:00Z"}),
        json!({"type":"hold_threads","purpose":"build","threads":1,"for_ms":null,"until":null}),
        json!({"type":"hold_threads","purpose":"build","threads":1,"for_ms":10,"until":"2026-12-11T15:40:00Z"}),
        json!({"type":"maintenance","action":"block","level":"drain"}),
        json!({"type":"maintenance","action":"block","level":"drain","owner":""}),
        json!({"type":"maintenance","action":"open","owner":"two\nlines"}),
        json!({"type":"maintenance","action":"block","level":"pause","owner":"upgrade-1"}),
        json!({"type":"maintenance","action":"close","owner":"upgrade-1"}),
        json!({"type":"maintenance","action":"block","level":"drain","owner":"upgrade-1","for_ms":0}),
        json!({"type":"maintenance","action":"block","level":"drain","owner":"upgrade-1","for_ms":1_200_001}),
        json!({"type":"maintenance","action":"block","level":"drain","owner":"upgrade-1","reason":""}),
    ] {
        assert!(decode(&document).is_err(), "{document}");
    }
    let duplicate = b"{\"type\":\"cancel\",\"id\":\"r-1\",\"id\":\"r-2\"}\n";
    assert_eq!(
        read_line(&mut &duplicate[..]).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
}

#[test]
fn messages_require_named_fields_instead_of_positional_arrays() {
    for line in [
        r#"["status"]"#,
        r#"["cancel","r-1"]"#,
        r#"["started","g-1","j-1",123]"#,
        r#"{"type":"submit_run","argv":["cargo","test"],"cwd":"/abs","env":{},"threads":[1,8],"mem_bytes":null,"label":null,"fail_fast":false,"preemptible":true,"id":null}"#,
    ] {
        assert!(serde_json::from_str::<Message>(line).is_err(), "{line}");
        assert_eq!(
            read_line(&mut format!("{line}\n").as_bytes())
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData,
            "{line}"
        );
    }
}

#[test]
fn responses_and_events_round_trip_and_ignore_extensions() {
    let wait = json!({
        "ts":"2026-12-11T21:40:00Z","event":"leave","id":"g-1","job":"j-1","kind":"shard",
        "repo":"/abs","gate":"unit","step":"unit","shard":6,"reason":"cpu","detail":"busy",
        "position":1,"queue_depth":2,"busy_threads":31.5,"threads":32,"mem_available":512,
        "mode":"desk","waited_ms":1000
    });
    let proposal = json!({
        "step":"unit","unit":"a","gate":"g-1","observed_at":"2026-12-11T21:40:00Z",
        "failed_in_parallel":true,"passed_alone":true
    });
    let serial_entry = json!({
        "step":"unit","unit":"a","reason":"race","evidence":"g-1","since":"2026-12-11","note":null
    });
    let queued = json!({
        "position":1,"id":"g-1","job":"j-2","kind":"shard","repo":"/abs","gate":"unit",
        "step":"unit","shard":2,"since":"2026-12-11T21:40:00Z","reason":"resource:mysql","detail":"full",
        "need":{"kind":"resource","name":"mysql","need":1,"free":0,"total":4,"holder":"g-2","eta_ms":null}
    });
    let finding = json!({
        "path":"a/x_test.go","line":12,"col":9,"rule":"fixed-port","severity":"error","message":"fixed port"
    });
    let shard_wait = json!({"reason":"cpu","ms":1000});
    let result = json!({
        "type":"gate_result","proto":1,"id":"g-1","repo":"/abs","gate":"unit","outcome":"failed",
        "exit_code":1,"submitted_at":"2026-12-11T21:40:00Z","finished_at":"2026-12-11T21:40:06Z",
        "wall_ms":6000,"waited_ms":1000,"serial_proposals":[serial_entry],"serial_written":true,
        "lint":[finding],"resource_interruptions":[{"step":"e2e","shard":2,"kind":"memory_cap","detail":"limit"}],
        "steps":[{"step":"unit","outcome":"failed","needs":["install"],"wall_ms":5000,
            "shards":[{"shard":6,"of":6,"serial":false,"units":["./a"],"threads":4,"attempts":1,
                "outcome":"failed","exit_code":1,"duration_ms":4000,"log":"/logs/6","peak_bytes":123,"waits":[shard_wait]}],
            "guard":[{"unit":"a","failed_in_parallel":true,"passed_alone":true}]},
            {"step":"e2e","outcome":"failed","needs":[],"wall_ms":1,"shards":[],"guard":[],
            "guard_skips":[{"shard":2,"units":3,"reason":"not re-run: the shard timed out"}]}]
    });
    for document in [
        json!({"type":"hello","proto":1,"min_proto":1,"server_version":"0.1.0","pid":1234}),
        json!({"type":"accepted","id":"r-1","state":"ready"}),
        json!({"type":"applied","op":"release_starts","detail":"released"}),
        json!({"type":"error","code":"token_required","message":"token required"}),
        json!({"type":"queue","entries":[queued]}),
        json!({"type":"why","id":"g-1","waits":[wait]}),
        json!({"type":"why","id":"g-1","waits":[],"finish":{"outcome":"failed","cause":"1 of 2 shards failed",
            "exit_code":1,"signal":null,"log":null,"run_dir":"/runs/g-1","run_dir_gone":true,
            "started_at":"2026-12-11T21:40:00Z","ended_at":"2026-12-11T21:40:05Z",
            "shards":[{"step":"unit","shard":2,"outcome":"failed","cause":"killed by SIGKILL",
                "exit_code":null,"signal":9,"log":"/logs/2","run_dir":"/runs/g-1",
                "started_at":null,"ended_at":null}],"more_shards":3}}),
        json!({"type":"status_page","section":"gates","rows":[{"id":"g-1"}],"next":"g-1"}),
        json!({"type":"why_page","id":"g-1","waits":[wait],"next":"1"}),
        json!({"type":"why_page","id":"g-1","waits":[],"next":null}),
        json!({"type":"why_page","id":"g-1","state":"ready","waits":[],"next":null}),
        json!({"type":"why","id":"g-1","waits":[wait],"waits_cut":true}),
        json!({"type":"why_page","id":"g-1","waits":[],"next":null,"waits_cut":true}),
        json!({"type":"doctor","checks":[{"name":"psi","ok":false,"detail":"missing"}]}),
        json!({"type":"serial","repo":"/abs","entries":[serial_entry],"proposals":[proposal]}),
        json!({"type":"token","token":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}),
        json!({"type":"gate_detail","id":"g-2","repo":"/abs","gate":"unit","label":null,"client":"dp",
            "state":"queued","outcome":null,"submitted_at":"2026-12-11T21:40:00Z","started_at":null,
            "finished_at":null,"limit":null,"seed":42,"steps":[],"shards":[],"lint":[],"proposals":[],"result":null}),
        json!({"type":"gate_detail","id":"g-1","repo":"/abs","gate":"unit","label":null,"client":"dp",
            "state":"finished","outcome":"failed","submitted_at":"2026-12-11T21:40:00Z","started_at":null,
            "finished_at":"2026-12-11T21:40:06Z","limit":null,"seed":42,"guard":"report",
            "steps":[{"step":"unit","state":"failed","needs":["install"],"threads_max":4,"shards_total":6,"shards_done":6,"wall_ms":5000}],
            "shards":[{"step":"unit","shard":6,"of":6,"serial":false,"guard":false,"units":["./a"],"state":"failed","threads":4,"attempts":1,
                "queued_at":"2026-12-11T21:40:00Z","started_at":"2026-12-11T21:40:01Z","finished_at":"2026-12-11T21:40:05Z",
                "estimate_ms":5000,"exit_code":1,"log":"/logs/6","waits":[shard_wait]}],
            "lint":[finding],"proposals":[proposal],"result":result}),
        json!({"type":"queued","id":"g-1","position":1,"of":2,"reason":"cpu","detail":"busy"}),
        json!({"type":"started","id":"r-1","job":"j-1","pid":1234}),
        json!({"type":"output","id":"r-1","job":"j-1","input":true}),
        json!({"type":"output","id":"r-1","job":"j-1","input":false}),
        json!({"type":"output_lost","id":"r-1","job":"j-1"}),
        json!({"type":"shard","id":"g-1","step":"unit","shard":6,"of":6,"state":"retrying","units":["a"],"log":"/logs/6"}),
        json!({"type":"shard","id":"g-1","step":"unit","shard":6,"of":6,"state":"failed","units":["a"],"log":"/logs/6","duration_ms":10,"exit_code":1,"reason":"memory"}),
        json!({"type":"preempted","id":"r-1","reason":"pressure"}),
        json!({"type":"run_finished","id":"r-1","outcome":"preempted","exit_code":76,"waited_ms":0,"wall_ms":1000,"peak_bytes":123}),
        json!({"type":"gate_finished","id":"g-1","result":result}),
    ] {
        assert_response_variant_and_extensions(&document);
    }
}

fn assert_response_variant_and_extensions(document: &Value) {
    let (tag, paths): (&str, &[&str]) = match round_trip(document) {
        Message::Response(Response::Hello { .. }) => ("hello", &[""]),
        Message::Response(Response::Accepted { .. }) => ("accepted", &[""]),
        Message::Response(Response::Applied { .. }) => ("applied", &[""]),
        Message::Response(Response::Error { .. }) => ("error", &[""]),
        Message::Response(Response::Queue { .. }) => ("queue", &["", "/entries/0/need"]),
        Message::Response(Response::Why { finish: None, .. }) => ("why", &["", "/waits/0"]),
        Message::Response(Response::Why { .. }) => ("why", &["", "/finish", "/finish/shards/0"]),
        Message::Response(Response::StatusPage { .. }) => ("status_page", &[""]),
        Message::Response(Response::WhyPage { .. }) => ("why_page", &[""]),
        Message::Response(Response::Doctor(_)) => ("doctor", &["", "/checks/0"]),
        Message::Response(Response::Serial(_)) => ("serial", &["", "/entries/0", "/proposals/0"]),
        Message::Response(Response::Token { .. }) => ("token", &[""]),
        Message::Response(Response::GateDetail(detail)) => {
            if document["result"].is_null() {
                assert_eq!(detail.state, GateState::Queued);
                assert_eq!(detail.result, None);
                ("gate_detail", &[""])
            } else {
                (
                    "gate_detail",
                    &["", "/steps/0", "/shards/0/waits/0", "/lint/0", "/result"],
                )
            }
        }
        Message::Response(Response::Queued { .. }) => ("queued", &[""]),
        Message::Response(Response::Started { .. }) => ("started", &[""]),
        Message::Response(Response::Output { input, .. }) => {
            assert_eq!(document["input"], input);
            ("output", &[""])
        }
        Message::Response(Response::OutputLost { .. }) => ("output_lost", &[""]),
        Message::Response(Response::Shard { .. }) => ("shard", &[""]),
        Message::Response(Response::Preempted { .. }) => ("preempted", &[""]),
        Message::Response(Response::RunFinished { .. }) => ("run_finished", &[""]),
        Message::Response(Response::GateFinished { .. }) => (
            "gate_finished",
            &[
                "",
                "/result",
                "/result/steps/0/shards/0",
                "/result/steps/1/guard_skips/0",
            ],
        ),
        message => panic!("unexpected variant for {document}: {message:?}"),
    };
    assert_eq!(document["type"], tag);
    assert_extensions(document, paths);
}

#[test]
fn profiles_preserve_work_policies_priorities_and_expiry() {
    const UNTIL: &str = "2026-12-11T22:40:00Z";
    for (wire_new_work, new_work, until) in [
        ("start", NewWork::Start, None),
        ("hold-heavy", NewWork::HoldHeavy, Some(UNTIL)),
        ("hold-all", NewWork::HoldAll, Some(UNTIL)),
    ] {
        let document = json!({
            "type":"profiles","active":{"name":"gaming","source":"set","until":until,"set_at":"2026-12-11T21:40:00Z"},
            "default":"desk","profiles":[{"name":"gaming","builtin":false,"keep_cpus":"0-7,16-23",
                "max_threads":12,"margin_bytes":8_589_934_592_u64,"new_work":wire_new_work,
                "priority":{"api":"low","aspc":"normal","dp":"high"}}]
        });
        let Message::Response(Response::Profiles(profiles)) = decode(&document).unwrap() else {
            panic!("expected profiles response");
        };
        assert_eq!(profiles.active.until.as_deref(), until);
        let gaming = &profiles.profiles[0];
        assert_eq!(gaming.new_work, new_work);
        assert_eq!(gaming.priority["api"], Priority::Low);
        assert_eq!(gaming.priority["aspc"], Priority::Normal);
        assert_eq!(gaming.priority["dp"], Priority::High);
        let mut extended = document.clone();
        let row = &mut extended["profiles"][0];
        row["cpu"] = json!(12.5);
        row["memory_bytes"] = json!(16_000);
        row["keep_free_cpu"] = json!(2);
        row["built_in"] = json!(true);
        row["enforced"] = json!(true);
        let Message::Response(Response::Profiles(new)) = round_trip(&extended) else {
            panic!()
        };
        let p = &new.profiles[0];
        assert_eq!(
            (
                p.cpu,
                p.memory_bytes,
                p.keep_free_cpu,
                p.built_in,
                p.enforced
            ),
            (12.5, 16_000, 2, true, true)
        );
        assert_extensions(&extended, &["", "/active", "/profiles/0"]);
    }
}

#[test]
fn protocol_outcomes_and_named_states_have_stable_wire_values() {
    assert_wire_values([
        (Outcome::Passed, "passed"),
        (Outcome::Failed, "failed"),
        (Outcome::Queued, "queued"),
        (Outcome::Preempted, "preempted"),
        (Outcome::ResourceInterrupted, "resource_interrupted"),
        (Outcome::Cancelled, "cancelled"),
        (Outcome::Deadline, "deadline"),
        (Outcome::Skipped, "skipped"),
        (Outcome::Error, "error"),
    ]);
    assert_wire_values([
        (AcceptedState::Queued, "queued"),
        (AcceptedState::Running, "running"),
        (AcceptedState::Ready, "ready"),
        (AcceptedState::Finished, "finished"),
    ]);
    assert_wire_values([
        (ShardState::Queued, "queued"),
        (ShardState::Provisioning, "provisioning"),
        (ShardState::Running, "running"),
        (ShardState::Passed, "passed"),
        (ShardState::Failed, "failed"),
        (ShardState::Interrupted, "interrupted"),
        (ShardState::Retrying, "retrying"),
        (ShardState::Guard, "guard"),
    ]);
    assert_wire_values([
        (GateState::Queued, "queued"),
        (GateState::Running, "running"),
        (GateState::Finished, "finished"),
    ]);
    assert_wire_values([
        (ProfileSource::Default, "default"),
        (ProfileSource::Set, "set"),
    ]);
    assert_wire_values([
        (StepState::Waiting, "waiting"),
        (StepState::Running, "running"),
        (StepState::Passed, "passed"),
        (StepState::Failed, "failed"),
        (StepState::Skipped, "skipped"),
    ]);
    assert_wire_values([
        (WaitEvent::Wait, "wait"),
        (WaitEvent::Admit, "admit"),
        (WaitEvent::Leave, "leave"),
    ]);
    assert_wire_values([(Severity::Error, "error"), (Severity::Warning, "warning")]);
    assert_wire_values([
        (EnforcementState::Advisory, "advisory"),
        (EnforcementState::Cgroup, "cgroup"),
    ]);
    assert_wire_values([
        (MemoryMode::Shadow, "shadow"),
        (MemoryMode::Enforce, "enforce"),
    ]);
    assert_wire_values([
        (PressureState::Open, "open"),
        (PressureState::Paused, "paused"),
        (PressureState::Stopping, "stopping"),
    ]);
    assert_wire_values([
        (NeedKind::Threads, "threads"),
        (NeedKind::Resource, "resource"),
        (NeedKind::Profile, "profile"),
        (NeedKind::Hold, "hold"),
        (NeedKind::GateLimit, "gate_limit"),
        (NeedKind::Memory, "memory"),
    ]);
}

fn assert_wire_values<T>(cases: impl IntoIterator<Item = (T, &'static str)>)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    for (value, wire) in cases {
        let string = json!(wire);
        assert_eq!(serde_json::to_value(&value).unwrap(), string);
        assert_eq!(
            serde_json::from_value::<T>(string).unwrap(),
            value,
            "{wire}"
        );
    }
}

#[test]
fn run_report_carries_its_type_and_result_fields() {
    let run = json!({"type":"run_result","proto":1,"id":"r-1","outcome":"passed","exit_code":0,"waited_ms":0,"wall_ms":1234,"peak_bytes":123_456_789});
    let report: RunResult = serde_json::from_value(run.clone()).unwrap();
    assert_eq!(report.outcome, Outcome::Passed);
    assert_eq!(report.peak_bytes, 123_456_789);
    assert_eq!(serde_json::to_value(&report).unwrap(), run);
    let mut extended = run;
    extended["future"] = json!(1);
    assert_eq!(
        serde_json::from_value::<RunResult>(extended).unwrap(),
        report
    );
}

#[test]
fn status_preserves_running_argv_and_other_dashboard_fields() {
    let running = json!({
        "id":"g-1","job":"j-1","kind":"shard","repo":"/abs","gate":"unit","step":"unit","shard":6,
        "of":6,"threads":4,"started_at":"2026-12-11T21:40:00Z","mem_current":123,"label":null,
        "argv":["cargo","test",""]
    });
    let command = json!({
        "id":"r-2","job":"j-2","kind":"run","repo":null,"gate":null,"step":null,"shard":null,
        "of":null,"threads":2,"started_at":"2026-12-11T21:40:01Z","mem_current":42,"label":"build",
        "argv":["make","-j2",""]
    });
    let mut empty_shard_argv = running.clone();
    empty_shard_argv["argv"] = json!([]);
    let mut empty_command_argv = command.clone();
    empty_command_argv["id"] = json!("r-3");
    empty_command_argv["job"] = json!("j-3");
    empty_command_argv["argv"] = json!([]);
    let queued = json!({
        "position":1,"id":"g-1","job":"j-2","kind":"shard","repo":"/abs","gate":"unit",
        "step":"unit","shard":2,"since":"2026-12-11T21:40:00Z","reason":"resource:mysql","detail":"full",
        "need":{"kind":"resource","name":"mysql","need":1,"free":0,"total":4,"holder":"g-2","eta_ms":null}
    });
    let proposal = json!({
        "step":"unit","unit":"a","gate":"g-1","observed_at":"2026-12-11T21:40:00Z",
        "failed_in_parallel":true,"passed_alone":true
    });
    let gates = json!([{"id":"g-1","repo":"/abs","gate":"unit","label":null,"client":"dp","state":"running",
                "submitted_at":"2026-12-11T21:40:00Z","started_at":"2026-12-11T21:40:01Z","threads":4,"limit":null,"mem_current":123,
                "steps":[{"step":"unit","state":"running","threads_max":4,
                    "shards":[{"shard":6,"state":"running","progress":0.5},{"shard":1,"state":"queued","progress":null}]}]}]);
    let mut status = json!({"type":"status","server_version":"0.1.0","proto":1,"mode":"desk",
            "enforcement":{"state":"advisory","reason":"conflict"},"memory_model":"shadow","pressure":"open",
            "host":{"name":"workstation","threads":32,"busy_threads":31.5,"mem_total":1024,"mem_available":512,
                "mem_used":512,"psi_mem_some_avg10":0.5,"psi_mem_full_avg10":null},
            "running":[running,command,empty_shard_argv,empty_command_argv],"queued":[queued],"conflicts":[{"name":"other-scheduler","active":true}],
            "sampled_at":"2026-12-11T21:40:00Z","free_threads":0,"kept_threads":0,"margin_bytes":512,
            "profile":{"name":"desk","source":"default","until":null},
            "holds":{"starts":{"until":null},"threads":[{"purpose":"build","threads":2,"until":"2026-12-11T21:50:00Z"}]},
            "gates":gates,
            "serial":[{"repo":"/abs","entries":1,"proposals":[proposal]}]});
    let Message::Response(Response::Status(decoded)) = round_trip(&status) else {
        panic!("expected status response");
    };
    assert_eq!(
        decoded
            .running
            .iter()
            .map(|entry| entry.kind)
            .collect::<Vec<_>>(),
        [JobKind::Shard, JobKind::Run, JobKind::Shard, JobKind::Run]
    );
    assert_eq!(decoded.running[0].argv, ["cargo", "test", ""]);
    assert_eq!(decoded.running[1].argv, ["make", "-j2", ""]);
    assert_eq!(decoded.running[2].argv, Vec::<String>::new());
    assert_eq!(decoded.running[3].argv, Vec::<String>::new());
    assert_extensions(
        &status,
        &[
            "",
            "/host",
            "/running/1",
            "/queued/0/need",
            "/gates/0/steps/0",
        ],
    );

    status["holds"]["starts"] = Value::Null;
    status["profile"] = json!({"name":"gaming","source":"set","until":"2026-12-11T22:40:00Z"});
    let Message::Response(Response::Status(timed)) = round_trip(&status) else {
        panic!("expected status response");
    };
    assert_eq!(timed.facts.notes, Vec::<String>::new());
    assert!(timed.holds.starts.is_none());
    assert_eq!(timed.profile.until.as_deref(), Some("2026-12-11T22:40:00Z"));

    let mut noted = status.clone();
    noted["facts"] = json!({"notes":["Starts wait for a restart."]});
    let Message::Response(Response::Status(noted)) = round_trip(&noted) else {
        panic!("expected status response");
    };
    assert_eq!(noted.facts.notes, ["Starts wait for a restart."]);
    assert!(noted.facts.cpu.is_none());

    let mut measured = status.clone();
    measured["facts"] = json!({
        "cpu":{"total":32.0,"usable":24.0,"limit":8.0,"reserved":2.0,"used":0.4,"used_elsewhere":4.0,"free_to_start":7.0},
        "memory":{"total":32,"usable":24,"limit":8,"reserved":2,"used":1,"used_elsewhere":4,"free_to_start":7},
        "running_cpu":{"j-1":0.4},
        "gate_progress":{"g-1":{"running":8,"remaining_ms":22_000}}
    });
    round_trip(&measured);

    for index in [0, 1] {
        let mut invalid = status.clone();
        invalid["running"][index]
            .as_object_mut()
            .unwrap()
            .remove("argv");
        assert!(decode(&invalid).is_err(), "{invalid}");
        invalid["running"][index]["argv"] = json!(["cargo", 42]);
        assert!(decode(&invalid).is_err(), "{invalid}");
    }
}

#[test]
fn history_preserves_summary_and_series() {
    let history = json!({"type":"history","from":"2026-12-04T00:00:00Z","to":"2026-12-11T00:00:00Z","days":7,
            "gates":{"count":1,"wall_ms":6000,"one_at_a_time_ms":4000},
            "hourly":[{"hour":"2026-12-11T21:00:00Z","threads":32,"busy_avg":18.5,"held_avg":2.5}],
            "held_windows":[{"purpose":"build","threads":2,"from":"2026-12-11T21:00:00Z","to":null}],
            "waiting_per_day":[{"day":"2026-12-11","waited_ms":1000,"by_reason":{"cpu":1000}}],
            "slowest_units":[{"repo":"/abs","step":"unit","unit":"a","median_ms":4000,"runs":3}],
            "memory":{"mode":"shadow","days_recorded":2,"days_required":7,"paused_starts":0,"waited_starts":1,
                "stops":[{"ts":"2026-12-11T21:40:00Z","repo":"/abs","step":"unit","job":"j-1","bytes":512}]}});
    assert!(matches!(
        round_trip(&history),
        Message::Response(Response::History(_))
    ));
    assert_extensions(&history, &["", "/gates", "/hourly/0", "/memory/stops/0"]);

    let mut counted = history.clone();
    counted["hourly"][0]["idle_waiting_ms"] = json!(0);
    counted["hourly"][0]["idle_waiting_thread_ms"] = json!(4_294_967_296_u64);
    counted["memory"]["shadow_paused_starts"] = json!(2);
    counted["memory"]["shadow_waited_starts"] = json!(0);
    counted["memory"]["shadow_stops"] = json!(3);
    counted["hourly"][0]["missed_starts"] = json!({"cpu":1000,"memory":2000,"start_burst":500});
    counted["hourly"][0]["corrected"] = json!({
        "idle_waiting_ms":900,"idle_waiting_thread_ms":1800,"missed_starts":{"cpu":900}
    });
    counted["refused_calls"] = json!([{
        "op":"limit","target":"g-1","client":"aspc","result":"limit is in force","count":5819,
        "first":"2026-12-10T12:00:00Z","last":"2026-12-10T13:00:00Z"
    }]);
    counted["suggested_values"] = json!([{
        "repo":"/repo","step":"test","runs":10,
        "lines":["request.cpu = 0.4","request.memory = \"1GiB\"","limit.memory = \"2GiB\""]
    }]);
    counted["memory_rule"] = json!("hold");
    assert_extensions(
        &counted,
        &["", "/hourly/0", "/hourly/0/corrected", "/memory"],
    );
    for (document, hour, shadow) in [
        (&history, [None, None], [None, None, None]),
        (
            &counted,
            [Some(0), Some(4_294_967_296)],
            [Some(2), Some(0), Some(3)],
        ),
    ] {
        let Message::Response(Response::History(doc)) = round_trip(document) else {
            panic!("expected a history response");
        };
        let row = &doc.hourly[0];
        assert_eq!([row.idle_waiting_ms, row.idle_waiting_thread_ms], hour);
        assert_eq!(
            [
                doc.memory.shadow_paused_starts,
                doc.memory.shadow_waited_starts,
                doc.memory.shadow_stops
            ],
            shadow
        );
    }
}

#[test]
fn log_size_is_an_integer_even_when_empty_or_larger_than_the_read_limit() {
    for (size, offset, data, eof) in [
        (0_u64, 0_u64, "", true),
        (524_289, 128, "one line\n", false),
        (4_294_967_297, 4_294_967_296, "x", true),
        (u64::MAX, 1, "one line\n", false),
    ] {
        let document = json!({
            "type":"log","id":"g-1","step":"unit","shard":6,"path":"/logs/6",
            "offset":offset,"data":data,"eof":eof,"size_bytes":size
        });
        let Message::Response(Response::Log(log)) = round_trip(&document) else {
            panic!("expected log response");
        };
        assert_eq!(log.size_bytes, size);
        assert_eq!(log.offset, offset);
        assert_eq!(log.data, data);
        assert_eq!(log.eof, eof);
        assert_extensions(&document, &[""]);
    }
    let mut invalid = json!({
        "type":"log","id":"g-1","step":"unit","shard":6,"path":"/logs/6",
        "offset":0,"data":"","eof":true,"size_bytes":-1
    });
    for size in [json!(-1), json!(1.5), json!("1"), json!(null)] {
        invalid["size_bytes"] = size;
        assert!(decode(&invalid).is_err(), "{invalid}");
    }
    invalid.as_object_mut().unwrap().remove("size_bytes");
    assert!(decode(&invalid).is_err());
    let overflow = br#"{"type":"log","id":"g-1","step":"unit","shard":6,"path":"/logs/6","offset":0,"data":"","eof":true,"size_bytes":18446744073709551616}
"#;
    assert_eq!(
        read_line(&mut overflow.as_slice()).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
}

#[test]
fn hello_accepts_current_protocol_and_rejects_both_sides_of_the_range() {
    let hello = server_hello(1, "0.1.0", 1234);
    assert_eq!(
        serde_json::to_value(hello).unwrap(),
        json!({
            "type":"hello","proto":1,"min_proto":1,"submission_tokens":true,
            "submission_fingerprints":true,"repro_env_guard":true,"server_version":"0.1.0","pid":1234
        })
    );
    for proto in [0, 2, u32::MAX] {
        let error = serde_json::to_value(server_hello(proto, "0.1.0", 1234)).unwrap();
        assert_eq!(error["type"], "error");
        assert_eq!(error["code"], "version_skew");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains(&proto.to_string())
        );
    }
}

#[test]
fn hello_reads_an_absent_repro_env_guard_as_false_and_omits_false_on_write() {
    let older_hello = json!({
        "type":"hello","proto":1,"min_proto":1,"submission_tokens":true,
        "submission_fingerprints":true,"server_version":"0.1.0","pid":1234
    });
    let mut explicit_false = older_hello.clone();
    explicit_false["repro_env_guard"] = json!(false);
    for input in [older_hello.clone(), explicit_false] {
        let message: Message = serde_json::from_value(input.clone()).unwrap();
        assert!(
            matches!(
                &message,
                Message::Response(Response::Hello {
                    repro_env_guard: false,
                    ..
                })
            ),
            "{input}"
        );
        assert_eq!(
            serde_json::to_value(message).unwrap(),
            older_hello,
            "{input}"
        );
    }
}

#[test]
fn framing_bounds_each_line_and_preserves_the_next_message() {
    const LIMIT: usize = 1_048_576;
    assert_eq!(MAX_LINE_BYTES, LIMIT);
    let prefix = b"{\"type\":\"cancel\",\"id\":\"";
    let suffix = b"\"}\n";
    for (symbol, delta) in [("x", 0), ("x", 1), ("🦀", 0), ("🦀", 1)] {
        let padding_bytes = LIMIT + delta - prefix.len() - suffix.len();
        let padding =
            symbol.repeat(padding_bytes / symbol.len()) + &"x".repeat(padding_bytes % symbol.len());
        let bytes = [prefix.as_slice(), padding.as_bytes(), suffix.as_slice()].concat();
        let mut reader = BufReader::new(Cursor::new(bytes));
        let decoded = read_line(&mut reader);
        let message = Message::Request(Request::Cancel { id: padding });
        let mut written = Vec::new();
        let encoded = write_line(&mut written, &message);
        if delta == 0 {
            assert_eq!(decoded.unwrap(), Some(message));
            encoded.unwrap();
            assert_eq!(written.len(), LIMIT);
        } else {
            assert_eq!(decoded.unwrap_err().kind(), ErrorKind::InvalidData);
            assert_eq!(encoded.unwrap_err().kind(), ErrorKind::InvalidData);
            assert_eq!(written, [] as [u8; 0]);
        }
    }
    let mut two = &b"{\"type\":\"status\"}\n{\"type\":\"queue\"}\n"[..];
    assert_eq!(
        read_line(&mut two).unwrap(),
        Some(decode(&json!({"type":"status"})).unwrap())
    );
    assert_eq!(
        read_line(&mut two).unwrap(),
        Some(decode(&json!({"type":"queue"})).unwrap())
    );
    assert_eq!(read_line(&mut two).unwrap(), None);
}

#[test]
fn framing_rejects_truncation_bad_utf8_and_non_objects() {
    for bytes in [
        b"{\"type\":\"status\"}".as_slice(),
        b"{\"type\":\"status\"}\xff\n".as_slice(),
        b"\n".as_slice(),
        b"null\n".as_slice(),
        b"{\"type\":\"status\"} {\"type\":\"queue\"}\n".as_slice(),
    ] {
        assert_eq!(
            read_line(&mut &bytes[..]).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
}

#[test]
fn exit_codes_match_the_contract() {
    for (slug, code) in [
        ("gate_failed", 1),
        ("lint_failed", 1),
        ("prove_failed", 1),
        ("doctor_failed", 1),
        ("too_late", 1),
        ("usage", 64),
        ("unknown_id", 64),
        ("submission_conflict", 64),
        ("unknown_profile", 64),
        ("decl_invalid", 65),
        ("daemon_unreachable", 69),
        ("outcome_unknown", 72),
        ("internal", 70),
        ("lint_unknown", 70),
        ("resource_interrupted", 71),
        ("queued", 75),
        ("inputs_full", 75),
        ("maintenance", 75),
        ("preempted", 76),
        ("version_skew", 78),
        ("deadline", 124),
        ("spawn_failed", 125),
        ("not_executable", 126),
        ("not_found", 127),
        ("cancelled", 130),
        ("bad_request", 64),
        ("forbidden", 77),
        ("token_required", 77),
        ("unknown_error", 70),
    ] {
        let exit = airspace_proto::for_error_code(slug);
        let expected_slug = match slug {
            "bad_request" => "usage",
            "unknown_error" => "internal",
            _ => slug,
        };
        assert_eq!(exit.code(), code, "{slug}");
        assert_eq!(exit.slug(), Some(expected_slug), "{slug}");
    }
    assert_eq!(ExitCode::Command(128 + 9).code(), 137);
    assert_eq!(ExitCode::Command(75).code(), 75);
    assert_eq!(ExitCode::Command(75).slug(), None);
    assert_eq!(ExitCode::Success.code(), 0);
    assert_eq!(ExitCode::Success.slug(), None);
    assert_eq!(ExitCode::GateFailed.slug(), Some("gate_failed"));
}

fn assert_extensions(document: &Value, paths: &[&str]) {
    for path in paths {
        let mut extended = document.clone();
        extended.pointer_mut(path).unwrap()["future"] = json!("ignored");
        let response = decode(&extended)
            .unwrap_or_else(|error| panic!("extension at {path:?} in {document}: {error}"));
        assert_eq!(&serde_json::to_value(response).unwrap(), document);
    }
}

// The ledger stores `Request` whole, and an installed daemon cannot replay a row holding a
// field or type it does not know.
const STORED_FIELDS: &[(&str, &[&str])] = &[
    ("hello", &["proto", "client", "client_version"]),
    (
        "submit_run",
        &[
            "submission_token",
            "argv",
            "cwd",
            "env",
            "threads",
            "mem_bytes",
            "label",
            "fail_fast",
            "preemptible",
            "id",
        ],
    ),
    (
        "submit_gate",
        &[
            "submission_token",
            "id",
            "repo",
            "gate",
            "steps",
            "base",
            "env",
            "fallback_argv",
            "fail_fast",
            "deadline_ms",
            "guard",
            "label",
            "client",
        ],
    ),
    ("attach_submission", &["submission_token", "fingerprint"]),
    ("cancel_submission", &["submission_token", "fingerprint"]),
    ("attach", &["id"]),
    ("cancel", &["id"]),
    ("status", &[]),
    ("queue", &[]),
    ("why", &["id"]),
    ("doctor", &[]),
    ("profile_list", &[]),
    ("profile_use", &["name", "for_ms", "until"]),
    ("hold_starts", &["for_ms", "until"]),
    ("release_starts", &[]),
    ("hold_threads", &["purpose", "threads", "for_ms", "until"]),
    ("release_threads", &["purpose"]),
    ("limit", &["id", "threads"]),
    ("serial_list", &["repo"]),
    (
        "serial_add",
        &["repo", "step", "unit", "reason", "evidence", "note"],
    ),
    ("serial_remove", &["repo", "step", "unit"]),
    ("serial_dismiss", &["repo", "step", "unit"]),
    (
        "serial_prove",
        &[
            "submission_token",
            "repo",
            "step",
            "unit",
            "runs",
            "seed",
            "label",
            "client",
        ],
    ),
    (
        "submit_repro",
        &["submission_token", "id", "step", "shard", "label"],
    ),
    ("config_set", &["key", "value"]),
    ("dashboard_token", &["rotate"]),
    ("gate_detail", &["id"]),
    ("log", &["id", "step", "shard", "offset", "max_bytes"]),
    ("history", &["days"]),
    ("status_page", &["section", "after", "limit"]),
    ("why_page", &["id", "after", "limit"]),
    (
        "maintenance",
        &["action", "level", "owner", "reason", "for_ms"],
    ),
];

/// The names serde lists when it refuses an unknown one, which include fields that are left
/// out of JSON while unset.
fn names_serde_expects(document: &Value) -> Vec<String> {
    let error = serde_json::from_value::<Request>(document.clone())
        .unwrap_err()
        .to_string();
    assert!(error.contains("`__probe`"), "{document}: {error}");
    error
        .split('`')
        .skip(3)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

#[test]
fn stored_request_types_take_no_new_type_or_field() {
    const ELSEWHERE: &str = "a stored request type changed, which stops an installed daemon from \
                             reading its ledger after a rollback; put the new value in \
                             `RequestOptions`, which travels beside the request";
    let types: Vec<_> = STORED_FIELDS.iter().map(|(name, _)| *name).collect();
    assert_eq!(
        names_serde_expects(&json!({"type":"__probe"})),
        types,
        "{ELSEWHERE}"
    );
    for (name, fields) in STORED_FIELDS {
        assert_eq!(
            names_serde_expects(&json!({"type":name,"__probe":1})),
            *fields,
            "{name}: {ELSEWHERE}"
        );
    }
    let threads = json!({"type":"submit_run","argv":[],"cwd":"/","env":{},
        "threads":{"min":1,"max":1,"__probe":1},"mem_bytes":null,"label":null,
        "fail_fast":false,"preemptible":true,"id":null});
    assert_eq!(names_serde_expects(&threads), ["min", "max"], "{ELSEWHERE}");
}

const RUN_LINE: &str = concat!(
    r#"{"type":"submit_run","submission_token":"t-1","argv":["true"],"cwd":"/abs","env":{},"#,
    r#""threads":{"min":1,"max":1},"mem_bytes":null,"label":null,"fail_fast":false,"#,
    r#""preemptible":true,"id":null}"#
);

fn run_request() -> Request {
    let Message::Request(request) = serde_json::from_str(RUN_LINE).unwrap() else {
        panic!("not a request");
    };
    request
}

fn every_option() -> RequestOptions {
    RequestOptions {
        caller_env: BTreeMap::from([("K".into(), "V".into())]),
        reason: Some("release".into()),
        follow: true,
        rejoin_ms: Some(250),
        parent_job: Some("s-1".into()),
        limits: None,
    }
}

fn written(request: &Request, options: &RequestOptions) -> Vec<u8> {
    let mut bytes = Vec::new();
    write_request(&mut bytes, request, options).unwrap();
    bytes
}

#[test]
fn a_request_without_options_is_the_plain_line() {
    assert_eq!(
        written(&run_request(), &RequestOptions::default()),
        format!("{RUN_LINE}\n").into_bytes()
    );
    for case in REQUESTS {
        let message: Message = serde_json::from_str(case.wire).unwrap();
        let Message::Request(request) = &message else {
            panic!("not a request: {}", case.wire);
        };
        let mut plain = Vec::new();
        write_line(&mut plain, &message).unwrap();
        assert_eq!(written(request, &RequestOptions::default()), plain);

        let frame = read_frame(&mut plain.as_slice()).unwrap().unwrap();
        assert_eq!(frame.message, message, "{}", case.wire);
        assert_eq!(frame.options, RequestOptions::default(), "{}", case.wire);
    }
    assert_eq!(read_frame(&mut &b""[..]).unwrap(), None);
}

#[test]
fn custom_totals_travel_outside_the_frozen_request() {
    let line = br#"{"type":"with_options","options":{"limits":{"cpu":"50%","memory":"16GiB"}},"request":{"type":"profile_use","name":"gaming","for_ms":7200000,"until":null}}
"#;
    let frame = read_frame(&mut line.as_slice()).unwrap().unwrap();
    let request = Request::ProfileUse {
        name: "gaming".into(),
        for_ms: Some(7_200_000),
        until: None,
    };
    assert_eq!(frame.message, Message::Request(request.clone()));
    assert_eq!(frame.options.set_names(), ["limits"]);
    assert_eq!(
        frame.options.limits,
        Some(AskedLimits {
            cpu: Some(Amount::Percent(0.5)),
            memory: Some(Amount::Exact(17_179_869_184.0))
        })
    );
    let bytes = written(&request, &frame.options);
    assert_eq!(read_frame(&mut bytes.as_slice()).unwrap(), Some(frame));
    for value in [
        json!(0.5),
        json!("0GiB"),
        json!("1GB"),
        json!("2.GiB"),
        json!("18446744073709551616"),
    ] {
        let error = serde_json::from_value::<RequestOptions>(json!({"limits":{"memory":value}}))
            .unwrap_err();
        assert!(error.to_string().contains("positive size"), "{error}");
    }
    for (key, form) in [("cpu", "number"), ("memory", "size")] {
        for value in [
            json!(0),
            json!(-1),
            json!("0%"),
            json!("101%"),
            json!("NaN"),
            json!("wrong"),
        ] {
            let err = serde_json::from_value::<RequestOptions>(json!({"limits":{(key):value}}))
                .unwrap_err();
            for word in [form, "auto", "100%"] {
                assert!(err.to_string().contains(word), "{err}");
            }
        }
    }
}

#[test]
fn options_travel_beside_the_request_and_come_back() {
    for (options, object) in [
        (
            every_option(),
            r#"{"caller_env":{"K":"V"},"reason":"release","follow":true,"rejoin_ms":250,"parent_job":"s-1"}"#,
        ),
        (
            RequestOptions {
                follow: true,
                ..RequestOptions::default()
            },
            r#"{"follow":true}"#,
        ),
    ] {
        let line =
            format!("{{\"type\":\"with_options\",\"options\":{object},\"request\":{RUN_LINE}}}\n");
        let bytes = written(&run_request(), &options);
        assert_eq!(String::from_utf8(bytes.clone()).unwrap(), line);
        let frame = read_frame(&mut bytes.as_slice()).unwrap().unwrap();
        assert_eq!(frame.message, Message::Request(run_request()));
        assert_eq!(frame.options, options);
    }
    assert_eq!(
        every_option().set_names(),
        ["caller_env", "follow", "parent_job", "reason", "rejoin_ms"]
    );
    assert_eq!(RequestOptions::default().set_names(), Vec::<String>::new());
}

#[test]
fn frames_with_an_unknown_option_or_a_bad_shape_are_refused() {
    let status = r#"{"type":"status"}"#;
    let framed = |options: &str, request: &str| {
        format!(r#"{{"type":"with_options","options":{options},"request":{request}}}"#)
    };
    for (line, names) in [
        (framed(r#"{"max_cores":2}"#, status), "`max_cores`"),
        (framed("[]", status), "object"),
        (framed("{}", r#"["status"]"#), "object"),
        (
            framed("{}", r#"{"type":"status","follow":true}"#),
            "`follow`",
        ),
        (
            framed(
                "{}",
                r#"{"type":"attach_submission","submission_token":""}"#,
            ),
            "invalid submission token",
        ),
        (
            format!(r#"{{"type":"with_options","request":{status}}}"#),
            "`options`",
        ),
        (
            r#"{"type":"with_options","options":{}}"#.into(),
            "`request`",
        ),
        (
            format!(r#"{{"type":"with_options","options":{{}},"request":{status},"x":1}}"#),
            "`x`",
        ),
        (format!(r#"["with_options",{{}},{status}]"#), ""),
    ] {
        let error = read_frame(&mut format!("{line}\n").as_bytes()).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData, "{line}");
        assert!(error.to_string().contains(names), "{line}: {error}");
    }
    let unended = framed("{}", status);
    let error = read_frame(&mut unended.as_bytes()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
}

#[test]
fn a_frame_with_options_has_the_same_line_limit() {
    const LIMIT: usize = 1_048_576;
    let framed = |reason: &str| {
        format!(
            "{{\"type\":\"with_options\",\"options\":{{\"reason\":\"{reason}\"}},\
             \"request\":{{\"type\":\"status\"}}}}\n"
        )
    };
    for delta in [0, 1] {
        let reason = "x".repeat(LIMIT + delta - framed("").len());
        let line = framed(&reason);
        let decoded = read_frame(&mut line.as_bytes());
        let options = RequestOptions {
            reason: Some(reason),
            ..RequestOptions::default()
        };
        let mut bytes = Vec::new();
        let encoded = write_request(&mut bytes, &Request::Status {}, &options);
        if delta == 0 {
            assert_eq!(decoded.unwrap().unwrap().options, options);
            encoded.unwrap();
            assert_eq!(bytes, line.as_bytes());
        } else {
            assert_eq!(decoded.unwrap_err().kind(), ErrorKind::InvalidData);
            assert_eq!(encoded.unwrap_err().kind(), ErrorKind::InvalidData);
            assert_eq!(bytes, [] as [u8; 0]);
        }
    }
}

#[test]
fn only_options_that_change_what_runs_change_the_fingerprint() {
    let request = run_request();
    let hashed = |input: &str| Some(blake3::hash(input.as_bytes()).to_hex().to_string());
    let without_env = RequestOptions {
        caller_env: BTreeMap::new(),
        ..every_option()
    };
    assert_eq!(request.submission_fingerprint(), hashed(RUN_LINE));
    assert_eq!(
        request.fingerprint_with(&RequestOptions::default()),
        hashed(RUN_LINE)
    );
    assert_eq!(request.fingerprint_with(&without_env), hashed(RUN_LINE));
    assert_eq!(
        request.fingerprint_with(&every_option()),
        hashed(&format!(r#"{RUN_LINE}{{"caller_env":{{"K":"V"}}}}"#))
    );
    assert_eq!(Request::Status {}.fingerprint_with(&every_option()), None);

    let limited = |cpu, memory| RequestOptions {
        limits: Some(AskedLimits { cpu, memory }),
        ..without_env.clone()
    };
    assert_eq!(
        request.fingerprint_with(&limited(None, None)),
        hashed(RUN_LINE),
        "limits that state nothing"
    );
    assert_eq!(
        request.fingerprint_with(&limited(
            Some(Amount::Exact(2.5)),
            Some(Amount::Exact(1024.0))
        )),
        hashed(&format!(
            r#"{RUN_LINE}{{"limits":{{"cpu":2.5,"memory":1024.0}}}}"#
        ))
    );
}

#[test]
fn a_submission_carries_its_limits_beside_the_request() {
    let line = |request: &str| {
        format!(
            r#"{{"type":"with_options","options":{{"limits":{{"cpu":2.5,"memory":"2GiB"}}}},"request":{request}}}"#
        ) + "\n"
    };
    let gate = concat!(
        r#"{"type":"submit_gate","submission_token":"t-1","repo":"/repo","gate":"default","#,
        r#""steps":[],"base":null,"env":{},"fallback_argv":null,"fail_fast":false,"#,
        r#""deadline_ms":null,"guard":"off","label":null,"client":null}"#
    );
    for request in [RUN_LINE, gate] {
        let frame = read_frame(&mut line(request).as_bytes()).unwrap().unwrap();
        assert_eq!(
            frame.options,
            RequestOptions {
                limits: Some(AskedLimits {
                    cpu: Some(Amount::Exact(2.5)),
                    memory: Some(Amount::Exact(2_147_483_648.0)),
                }),
                ..RequestOptions::default()
            },
            "{request}"
        );
        assert_eq!(
            frame.message,
            serde_json::from_str::<Message>(request).unwrap()
        );
    }
}

#[test]
fn results_say_what_was_used_and_older_ones_say_nothing() {
    type Read = fn(Value) -> (Option<UseSummary>, Value);
    let used = json!({"cpu_seconds":12.5,"cpu_peak":3.75,"cpu_limit":4.0,
        "memory_peak":123_456_789,"waited_ms":250});
    let expected = UseSummary {
        cpu_seconds: 12.5,
        cpu_peak: 3.75,
        cpu_limit: Some(4.0),
        memory_peak: 123_456_789,
        waited_ms: 250,
    };
    let run = json!({"type":"run_result","proto":1,"id":"r-1","outcome":"passed","exit_code":0,
        "waited_ms":250,"wall_ms":1234,"peak_bytes":123_456_789});
    let shard = json!({"shard":1,"of":1,"serial":false,"units":[],"threads":1,"attempts":1,
        "outcome":"passed","exit_code":0,"duration_ms":5,"log":"","peak_bytes":123_456_789,
        "waits":[]});
    let finish = json!({"outcome":"passed","cause":"passed","exit_code":0,"signal":null,
        "log":null,"run_dir":"/runs/r-1","started_at":null,"ended_at":null});
    let as_run: Read = |row| {
        let result: RunResult = serde_json::from_value(row).unwrap();
        (result.used, serde_json::to_value(result).unwrap())
    };
    let as_shard: Read = |row| {
        let result: ShardResult = serde_json::from_value(row).unwrap();
        (result.used, serde_json::to_value(result).unwrap())
    };
    let as_finish: Read = |row| {
        let finish: Finish = serde_json::from_value(row).unwrap();
        (finish.used, serde_json::to_value(finish).unwrap())
    };
    for (mut row, parse) in [(run, as_run), (shard, as_shard), (finish, as_finish)] {
        let read = |row: &Value| {
            let (used, written) = parse(row.clone());
            assert_eq!(&written, row);
            used
        };
        assert_eq!(read(&row), None, "{row}");
        row["used"] = used.clone();
        assert_eq!(read(&row), Some(expected), "{row}");
        row["used"].as_object_mut().unwrap().remove("cpu_limit");
        let unlimited = UseSummary {
            cpu_limit: None,
            ..expected
        };
        assert_eq!(read(&row), Some(unlimited), "{row}");
    }
}

#[test]
fn hello_carries_the_daemons_facts_only_when_it_has_some() {
    let plain = serde_json::to_value(server_hello(1, "0.1.0", 7)).unwrap();
    assert_eq!(
        serde_json::to_value(server_hello_with(1, "0.1.0", 7, ServerFacts::default())).unwrap(),
        plain
    );
    let Message::Response(Response::Hello { server, .. }) = round_trip(&plain) else {
        panic!("expected hello");
    };
    assert_eq!(server, ServerFacts::default());

    let every = ServerFacts {
        commit: Some("abc".into()),
        state_dir: Some("/state".into()),
        options: vec!["follow".into()],
        status_pages: true,
        maintenance: true,
        why_pages: true,
        why_tokens: true,
    };
    let commit_only = ServerFacts {
        commit: Some("abc".into()),
        ..ServerFacts::default()
    };
    for (facts, object) in [
        (
            every,
            json!({"commit":"abc","state_dir":"/state","options":["follow"],
                "status_pages":true,"maintenance":true,"why_pages":true,"why_tokens":true}),
        ),
        (commit_only, json!({"commit":"abc"})),
    ] {
        let mut expected = plain.clone();
        expected["server"] = object;
        let sent = server_hello_with(1, "0.1.0", 7, facts.clone());
        assert_eq!(serde_json::to_value(&sent).unwrap(), expected);
        expected["server"]["newer"] = json!(1);
        assert_eq!(decode(&expected).unwrap(), sent);
    }
    assert!(matches!(
        server_hello_with(2, "0.1.0", 7, ServerFacts::default()),
        Message::Response(Response::Error { code, .. }) if code == "version_skew"
    ));
}

#[test]
fn a_status_page_takes_a_limit_of_1_to_200_and_a_known_section() {
    let page = |fields: Value| {
        let mut document = json!({"type":"status_page"});
        document
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        decode(&document)
    };
    for limit in [1, 200] {
        assert!(matches!(
            page(json!({"limit":limit})),
            Ok(Message::Request(Request::StatusPage { section: None, after: None, limit: sent }))
                if sent == limit
        ));
    }
    for section in ["running", "queued", "gates", "serial"] {
        round_trip(&json!({"type":"status_page","section":section,"limit":20}));
    }
    for refused in [
        json!({"limit":0}),
        json!({"limit":201}),
        json!({"limit":20,"section":"holds"}),
        json!({}),
    ] {
        assert!(page(refused.clone()).is_err(), "{refused}");
    }
}

#[test]
fn a_reason_is_1_to_200_characters_without_control_characters() {
    let length = Err("a reason is 1 to 200 characters");
    let control = Err("a reason cannot hold control characters");
    for (reason, expected) in [
        ("x".to_owned(), Ok(())),
        ("é".repeat(200), Ok(())),
        (String::new(), length),
        ("é".repeat(201), length),
        ("two\nlines".into(), control),
        ("tab\there".into(), control),
        ("escape\u{1b}[31m".into(), control),
    ] {
        assert_eq!(check_reason(&reason), expected, "{reason:?}");
    }
}

fn decode(document: &Value) -> std::io::Result<Message> {
    read_line(&mut format!("{document}\n").as_bytes())?
        .ok_or_else(|| std::io::Error::from(ErrorKind::UnexpectedEof))
}

fn round_trip(document: &Value) -> Message {
    let message = decode(document).unwrap();
    let mut bytes = Vec::new();
    write_line(&mut bytes, &message).unwrap();
    assert_eq!(bytes.last(), Some(&b'\n'));
    assert_eq!(bytes.split_inclusive(|&byte| byte == b'\n').count(), 1);
    assert_eq!(&serde_json::from_slice::<Value>(&bytes).unwrap(), document);
    assert_eq!(
        read_line(&mut bytes.as_slice()).unwrap(),
        Some(message.clone())
    );
    message
}

#[test]
fn status_facts_carry_the_full_counts_and_who_holds() {
    let sent = json!({"notes":[],"totals":{"running":21,"queued":0,"gates":1,"serial":2},
        "held":[{"purpose":null,"by":"held by aspc (pid 4121) 1 min ago"},
            {"purpose":"bench","by":"held by dashboard (pid 7) 2 min ago: x"}]});
    let facts: airspace_proto::StatusFacts = serde_json::from_value(sent.clone()).unwrap();
    assert_eq!(
        facts.totals,
        Some(airspace_proto::StatusTotals {
            running: 21,
            queued: 0,
            gates: 1,
            serial: 2
        })
    );
    assert_eq!(facts.held.len(), 2);
    let mut again = serde_json::to_value(facts).unwrap();
    again["notes"] = json!([]);
    assert_eq!(again, sent);
}

#[test]
fn status_facts_say_whether_queued_work_survives_a_restart() {
    for sent in [
        json!({"queued_survives_restart":{"ok":true}}),
        json!({"queued_survives_restart":{"ok":false,"reason":"no store"}}),
    ] {
        let facts: airspace_proto::StatusFacts = serde_json::from_value(sent.clone()).unwrap();
        let survives = facts.queued_survives_restart.clone().unwrap();
        assert_eq!(survives.ok, sent["queued_survives_restart"]["ok"] == true);
        assert_eq!(
            survives.reason.as_deref(),
            sent["queued_survives_restart"]["reason"].as_str()
        );
        assert_eq!(serde_json::to_value(facts).unwrap(), sent);
    }
    let older: airspace_proto::StatusFacts = serde_json::from_value(json!({})).unwrap();
    assert_eq!(older.queued_survives_restart, None);
}

#[test]
fn replies_about_output_do_not_end_a_follow() {
    let (id, job) = ("r-1".to_owned(), "j-1".to_owned());
    let output = Response::Output {
        id: id.clone(),
        job: job.clone(),
        input: true,
    };
    assert!(!output.ends_follow());
    assert!(!Response::OutputLost { id, job }.ends_follow());
}

#[test]
fn why_page_takes_a_limit_of_1_to_200() {
    for (limit, taken) in [(0, false), (1, true), (200, true), (201, false)] {
        let line = format!("{{\"type\":\"why_page\",\"id\":\"r-1\",\"limit\":{limit}}}");
        let decoded = decode(&serde_json::from_str(&line).unwrap());
        assert_eq!(decoded.is_ok(), taken, "{limit}: {decoded:?}");
    }
}
