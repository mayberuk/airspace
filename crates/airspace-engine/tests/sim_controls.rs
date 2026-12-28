mod sim_support;

use std::fs;
use std::path::PathBuf;

use airspace_engine::{CallerInfo, CallerKind, Engine};
use airspace_model::RequestId;
use airspace_proto::{
    GateState, Guard, LogChunk, Message, Outcome, ProfileSource, Request, Response, ShardState,
};
use sim_support::{GIB, Sim, control, outcome};

const SINGLE: &str = "version = 1\n[steps.unit]\nrun = 'test {units}'\nunits = ['*.case']\nshards = 2\n[gates]\ndefault = ['unit']\n";

#[test]
fn profile_duration_expires_exactly_and_replays() {
    let sim = Sim::new(
        "[profiles.work]\nmax_threads = 3\n",
        Some(airspace_host::CgroupSupport {
            controllers: airspace_host::Controllers {
                cpu: true,
                memory: true,
                pids: true,
            },
            can_create_child: true,
        }),
    );
    let groups = sim.groups.as_ref().unwrap();
    let mut engine = sim.open();
    control(
        &mut engine,
        Request::ProfileUse {
            name: "work".into(),
            for_ms: Some(3_600_000),
            until: None,
        },
    );
    let status = engine.status();
    assert_eq!(
        (
            status.mode.as_str(),
            status.profile.source,
            status.profile.until.as_deref()
        ),
        ("work", ProfileSource::Set, Some("2026-12-11T01:00:00Z"))
    );
    assert_eq!(groups.jobs_limits(), [None, Some(3.0)]);
    drop(engine);
    let mut engine = sim.open();
    assert_eq!(engine.status().mode, "work");
    assert_eq!(groups.jobs_limits(), [None, Some(3.0), Some(3.0)]);
    sim.tick(&mut engine, 3_599_999);
    assert_eq!(engine.status().mode, "work");
    sim.tick(&mut engine, 1);
    let status = engine.status();
    assert_eq!(
        (
            status.mode.as_str(),
            status.profile.source,
            status.profile.until
        ),
        ("desk", ProfileSource::Default, None)
    );
    assert_eq!(groups.jobs_limits().last(), Some(&None));
    let records = sim.rows("ledger.jsonl");
    let profiles = records
        .iter()
        .filter(|r| r["rec"]["type"] == "profile_set")
        .map(|r| &r["rec"])
        .collect::<Vec<_>>();
    assert_eq!(profiles.len(), 2);
    assert_eq!(
        profiles[1],
        &serde_json::json!({"type":"profile_set","ts":"2026-12-11T01:00:00Z","name":"desk","source":"default","until":null})
    );
    drop(engine);
    let engine = sim.open();
    assert_eq!(engine.status().mode, "desk");
}

#[test]
fn profile_unknown_and_invalid_config_leave_controls_and_file_intact() {
    let config = "# host settings\n[cpu]\nheadroom_threads = 1 # keep this\n";
    let sim = Sim::new(config, None);
    let mut engine = sim.open();
    for (request, code) in [
        (
            Request::ProfileUse {
                name: String::new(),
                for_ms: None,
                until: None,
            },
            "unknown_profile",
        ),
        (
            Request::ProfileUse {
                name: "missing".into(),
                for_ms: None,
                until: None,
            },
            "unknown_profile",
        ),
        (
            Request::ProfileUse {
                name: "desk".into(),
                for_ms: Some(1),
                until: Some("bad".into()),
            },
            "bad_request",
        ),
        (
            Request::ProfileUse {
                name: "desk".into(),
                for_ms: None,
                until: Some("bad".into()),
            },
            "bad_request",
        ),
        (
            Request::ConfigSet {
                key: "cpu.headroom_threads".into(),
                value: "-1".into(),
            },
            "decl_invalid",
        ),
        (
            Request::ConfigSet {
                key: String::new(),
                value: "1".into(),
            },
            "decl_invalid",
        ),
        (
            Request::ConfigSet {
                key: "dashboard.hosts".into(),
                value: "[\"https://dash.example\"]".into(),
            },
            "decl_invalid",
        ),
    ] {
        assert_eq!(
            engine
                .control(
                    airspace_proto::Message::Request(request),
                    airspace_engine::CallerKind::Local
                )
                .unwrap_err()
                .code(),
            code
        );
        assert_eq!(engine.status().mode, "desk");
        assert_eq!(fs::read_to_string(&sim.config).unwrap(), config);
    }
}

