use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use airspace_proto::{
    DailyWait, GateResult, HeldWindow, HistoryGates, HistoryMemory, HourlyUse, MemoryMode,
    MemoryStop, Outcome, RunResult, ShardResult, SlowUnit, StepResult,
};
use airspace_store::{Ledger, LedgerRecord, RequestResult, StoreError, summarise};
use jiff::Timestamp;
use tempfile::tempdir;

#[test]
fn the_report_groups_refusals_and_suggests_values_from_the_most_recent_runs() {
    use serde_json::json;
    use std::fmt::Write as _;

    let state = tempdir().unwrap();
    let dir = state.path();
    let at = "2026-12-10T01:00:00Z";
    let last = "2026-12-10T01:01:00Z";
    let refusal = |time, target, client, result| {
        json!({"v":1,"rec":{
            "type":"control","ts":time,"op":"limit","caller":"local","target":target,
            "client":client,"result":result
        }})
    };
    let refused = refusal(at, "g-1", "aspc", "limit is in force");
    let mut records = vec![refused; 5818];
    records.extend([
        refusal(last, "g-1", "aspc", "limit is in force"),
        refusal(at, "g-1", "mcp", "limit is in force"),
        refusal(at, "g-2", "aspc", "limit is in force"),
        refusal(at, "g-1", "aspc", "different error"),
        refusal(at, "g-1", "aspc", "applied"),
        refusal("2026-12-08T01:00:00Z", "g-1", "aspc", "limit is in force"),
    ]);
    for index in 0_u64..=100 {
        let mut sample = shard(vec![], 1000);
        sample.peak_bytes = if index == 0 { 100_000 } else { index };
        let record = gate(&format!("g-sample-{index}"), at, 1000, vec![sample]);
        records.push(json!({"v":1,"rec":record}));
    }
    let record = gate("g-small", at, 1000, vec![shard(vec![], 1000)]);
    let mut short = serde_json::to_value(record).unwrap();
    short["result"]["steps"][0]["step"] = json!("short");
    records.push(json!({"v":1,"rec":short}));
    let mut ledger = String::new();
    for row in &records {
        writeln!(ledger, "{row}").unwrap();
    }
    fs::write(dir.join("ledger.jsonl"), ledger).unwrap();
    fs::write(
        dir.join("utilisation.jsonl"),
        concat!(
            "{\"ts\":\"2026-12-10T01:02:00Z\",\"threads\":8,\"busy_avg\":3,",
            "\"idle_waiting_ms\":100,\"idle_waiting_thread_ms\":200,",
            "\"missed_starts\":{\"cpu\":100,\"memory\":600}}\n",
            "{\"ts\":\"2026-12-10T01:03:00Z\",\"threads\":8,\"busy_avg\":3,",
            "\"idle_waiting_ms\":700,\"idle_waiting_thread_ms\":1400}\n",
            "{\"ts\":\"2026-12-10T02:02:00Z\",\"threads\":8,\"busy_avg\":3}\n",
            "{\"ts\":\"2026-12-10T02:03:00Z\",\"threads\":8,\"busy_avg\":3,",
            "\"idle_waiting_ms\":900,\"idle_waiting_thread_ms\":1800,",
            "\"missed_starts\":{\"cpu\":900},",
            "\"corrected\":{\"idle_waiting_ms\":300,\"idle_waiting_thread_ms\":500,",
            "\"missed_starts\":{\"cpu\":300,\"memory\":40}}}\n",
            "{\"ts\":\"2026-12-10T02:04:00Z\",\"threads\":8,\"busy_avg\":3,",
            "\"idle_waiting_ms\":0,\"idle_waiting_thread_ms\":0,\"missed_starts\":{},",
            "\"corrected\":{\"idle_waiting_ms\":20,\"idle_waiting_thread_ms\":30,",
            "\"missed_starts\":{\"cpu\":20}}}\n",
        ),
    )
    .unwrap();

    let report = summarise(dir, 1, ts("2026-12-11T00:00:00Z")).unwrap();
    assert_eq!(
        serde_json::to_value(&report.refused_calls).unwrap(),
        json!([
            {"op":"limit","target":"g-1","client":"aspc","result":"limit is in force","count":5819,
                "first":at,"last":last},
            {"op":"limit","target":"g-1","client":"aspc","result":"different error","count":1,
                "first":at,"last":at},
            {"op":"limit","target":"g-1","client":"mcp","result":"limit is in force","count":1,
                "first":at,"last":at},
            {"op":"limit","target":"g-2","client":"aspc","result":"limit is in force","count":1,
                "first":at,"last":at}
        ])
    );
    assert_eq!(
        serde_json::to_value(&report.suggested_values).unwrap(),
        json!([
            {"repo":"/repo","step":"short","runs":1,"missing":9},
            {"repo":"/repo","step":"test","runs":101,
                "lines":["request.memory = \"95\"","limit.memory = \"200\""]}
        ])
    );
    assert_eq!(report.hourly[0].idle_waiting_ms, Some(800));
    assert_eq!(report.hourly[0].idle_waiting_thread_ms, Some(1600));
    assert_eq!(
        report.hourly[0].missed_start_totals(),
        Some((1400, Some("cpu")))
    );
    assert_eq!(report.hourly[0].corrected, None);
    assert_eq!(report.hourly[1].idle_waiting_thread_ms, Some(1800));
    let corrected = report.hourly[1].corrected.as_ref().unwrap();
    assert_eq!(
        serde_json::to_value(corrected).unwrap(),
        json!({"idle_waiting_ms":320,"idle_waiting_thread_ms":530,
            "missed_starts":{"cpu":320,"memory":40}})
    );
    assert_eq!(corrected.missed_ms(), 360);
}

