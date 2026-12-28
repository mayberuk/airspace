mod sim_support;

use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::{MetadataExt as _, symlink};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use airspace_decl::repo_key;
use airspace_engine::Engine;
use airspace_host::Clock;
use airspace_model::{ClassKey, RequestId};
use airspace_proto::{Guard, Outcome, Request, Response};
use airspace_store::Estimates;
use sim_support::{KeptInputs, Sim, control};

const REPORT: &str = "report = '.junit/{shard}-{shards}-{threads}.xml'";
const XML: &str = r#"<testsuite><testcase file="b.case" time="36"/><testcase file="a.case" time="4"/><testcase file="other.case" time="99"/></testsuite>"#;

fn declare(sim: &Sim, settings: &str, names: &[&str]) {
    sim.declaration(&format!(
        "version = 1\n[steps.unit]\nrun = 'test {{units}}'\ndir = 'tests'\nunits = ['*.case']\n{settings}\n[gates]\ndefault = ['unit']\n"
    ));
    let dir = sim.repo.join("tests");
    fs::create_dir_all(dir.join(".junit")).unwrap();
    for name in names {
        fs::write(dir.join(name), "").unwrap();
    }
}

fn plan(engine: &mut Engine, id: &RequestId) -> Vec<(Vec<String>, u64)> {
    let Response::GateDetail(detail) = control(engine, Request::GateDetail { id: id.to_string() })
    else {
        panic!("expected gate detail")
    };
    detail
        .shards
        .into_iter()
        .map(|s| (s.units, s.estimate_ms.unwrap()))
        .collect()
}

fn submit(sim: &Sim, engine: &mut Engine) -> RequestId {
    let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(engine, 1);
    id
}

fn finish(sim: &Sim, engine: &mut Engine, id: &RequestId, ms: u64, code: i32) {
    sim.clock.advance(Duration::from_millis(ms));
    for pid in sim.spawner.running() {
        sim.finish(pid, code);
    }
    let start = Instant::now();
    loop {
        sim.tick(engine, 0);
        let Response::GateDetail(detail) =
            control(engine, Request::GateDetail { id: id.to_string() })
        else {
            panic!("expected gate detail")
        };
        if let Some(result) = detail.result {
            assert_eq!(result.exit_code, code);
            assert_eq!(
                result.outcome,
                if code == 0 {
                    Outcome::Passed
                } else {
                    Outcome::Failed
                }
            );
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "gate did not finish"
        );
        std::thread::yield_now();
    }
}

fn write_report(sim: &Sim, path: &Path, xml: &str) {
    fs::write(path, xml).unwrap();
    fs::File::open(path)
        .unwrap()
        .set_modified(sim.clock.wall() + Duration::from_millis(1))
        .unwrap();
}

fn origin(sim: &Sim, user: &str) {
    fs::create_dir(sim.repo.join(".git")).unwrap();
    fs::write(
        sim.repo.join(".git/config"),
        format!("[remote \"origin\"]\nurl = https://{user}@example.com/team/project.git\n"),
    )
    .unwrap();
}

fn check_files(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            check_files(&path);
        } else if path.is_file() {
            let Some(data) = sim_support::read_listed(&path) else {
                continue;
            };
            assert!(
                !String::from_utf8_lossy(&data).contains("secret-fixture"),
                "{}",
                path.display()
            );
        }
    }
}