#[test]
fn atomic_config_update_keeps_comments_and_applies_on_next_tick() {
    use std::io::Read as _;
    let sim = Sim::new(
        "# host settings\n[cpu]\nheadroom_threads = 6 # keep this\n",
        None,
    );
    sim.host.set_snapshot(Sim::snapshot(1, 16 * GIB));
    let mut old = fs::File::open(&sim.config).unwrap();
    let mut engine = sim.open();
    let (id, _) = sim.submit_run(&mut engine, 2, 2);
    sim.tick(&mut engine, 1);
    assert_eq!(engine.queue()[0].reason, "cpu");
    let reply = control(
        &mut engine,
        Request::ConfigSet {
            key: "cpu.headroom_threads".into(),
            value: "5".into(),
        },
    );
    assert!(matches!(reply, Response::Applied { op, .. } if op == "config_set"));
    assert_eq!(
        fs::read_to_string(&sim.config).unwrap(),
        "# host settings\n[cpu]\nheadroom_threads = 5 # keep this\n"
    );
    let mut old_text = String::new();
    old.read_to_string(&mut old_text).unwrap();
    assert_eq!(
        old_text,
        "# host settings\n[cpu]\nheadroom_threads = 6 # keep this\n"
    );
    sim.tick(&mut engine, 1);
    assert_eq!(engine.status().running[0].id, id.as_str());
    assert!(sim.rows("ledger.jsonl").iter().any(|row| row["rec"] == serde_json::json!({"type":"control","ts":"2026-12-11T00:00:00.001Z","op":"config_set","caller":"local","target":"cpu.headroom_threads","result":"applied"})));
}

#[test]
fn holds_change_wait_reason_and_free_threads_then_release() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    control(
        &mut engine,
        Request::HoldStarts {
            for_ms: None,
            until: None,
        },
    );
    control(
        &mut engine,
        Request::HoldThreads {
            purpose: "editor".into(),
            threads: 6,
            for_ms: Some(50),
            until: None,
        },
    );
    let (id, _) = sim.submit_run(&mut engine, 2, 2);
    sim.tick(&mut engine, 1);
    assert_eq!(engine.queue()[0].reason, "hold");
    assert_eq!(engine.status().free_threads, 1);
    control(&mut engine, Request::ReleaseStarts {});
    sim.tick(&mut engine, 1);
    assert_eq!(engine.queue()[0].reason, "held");
    control(
        &mut engine,
        Request::ReleaseThreads {
            purpose: "editor".into(),
        },
    );
    sim.tick(&mut engine, 1);
    assert_eq!(engine.status().running[0].id, id.as_str());
    assert_eq!(
        engine.status().holds.threads,
        [] as [airspace_proto::ThreadsHold; 0]
    );
}