#[test]
fn suggestions_use_measured_cpu_and_raise_memory_for_a_killed_attempt() {
    use serde_json::json;

    let state = tempdir().unwrap();
    let dir = state.path();
    let at = "2026-12-10T01:00:00Z";
    let mut ledger = String::new();
    for index in 1_u32..=10 {
        let request = format!("g-{index}");
        let job = format!("{request}-1");
        let mut sample = shard(vec![], 1000);
        sample.peak_bytes = 80;
        let oom = (index == 10).then_some(
            "memory_cap: the kernel killed this step for memory; it reached its limit of 120 bytes",
        );
        let rows = [
            json!({"type":"job_queued","job":{"id":job,"request":request,"kind":"shard",
                "argv":["true"],"cwd":"/repo","env":{},"threads":{"min":1,"max":1},
                "preemptible":false,"rerunnable":false,"step":"test","seed":0},"ts":at}),
            json!({"type":"job_started","ts":at,"job":job,"pid":1,
                "start_token":{"boot_id":"boot","starttime":1}}),
            json!({"type":"job_finished","ts":at,"job":job,
                "outcome":if oom.is_some() { "resource_interrupted" } else { "passed" },
                "reason":oom,"exit_code":0,"duration_ms":1000,"peak_bytes":80}),
            serde_json::to_value(gate(&request, at, 1000, vec![sample])).unwrap(),
        ];
        for row in rows {
            use std::fmt::Write as _;
            writeln!(ledger, "{}", json!({"v":1,"rec":row})).unwrap();
        }
        let run_dir = dir.join("runs").join(request);
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join(format!("{job}.used.json")),
            json!({
                "cpu_seconds":0.25,"cpu_peak":f64::from(index) / 10.0,"memory_peak":80,"waited_ms":0
            })
            .to_string(),
        )
        .unwrap();
        if oom.is_some() {
            fs::write(run_dir.join(format!("{job}.launch.json")), r#"{"cap":120}"#).unwrap();
        }
    }
    fs::write(dir.join("ledger.jsonl"), ledger).unwrap();
    let history = summarise(dir, 1, ts("2026-12-11T00:00:00Z")).unwrap();
    assert_eq!(
        serde_json::to_value(&history.suggested_values).unwrap(),
        json!([
            {"repo":"/repo","step":"test","runs":10,"lines":[
                "request.cpu = 0.55", "request.memory = \"150\"", "limit.memory = \"300\""
            ]}
        ])
    );
}

fn ts(value: &str) -> Timestamp {
    value.parse().unwrap()
}

fn shard(units: Vec<String>, duration_ms: u64) -> ShardResult {
    ShardResult {
        shard: 1,
        of: 1,
        serial: false,
        units,
        threads: 1,
        attempts: 1,
        outcome: Outcome::Passed,
        exit_code: Some(0),
        duration_ms,
        log: String::new(),
        peak_bytes: 0,
        waits: vec![],
        used: None,
    }
}