#[test]
fn report_survives_a_restart_and_guides_the_first_run_in_another_clone() {
    let mut sim = Sim::new("", None);
    origin(&sim, "runner:secret-fixture");
    let key = repo_key(&sim.repo);
    let mut previous = Estimates::load(&sim.state).unwrap();
    previous.record_exact(&key, "unit", "a.case", 7_000);
    previous.record_exact(&key, "unit", "b.case", 3_000);
    previous.save().unwrap();
    declare(&sim, REPORT, &["a.case", "b.case"]);
    let inputs = Arc::<KeptInputs>::default();
    let mut engine = sim.open_keeping(&inputs);
    let id = submit(&sim, &mut engine);
    assert_eq!(
        plan(&mut engine, &id),
        [(vec!["a.case".into(), "b.case".into()], 10_000)]
    );
    write_report(&sim, &sim.repo.join("tests/.junit/1-1-1.xml"), XML);
    sim.declaration("version = 1");
    fs::write(
        sim.repo.join(".git/config"),
        "[remote \"origin\"]\nurl = https://example.com/other\n",
    )
    .unwrap();
    drop(engine);
    let mut engine = sim.open_keeping(&inputs);
    let _client = engine.attach(id.clone(), None).unwrap();
    finish(&sim, &mut engine, &id, 40_000, 0);
    sim.tick(&mut engine, 5000);
    drop(engine);
    let estimates = Estimates::load(&sim.state).unwrap();
    assert_eq!(
        estimates.unit_duration(&key, "unit", "b.case"),
        Some(36_000)
    );
    assert_eq!(estimates.unit_duration(&key, "unit", "a.case"), Some(4_000));
    assert_eq!(estimates.unit_duration(&key, "unit", "other.case"), None);
    assert_eq!(
        estimates.peaks(&ClassKey {
            repo: key,
            tool: "test".into()
        }),
        [131_072]
    );
    check_files(&sim.state);

    sim.repo = sim.dir.path().join("clone");
    fs::create_dir(&sim.repo).unwrap();
    origin(&sim, "another");
    declare(&sim, REPORT, &["a.case", "b.case"]);
    let mut engine = sim.open();
    let second = submit(&sim, &mut engine);
    assert_eq!(
        plan(&mut engine, &second),
        [
            (vec!["b.case".into()], 36_000),
            (vec!["a.case".into()], 4_000)
        ]
    );
}