#[test]
fn limit_lowering_keeps_running_and_finished_controls_are_too_late() {
    let sim = Sim::new("", None);
    sim.declaration(SINGLE);
    for unit in ["one.case", "two.case"] {
        fs::write(sim.repo.join(unit), "").unwrap();
    }
    let mut engine = sim.open();
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let events = engine.attach(id.clone(), None).unwrap();
    control(
        &mut engine,
        Request::Limit {
            id: id.to_string(),
            threads: Some(1),
        },
    );
    sim.tick(&mut engine, 1);
    assert_eq!(engine.status().running.len(), 1);
    assert_eq!(engine.queue()[0].reason, "gate_limit");
    control(
        &mut engine,
        Request::Limit {
            id: id.to_string(),
            threads: Some(0),
        },
    );
    sim.tick(&mut engine, 1);
    assert_eq!(engine.status().running.len(), 1);
    assert_eq!(
        sim.spawner.signals(),
        [] as [(u32, airspace_host::Signal); 0]
    );
    sim.finish(1000, 0);
    control(
        &mut engine,
        Request::Limit {
            id: id.to_string(),
            threads: None,
        },
    );
    sim.tick(&mut engine, 1);
    sim.finish(1001, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
    let ledger = fs::read(sim.state.join("ledger.jsonl")).unwrap();
    let error = engine.cancel(id.clone()).unwrap_err();
    assert_eq!(error.code(), "too_late");
    assert!(error.to_string().contains("passed"));
    let error = engine
        .control(
            airspace_proto::Message::Request(Request::Limit {
                id: id.to_string(),
                threads: Some(9),
            }),
            airspace_engine::CallerKind::Local,
        )
        .unwrap_err();
    assert_eq!(error.code(), "too_late");
    assert!(error.to_string().contains("passed"));
    let after = fs::read(sim.state.join("ledger.jsonl")).unwrap();
    let added: serde_json::Value = serde_json::from_slice(&after[ledger.len()..]).unwrap();
    assert_eq!(after[..ledger.len()], ledger);
    assert_eq!(
        (&added["rec"]["op"], &added["rec"]["result"]),
        (&"limit".into(), &error.to_string().into())
    );
}

#[test]
fn running_argv_detail_timestamps_log_boundaries_and_history() {
    let sim = Sim::new("", None);
    sim.declaration(SINGLE);
    fs::write(sim.repo.join("one.case"), "").unwrap();
    let mut engine = sim.open();
    let (run, _) = sim.submit_run(&mut engine, 1, 1);
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    let detail = |engine: &mut airspace_engine::Engine| match control(
        engine,
        Request::GateDetail { id: id.to_string() },
    ) {
        Response::GateDetail(detail) => detail,
        other => panic!("expected detail, got {other:?}"),
    };
    sim.tick(&mut engine, 1);
    let status = engine.status();
    let entry = status
        .running
        .iter()
        .find(|entry| entry.id == run.as_str())
        .unwrap();
    assert_eq!(entry.argv, ["printf", "%s", "two words", ""]);
    assert_eq!(
        status
            .running
            .iter()
            .find(|entry| entry.id == id.as_str())
            .unwrap()
            .argv,
        [] as [String; 0]
    );
    let running = detail(&mut engine);
    assert_eq!(running.state, GateState::Running);
    let shard = &running.shards[0];
    assert_eq!(shard.state, ShardState::Running);
    assert_eq!(shard.queued_at.as_deref(), Some(sim_support::EPOCH));
    assert_eq!(
        shard.started_at.as_deref(),
        Some("2026-12-11T00:00:00.001Z")
    );
    assert_eq!(shard.finished_at, None);
    assert_eq!(shard.estimate_ms, Some(5_000));
    let path = shard.log.clone().unwrap();
    let read = |engine: &mut airspace_engine::Engine, offset, max_bytes| match control(
        engine,
        Request::Log {
            id: id.to_string(),
            step: "unit".into(),
            shard: 1,
            offset,
            max_bytes,
        },
    ) {
        Response::Log(value) => value,
        other => panic!("expected log, got {other:?}"),
    };
    fs::write(&path, b"abcde").unwrap();
    for (offset, max, data, eof) in [
        (1, 2, "bc", false),
        (5, 5, "", true),
        (9, 1, "", true),
        (2, 0, "", false),
    ] {
        let log = read(&mut engine, offset, max);
        assert_eq!(
            (log.offset, log.data.as_str(), log.eof, log.size_bytes),
            (offset, data, eof, 5)
        );
    }
    fs::write(path, "").unwrap();
    let log = read(&mut engine, 0, 524_288);
    assert_eq!((log.data.as_str(), log.eof, log.size_bytes), ("", true, 0));
    let pid = sim
        .spawner
        .spawns()
        .into_iter()
        .find(|spawn| spawn.env.contains_key("AIRSPACE_STEP"))
        .unwrap()
        .pid;
    sim.finish(pid, 0);
    sim.tick(&mut engine, 2);
    let finished = detail(&mut engine);
    assert_eq!(finished.outcome, Some(Outcome::Passed));
    assert_eq!(
        finished.shards[0].finished_at.as_deref(),
        Some("2026-12-11T00:00:00.001Z")
    );
    let Response::History(history) = control(&mut engine, Request::History { days: 7 }) else {
        panic!("history")
    };
    assert_eq!((history.days, history.gates.count), (7, 1));
}

#[test]
fn serial_prove_requires_all_runs_and_names_only_failed_seeds() {
    for codes in [[0, 0, 0], [0, 7, 0], [7, 0, 7]] {
        let sim = Sim::new("", None);
        sim.declaration(SINGLE);
        fs::write(sim.repo.join("one.case"), "").unwrap();
        let repo = sim.repo.display().to_string();
        let mut engine = sim.open();
        control(
            &mut engine,
            Request::SerialAdd {
                repo: repo.clone(),
                step: "unit".into(),
                unit: "one.case".into(),
                reason: "interference".into(),
                evidence: Some("original".into()),
                note: None,
            },
        );
        let id = engine
            .submit_prove(Request::SerialProve {
                submission_token: None,
                repo: repo.clone(),
                step: "unit".into(),
                unit: "one.case".into(),
                runs: 3,
                seed: Some(12),
                label: None,
                client: None,
            })
            .unwrap();
        let events = engine.attach(id, None).unwrap();
        for (index, code) in codes.into_iter().enumerate() {
            sim.tick(&mut engine, 1);
            let spawned = sim.spawner.spawns();
            assert_eq!(spawned.len(), index + 1);
            assert_eq!(
                spawned[index].env["AIRSPACE_SEED"],
                (12 + index).to_string()
            );
            sim.finish(spawned[index].pid, code);
        }
        sim.tick(&mut engine, 1);
        let failed = codes != [0, 0, 0];
        assert_eq!(
            outcome(&events),
            if failed {
                (Outcome::Failed, 1)
            } else {
                (Outcome::Passed, 0)
            }
        );
        let Response::Serial(serial) = control(&mut engine, Request::SerialList { repo }) else {
            panic!("serial")
        };
        match codes {
            [0, 0, 0] => assert_eq!(serial.entries, [] as [airspace_proto::SerialProposal; 0]),
            [0, 7, 0] => assert_eq!(
                serial.entries[0].evidence,
                "original | prove 2026-12-11: failed 1/3 (seeds 13)"
            ),
            _ => assert_eq!(
                serial.entries[0].evidence,
                "original | prove 2026-12-11: failed 2/3 (seeds 12, 14)"
            ),
        }
    }
}

#[test]
fn guard_report_proposal_survives_reopen_and_can_be_dismissed() {
    let sim = Sim::new("", None);
    sim.declaration(SINGLE);
    for unit in ["one.case", "two.case"] {
        fs::write(sim.repo.join(unit), "").unwrap();
    }
    let mut engine = sim.open();
    let id = engine.submit_gate(sim.gate(Guard::Report)).unwrap();
    let events = engine.attach(id.clone(), None).unwrap();
    sim.tick(&mut engine, 1);
    let jobs = sim.spawner.spawns();
    assert_eq!(
        jobs.iter()
            .map(|job| job.command.as_str())
            .collect::<Vec<_>>(),
        ["test 'one.case'", "test 'two.case'"]
    );
    sim.finish(jobs[0].pid, 1);
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.spawns().len(), 2);
    sim.finish(jobs[1].pid, 0);
    sim.tick(&mut engine, 1);
    let guard = sim.spawner.spawns().pop().unwrap();
    assert_eq!(guard.command, "test 'one.case'");
    sim.finish(guard.pid, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&events), (Outcome::Passed, 0));
    assert!(!sim.repo.join("airspace.serial.toml").exists());
    drop(engine);
    let mut engine = sim.open();
    let repo = sim.repo.display().to_string();
    let Response::Serial(serial) = control(&mut engine, Request::SerialList { repo: repo.clone() })
    else {
        panic!("serial")
    };
    assert_eq!(
        serial.proposals,
        [airspace_proto::PendingProposal {
            step: "unit".into(),
            unit: "one.case".into(),
            gate: id.to_string(),
            observed_at: "2026-12-11T00:00:00.004Z".into(),
            failed_in_parallel: true,
            passed_alone: true,
        }]
    );
    control(
        &mut engine,
        Request::SerialDismiss {
            repo: repo.clone(),
            step: "unit".into(),
            unit: "one.case".into(),
        },
    );
    let Response::Serial(serial) = control(&mut engine, Request::SerialList { repo }) else {
        panic!("serial")
    };
    assert_eq!(serial.proposals, [] as [airspace_proto::PendingProposal; 0]);
    assert_eq!(serial.entries, [] as [airspace_proto::SerialProposal; 0]);
}