fn gate(id: &str, finished_at: &str, wall_ms: u64, shards: Vec<ShardResult>) -> LedgerRecord {
    LedgerRecord::RequestFinished {
        ts: ts(finished_at),
        result: RequestResult::Gate(GateResult {
            proto: 1,
            id: id.into(),
            repo: "/repo".into(),
            gate: "unit".into(),
            outcome: Outcome::Passed,
            exit_code: 0,
            submitted_at: finished_at.into(),
            finished_at: finished_at.into(),
            wall_ms,
            waited_ms: 0,
            steps: vec![StepResult {
                step: "test".into(),
                outcome: Outcome::Passed,
                needs: vec![],
                wall_ms,
                shards,
                guard: vec![],
                guard_skips: vec![],
            }],
            serial_proposals: vec![],
            serial_written: false,
            lint: vec![],
            resource_interruptions: vec![],
        }),
    }
}

fn write_history_logs(dir: &Path) {
    fs::write(
        dir.join("utilisation.jsonl.1"),
        concat!(
            "{\"ts\":\"2026-12-10T04:05:00-06:00\",\"threads\":16,\"busy_avg\":2}\n",
            "{\"ts\":\"2026-12-04T12:00:00Z\",\"threads\":16,\"busy_avg\":1}\n",
            "{\"ts\":\"2026-12-04T11:59:59Z\",\"threads\":16,\"busy_avg\":99}\n",
        ),
    )
    .unwrap();
    fs::write(
        dir.join("utilisation.jsonl"),
        concat!(
            "{\"ts\":\"2026-12-10T10:55:00Z\",\"threads\":16,\"busy_avg\":6}\n",
            "{\"ts\":\"2026-12-10T11:05:00Z\",\"threads\":16,\"busy_avg\":7}\n",
            "{\"ts\":\"2026-12-11T12:00:00Z\",\"threads\":16,\"busy_avg\":99}\n",
        ),
    )
    .unwrap();
    fs::write(dir.join("waits.jsonl.1"), concat!(
        "{\"ts\":\"2026-12-04T12:00:00Z\",\"event\":\"admit\",\"reason\":\"cpu\",\"waited_ms\":13}\n",
        "{\"ts\":\"2026-12-10T23:30:00-02:00\",\"event\":\"admit\",\"reason\":\"cpu\",\"waited_ms\":50}\n",
    )).unwrap();
    fs::write(dir.join("waits.jsonl"), concat!(
        "torn\n",
        "{\"ts\":\"2026-12-11T02:00:00Z\",\"event\":\"leave\",\"reason\":\"cpu\",\"waited_ms\":30}\n",
        "{\"ts\":\"2026-12-11T02:10:00Z\",\"event\":\"leave\",\"reason\":\"held\",\"waited_ms\":20}\n",
        "{\"ts\":\"2026-12-11T02:20:00Z\",\"event\":\"wait\",\"reason\":\"held\",\"waited_ms\":99}\n",
        "{\"ts\":\"2026-12-11T12:00:00Z\",\"event\":\"admit\",\"reason\":\"cpu\",\"waited_ms\":99}\n",
    )).unwrap();
    fs::write(
        dir.join("decisions.jsonl.1"),
        concat!(
            "{\"ts\":\"2026-12-10T03:00:00Z\",\"would\":\"pause\",\"enforced\":false}\n",
            "{\"ts\":\"2026-12-10T02:00:00Z\",\"would\":\"wait\",\"job\":\"j-w1\",\"enforced\":false}\n",
            "{\"ts\":\"2026-12-09T04:00:00Z\",\"would\":\"admit\",\"enforced\":false}\n",
        ),
    )
    .unwrap();
    fs::write(dir.join("decisions.jsonl"), concat!(
        "{\"ts\":\"2026-12-11T02:00:00Z\",\"would\":\"stop\",\"enforced\":true,\"job\":\"j-1\",\"repo\":\"/repo\",\"step\":\"test\",\"bytes\":123}\n",
        "{\"ts\":\"2026-12-11T01:00:00Z\",\"would\":\"wait\",\"job\":\"j-w2\",\"enforced\":false}\n",
        "{\"ts\":\"2026-12-11T12:00:00Z\",\"would\":\"pause\",\"enforced\":false}\n",
    )).unwrap();
}

