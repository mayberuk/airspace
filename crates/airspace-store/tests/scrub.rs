use std::fs::{self, File};
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use airspace_store::{clear_stored_environments, stored_environments};
use serde_json::{Value, json};
use tempfile::tempdir;

const SECRET: &str = "s3cret-value";

fn frame(rec: &Value) -> String {
    format!("{}\n", json!({"v": 1, "rec": rec}))
}

fn queued(job: &str, env: &Value) -> Value {
    json!({"type": "job_queued", "ts": "1970-01-01T00:00:00Z",
        "job": {"id": job, "request": "r-1", "kind": "run", "argv": ["true"], "cwd": "/",
            "env": env, "threads": {"min": 1, "max": 2}, "mem_bytes": 7,
            "preemptible": false, "rerunnable": true, "label": "unit", "client": null,
            "repo": null, "repo_name": null, "gate": null, "step": null, "shard": null,
            "seed": 9}})
}

fn started() -> String {
    frame(&json!({"type": "daemon_started", "ts": "1970-01-01T00:00:00Z", "pid": 1}))
}

fn old_job(job: &str) -> String {
    frame(&queued(job, &json!({"TOKEN": SECRET, "HOME": "/h"})))
}

fn submitted(env: &Value) -> Value {
    json!({"type": "request_submitted", "ts": "1970-01-01T00:00:00Z", "id": "r-3",
        "rejoin_ms": 1200, "request": {"type": "submit_run", "id": "r-3", "argv": ["true"],
            "cwd": "/work", "env": env, "threads": {"min": 1, "max": 2}, "mem_bytes": 7,
            "label": "unit", "fail_fast": true, "preemptible": false}})
}