#[test]
fn cancellation_preserves_an_exit_recorded_before_the_next_tick() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let mut request = sim.run(1, 1, false, true);
    let Request::SubmitRun {
        submission_token, ..
    } = &mut request
    else {
        unreachable!()
    };
    *submission_token = Some("already-exited".into());
    let fingerprint = request.submission_fingerprint().unwrap();
    let id = engine.submit_run(request, sim.stdio()).unwrap();
    let owner = engine.attach(id, None).unwrap();
    sim.tick(&mut engine, 1);
    sim.finish(sim.spawner.spawns()[0].pid, 0);

    let cancel = engine
        .cancel_and_wait(
            Request::CancelSubmission {
                submission_token: "already-exited".into(),
                fingerprint,
            },
            airspace_engine::CallerKind::Local,
        )
        .unwrap();
    sim.tick(&mut engine, 1);
    assert_eq!(outcome(&cancel), (Outcome::Passed, 0));
    assert_eq!(outcome(&owner), (Outcome::Passed, 0));
    assert_eq!(
        sim.spawner.signals(),
        [] as [(u32, airspace_host::Signal); 0]
    );
}

/// The records a control writes, copied from b2f00cc: a daemon of that build must still read them.
#[derive(Debug, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(dead_code)]
enum B2f00ccRecord {
    JobFinished {
        ts: jiff::Timestamp,
        #[serde(default)]
        reason: Option<String>,
        job: String,
        outcome: Outcome,
        exit_code: i32,
        duration_ms: u64,
        peak_bytes: u64,
    },
    RequestFinished {
        ts: jiff::Timestamp,
        result: serde_json::Value,
    },
    ProfileSet {
        ts: jiff::Timestamp,
        name: String,
        source: ProfileSource,
        until: Option<jiff::Timestamp>,
    },
    HoldSet {
        ts: jiff::Timestamp,
        purpose: String,
        threads: u32,
        until: Option<jiff::Timestamp>,
    },
    HoldReleased {
        ts: jiff::Timestamp,
        purpose: String,
    },
    LimitSet {
        ts: jiff::Timestamp,
        id: String,
        threads: Option<u32>,
    },
    ConfigSet {
        ts: jiff::Timestamp,
        key: String,
        value: String,
    },
    ProposalResolved {
        ts: jiff::Timestamp,
        repo: PathBuf,
        step: String,
        unit: String,
    },
    Control {
        ts: jiff::Timestamp,
        op: String,
        caller: String,
    },
}