fn write_history_ledger(dir: &Path) {
    let (mut ledger, _) = Ledger::open(dir).unwrap();
    let hold = |purpose: &str, threads, from, to| LedgerRecord::HoldSet {
        ts: ts(from),
        purpose: purpose.into(),
        threads,
        until: Some(ts(to)),
    };
    let build = hold("build", 4, "2026-12-10T10:00:00Z", "2026-12-10T10:45:00Z");
    ledger.append(&build).unwrap();
    ledger
        .append(hold(
            "desk",
            2,
            "2026-12-10T10:15:00Z",
            "2026-12-10T11:15:00Z",
        ))
        .unwrap();
    let first_gate = gate(
        "g-a",
        "2026-12-04T12:00:00Z",
        200,
        vec![shard(vec!["a".into(), "b".into()], 400)],
    );
    ledger.append(&first_gate).unwrap();
    // A compaction has to leave at most half.
    for _ in 0..40 {
        ledger
            .append(LedgerRecord::DaemonStarted {
                ts: ts("2026-12-04T12:00:00Z"),
                pid: 1,
            })
            .unwrap();
    }
    let kept = [build, first_gate];
    ledger
        .compact(|record| kept.contains(record).then_some(Cow::Borrowed(record)))
        .unwrap()
        .expect("an archive");
    ledger
        .append(LedgerRecord::HoldReleased {
            ts: ts("2026-12-10T10:30:00Z"),
            purpose: "build".into(),
        })
        .unwrap();
    ledger
        .append(hold(
            "desk",
            6,
            "2026-12-10T10:45:00Z",
            "2026-12-10T11:15:00Z",
        ))
        .unwrap();

    let mut shards = vec![shard(vec!["a".into()], 1_000)];
    shards.extend((0..9).map(|index| shard(vec![format!("top{index}")], 700 + index)));
    shards.push(shard(vec!["top8".into()], 500));
    shards.push(shard(vec!["top8".into()], 1_600));
    ledger
        .append(gate("g-b", "2026-12-10T11:00:00Z", 300, shards))
        .unwrap();
    ledger
        .append(gate("g-cutoff", "2026-12-11T12:00:00Z", 99, vec![]))
        .unwrap();
    ledger
        .append(LedgerRecord::RequestFinished {
            ts: ts("2026-12-10T13:00:00Z"),
            result: RequestResult::Run(RunResult {
                reason: None,
                proto: 1,
                id: "r-1".into(),
                outcome: Outcome::Passed,
                exit_code: 0,
                waited_ms: 0,
                wall_ms: 99,
                peak_bytes: 100,
                used: None,
            }),
        })
        .unwrap();
}

#[test]
fn seven_days_roll_up_utc_thread_use_and_hold_windows() {
    let state = tempdir().unwrap();
    let dir = state.path();
    write_history_logs(dir);
    write_history_ledger(dir);

    let report = summarise(dir, 7, ts("2026-12-11T12:00:00Z")).unwrap();
    assert_eq!(report.from, "2026-12-04T12:00:00Z");
    assert_eq!(report.to, "2026-12-11T12:00:00Z");
    assert_eq!(report.days, 7);
    assert_eq!(
        report.hourly,
        [
            HourlyUse {
                hour: "2026-12-04T12:00:00Z".into(),
                threads: 16,
                busy_avg: 1.0,
                held_avg: 0.0,
                idle_waiting_ms: None,
                idle_waiting_thread_ms: None,
                missed_starts: None,
                corrected: None,
            },
            HourlyUse {
                hour: "2026-12-10T10:00:00Z".into(),
                threads: 16,
                busy_avg: 4.0,
                held_avg: 4.5,
                idle_waiting_ms: None,
                idle_waiting_thread_ms: None,
                missed_starts: None,
                corrected: None,
            },
            HourlyUse {
                hour: "2026-12-10T11:00:00Z".into(),
                threads: 16,
                busy_avg: 7.0,
                held_avg: 1.5,
                idle_waiting_ms: None,
                idle_waiting_thread_ms: None,
                missed_starts: None,
                corrected: None,
            },
        ]
    );
    assert_eq!(
        report.held_windows,
        [
            HeldWindow {
                purpose: "build".into(),
                threads: 4,
                from: "2026-12-10T10:00:00Z".into(),
                to: Some("2026-12-10T10:30:00Z".into())
            },
            HeldWindow {
                purpose: "desk".into(),
                threads: 2,
                from: "2026-12-10T10:15:00Z".into(),
                to: Some("2026-12-10T10:45:00Z".into())
            },
            HeldWindow {
                purpose: "desk".into(),
                threads: 6,
                from: "2026-12-10T10:45:00Z".into(),
                to: Some("2026-12-10T11:15:00Z".into())
            },
        ]
    );
}