fn frames(path: &Path) -> Vec<Value> {
    let text = fs::read_to_string(path).unwrap();
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn cleared(job: &str) -> Value {
    json!({"v": 1, "rec": queued(job, &json!({}))})
}

#[test]
fn every_ledger_file_is_cleared_and_nothing_else_is_touched() {
    let state = tempdir().unwrap();
    let path = |name: &str| state.path().join(name);
    let torn = r#"{"v":1,"rec":{"type":"job_que"#;
    let live = format!("{}{}{}{torn}", started(), old_job("j-1"), old_job("j-2"));
    fs::write(path("ledger.jsonl"), &live).unwrap();
    fs::set_permissions(path("ledger.jsonl"), fs::Permissions::from_mode(0o640)).unwrap();
    fs::write(
        path("ledger.jsonl.1"),
        frame(&submitted(&json!({"TOKEN": SECRET, "HOME": "/work"}))) + &old_job("j-3"),
    )
    .unwrap();
    fs::write(
        path("ledger.20260101T000000.000000000.0000000000.jsonl"),
        old_job("j-4"),
    )
    .unwrap();
    let clean = format!("{}{}", started(), frame(&queued("j-5", &json!({}))));
    fs::write(path("ledger.kept.jsonl"), &clean).unwrap();
    for other in ["waits.jsonl", "ledger.pending"] {
        fs::write(path(other), old_job("j-6")).unwrap();
    }
    let clean_inode = fs::metadata(path("ledger.kept.jsonl")).unwrap().ino();
    let mut before = File::open(path("ledger.jsonl")).unwrap();

    assert_eq!(stored_environments(state.path()).unwrap(), (5, 3));
    assert_eq!(fs::read_to_string(path("ledger.jsonl")).unwrap(), live);
    assert_eq!(clear_stored_environments(state.path()).unwrap(), (5, 3));

    let text = fs::read_to_string(path("ledger.jsonl")).unwrap();
    let (whole, last) = text.rsplit_once('\n').unwrap();
    assert_eq!(last, torn);
    assert!(whole.starts_with(&started()), "{whole}");
    let rows: Vec<Value> = whole
        .lines()
        .skip(1)
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows, [cleared("j-1"), cleared("j-2")]);
    assert_eq!(
        frames(&path("ledger.jsonl.1")),
        [
            json!({"v": 1, "rec": submitted(&json!({}))}),
            cleared("j-3")
        ]
    );
    assert_eq!(
        frames(&path("ledger.20260101T000000.000000000.0000000000.jsonl")),
        [cleared("j-4")]
    );
    let mode = fs::metadata(path("ledger.jsonl"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o640);
    let mut old = String::new();
    before.read_to_string(&mut old).unwrap();
    assert_eq!(old, live, "the old file was written in place");
    assert_eq!(
        fs::metadata(path("ledger.kept.jsonl")).unwrap().ino(),
        clean_inode
    );
    for other in ["waits.jsonl", "ledger.pending"] {
        assert_eq!(fs::read_to_string(path(other)).unwrap(), old_job("j-6"));
    }
    assert_eq!(fs::read_dir(state.path()).unwrap().count(), 6);
    assert_eq!(stored_environments(state.path()).unwrap(), (0, 0));
    assert_eq!(clear_stored_environments(state.path()).unwrap(), (0, 0));
}

#[test]
fn a_frame_that_does_not_decode_leaves_its_file_alone_and_names_it() {
    let another_version = format!("{}\n", json!({"v": 9, "rec": queued("j-9", &json!({}))}));
    let wrong_type = format!(
        "{}\n",
        json!({"v": 1, "rec": {"type": "daemon_started", "ts": "1970-01-01T00:00:00Z", "pid": SECRET}})
    );
    for bad in [another_version, wrong_type] {
        let state = tempdir().unwrap();
        let broken = format!("{}{bad}", old_job("j-1"));
        fs::write(state.path().join("ledger.jsonl.1"), &broken).unwrap();
        fs::write(state.path().join("ledger.jsonl"), old_job("j-2")).unwrap();

        for error in [
            stored_environments(state.path()).unwrap_err(),
            clear_stored_environments(state.path()).unwrap_err(),
        ] {
            let text = error.to_string();
            assert!(
                text.contains("ledger.jsonl.1: line 2 does not decode"),
                "{text}"
            );
            assert!(!text.contains(SECRET), "{text}");
        }
        let kept = fs::read_to_string(state.path().join("ledger.jsonl.1")).unwrap();
        assert_eq!(kept, broken);
        assert_eq!(frames(&state.path().join("ledger.jsonl")), [cleared("j-2")]);
        assert_eq!(fs::read_dir(state.path()).unwrap().count(), 2);
    }
}

#[test]
fn an_archive_that_is_the_live_file_is_counted_once_and_keeps_no_value() {
    let state = tempdir().unwrap();
    let live = state.path().join("ledger.jsonl");
    let twin = state
        .path()
        .join("ledger.20260101T000000.000000000.0000000000.jsonl");
    fs::write(&live, old_job("j-1")).unwrap();
    fs::hard_link(&live, &twin).unwrap();

    assert_eq!(stored_environments(state.path()).unwrap(), (1, 1));
    assert_eq!(clear_stored_environments(state.path()).unwrap(), (1, 1));

    assert_eq!(frames(&live), [cleared("j-1")]);
    assert!(!twin.exists());
}

#[test]
fn a_corrupt_live_file_and_its_linked_archive_are_both_kept_and_named() {
    let state = tempdir().unwrap();
    let live = state.path().join("ledger.jsonl");
    let archive = state
        .path()
        .join("ledger.20260101T000000.000000000.0000000000.jsonl");
    let broken = old_job("j-1") + &format!("{{\"v\":1,\"rec\":\"{SECRET}\"}}\n");
    fs::write(&live, &broken).unwrap();
    fs::hard_link(&live, &archive).unwrap();

    let error = clear_stored_environments(state.path())
        .unwrap_err()
        .to_string();

    for path in [&live, &archive] {
        assert!(
            error.contains(&format!("{}: line 2 does not decode", path.display())),
            "{error}"
        );
        assert_eq!(fs::read_to_string(path).unwrap(), broken);
    }
    assert!(!error.contains(SECRET), "{error}");
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod interrupted_rewrite {
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::Command;

    use super::*;

    #[test]
    fn a_process_killed_at_sync_or_rename_leaves_the_original_ledger() {
        for at in ["sync", "rename"] {
            let root = tempdir().unwrap();
            let state = root.path().join("state");
            fs::create_dir(&state).unwrap();
            let path = state.join("ledger.jsonl");
            let before = started() + &old_job("j-1") + &old_job("j-2");
            fs::write(&path, &before).unwrap();

            let result = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "interrupted_rewrite::rewrite_child"])
                .current_dir(root.path())
                .env("AIRSPACE_STATE_DIR", &state)
                .env("AIRSPACE_SOCKET", root.path().join("socket"))
                .env("AIRSPACE_CONFIG", root.path().join("machine.toml"))
                .env("AIRSPACE_TEST_KILL_REWRITE_AT", at)
                .output()
                .unwrap();

            assert_eq!(result.status.signal(), Some(31), "{at}: {result:?}");
            assert_eq!(fs::read_to_string(&path).unwrap(), before, "{at}");
        }
    }

    #[test]
    fn rewrite_child() {
        let Ok(at) = std::env::var("AIRSPACE_TEST_KILL_REWRITE_AT") else {
            return;
        };
        let state = std::env::var_os("AIRSPACE_STATE_DIR").unwrap();
        #[cfg(target_arch = "x86_64")]
        let (fsync, renames) = (74, [82, 264, 316]);
        #[cfg(target_arch = "aarch64")]
        let (fsync, renames) = (82, [38, 38, 276]);
        let syscalls = match at.as_str() {
            "sync" => [fsync; 3],
            "rename" => renames,
            _ => panic!("unknown interruption point: {at}"),
        };

        kill_at_syscall(syscalls);
        clear_stored_environments(Path::new(&state)).unwrap();
        panic!("rewrite reached neither configured interruption point: {at}");
    }

    fn kill_at_syscall(syscalls: [u32; 3]) {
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
        const PR_SET_DUMPABLE: i32 = 4;
        const PR_SET_NO_NEW_PRIVS: i32 = 38;
        const PR_SET_SECCOMP: i32 = 22;
        const SECCOMP_MODE_FILTER: usize = 2;
        const KILL_PROCESS: u32 = 0x8000_0000;
        const ALLOW: u32 = 0x7fff_0000;
        const LOAD_SYSCALL: u16 = 0x20;
        const JUMP_IF_EQUAL: u16 = 0x15;
        const RETURN: u16 = 0x06;
        let filter = [
            Instruction(LOAD_SYSCALL, 0, 0, 0),
            Instruction(JUMP_IF_EQUAL, 2, 0, syscalls[0]),
            Instruction(JUMP_IF_EQUAL, 1, 0, syscalls[1]),
            Instruction(JUMP_IF_EQUAL, 0, 1, syscalls[2]),
            Instruction(RETURN, 0, 0, KILL_PROCESS),
            Instruction(RETURN, 0, 0, ALLOW),
        ];
        let program = Program {
            len: u16::try_from(filter.len()).unwrap(),
            filter: filter.as_ptr(),
        };
        // The child installs the filter on its rewrite thread and Linux copies it during prctl.
        unsafe {
            assert_eq!(prctl(PR_SET_DUMPABLE, 0usize, 0usize, 0usize, 0usize), 0);
            assert_eq!(
                prctl(PR_SET_NO_NEW_PRIVS, 1usize, 0usize, 0usize, 0usize),
                0
            );
            assert_eq!(
                prctl(
                    PR_SET_SECCOMP,
                    SECCOMP_MODE_FILTER,
                    &raw const program,
                    0usize,
                    0usize
                ),
                0
            );
        }
    }
}

#[test]
fn a_state_folder_that_is_not_there_holds_nothing() {
    let root = tempdir().unwrap();
    let state = root.path().join("state");

    assert_eq!(stored_environments(&state).unwrap(), (0, 0));
    assert_eq!(clear_stored_environments(&state).unwrap(), (0, 0));
    assert!(!state.exists());
}
