use std::borrow::Cow;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use airspace_model::{CpuList, JobId, RequestId};
use airspace_store::ledger::{
    BootTime, CompactionFailure, GateTime, JobTime, Pace, ProfileTime, TimeSpent,
};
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
fn profile_rows_with_and_without_resolved_custom_values_reopen() {
    let root = tempdir().unwrap();
    let state = root.path();
    fs::write(state.join(LEDGER),concat!(r#"{"v":1,"rec":{"type":"profile_set","ts":"1970-01-01T00:00:00Z","name":"desk","source":"default","until":null}}"#,"\n")).unwrap();
    let (mut ledger, records) = Ledger::open(state).unwrap();
    assert!(
        matches!(&records[..],[LedgerRecord::ProfileSet { name, custom: None, .. }] if name == "desk")
    );
    let host = airspace_model::HostFacts {
        threads: 8,
        mem_total: 16 << 30,
        name: "test".into(),
        l3_cpu0: CpuList::default(),
    };
    let mut profile = airspace_model::MachineConfig::resolve_with_state_dir(None, &host, state)
        .unwrap()
        .profiles
        .remove("gaming")
        .unwrap();
    profile.cpu = 2.5;
    let record = LedgerRecord::ProfileSet {
        ts: Timestamp::UNIX_EPOCH,
        name: "custom".into(),
        source: airspace_model::ProfileSource::Set,
        until: None,
        custom: Some(profile),
    };
    ledger.append(record.clone()).unwrap();
    drop(ledger);
    let (_, records) = Ledger::open(state).unwrap();
    assert_eq!(records[1], record);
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
fn job_rows_with_and_without_the_time_spent_reopen_as_they_were() {
    let start = r#""job":"s-1","pid":7,"start_token":{"boot_id":"b","starttime":3},"leaf":null"#;
    let end = r#""job":"s-1","outcome":"failed","exit_code":1,"duration_ms":9,"peak_bytes":0"#;
    let row = |kind: &str, fields: &str, spent: &str| {
        format!(
            r#"{{"v":1,"rec":{{"type":"{kind}","ts":"1970-01-01T00:00:00Z",{fields}{spent}}}}}"#
        )
    };
    let full = r#","spent":{"at":"1970-01-01T00:04:00Z","boot":{"boot_id":"b","ms":240000},"job":{"counted_ms":60000,"start":{"profile":"desk","cpu":8.0},"now":{"profile":"gaming","cpu":2.0},"changes":[{"profile":"gaming","ms":240000}]},"gate":{"ran_ms":240000,"waited_ms":5000}}"#;
    let least = r#","spent":{"at":"1970-01-01T00:04:00Z"}"#;
    let written: Vec<String> = [("job_started", start), ("job_finished", end)]
        .iter()
        .flat_map(|(kind, fields)| ["", full, least].map(|spent| row(kind, fields, spent)))
        .collect();
    let root = tempdir().unwrap();
    let state = root.path().join("state");
    fs::create_dir(&state).unwrap();
    fs::write(state.join(LEDGER), written.join("\n") + "\n").unwrap();

    let (mut ledger, records) = Ledger::open(&state).unwrap();

    let spent = TimeSpent {
        at: "1970-01-01T00:04:00Z".parse().unwrap(),
        boot: Some(BootTime {
            boot_id: "b".into(),
            ms: 240_000,
        }),
        job: Some(JobTime {
            counted_ms: 60_000,
            start: Pace {
                profile: "desk".into(),
                cpu: 8.0,
            },
            now: Pace {
                profile: "gaming".into(),
                cpu: 2.0,
            },
            changes: vec![ProfileTime {
                profile: "gaming".into(),
                ms: 240_000,
            }],
        }),
        gate: Some(GateTime {
            ran_ms: 240_000,
            waited_ms: 5_000,
        }),
    };
    let bare = TimeSpent {
        boot: None,
        job: None,
        gate: None,
        ..spent.clone()
    };
    let read: Vec<Option<TimeSpent>> = records
        .iter()
        .map(|record| match record {
            LedgerRecord::JobStarted { spent, .. } | LedgerRecord::JobFinished { spent, .. } => {
                spent.clone()
            }
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    let each = [None, Some(spent), Some(bare)];
    assert_eq!(read, [each.clone(), each].concat());

    for record in &records {
        ledger.append(record).unwrap();
    }
    let parsed = |line: &str| serde_json::from_str::<serde_json::Value>(line).unwrap();
    let stored = fs::read_to_string(state.join(LEDGER)).unwrap();
    let appended: Vec<_> = stored.lines().skip(written.len()).map(parsed).collect();
    let expected: Vec<_> = written.iter().map(|line| parsed(line)).collect();
    assert_eq!(appended, expected);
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

/// Compacts to the records of these daemons.
fn keep_started(ledger: &mut Ledger, kept: &[u32]) -> Result<Option<PathBuf>, StoreError> {
    ledger.compact(|record| {
        let LedgerRecord::DaemonStarted { pid, .. } = record else {
            return None;
        };
        kept.contains(pid).then_some(Cow::Borrowed(record))
    })
}

/// What is in the state folder beside the ledger.
fn beside(state: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != LEDGER)
        .collect();
    names.sort();
    names
}

#[test]
fn rotation_preserves_each_archive_and_reopens_with_only_live_records() {
    let state = tempdir().unwrap();
    let path = state.path().join(LEDGER);
    let (mut ledger, _) = Ledger::open(state.path()).unwrap();
    assert_eq!(keep_started(&mut ledger, &[]).unwrap(), None);
    for pid in [4, 1, 2, 1] {
        ledger.append(started(pid)).unwrap();
    }
    let old = fs::read(&path).unwrap();
    assert_eq!(ledger.size().unwrap(), old.len() as u64);

    let first = keep_started(&mut ledger, &[4, 2]).unwrap().unwrap();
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
    let second = keep_started(&mut ledger, &[]).unwrap().unwrap();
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
fn a_ledger_that_would_stay_over_half_its_size_is_left_alone() {
    let just_over_half = [10, 10, 11, 2];
    for (case, rows, published) in [
        ("exactly half", [10, 10, 20, 20], true),
        ("three quarters", [10, 10, 10, 20], false),
        ("odd size, one byte above the floor", just_over_half, false),
    ] {
        let state = tempdir().unwrap();
        let (mut ledger, _) = Ledger::open(state.path()).unwrap();
        for pid in rows {
            ledger.append(started(pid)).unwrap();
        }
        let before = fs::read(state.path().join(LEDGER)).unwrap();
        if rows == just_over_half {
            let retained = before
                .split_inclusive(|b| *b == b'\n')
                .take(2)
                .map(<[u8]>::len)
                .sum::<usize>();
            assert_eq!(2 * retained, before.len() + 1);
        }
        let archive = keep_started(&mut ledger, &[10]).unwrap();
        assert_eq!(archive.is_some(), published, "{case}");
        assert_eq!(beside(state.path()).len(), usize::from(published));
        if !published {
            assert_eq!(fs::read(state.path().join(LEDGER)).unwrap(), before);
        }
        ledger.append(started(3)).unwrap();
        drop(ledger);
        let mut expected: Vec<_> = rows
            .into_iter()
            .filter(|pid| !published || *pid == 10)
            .collect();
        expected.push(3);
        assert_eq!(
            Ledger::open(state.path()).unwrap().1,
            expected.into_iter().map(started).collect::<Vec<_>>()
        );
    }
}

#[test]
fn a_kept_record_is_copied_byte_for_byte_and_a_changed_one_is_written_anew() {
    let state = tempdir().unwrap();
    let path = state.path().join(LEDGER);
    let row = |pid: u32, more: &str| {
        format!(
            r#"{{"rec":{{"ts":"1970-01-01T00:00:00Z","pid":{pid},"type":"daemon_started"{more}}},"v":1}}"#
        ) + "\n"
    };
    let from_a_newer_version = row(1, r#","added_later":true"#);
    let filler = row(9, &format!(r#","filler":"{}""#, "x".repeat(400)));
    fs::write(&path, from_a_newer_version.clone() + &row(2, "") + &filler).unwrap();
    let (mut ledger, _) = Ledger::open(state.path()).unwrap();
    ledger
        .compact(|record| match record {
            LedgerRecord::DaemonStarted { pid: 1, .. } => Some(Cow::Borrowed(record)),
            LedgerRecord::DaemonStarted { pid: 2, .. } => Some(Cow::Owned(started(7))),
            _ => None,
        })
        .unwrap()
        .unwrap();
    let written = fs::read_to_string(&path).unwrap();
    let (first, second) = written.split_once('\n').unwrap();
    assert_eq!(first.to_owned() + "\n", from_a_newer_version);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(second).unwrap(),
        serde_json::json!({
            "v": 1,
            "rec": {"type": "daemon_started", "ts": "1970-01-01T00:00:00Z", "pid": 7}
        })
    );
}

#[test]
fn a_death_at_any_step_of_a_compaction_loses_no_live_record() {
    let old = [1, 2, 3, 4, 5, 6];
    for (at, left, records, archives) in [
        (CompactionFailure::DeathAfterWrite, 1, old.as_slice(), 0),
        (CompactionFailure::DeathAfterLink, 2, &old, 0),
        (CompactionFailure::DeathAfterRename, 1, &[2, 5], 1),
    ] {
        for torn in [false, true] {
            let state = tempdir().unwrap();
            let path = state.path().join(LEDGER);
            let (mut ledger, _) = Ledger::open(state.path()).unwrap();
            for pid in old {
                ledger.append(started(pid)).unwrap();
            }
            let before = fs::read(&path).unwrap();
            ledger.fail_next_compaction(at);
            keep_started(&mut ledger, &[2, 5]).unwrap_err();
            drop(ledger);
            assert_eq!(beside(state.path()).len(), left, "{at:?}: what death left");
            if torn {
                let mut file = OpenOptions::new().append(true).open(&path).unwrap();
                file.write_all(b"{\"v\":1,\"rec\":{").unwrap();
            }

            let expected: Vec<_> = records.iter().copied().map(started).collect();
            let (mut ledger, replayed) = Ledger::open(state.path()).unwrap();
            assert_eq!(replayed, expected, "{at:?} {torn}");
            assert_eq!(ledger.torn_lines(), u64::from(torn), "{at:?}");
            let kept = beside(state.path());
            assert_eq!(kept.len(), archives, "{at:?} {torn}: {kept:?}");
            for archive in kept {
                let archived = fs::read(state.path().join(archive)).unwrap();
                assert!(archived.starts_with(&before), "{at:?} {torn}");
            }

            ledger.append(started(7)).unwrap();
            keep_started(&mut ledger, &[7]).unwrap().unwrap();
            drop(ledger);
            assert_eq!(Ledger::open(state.path()).unwrap().1, [started(7)]);
        }
    }
}

#[test]
fn a_full_disk_leaves_the_ledger_as_it_was_and_open_for_appends() {
    check_full_disk(|ledger| ledger.fail_next_compaction(CompactionFailure::DiskFull));
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn a_full_disk_during_the_pending_write_or_archive_link_preserves_the_ledger() {
    fn fail_calls(case: &str, calls: [u32; 2]) {
        #[repr(C)]
        struct Instruction(u16, u8, u8, u32);
        #[repr(C)]
        struct Program {
            len: u16,
            filter: *const Instruction,
        }
        unsafe extern "C" {
            fn prctl(option: i32, ...) -> i32;
        }
        const PR_SET_NO_NEW_PRIVS: i32 = 38;
        const PR_SET_SECCOMP: i32 = 22;
        const SECCOMP_MODE_FILTER: usize = 2;
        const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
        const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
        const LOAD_SYSCALL: u16 = 0x20;
        const JUMP_IF_EQUAL: u16 = 0x15;
        const RETURN: u16 = 0x06;
        let no_space = u32::try_from(rustix::io::Errno::NOSPC.raw_os_error()).unwrap();
        let filter = [
            Instruction(LOAD_SYSCALL, 0, 0, 0),
            Instruction(JUMP_IF_EQUAL, 1, 0, calls[0]),
            Instruction(JUMP_IF_EQUAL, 0, 1, calls[1]),
            Instruction(RETURN, 0, 0, SECCOMP_RET_ERRNO | no_space),
            Instruction(RETURN, 0, 0, SECCOMP_RET_ALLOW),
        ];
        let program = Program {
            len: u16::try_from(filter.len()).unwrap(),
            filter: filter.as_ptr(),
        };
        // SAFETY: Linux copies the filter during prctl. Only this scoped thread gets it.
        unsafe {
            assert_eq!(
                prctl(PR_SET_NO_NEW_PRIVS, 1usize, 0usize, 0usize, 0usize),
                0,
                "{case}"
            );
            assert_eq!(
                prctl(
                    PR_SET_SECCOMP,
                    SECCOMP_MODE_FILTER,
                    &raw const program,
                    0usize,
                    0usize
                ),
                0,
                "{case}"
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    let (write, link, linkat) = (1, 86, 265);
    #[cfg(target_arch = "aarch64")]
    let (write, link, linkat) = (64, 37, 37);
    for (case, calls) in [
        ("pending write", [write, write]),
        ("archive link", [link, linkat]),
    ] {
        check_full_disk(|_| fail_calls(case, calls));
    }
}

fn check_full_disk(inject: impl FnOnce(&mut Ledger) + Send) {
    let state = tempdir().unwrap();
    let path = state.path().join(LEDGER);
    let (mut ledger, _) = Ledger::open(state.path()).unwrap();
    for pid in [1, 2, 3, 4] {
        ledger.append(started(pid)).unwrap();
    }
    let before = fs::read(&path).unwrap();
    let result = thread::scope(|scope| {
        scope
            .spawn(|| {
                inject(&mut ledger);
                keep_started(&mut ledger, &[1])
            })
            .join()
            .unwrap()
    });
    let Err(StoreError::Io(error)) = result else {
        panic!("expected an i/o error");
    };
    assert_eq!(error.kind(), std::io::ErrorKind::StorageFull);
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(beside(state.path()), [""; 0]);
    ledger.append(started(5)).unwrap();
    assert!(keep_started(&mut ledger, &[1, 5]).unwrap().is_some());
    drop(ledger);
    assert_eq!(
        Ledger::open(state.path()).unwrap().1,
        [started(1), started(5)]
    );
}

#[test]
fn the_newest_eight_archives_are_kept_and_files_of_other_names_are_not_touched() {
    let state = tempdir().unwrap();
    // The clock was ahead when this one was made.
    let ahead = "ledger.20991231T000000.000000000.0000000003.jsonl";
    let mine = ["ledger.before-upgrade.jsonl", "ledger.jsonl.1"];
    for name in [ahead].iter().chain(&mine) {
        fs::write(state.path().join(name), "").unwrap();
    }
    let (mut ledger, _) = Ledger::open(state.path()).unwrap();
    let mut made = vec![state.path().join(ahead)];
    for round in 0..10 {
        ledger.append(started(round)).unwrap();
        made.push(keep_started(&mut ledger, &[]).unwrap().unwrap());
        let mut expected: Vec<_> = made[made.len().saturating_sub(8)..]
            .iter()
            .map(|path| path.file_name().unwrap().to_str().unwrap().to_owned())
            .chain(mine.map(str::to_owned))
            .collect();
        expected.sort();
        assert_eq!(beside(state.path()), expected, "{round}");
    }
    drop(ledger);

    let extra = "ledger.20200101T000000.000000000.0000000000.jsonl";
    fs::write(state.path().join(extra), "").unwrap();
    drop(Ledger::open(state.path()).unwrap());
    let left = beside(state.path());
    assert_eq!(left.len(), 8 + mine.len(), "{left:?}");
    assert!(!left.contains(&extra.to_owned()));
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
        ledger.append(control(op, "r-2", "aspc")).unwrap();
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
    let last_limit = control("limit", "r-1", "dashboard");
    ledger
        .compact(|record| (*record == last_limit).then_some(Cow::Borrowed(record)))
        .unwrap()
        .unwrap();
    assert_eq!(ledger.last_applied("limit", "r-1"), Some(&last_limit));
    for (op, target) in [("cancel", "r-1"), ("limit", "r-2")] {
        assert_eq!(ledger.last_applied(op, target), None, "{op} {target}");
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
    for _ in 0..20 {
        ledger.append(&records[1]).unwrap();
    }
    ledger
        .compact(|record| {
            records[2..]
                .contains(record)
                .then_some(Cow::Borrowed(record))
        })
        .unwrap()
        .unwrap();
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

#[test]
fn an_id_is_free_again_once_no_record_names_it() {
    let finish = |id: &str| -> LedgerRecord {
        serde_json::from_value(serde_json::json!({
            "type": "request_finished", "ts": "1970-01-01T00:00:00Z",
            "result": {"type": "run_result", "proto": 1, "id": id, "outcome": "passed",
                "exit_code": 0, "waited_ms": 0, "wall_ms": 0, "peak_bytes": 0}
        }))
        .unwrap()
    };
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
    let names = |ledger: &Ledger, id: &str, job: &str| {
        let id = RequestId(id.into());
        let named = [
            ledger.names_request(&id),
            ledger.holds_finish(&id),
            ledger.names_job(&JobId(job.into())),
        ];
        named.map(u8::from)
    };
    let kept = queued("j-2", "r-2");
    let state = tempdir().unwrap();
    let (mut ledger, _) = Ledger::open(state.path()).unwrap();
    for record in [&queued("j-1", "r-1"), &finish("r-1"), &kept] {
        ledger.append(record).unwrap();
    }
    for reopened in [false, true] {
        if reopened {
            drop(ledger);
            (ledger, _) = Ledger::open(state.path()).unwrap();
        }
        assert_eq!(names(&ledger, "r-1", "j-1"), [1, 1, 1]);
        assert_eq!(names(&ledger, "r-2", "j-2"), [1, 0, 1]);
        assert_eq!(names(&ledger, "r-3", "j-3"), [0, 0, 0]);
    }
    ledger
        .compact(|record| (*record == kept).then_some(Cow::Borrowed(record)))
        .unwrap()
        .unwrap();
    assert_eq!(names(&ledger, "r-1", "j-1"), [0, 0, 0]);
    assert_eq!(names(&ledger, "r-2", "j-2"), [1, 0, 1]);
}