#[test]
fn seven_days_roll_up_waits_gate_results_and_memory_decisions() {
    let state = tempdir().unwrap();
    let dir = state.path();
    write_history_logs(dir);
    write_history_ledger(dir);

    let report = summarise(dir, 7, ts("2026-12-11T12:00:00Z")).unwrap();
    assert_eq!(
        report.waiting_per_day,
        [
            DailyWait {
                day: "2026-12-04".into(),
                waited_ms: 13,
                by_reason: BTreeMap::from([("cpu".into(), 13)]),
            },
            DailyWait {
                day: "2026-12-11".into(),
                waited_ms: 100,
                by_reason: BTreeMap::from([("cpu".into(), 80), ("held".into(), 20)]),
            },
        ]
    );
    assert_eq!(
        report.gates,
        HistoryGates {
            count: 2,
            wall_ms: 500,
            one_at_a_time_ms: 9_836
        }
    );
    let expected_units = [
        ("top8", 708, 3),
        ("top7", 707, 1),
        ("top6", 706, 1),
        ("top5", 705, 1),
        ("top4", 704, 1),
        ("top3", 703, 1),
        ("top2", 702, 1),
        ("top1", 701, 1),
        ("top0", 700, 1),
        ("a", 600, 2),
    ];
    assert_eq!(
        report.slowest_units,
        expected_units.map(|(unit, median_ms, runs)| SlowUnit {
            repo: "/repo".into(),
            step: "test".into(),
            unit: unit.into(),
            median_ms,
            runs,
        })
    );
    assert_eq!(
        report.memory,
        HistoryMemory {
            mode: MemoryMode::Enforce,
            days_recorded: 3,
            days_required: 7,
            paused_starts: 0,
            waited_starts: 0,
            shadow_paused_starts: Some(1),
            shadow_waited_starts: Some(2),
            shadow_stops: Some(0),
            stops: vec![MemoryStop {
                ts: "2026-12-11T02:00:00Z".into(),
                repo: Some("/repo".into()),
                step: Some("test".into()),
                job: "j-1".into(),
                bytes: 123,
            }],
        }
    );
}

#[test]
fn an_hour_sums_idle_waiting_and_leaves_older_rows_unknown() {
    let state = tempdir().unwrap();
    let dir = state.path();
    let row = |time: &str, counters: &str| {
        format!("{{\"ts\":\"2026-12-10T{time}:00Z\",\"threads\":8,\"busy_avg\":1{counters}}}\n")
    };
    let counters = |ms: u64, thread_ms: u64| {
        format!(",\"idle_waiting_ms\":{ms},\"idle_waiting_thread_ms\":{thread_ms}")
    };
    let rows = [
        row("10:10", ""),
        row("10:20", &counters(1_000, 3_000)),
        row("10:30", &counters(500, 500)),
        row("11:10", ""),
        row("12:10", &counters(0, 0)),
    ];
    fs::write(dir.join("utilisation.jsonl"), rows.concat()).unwrap();

    let report = summarise(dir, 7, ts("2026-12-11T12:00:00Z")).unwrap();
    assert_eq!(
        report
            .hourly
            .iter()
            .map(|hour| (hour.idle_waiting_ms, hour.idle_waiting_thread_ms))
            .collect::<Vec<_>>(),
        [(Some(1_500), Some(3_500)), (None, None), (Some(0), Some(0))]
    );
}

#[test]
fn memory_history_reports_hold_for_a_wait_that_took_effect() {
    let state = tempdir().unwrap();
    let wait = serde_json::json!({
        "ts": "2026-12-10T10:00:00Z", "kind": "admit", "would": "wait",
        "job": "j-1", "enforced": true, "memory_rule": "hold",
    });
    fs::write(state.path().join("decisions.jsonl"), format!("{wait}\n")).unwrap();

    let report = summarise(state.path(), 1, ts("2026-12-11T00:00:00Z")).unwrap();
    assert_eq!(report.memory.mode, MemoryMode::Shadow);
    assert_eq!(report.memory_rule.as_deref(), Some("hold"));
    assert_eq!(report.memory.waited_starts, 1);
    assert_eq!(report.memory.shadow_waited_starts, Some(0));
}