fn caller(reason: &str) -> CallerInfo {
    CallerInfo {
        uid: Some(1000),
        pid: Some(4121),
        client: Some("aspc".into()),
        reason: Some(reason.into()),
    }
}

fn ask(
    engine: &mut Engine,
    request: Request,
    info: CallerInfo,
) -> Result<airspace_proto::Message, airspace_engine::EngineError> {
    engine.control_as(
        airspace_proto::Message::Request(request),
        CallerKind::Local,
        info,
    )
}

fn control_rows(sim: &Sim) -> Vec<serde_json::Value> {
    sim.rows("ledger.jsonl")
        .into_iter()
        .map(|mut row| row["rec"].take())
        .filter(|record| record["type"] == "control")
        .collect()
}

#[test]
fn a_control_row_records_the_caller_the_reason_and_the_result() {
    let sim = Sim::new(
        "[profiles.desk]\nmax_threads = 1\n[profiles.work]\nmax_threads = 1\n",
        None,
    );
    sim.declaration("version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n");
    let mut engine = sim.open();
    sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    let gate = engine
        .submit_gate(sim.gate(Guard::Off))
        .unwrap()
        .to_string();
    let (queued, _) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    let queued = queued.to_string();
    let before = sim.rows("ledger.jsonl").len();

    for (request, op, target) in [
        (
            Request::ProfileUse {
                name: "work".into(),
                for_ms: None,
                until: None,
            },
            "profile_use",
            "work",
        ),
        (
            Request::HoldThreads {
                purpose: "bench".into(),
                threads: 1,
                for_ms: Some(3_600_000),
                until: None,
            },
            "hold_threads",
            "bench",
        ),
        (
            Request::ReleaseThreads {
                purpose: "bench".into(),
            },
            "release_threads",
            "bench",
        ),
        (
            Request::HoldStarts {
                for_ms: None,
                until: None,
            },
            "hold_starts",
            "starts",
        ),
        (Request::ReleaseStarts {}, "release_starts", "starts"),
        (
            Request::Limit {
                id: gate.clone(),
                threads: Some(1),
            },
            "limit",
            gate.as_str(),
        ),
        (
            Request::ConfigSet {
                key: "cpu.headroom_threads".into(),
                value: "1".into(),
            },
            "config_set",
            "cpu.headroom_threads",
        ),
        (
            Request::Cancel { id: queued.clone() },
            "cancel",
            queued.as_str(),
        ),
    ] {
        ask(&mut engine, request, caller("testing")).unwrap();
        let mut row = control_rows(&sim).pop().unwrap();
        row.as_object_mut().unwrap().remove("ts");
        assert_eq!(
            row,
            serde_json::json!({"type":"control","op":op,"caller":"local","target":target,
                "uid":1000,"pid":4121,"client":"aspc","reason":"testing","result":"applied"})
        );
    }
    for row in sim.rows("ledger.jsonl").split_off(before) {
        serde_json::from_value::<B2f00ccRecord>(row["rec"].clone())
            .unwrap_or_else(|error| panic!("{error}: {row}"));
    }
}