#[test]
fn forty_seconds_of_a_hundred_and_fifty_are_planned_first_on_the_second_run() {
    let sim = Sim::new("", None);
    let names = [
        "a.case", "b.case", "c.case", "d.case", "e.case", "f.case", "g.case", "h.case", "i.case",
        "j.case", "k.case", "z.case",
    ];
    declare(&sim, &format!("{REPORT}\nshards = 1"), &names);
    let mut engine = sim.open();
    let id = submit(&sim, &mut engine);
    let mut xml = String::from("<testsuite>");
    for file in &names[..11] {
        write!(xml, r#"<testcase file="{file}" time="10"/>"#).unwrap();
    }
    xml.push_str(r#"<testcase file="z.case" time="40"/></testsuite>"#);
    write_report(&sim, &sim.repo.join("tests/.junit/1-1-1.xml"), &xml);
    finish(&sim, &mut engine, &id, 150_000, 0);
    declare(&sim, REPORT, &names);
    let second = submit(&sim, &mut engine);
    let batches = plan(&mut engine, &second);
    assert_eq!(batches[0], (vec!["z.case".into()], 40_000));
    assert_eq!(batches.iter().map(|(_, ms)| ms).sum::<u64>(), 150_000);
}

#[test]
fn each_shard_reads_only_its_own_files_including_a_report_exactly_at_the_limit() {
    let sim = Sim::new("", None);
    declare(
        &sim,
        "report = '{repo}/tests/.junit/{shard}-{shards}-{threads}.xml'\nshards = 2",
        &["a.case", "b.case"],
    );
    let mut engine = sim.open();
    let id = submit(&sim, &mut engine);
    let reports = sim.repo.join("tests/.junit");
    let mut xml = XML.replace("36", "98").into_bytes();
    xml.resize(32 * 1024 * 1024, b' ');
    write_report(
        &sim,
        &reports.join("1-2-1.xml"),
        std::str::from_utf8(&xml).unwrap(),
    );
    write_report(
        &sim,
        &reports.join("2-2-1.xml"),
        &XML.replace("time=\"4\"", "time=\"97\""),
    );
    finish(&sim, &mut engine, &id, 15_000, 0);
    let next = submit(&sim, &mut engine);
    assert_eq!(
        plan(&mut engine, &next),
        [
            (vec!["b.case".into()], 36_000),
            (vec!["a.case".into()], 4_000),
        ]
    );
}

#[test]
fn missing_report_without_units_explains_the_fallback_and_preserves_the_verdict() {
    let sim = Sim::new("", None);
    sim.declaration("version = 1\n[steps.unit]\nrun = 'test'\nreport = 'missing.xml'\n[gates]\ndefault = ['unit']\n");
    let mut engine = sim.open();
    let id = submit(&sim, &mut engine);
    finish(&sim, &mut engine, &id, 500, 0);
    let Response::Why { waits, .. } = control(&mut engine, Request::Why { id: id.to_string() })
    else {
        panic!("expected why")
    };
    assert!(
        waits.iter().any(|row| row.step.as_deref() == Some("unit")
            && row.reason == "report"
            && row.detail.contains("missing")
            && row.detail.contains("wall time")),
        "{waits:?}"
    );
}

#[test]
fn unusable_reports_explain_the_fallback_and_preserve_the_verdict() {
    for (case, reason) in [
        ("missing", "missing"),
        ("unreadable", "could not be read"),
        ("old", "older"),
        ("equal", "older"),
        ("large", "32 MiB"),
        ("directory", "regular file"),
        ("pipe", "regular file"),
        ("outside", "outside"),
        ("parent", "outside"),
        ("xml", "invalid XML"),
        ("xml-passing", "invalid XML"),
        ("absolute", "outside"),
        ("unmatched", "no matching"),
    ] {
        let sim = Sim::new("", None);
        let report = if case == "absolute" {
            "report = '{tmpdir}/results.xml'"
        } else {
            REPORT
        };
        declare(&sim, report, &["a.case"]);
        let mut engine = sim.open();
        let id = submit(&sim, &mut engine);
        let path = sim.repo.join("tests/.junit/1-1-1.xml");
        match case {
            "old" | "equal" => {
                fs::write(&path, XML).unwrap();
                let age = if case == "old" {
                    Duration::from_secs(1)
                } else {
                    Duration::ZERO
                };
                fs::File::open(path)
                    .unwrap()
                    .set_modified(sim.clock.wall() - age)
                    .unwrap();
            }
            "large" => {
                fs::write(&path, XML).unwrap();
                fs::File::options()
                    .write(true)
                    .open(path)
                    .unwrap()
                    .set_len(32 * 1024 * 1024 + 1)
                    .unwrap();
            }
            "outside" | "parent" => {
                let out = sim.dir.path().join("1-1-1.xml");
                write_report(&sim, &out, XML);
                if case == "parent" {
                    fs::rename(path.parent().unwrap(), sim.repo.join("old")).unwrap();
                    symlink(sim.dir.path(), path.parent().unwrap()).unwrap();
                } else {
                    symlink(out, path).unwrap();
                }
            }
            "unreadable" => {
                fs::rename(path.parent().unwrap(), sim.repo.join("old")).unwrap();
                fs::write(path.parent().unwrap(), "").unwrap();
            }
            "directory" => fs::create_dir(path).unwrap(),
            "pipe" => rustix::fs::mkfifoat(rustix::fs::CWD, path, rustix::fs::Mode::RUSR).unwrap(),
            "xml" | "xml-passing" => write_report(&sim, &path, "<testsuite>"),
            "unmatched" => write_report(&sim, &path, "<testsuite/>"),
            "missing" | "absolute" => {}
            _ => unreachable!(),
        }
        finish(&sim, &mut engine, &id, 13_000, i32::from(case == "xml"));
        let Response::Why { waits, .. } = control(&mut engine, Request::Why { id: id.to_string() })
        else {
            panic!("expected why")
        };
        assert!(
            waits.iter().any(|row| row.step.as_deref() == Some("unit")
                && row.shard == Some(1)
                && row.detail.contains(reason)),
            "{case}: {waits:?}"
        );
        if case == "parent" {
            fs::rename(sim.repo.join("tests/.junit"), sim.repo.join("outside-link")).unwrap();
        }
        let next = submit(&sim, &mut engine);
        assert_eq!(
            plan(&mut engine, &next),
            [(vec!["a.case".into()], 13_000)],
            "{case}"
        );
    }
}

fn wait_for_snapshot(sim: &Sim, name: &str, expected: u64) {
    let key = repo_key(&sim.repo);
    let start = Instant::now();
    loop {
        let estimates = Estimates::load(&sim.state).unwrap();
        if estimates.unit_duration(&key, "unit", name) == Some(expected) {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "missing {name}");
        std::thread::yield_now();
    }
}

#[test]
fn a_burst_is_saved_together_and_a_restart_loses_only_the_unsaved_tail() {
    use rustix::fs::inotify;
    let sim = Sim::new("[gate]\nmax_shards = 100\n", None);
    declare(&sim, "", &["first.case"]);
    let mut engine = sim.open();
    let first = submit(&sim, &mut engine);
    finish(&sim, &mut engine, &first, 100, 0);
    let path = sim.state.join("estimates.json");
    wait_for_snapshot(&sim, "first.case", 100);
    let watch =
        inotify::init(inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC).unwrap();
    inotify::add_watch(&watch, &sim.state, inotify::WatchFlags::MOVED_TO).unwrap();
    let mut buffer = [std::mem::MaybeUninit::uninit(); 4096];
    let mut events = inotify::Reader::new(watch, &mut buffer);
    let mut replacements = || {
        let mut count = 0;
        loop {
            match events.next() {
                Ok(event) => {
                    assert!(!event.events().contains(inotify::ReadFlags::QUEUE_OVERFLOW));
                    if event.file_name() == Some(c"estimates.json") {
                        count += 1;
                    }
                }
                Err(rustix::io::Errno::AGAIN) => return count,
                Err(error) => panic!("watching estimates: {error}"),
            }
        }
    };
    let original = fs::File::open(&path).unwrap();
    let start = sim.clock.now_ms();
    let mut files: Vec<_> = (1..100).map(|i| format!("{i}.case")).collect();
    files.push("first.case".into());
    declare(
        &sim,
        "shards = 100",
        &files.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    let burst = submit(&sim, &mut engine);
    assert_eq!(plan(&mut engine, &burst).len(), 100);
    while !sim.spawner.running().is_empty() {
        sim.clock.advance(Duration::from_millis(2));
        for pid in sim.spawner.running() {
            sim.finish(pid, 0);
        }
        sim.tick(&mut engine, 0);
        assert!(sim.clock.now_ms() - start < 1000);
    }
    assert_eq!(sim.spawner.spawns().len(), 101);
    sim.tick(&mut engine, 4999 - (sim.clock.now_ms() - start));
    assert_eq!(
        fs::metadata(&path).unwrap().ino(),
        original.metadata().unwrap().ino()
    );
    assert_eq!(replacements(), 0);
    sim.tick(&mut engine, 1);
    wait_for_snapshot(&sim, "first.case", 2);
    sim.tick(&mut engine, 1000);
    assert_eq!(sim.clock.now_ms() - start, 6_000);
    let saved = Estimates::load(&sim.state).unwrap();
    assert_eq!(replacements(), 1);
    assert_ne!(
        fs::metadata(&path).unwrap().ino(),
        original.metadata().unwrap().ino()
    );
    let key = repo_key(&sim.repo);
    for name in files {
        assert_eq!(saved.unit_duration(&key, "unit", &name), Some(2), "{name}");
    }

    sim.declaration("version = 1\n[steps.unit]\nrun = 'test {units}'\ndir = 'tests'\nunits = ['first.case']\n[gates]\ndefault = ['unit']\n");
    let last = submit(&sim, &mut engine);
    finish(&sim, &mut engine, &last, 99, 0);
    drop(engine);
    let mut engine = sim.open();
    let after = submit(&sim, &mut engine);
    assert_eq!(plan(&mut engine, &after), [(vec!["first.case".into()], 2)]);
}

#[test]
fn a_later_save_cycle_keeps_measurements_older_than_five_seconds_after_restart() {
    let sim = Sim::new("", None);
    declare(&sim, "", &["a.case"]);
    let mut engine = sim.open();
    for ms in [100, 200] {
        let id = submit(&sim, &mut engine);
        finish(&sim, &mut engine, &id, ms, 0);
        wait_for_snapshot(&sim, "a.case", ms);
        if ms == 100 {
            sim.tick(&mut engine, 5_000);
        }
    }
    let pending = submit(&sim, &mut engine);
    finish(&sim, &mut engine, &pending, 300, 0);
    let measured = sim.clock.now_ms();
    sim.tick(&mut engine, 4_699);
    let last = submit(&sim, &mut engine);
    finish(&sim, &mut engine, &last, 400, 0);
    assert!(sim.clock.now_ms() - measured > 5_000);
    drop(engine);
    let mut engine = sim.open();
    let after = submit(&sim, &mut engine);
    assert_eq!(plan(&mut engine, &after), [(vec!["a.case".into()], 300)]);
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod interrupted_save {
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::Command;

    use super::*;

    #[test]
    fn restart_at_replacement_loads_the_last_complete_snapshot() {
        let sim = Sim::new("", None);
        declare(&sim, "", &["a.case"]);
        let result = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "interrupted_save::writer"])
            .current_dir(sim.dir.path())
            .env("TMPDIR", sim.dir.path())
            .env("AIRSPACE_STATE_DIR", &sim.state)
            .env("AIRSPACE_SOCKET", sim.dir.path().join("socket"))
            .env("AIRSPACE_CONFIG", &sim.config)
            .env("AIRSPACE_TEST_INTERRUPT_ESTIMATES", "1")
            .output()
            .unwrap();
        assert_eq!(result.status.signal(), Some(31), "{result:?}");
        let pending = fs::read_dir(&sim.state)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "tmp"))
            .expect("the new snapshot must have reached rename");
        let snapshot: serde_json::Value =
            serde_json::from_slice(&fs::read(pending).unwrap()).unwrap();
        assert_eq!(
            snapshot["unit_ms"][repo_key(&sim.repo)]["unit"]["a.case"],
            200
        );
        assert_eq!(
            fs::read(sim.state.join("estimates.json")).unwrap(),
            fs::read(sim.dir.path().join("before")).unwrap()
        );
        let mut engine = sim.open();
        let next = submit(&sim, &mut engine);
        assert_eq!(plan(&mut engine, &next), [(vec!["a.case".into()], 100)]);
    }

    #[test]
    fn writer() {
        if std::env::var_os("AIRSPACE_TEST_INTERRUPT_ESTIMATES").is_none() {
            return;
        }
        let mut sim = Sim::new("", None);
        sim.repo = std::env::current_dir().unwrap().join("repo");
        sim.state = std::env::var_os("AIRSPACE_STATE_DIR").unwrap().into();
        let mut engine = sim.open();
        let first = submit(&sim, &mut engine);
        finish(&sim, &mut engine, &first, 100, 0);
        wait_for_snapshot(&sim, "a.case", 100);
        fs::copy(sim.state.join("estimates.json"), "before").unwrap();
        let next = submit(&sim, &mut engine);
        finish(&sim, &mut engine, &next, 200, 0);
        interrupt_at_rename();
        sim.tick(&mut engine, 5_000);
        drop(engine);
        panic!("the snapshot was never replaced");
    }

    fn interrupt_at_rename() {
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

        #[cfg(target_arch = "x86_64")]
        let syscalls = [82, 264, 316];
        #[cfg(target_arch = "aarch64")]
        let syscalls = [38, 38, 276];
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
        // Linux copies the filter during prctl. The next snapshot writer inherits it from this thread.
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
fn timing_report_cannot_reopen_a_finished_gate_for_cancellation() {
    let sim = Sim::new("", None);
    declare(&sim, REPORT, &["a.case"]);
    let mut engine = sim.open();
    let id = submit(&sim, &mut engine);
    write_report(&sim, &sim.repo.join("tests/.junit/1-1-1.xml"), XML);
    sim.finish(1000, 0);
    assert!(matches!(
        engine.cancel(&id),
        Err(airspace_engine::EngineError::TooLate(Outcome::Passed))
    ));
    finish(&sim, &mut engine, &id, 0, 0);
}

#[test]
fn timing_report_preserves_a_pre_deadline_exit_during_recovery() {
    let sim = Sim::new("", None);
    declare(&sim, REPORT, &["a.case"]);
    let inputs = Arc::<KeptInputs>::default();
    let mut engine = sim.open_keeping(&inputs);
    let mut request = sim.gate(Guard::Off);
    let Request::SubmitGate { deadline_ms, .. } = &mut request else {
        unreachable!()
    };
    *deadline_ms = Some(100);
    let id = engine.submit_gate(request).unwrap();
    sim.tick(&mut engine, 1);
    drop(engine);
    write_report(&sim, &sim.repo.join("tests/.junit/1-1-1.xml"), XML);
    sim.clock.advance(Duration::from_millis(98));
    sim.finish(1000, 0);
    sim.clock.advance(Duration::from_millis(2));
    let mut engine = sim.open_keeping(&inputs);
    finish(&sim, &mut engine, &id, 0, 0);
}

#[test]
fn timing_report_leaves_only_unaccounted_wall_time_for_missing_files() {
    let sim = Sim::new("", None);
    declare(&sim, REPORT, &["a.case", "b.case"]);
    let mut engine = sim.open();
    let id = submit(&sim, &mut engine);
    write_report(
        &sim,
        &sim.repo.join("tests/.junit/1-1-1.xml"),
        r#"<testsuite><testcase file="b.case" time="36"/></testsuite>"#,
    );
    finish(&sim, &mut engine, &id, 40_000, 0);
    drop(engine);
    let estimates = Estimates::load(&sim.state).unwrap();
    let key = repo_key(&sim.repo);
    assert_eq!(
        estimates.unit_duration(&key, "unit", "b.case"),
        Some(36_000)
    );
    let missing = estimates.stored_unit(&key, "unit", "a.case").unwrap();
    assert_eq!(
        (missing.time, missing.alone),
        (Duration::from_secs(4), false)
    );
}

#[test]
fn timing_estimates_survive_local_exit_between_saves() {
    let sim = Sim::new("", None);
    declare(&sim, "shards = 2", &["a.case", "b.case"]);
    let mut deps = sim.deps();
    deps.in_process = true;
    let mut engine = Engine::open(deps).unwrap();
    let id = submit(&sim, &mut engine);
    sim.clock.advance(Duration::from_secs(1));
    sim.finish(1000, 0);
    sim.tick(&mut engine, 0);
    finish(&sim, &mut engine, &id, 2_000, 0);
    drop(engine);
    let estimates = Estimates::load(&sim.state).unwrap();
    let key = repo_key(&sim.repo);
    assert_eq!(estimates.unit_duration(&key, "unit", "a.case"), Some(1_000));
    assert_eq!(estimates.unit_duration(&key, "unit", "b.case"), Some(3_000));
}

#[test]
fn a_zero_time_plan_shares_wall_time_equally_and_separates_the_files() {
    let sim = Sim::new("", None);
    declare(&sim, "", &["a.case", "b.case"]);
    fs::create_dir(&sim.state).unwrap();
    fs::write(sim.state.join("estimates.json"), serde_json::json!({
        "peaks": {}, "unit_ms": { (sim.repo.display().to_string()): { "unit": {"a.case": 0, "b.case": 0} } }
    }).to_string()).unwrap();
    let mut engine = sim.open();
    let first = submit(&sim, &mut engine);
    assert_eq!(
        plan(&mut engine, &first),
        [(vec!["a.case".into(), "b.case".into()], 0)]
    );
    finish(&sim, &mut engine, &first, 100, 0);
    let next = submit(&sim, &mut engine);
    assert_eq!(
        plan(&mut engine, &next),
        [(vec!["a.case".into()], 50), (vec!["b.case".into()], 50)]
    );
}

fn seed_legacy_times(sim: &Sim) {
    fs::create_dir(&sim.state).unwrap();
    fs::write(
        sim.state.join("estimates.json"),
        serde_json::json!({
            "peaks": {}, "unit_ms": { (sim.repo.display().to_string()): { "unit": {"a.case": 1000, "b.case": 3000} } }
        })
        .to_string(),
    )
    .unwrap();
}

#[test]
fn a_new_measurement_replaces_only_its_own_legacy_time() {
    let sim = Sim::new("", None);
    seed_legacy_times(&sim);
    declare(&sim, "", &["a.case"]);
    let mut engine = sim.open();
    let first = submit(&sim, &mut engine);
    assert_eq!(plan(&mut engine, &first), [(vec!["a.case".into()], 1_000)]);
    finish(&sim, &mut engine, &first, 9_000, 0);
    drop(engine);
    declare(&sim, "", &["a.case", "b.case"]);
    let mut engine = sim.open();
    let next = submit(&sim, &mut engine);
    assert_eq!(
        plan(&mut engine, &next),
        [
            (vec!["a.case".into()], 9_000),
            (vec!["b.case".into()], 3_000),
        ]
    );
}

#[test]
fn a_rejected_report_apportions_the_batch_wall_time_by_planned_duration() {
    let sim = Sim::new("", None);
    seed_legacy_times(&sim);
    declare(&sim, REPORT, &["a.case", "b.case"]);
    let mut engine = sim.open();
    let first = submit(&sim, &mut engine);
    assert_eq!(
        plan(&mut engine, &first),
        [(vec!["a.case".into(), "b.case".into()], 4_000)]
    );
    let path = sim.repo.join("tests/.junit/1-1-1.xml");
    fs::write(&path, XML).unwrap();
    fs::File::open(path)
        .unwrap()
        .set_modified(sim.clock.wall() - Duration::from_secs(1))
        .unwrap();
    finish(&sim, &mut engine, &first, 12_000, 0);
    let next = submit(&sim, &mut engine);
    assert_eq!(
        plan(&mut engine, &next),
        [
            (vec!["b.case".into()], 9_000),
            (vec!["a.case".into()], 3_000),
        ]
    );
}

#[test]
fn isolation_uses_the_running_batch_plan_when_an_overlapping_gate_updates_times() {
    let sim = Sim::new("", None);
    seed_legacy_times(&sim);
    declare(&sim, "", &["a.case", "b.case"]);
    let mut engine = sim.open();
    let first = submit(&sim, &mut engine);
    assert_eq!(
        plan(&mut engine, &first),
        [(vec!["a.case".into(), "b.case".into()], 4_000)]
    );
    let original = sim.spawner.running()[0];
    declare(&sim, "shards = 2", &["a.case", "b.case"]);
    let overlap = submit(&sim, &mut engine);
    assert_eq!(plan(&mut engine, &overlap).len(), 2);
    assert_eq!(sim.spawner.running().len(), 3);
    sim.clock.advance(Duration::from_secs(4));
    for pid in sim.spawner.running() {
        if pid != original {
            sim.finish(pid, 0);
        }
    }
    sim.tick(&mut engine, 0);
    wait_for_snapshot(&sim, "a.case", 4_000);
    finish(&sim, &mut engine, &first, 7_999, 0);
    declare(&sim, "", &["a.case", "b.case"]);
    let next = submit(&sim, &mut engine);
    assert_eq!(
        plan(&mut engine, &next),
        [
            (vec!["b.case".into()], 5_250),
            (vec!["a.case".into()], 3_750),
        ]
    );
}

#[test]
fn previous_path_times_weight_wall_time_until_exact_measurements_replace_them() {
    for (case, wall, alone) in [
        ("just below twice the plan", 7_999, false),
        ("exactly twice the plan", 8_000, false),
        ("just above twice the plan", 8_001, true),
    ] {
        let sim = Sim::new("", None);
        declare(&sim, "", &["a.case", "b.case"]);
        seed_legacy_times(&sim);
        let old = sim.repo.to_string_lossy().into_owned();
        let mut engine = sim.open();
        let first = submit(&sim, &mut engine);
        assert_eq!(
            plan(&mut engine, &first),
            [(vec!["a.case".into(), "b.case".into()], 4_000)]
        );
        finish(&sim, &mut engine, &first, wall, 0);
        let second = submit(&sim, &mut engine);
        if alone {
            assert_eq!(
                plan(&mut engine, &second),
                [
                    (vec!["b.case".into()], 6_000),
                    (vec!["a.case".into()], 2_000)
                ]
            );
            finish(&sim, &mut engine, &second, 800, 0);
            let third = submit(&sim, &mut engine);
            assert_eq!(
                plan(&mut engine, &third),
                [(vec!["a.case".into(), "b.case".into()], 1_600)]
            );
        } else {
            assert_eq!(
                plan(&mut engine, &second),
                [(
                    vec!["a.case".into(), "b.case".into()],
                    wall / 4 + wall * 3 / 4
                )],
                "{case}"
            );
        }
        sim.tick(&mut engine, 5000);
        drop(engine);
        let estimates = Estimates::load(&sim.state).unwrap();
        assert_eq!(estimates.unit_duration(&old, "unit", "a.case"), Some(1000));
        assert_eq!(estimates.unit_duration(&old, "unit", "b.case"), Some(3000));
    }
}