#[test]
fn memory_history_excludes_disk_transitions_from_pauses() {
    let state = tempdir().unwrap();
    let rows = [
        ("2026-12-09T10:00:00Z", "pause", "pause", false),
        ("2026-12-10T10:00:00Z", "disk", "pause", true),
        ("2026-12-10T10:00:02Z", "disk", "resume", true),
    ]
    .map(|(ts, kind, would, enforced)| {
        let row = serde_json::json!({
            "ts": ts, "kind": kind, "would": would, "enforced": enforced, "memory_rule": "shadow",
        });
        format!("{row}\n")
    });
    fs::write(state.path().join("decisions.jsonl"), rows.concat()).unwrap();

    let report = summarise(state.path(), 7, ts("2026-12-11T00:00:00Z")).unwrap();
    assert_eq!(report.memory.paused_starts, 0);
    assert_eq!(report.memory.shadow_paused_starts, Some(1));
    assert_eq!(report.memory.days_recorded, 1);
    assert_eq!(report.memory.mode, MemoryMode::Shadow);
}

#[test]
fn decisions_count_apart_by_whether_they_were_carried_out() {
    let state = tempdir().unwrap();
    let dir = state.path();
    // A shadow stop or wait leaves the job as it was, so later samples decide it again.
    let rows: String = [
        ("pause", false, None),
        ("pause", false, None),
        ("pause", true, None),
        ("wait", false, Some("a")),
        ("wait", false, Some("a")),
        ("wait", false, Some("b")),
        ("wait", true, Some("c")),
        ("wait", true, Some("c")),
        ("stop", false, Some("a")),
        ("stop", false, Some("a")),
        ("stop", false, Some("a")),
        ("stop", false, Some("b")),
        ("stop", true, Some("c")),
    ]
    .map(|(would, enforced, job)| {
        let row = serde_json::json!({
            "ts": "2026-12-10T10:00:00Z", "would": would, "enforced": enforced, "job": job,
        });
        format!("{row}\n")
    })
    .concat();
    fs::write(dir.join("decisions.jsonl"), rows).unwrap();

    let memory = summarise(dir, 7, ts("2026-12-11T12:00:00Z"))
        .unwrap()
        .memory;
    assert_eq!(
        (memory.paused_starts, memory.shadow_paused_starts),
        (1, Some(2))
    );
    assert_eq!(
        (memory.waited_starts, memory.shadow_waited_starts),
        (2, Some(2))
    );
    assert_eq!(memory.shadow_stops, Some(2));
    assert_eq!(
        memory
            .stops
            .iter()
            .map(|stop| &stop.job)
            .collect::<Vec<_>>(),
        ["c"]
    );
}

#[test]
fn a_same_timestamp_release_then_hold_preserves_the_new_hold() {
    let state = tempdir().unwrap();
    let dir = state.path();
    let (mut ledger, _) = Ledger::open(dir).unwrap();
    let set_at = ts("2026-12-10T10:00:00Z");
    let hold = LedgerRecord::HoldSet {
        ts: set_at,
        purpose: "build".into(),
        threads: 2,
        until: None,
    };
    ledger.append(&hold).unwrap();
    ledger
        .append(LedgerRecord::HoldReleased {
            ts: set_at,
            purpose: "build".into(),
        })
        .unwrap();
    ledger.append(hold).unwrap();

    let report = summarise(dir, 7, ts("2026-12-11T12:00:00Z")).unwrap();
    assert_eq!(
        report.held_windows,
        [HeldWindow {
            purpose: "build".into(),
            threads: 2,
            from: "2026-12-10T10:00:00Z".into(),
            to: None,
        }]
    );
}