#[test]
fn a_refused_control_is_recorded_with_its_error_and_applies_nothing() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let unknown = Request::Limit {
        id: "r-9999".into(),
        threads: Some(1),
    };
    let error = ask(&mut engine, unknown, caller("testing")).unwrap_err();
    let row = control_rows(&sim).pop().unwrap();
    assert_eq!(
        (&row["op"], &row["target"], &row["reason"], &row["result"]),
        (
            &"limit".into(),
            &"r-9999".into(),
            &"testing".into(),
            &error.to_string().into()
        )
    );
    assert_ne!(error.to_string(), "applied");

    for (reason, refusal) in [
        (String::new(), "a reason is 1 to 200 characters"),
        ("é".repeat(201), "a reason is 1 to 200 characters"),
        (
            "two\nlines".into(),
            "a reason cannot hold control characters",
        ),
    ] {
        let hold = Request::HoldStarts {
            for_ms: None,
            until: None,
        };
        let error = ask(&mut engine, hold, caller(&reason)).unwrap_err();
        assert_eq!(error.code(), "bad_request");
        assert!(error.to_string().contains(refusal), "{error}");
        assert_eq!(engine.status().holds.starts, None);
        let row = control_rows(&sim).pop().unwrap();
        assert_eq!(
            (&row["op"], &row["result"], row.get("reason")),
            (&"hold_starts".into(), &error.to_string().into(), None)
        );
    }
    let longest = Request::ReleaseStarts {};
    ask(&mut engine, longest, caller(&"é".repeat(200))).unwrap();
}

#[test]
fn status_queue_and_why_say_who_holds_a_waiting_job() {
    const BY: &str = "held by aspc (pid 4121) 12 min ago: testing";
    for (request, purpose) in [
        (
            Request::HoldStarts {
                for_ms: None,
                until: None,
            },
            None,
        ),
        (
            Request::HoldThreads {
                purpose: "bench".into(),
                threads: 8,
                for_ms: Some(3_600_000),
                until: None,
            },
            Some("bench".to_owned()),
        ),
    ] {
        let sim = Sim::new("", None);
        let mut engine = sim.open();
        ask(&mut engine, request, caller("testing")).unwrap();
        let (id, _events) = sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, 12 * 60 * 1000);

        let assert_held = |engine: &mut Engine, id: &RequestId| {
            let queued = engine.status().queued;
            assert!(queued[0].detail.ends_with(BY), "{}", queued[0].detail);
            assert_eq!(engine.queue()[0].detail, queued[0].detail);
            let waits = engine.why(RequestId(id.to_string())).unwrap();
            let last = &waits.last().unwrap().detail;
            assert!(last.ends_with(BY), "{last}");
            assert_eq!(
                engine.status().facts.held,
                [airspace_proto::HeldBy {
                    purpose: purpose.clone(),
                    by: BY.into()
                }]
            );
        };
        assert_held(&mut engine, &id);
        drop(engine);
        let mut engine = sim.open();
        let (id, _events) = sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, 0);
        assert_held(&mut engine, &id);

        // Rows from before these fields name nobody.
        drop(engine);
        let path = sim.state.join("ledger.jsonl");
        let old = sim
            .rows("ledger.jsonl")
            .into_iter()
            .map(|mut row| {
                if row["rec"]["type"] == "control" {
                    let record = row["rec"].as_object_mut().unwrap();
                    record.retain(|key, _| ["type", "ts", "op", "caller"].contains(&key.as_str()));
                }
                row.to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(path, old + "\n").unwrap();
        let mut engine = sim.open();
        let (_, _events) = sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, 0);
        assert_eq!(engine.status().facts.held, []);
        assert_eq!(engine.queue().len(), 1);
        assert!(
            engine
                .queue()
                .iter()
                .all(|entry| !entry.detail.contains("held by"))
        );
    }
}

