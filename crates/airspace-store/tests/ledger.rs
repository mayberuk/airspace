use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use airspace_store::{Ledger, LedgerRecord, StoreError, lock_state_dir, lock_state_dir_blocking};
use jiff::{Timestamp, civil::DateTime};
use tempfile::tempdir;

const LEDGER: &str = "ledger.jsonl";

fn started(pid: u32) -> LedgerRecord {
    LedgerRecord::DaemonStarted {
        ts: Timestamp::UNIX_EPOCH,
        pid,
    }
}

#[test]
fn reopen_preserves_order_and_duplicates() {
    let root = tempdir().unwrap();
    let state = root.path().join("state");
    let path = state.join(LEDGER);
    let (mut ledger, records) = Ledger::open(&state).unwrap();
    assert_eq!(records, [] as [LedgerRecord; 0]);
    assert_eq!(ledger.torn_lines(), 0);
    assert_eq!(
        fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    for record in [started(3), started(1), started(3)] {
        ledger.append(record).unwrap();
    }
    let frames = fs::read_to_string(&path).unwrap();
    assert!(frames.ends_with('\n'));
    let frames: Vec<serde_json::Value> = frames
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let frame = |pid| {
        serde_json::json!({
            "v": 1,
            "rec": {"type": "daemon_started", "ts": "1970-01-01T00:00:00Z", "pid": pid}
        })
    };
    assert_eq!(frames, [frame(3), frame(1), frame(3)]);
    drop(ledger);

    let (mut ledger, records) = Ledger::open(&state).unwrap();
    assert_eq!(records, [started(3), started(1), started(3)]);
    assert_eq!(ledger.torn_lines(), 0);
    ledger.append(started(2)).unwrap();
    drop(ledger);
    let (ledger, records) = Ledger::open(&state).unwrap();
    assert_eq!(records, [started(3), started(1), started(3), started(2)]);
    assert_eq!(ledger.torn_lines(), 0);
}

#[test]
fn a_submission_keeps_the_name_of_its_stored_inputs_only_when_it_has_one() {
    let root = tempdir().unwrap();
    let state = root.path().join("state");
    let row = |inputs: &str| {
        format!(
            r#"{{"v":1,"rec":{{"type":"request_submitted","ts":"1970-01-01T00:00:00Z","id":"r-1","request":{{"type":"status"}}{inputs}}}}}"#
        )
    };
    let with_name = row(r#","inputs":"aq-0123456789abcdefghij""#);
    let bare = row("");
    fs::create_dir(&state).unwrap();
    fs::write(state.join(LEDGER), format!("{with_name}\n{bare}\n")).unwrap();
    let (mut ledger, records) = Ledger::open(&state).unwrap();
    let names: Vec<Option<&str>> = records
        .iter()
        .map(|record| match record {
            LedgerRecord::RequestSubmitted { inputs, .. } => inputs.as_deref(),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(names, [Some("aq-0123456789abcdefghij"), None]);

    for record in &records {
        ledger.append(record).unwrap();
    }
    let written = fs::read_to_string(state.join(LEDGER)).unwrap();
    let parsed = |line: &str| serde_json::from_str::<serde_json::Value>(line).unwrap();
    let appended: Vec<_> = written.lines().skip(2).map(parsed).collect();
    assert_eq!(appended, [parsed(&with_name), parsed(&bare)]);
}

#[test]
fn unterminated_records_are_removed_even_when_the_json_is_complete() {
    for tail in [
        &b"{\"v\":"[..],
        &br#"{"v":1,"rec":{"type":"daemon_started","ts":"1970-01-01T00:00:00Z","pid":2}}"#[..],
    ] {
        let state = tempdir().unwrap();
        let path = state.path().join(LEDGER);
        let (mut ledger, _) = Ledger::open(state.path()).unwrap();
        ledger.append(started(1)).unwrap();
        let committed = fs::read(&path).unwrap();
        drop(ledger);
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(tail)
            .unwrap();

        let (mut ledger, records) = Ledger::open(state.path()).unwrap();
        assert_eq!(records, [started(1)]);
        assert_eq!(ledger.torn_lines(), 1);
        assert_eq!(fs::read(&path).unwrap(), committed);
        ledger.append(started(3)).unwrap();
        drop(ledger);
        let (ledger, records) = Ledger::open(state.path()).unwrap();
        assert_eq!(records, [started(1), started(3)]);
        assert_eq!(ledger.torn_lines(), 0);
    }
}

#[test]
fn torn_only_file_is_cut_but_committed_corruption_is_preserved() {
    let state = tempdir().unwrap();
    let path = state.path().join(LEDGER);
    fs::write(&path, b"{").unwrap();
    let (ledger, records) = Ledger::open(state.path()).unwrap();
    assert_eq!(records, [] as [LedgerRecord; 0]);
    assert_eq!(ledger.torn_lines(), 1);
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    drop(ledger);

    fs::write(&path, b"{\n").unwrap();
    assert!(matches!(
        Ledger::open(state.path()),
        Err(StoreError::Json(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), b"{\n");
}

#[test]
fn rotation_preserves_each_archive_and_reopens_with_only_live_records() {
    let state = tempdir().unwrap();
    let path = state.path().join(LEDGER);
    let (mut ledger, _) = Ledger::open(state.path()).unwrap();
    assert_eq!(ledger.rotate_if_over(0, &[]).unwrap(), None);
    ledger.append(started(1)).unwrap();
    let old = fs::read(&path).unwrap();
    let bytes = fs::metadata(&path).unwrap().len();
    assert_eq!(ledger.rotate_if_over(bytes, &[]).unwrap(), None);

    let first = ledger
        .rotate_if_over(bytes - 1, &[started(4), started(2)])
        .unwrap()
        .unwrap();
    let name = first.file_name().unwrap().to_str().unwrap();
    assert_eq!(first.parent(), Some(state.path()));
    let stamp = name
        .strip_prefix("ledger.")
        .and_then(|name| name.strip_suffix(".jsonl"))
        .unwrap()
        .split('.')
        .next()
        .unwrap();
    DateTime::strptime("%Y%m%dT%H%M%S", stamp).expect("archive name contains a UTC timestamp");
    assert_eq!(fs::read(&first).unwrap(), old);
    ledger.append(started(3)).unwrap();
    drop(ledger);

    let (mut ledger, records) = Ledger::open(state.path()).unwrap();
    assert_eq!(records, [started(4), started(2), started(3)]);
    let before_second = fs::read(&path).unwrap();
    let second = ledger.rotate_if_over(0, &[]).unwrap().unwrap();
    assert_ne!(first, second);
    assert_eq!(fs::read(first).unwrap(), old);
    assert_eq!(fs::read(second).unwrap(), before_second);
    drop(ledger);
    assert_eq!(
        Ledger::open(state.path()).unwrap().1,
        [] as [LedgerRecord; 0]
    );
}

#[test]
fn competing_process_gets_engine_busy_and_release_allows_reacquisition() {
    let root = tempdir().unwrap();
    let state = root.path().join("state");
    let guard = lock_state_dir(&state).unwrap();
    let _other = lock_state_dir(&root.path().join("other")).unwrap();
    let (completed, result) = mpsc::channel();
    thread::scope(|scope| {
        let state = &state;
        let directory = root.path();
        scope.spawn(move || {
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "lock_check_child"])
                .env("AIRSPACE_STATE_DIR", state)
                .env("AIRSPACE_SOCKET", directory.join("socket"))
                .env("AIRSPACE_CONFIG", directory.join("machine.toml"))
                .env("AIRSPACE_STORE_LOCK_CHECK", "1")
                .stdin(Stdio::null())
                .status();
            let _ = completed.send(status);
        });
        let status = result.recv_timeout(Duration::from_secs(2));
        drop(guard);
        assert!(status.unwrap().unwrap().success());
    });
    drop(lock_state_dir(&state).unwrap());
}

#[test]
fn lock_check_child() {
    if std::env::var_os("AIRSPACE_STORE_LOCK_CHECK").is_some() {
        let path = PathBuf::from(std::env::var_os("AIRSPACE_STATE_DIR").unwrap());
        assert!(matches!(lock_state_dir(&path), Err(StoreError::EngineBusy)));
    }
}

#[test]
fn blocking_lock_waits_for_release() {
    let state = tempdir().unwrap();
    let guard = lock_state_dir(state.path()).unwrap();
    let (acquired, receiver) = mpsc::channel();
    thread::scope(|scope| {
        let path = state.path();
        scope.spawn(move || {
            acquired.send(lock_state_dir_blocking(path)).unwrap();
        });
        let pending = receiver.recv_timeout(Duration::from_millis(30));
        drop(guard);
        assert!(matches!(pending, Err(mpsc::RecvTimeoutError::Timeout)));
        drop(
            receiver
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap(),
        );
    });
}

fn control(op: &str, target: &str, client: &str) -> LedgerRecord {
    LedgerRecord::Control {
        ts: Timestamp::UNIX_EPOCH,
        op: op.into(),
        caller: "local".into(),
        target: Some(target.into()),
        uid: None,
        pid: None,
        client: Some(client.into()),
        reason: None,
        result: Some("applied".into()),
    }
}

#[test]
fn the_first_cancel_and_the_latest_of_any_other_control_are_kept() {
    let root = tempdir().unwrap();
    let state = root.path().join("state");
    let (mut ledger, _) = Ledger::open(&state).unwrap();
    for op in ["cancel", "limit"] {
        ledger.append(control(op, "r-1", "aspc")).unwrap();
        ledger.append(control(op, "r-1", "dashboard")).unwrap();
    }
    for reopened in [false, true] {
        if reopened {
            drop(ledger);
            (ledger, _) = Ledger::open(&state).unwrap();
        }
        assert_eq!(
            ledger.last_applied("cancel", "r-1"),
            Some(&control("cancel", "r-1", "aspc"))
        );
        assert_eq!(
            ledger.last_applied("limit", "r-1"),
            Some(&control("limit", "r-1", "dashboard"))
        );
    }
}

#[test]
fn a_requests_job_records_are_read_alone_after_reopen_and_rotation() {
    let queued = |job: &str, request: &str| -> LedgerRecord {
        serde_json::from_value(serde_json::json!({
            "type": "job_queued", "ts": "1970-01-01T00:00:00Z",
            "job": {"id": job, "request": request, "kind": "run", "argv": [], "cwd": "/",
                "env": {}, "threads": {"min": 1, "max": 1}, "mem_bytes": null,
                "preemptible": false, "rerunnable": false, "label": null, "client": null,
                "repo": null, "repo_name": null, "gate": null, "step": null, "shard": null,
                "seed": 0}
        }))
        .unwrap()
    };
    let finished = |job: &str| -> LedgerRecord {
        serde_json::from_value(serde_json::json!({
            "type": "job_finished", "ts": "1970-01-01T00:00:00Z", "job": job,
            "outcome": "passed", "exit_code": 0, "duration_ms": 1, "peak_bytes": 1
        }))
        .unwrap()
    };
    let records = [
        queued("j-1", "r-1"),
        started(7),
        queued("j-2", "r-2"),
        finished("j-2"),
        finished("j-1"),
    ];
    let expected = [records[0].clone(), records[4].clone()];
    let root = tempdir().unwrap();
    let state = root.path().join("state");
    let (mut ledger, _) = Ledger::open(&state).unwrap();
    for record in &records {
        ledger.append(record).unwrap();
    }
    let id = "r-1".to_owned();
    let read = |ledger: &Ledger| {
        ledger
            .request_records(&serde_json::from_value(id.clone().into()).unwrap())
            .unwrap()
    };
    assert_eq!(read(&ledger), expected);
    drop(ledger);
    let (mut ledger, _) = Ledger::open(&state).unwrap();
    assert_eq!(read(&ledger), expected);
    ledger.rotate_if_over(0, &records[2..]).unwrap().unwrap();
    assert_eq!(
        read(&ledger),
        [] as [LedgerRecord; 0],
        "j-1's queue row left"
    );
    for record in &expected {
        ledger.append(record).unwrap();
    }
    assert_eq!(read(&ledger), expected);
}