#[test]
fn missing_active_files_do_not_hide_rotated_data() {
    let state = tempdir().unwrap();
    let dir = state.path();
    let now = ts("2026-12-11T12:00:00Z");
    let empty = summarise(dir, 7, now).unwrap();
    assert_eq!(
        empty.gates,
        HistoryGates {
            count: 0,
            wall_ms: 0,
            one_at_a_time_ms: 0,
        }
    );
    assert_eq!(empty.hourly, [] as [HourlyUse; 0]);
    assert_eq!(empty.held_windows, [] as [HeldWindow; 0]);
    assert_eq!(empty.waiting_per_day, [] as [DailyWait; 0]);
    assert_eq!(empty.slowest_units, [] as [SlowUnit; 0]);
    assert_eq!(
        empty.memory,
        HistoryMemory {
            mode: MemoryMode::Shadow,
            days_recorded: 0,
            days_required: 7,
            paused_starts: 0,
            waited_starts: 0,
            shadow_paused_starts: Some(0),
            shadow_waited_starts: Some(0),
            shadow_stops: Some(0),
            stops: vec![],
        }
    );

    fs::write(
        dir.join("utilisation.jsonl"),
        b"{\"ts\":\"2026-12-10T10:10:00Z\",\"threads\":8,\"busy_avg\":3}\n",
    )
    .unwrap();
    fs::write(
        dir.join("waits.jsonl.1"),
        b"{\"ts\":\"2026-12-10T10:10:00Z\",\"event\":\"leave\",\"reason\":\"cpu\",\"waited_ms\":8}\n",
    )
    .unwrap();
    fs::write(
        dir.join("decisions.jsonl.1"),
        b"{\"ts\":\"2026-12-10T02:00:00Z\",\"would\":\"wait\",\"enforced\":false,\"job\":\"j-9\"}\n",
    )
    .unwrap();
    let (mut ledger, _) = Ledger::open(dir).unwrap();
    ledger
        .append(gate("g-archived", "2026-12-10T11:00:00Z", 7, vec![]))
        .unwrap();
    drop(ledger);
    fs::rename(dir.join("ledger.jsonl"), dir.join("ledger.jsonl.1")).unwrap();
    let report = summarise(dir, 7, now).unwrap();
    assert_eq!(
        report.hourly,
        [HourlyUse {
            hour: "2026-12-10T10:00:00Z".into(),
            threads: 8,
            busy_avg: 3.0,
            held_avg: 0.0,
            idle_waiting_ms: None,
            idle_waiting_thread_ms: None,
            missed_starts: None,
            corrected: None,
        }]
    );
    assert_eq!(
        report.waiting_per_day,
        [DailyWait {
            day: "2026-12-10".into(),
            waited_ms: 8,
            by_reason: BTreeMap::from([("cpu".into(), 8)]),
        }]
    );
    assert_eq!(
        report.memory,
        HistoryMemory {
            mode: MemoryMode::Shadow,
            days_recorded: 1,
            days_required: 7,
            paused_starts: 0,
            waited_starts: 0,
            shadow_paused_starts: Some(0),
            shadow_waited_starts: Some(1),
            shadow_stops: Some(0),
            stops: vec![],
        }
    );
    assert_eq!(
        report.gates,
        HistoryGates {
            count: 1,
            wall_ms: 7,
            one_at_a_time_ms: 0
        }
    );
    assert_eq!(
        summarise(dir, 0, now).unwrap().memory.shadow_waited_starts,
        Some(0)
    );
}

fn unsupported_ledger_frame() -> String {
    serde_json::json!({
        "v": 2,
        "rec": gate("g-unsupported", "2026-12-10T10:00:00Z", 99, vec![]),
    })
    .to_string()
}

#[test]
fn invalid_committed_frames_are_skipped_by_history() {
    let state = tempdir().unwrap();
    let dir = state.path();
    let path = dir.join("ledger.jsonl");
    let (mut ledger, _) = Ledger::open(dir).unwrap();
    ledger
        .append(gate("g-valid", "2026-12-10T11:00:00Z", 7, vec![]))
        .unwrap();
    let now = ts("2026-12-11T12:00:00Z");
    let expected = summarise(dir, 7, now).unwrap();
    assert_eq!(
        expected.gates,
        HistoryGates {
            count: 1,
            wall_ms: 7,
            one_at_a_time_ms: 0,
        }
    );

    let mut committed = format!("garbage\n{}\n", unsupported_ledger_frame()).into_bytes();
    committed.extend(fs::read(&path).unwrap());
    fs::write(&path, &committed).unwrap();
    assert_eq!(summarise(dir, 7, now).unwrap(), expected);

    assert!(matches!(ledger.compact(|_| None), Err(StoreError::Json(_))));
    assert_eq!(fs::read(&path).unwrap(), committed);
    drop(ledger);
    fs::rename(&path, dir.join(OLDER)).unwrap();
    assert_eq!(summarise(dir, 7, now).unwrap(), expected);

    fs::rename(dir.join(OLDER), &path).unwrap();
    assert!(matches!(Ledger::open(dir), Err(StoreError::Json(_))));
    assert_eq!(fs::read(&path).unwrap(), committed);
}

#[test]
fn ledger_open_preserves_an_unsupported_committed_frame() {
    let state = tempdir().unwrap();
    let dir = state.path();
    let path = dir.join("ledger.jsonl");
    let committed = format!("{}\n", unsupported_ledger_frame());
    fs::write(&path, &committed).unwrap();

    assert!(matches!(
        Ledger::open(dir),
        Err(StoreError::LedgerVersion(2))
    ));
    assert_eq!(fs::read(&path).unwrap(), committed.as_bytes());
}