#[test]
fn a_refused_cancel_by_submission_is_recorded() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let mut request = sim.run(1, 1, false, true);
    let Request::SubmitRun {
        submission_token, ..
    } = &mut request
    else {
        unreachable!()
    };
    *submission_token = Some("done".into());
    let fingerprint = request.submission_fingerprint().unwrap();
    let id = engine.submit_run(request, sim.stdio()).unwrap();
    sim.tick(&mut engine, 1);
    sim.finish(sim.spawner.spawns()[0].pid, 0);
    sim.tick(&mut engine, 1);

    for (reason, result) in [("two\nlines", "control characters"), ("testing", "passed")] {
        let cancel = Request::CancelSubmission {
            submission_token: "done".into(),
            fingerprint: fingerprint.clone(),
        };
        let reply = engine.cancel_and_wait_as(cancel, CallerKind::Local, caller(reason));
        assert_eq!(reply.is_err(), reason != "testing");
        let row = control_rows(&sim).pop().unwrap();
        assert_eq!(row["op"], "cancel");
        assert!(row["result"].as_str().unwrap().contains(result), "{row}");
        if reason == "testing" {
            assert_eq!(row["target"], id.to_string());
        }
    }
}

fn log_reply(
    engine: &mut Engine,
    (id, step, shard): (&RequestId, &str, u32),
    offset: u64,
    caller: CallerKind,
) -> Result<LogChunk, (&'static str, String)> {
    let request = Request::Log {
        id: id.to_string(),
        step: step.into(),
        shard,
        offset,
        max_bytes: 4,
    };
    match engine.control(Message::Request(request), caller) {
        Ok(Message::Response(Response::Log(chunk))) => Ok(chunk),
        Ok(other) => panic!("expected a log, got {other:?}"),
        Err(error) => Err((error.code(), error.to_string())),
    }
}

fn read_part(chunk: &LogChunk) -> (u64, &str, bool, u64) {
    (
        chunk.offset,
        chunk.data.as_str(),
        chunk.eof,
        chunk.size_bytes,
    )
}

#[test]
fn a_runs_log_is_empty_before_its_start_then_read_by_bytes_until_its_file_is_removed() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let (id, _events) = sim.submit_run(&mut engine, 1, 1);
    let whole = (&id, "", 0);
    let waiting = log_reply(&mut engine, whole, 7, CallerKind::Local).unwrap();
    assert_eq!(read_part(&waiting), (7, "", true, 0));
    assert_eq!(waiting.path, "");

    sim.tick(&mut engine, 1);
    let job = engine.status().running[0].job.clone();
    let path = sim.state.join(format!("runs/{id}/{job}.log"));
    fs::write(&path, b"a\xffbcde").unwrap();
    for (offset, part) in [
        (0, (0, "a\u{fffd}bc", false, 6)),
        (4, (4, "de", true, 6)),
        (9, (9, "", true, 6)),
    ] {
        let chunk = log_reply(&mut engine, whole, offset, CallerKind::Local).unwrap();
        assert_eq!(read_part(&chunk), part);
        assert_eq!(chunk.path, path.display().to_string());
    }
    let refused = |engine: &mut Engine, log, caller| log_reply(engine, log, 0, caller).unwrap_err();
    assert_eq!(
        refused(&mut engine, (&id, "unit", 1), CallerKind::Local).0,
        "unknown_shard"
    );
    assert_eq!(
        refused(&mut engine, whole, CallerKind::Remote).0,
        "unknown_id"
    );

    fs::remove_file(&path).unwrap();
    assert_eq!(
        refused(&mut engine, whole, CallerKind::Local),
        (
            "log_gone",
            format!("the log of {id} is gone; its file was removed")
        )
    );
}