/// Writes a file of the state folder as a ledger that holds exactly these records.
fn write_ledger(dir: &Path, name: &str, records: &[LedgerRecord]) {
    let made = tempdir().unwrap();
    let (mut ledger, _) = Ledger::open(made.path()).unwrap();
    for record in records {
        ledger.append(record).unwrap();
    }
    fs::copy(made.path().join("ledger.jsonl"), dir.join(name)).unwrap();
}

const OLDER: &str = "ledger.20261211T000000.000000000.0000000000.jsonl";
const NEWER: &str = "ledger.20261211T010000.000000000.0000000000.jsonl";
const LIVE: &str = "ledger.jsonl";

#[test]
fn a_gate_in_several_files_counts_once_with_the_steps_that_one_of_them_kept() {
    let full = || {
        let shards = vec![shard(vec!["a".into()], 400), shard(vec!["b".into()], 600)];
        gate("g-a", "2026-12-10T11:00:00Z", 300, shards)
    };
    let slim = || {
        let mut record = gate("g-a", "2026-12-10T11:00:00Z", 300, vec![]);
        let LedgerRecord::RequestFinished {
            result: RequestResult::Gate(gate),
            ..
        } = &mut record
        else {
            unreachable!()
        };
        gate.steps.clear();
        record
    };
    for (case, files) in [
        ("archive then live", [(OLDER, full()), (LIVE, slim())]),
        ("two archives", [(OLDER, full()), (NEWER, full())]),
        (
            "the fuller one is read last",
            [(OLDER, slim()), (LIVE, full())],
        ),
    ] {
        let state = tempdir().unwrap();
        for (name, record) in files {
            write_ledger(state.path(), name, &[record]);
        }
        let report = summarise(state.path(), 7, ts("2026-12-11T12:00:00Z")).unwrap();
        assert_eq!(
            report.gates,
            HistoryGates {
                count: 1,
                wall_ms: 300,
                one_at_a_time_ms: 1_000,
            },
            "{case}"
        );
        let units = report.slowest_units.iter();
        assert_eq!(
            units
                .map(|unit| (unit.unit.as_str(), unit.median_ms, unit.runs))
                .collect::<Vec<_>>(),
            [("b", 600, 1), ("a", 400, 1)],
            "{case}"
        );
    }
}

#[test]
fn a_gate_id_that_was_used_again_counts_for_each_gate() {
    let state = tempdir().unwrap();
    let first = gate("g-a", "2026-12-08T11:00:00Z", 300, vec![]);
    let second = gate("g-a", "2026-12-10T11:00:00Z", 40, vec![]);
    write_ledger(state.path(), OLDER, &[first]);
    write_ledger(state.path(), LIVE, &[second]);
    let report = summarise(state.path(), 7, ts("2026-12-11T12:00:00Z")).unwrap();
    assert_eq!((report.gates.count, report.gates.wall_ms), (2, 340));
}

#[test]
fn a_hold_event_in_an_archive_and_the_live_file_counts_once() {
    let set_at = ts("2026-12-10T10:00:00Z");
    let set = LedgerRecord::HoldSet {
        ts: set_at,
        purpose: "build".into(),
        threads: 2,
        until: None,
    };
    let released = LedgerRecord::HoldReleased {
        ts: set_at,
        purpose: "build".into(),
    };
    let window = HeldWindow {
        purpose: "build".into(),
        threads: 2,
        from: "2026-12-10T10:00:00Z".into(),
        to: None,
    };
    for (case, archived, live, expected) in [
        (
            "still held",
            vec![set.clone()],
            vec![set.clone()],
            vec![window.clone()],
        ),
        (
            "a repeated set does not undo the release that followed it",
            vec![set.clone(), released.clone()],
            vec![set.clone()],
            vec![],
        ),
        (
            "a repeated release does not end the next hold at the same timestamp",
            vec![set.clone(), released.clone(), set.clone()],
            vec![released.clone()],
            vec![window.clone()],
        ),
        (
            "set again in the archive",
            vec![set.clone(), released.clone(), set.clone()],
            vec![set.clone()],
            vec![window],
        ),
        (
            "released after the archive was made",
            vec![set.clone()],
            vec![set, released],
            vec![],
        ),
    ] {
        let state = tempdir().unwrap();
        write_ledger(state.path(), OLDER, &archived);
        write_ledger(state.path(), LIVE, &live);
        let report = summarise(state.path(), 7, ts("2026-12-11T12:00:00Z")).unwrap();
        assert_eq!(report.held_windows, expected, "{case}");
    }
}