#[test]
fn a_gate_tells_a_shard_without_a_log_from_one_it_does_not_have() {
    let sim = Sim::new("", None);
    sim.declaration(SINGLE);
    for name in ["one.case", "two.case"] {
        fs::write(sim.repo.join(name), "").unwrap();
    }
    let mut engine = sim.open();
    let hold = Request::HoldStarts {
        for_ms: Some(60_000),
        until: None,
    };
    control(&mut engine, hold);
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    let missing = RequestId("g-none".into());
    let has_no_log = |engine: &mut Engine| {
        let chunk = log_reply(engine, (&id, "unit", 2), 3, CallerKind::Local).unwrap();
        assert_eq!(read_part(&chunk), (3, "", true, 0));
    };

    has_no_log(&mut engine);
    for (log, code, message) in [
        (
            (&id, "unit", 0),
            "unknown_shard",
            format!("step unit of gate {id} has no shard 0; its shards are 1 to 2"),
        ),
        (
            (&id, "lint", 1),
            "unknown_shard",
            format!("gate {id} has no step lint"),
        ),
        (
            (&id, "", 0),
            "bad_request",
            format!("{id} is a gate; name the step to read"),
        ),
        (
            (&missing, "unit", 1),
            "unknown_id",
            "unknown request or shard g-none".into(),
        ),
    ] {
        assert_eq!(
            log_reply(&mut engine, log, 0, CallerKind::Local),
            Err((code, message))
        );
    }
    engine.cancel(&id).unwrap();
    sim.tick(&mut engine, 1);
    has_no_log(&mut engine);
}

#[test]
fn a_log_replaced_by_a_link_a_pipe_or_a_folder_reads_as_removed() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let (id, _events) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    let job = engine.status().running[0].job.clone();
    let path = sim.state.join(format!("runs/{id}/{job}.log"));
    let other = sim.dir.path().join("other");
    fs::write(&other, "private").unwrap();
    // Holds the pipe open for writing, so that a blocking open or read cannot hang this test.
    let pipe = sim.dir.path().join("pipe");
    let mode = rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR;
    rustix::fs::mkfifoat(rustix::fs::CWD, &pipe, mode).unwrap();
    let _writer = fs::File::options()
        .read(true)
        .write(true)
        .open(&pipe)
        .unwrap();

    let replace: [&dyn Fn(); 3] = [
        &|| std::os::unix::fs::symlink(&other, &path).unwrap(),
        &|| fs::rename(&pipe, &path).unwrap(),
        &|| fs::create_dir(&path).unwrap(),
    ];
    for put in replace {
        fs::remove_file(&path).unwrap();
        put();
        let refused = log_reply(&mut engine, (&id, "", 0), 0, CallerKind::Local).unwrap_err();
        assert_eq!(refused.0, "log_gone");
    }
}

#[test]
fn a_handle_names_the_request_submitted_with_it_and_not_a_run_with_that_id() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let mut submit = |given: Option<&str>, token: Option<&str>| {
        let mut request = sim.run(1, 1, false, true);
        let Request::SubmitRun {
            id,
            submission_token,
            ..
        } = &mut request
        else {
            unreachable!()
        };
        *id = given.map(Into::into);
        *submission_token = token.map(Into::into);
        engine.submit_run(request, sim.stdio()).unwrap()
    };
    let submitted = submit(None, Some("mcp-same"));
    submit(Some("mcp-same"), None);
    submit(Some("mcp-alone"), None);
    submit(Some("r-given"), None);
    submit(None, Some("r-given"));

    for (asked, answered) in [
        ("mcp-same", submitted.as_str()),
        ("mcp-alone", "mcp-alone"),
        ("r-given", "r-given"),
    ] {
        let page = Request::WhyPage {
            id: asked.into(),
            after: None,
            limit: 1,
        };
        let Response::WhyPage { id, .. } = control(&mut engine, page) else {
            panic!("expected a page")
        };
        assert_eq!(id, answered, "{asked}");
    }
}
