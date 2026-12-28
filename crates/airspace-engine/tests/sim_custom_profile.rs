mod sim_support;

use airspace_engine::{CallerInfo, CallerKind, Engine};
use airspace_host::{CgroupSupport, Controllers};
use airspace_proto::{Message, Request, Response};
use sim_support::{Sim, control};

fn assert_custom(engine: &mut Engine, threads: u32) {
    let status = engine.status();
    assert_eq!(status.mode, "custom");
    assert_eq!(status.free_threads, threads);
    let profile = status.facts.profile.unwrap();
    assert_eq!(profile.max_threads, threads);
    let Response::Profiles(list) = control(engine, Request::ProfileList {}) else {
        panic!("expected profiles")
    };
    let custom: Vec<_> = list
        .profiles
        .iter()
        .filter(|p| p.name == "custom")
        .collect();
    assert_eq!(custom, [&profile]);
}

#[test]
fn file_edits_apply_to_custom_except_while_temporary_limits_are_active() {
    let sim = Sim::new(
        "[profile]\ndefault='custom'\n[profiles.custom]\ncpu=2\n",
        None,
    );
    let mut engine = sim.open();
    let edit = |cpu: &str| Request::ConfigSet {
        key: "profiles.custom.cpu".into(),
        value: cpu.into(),
    };
    control(&mut engine, edit("3"));
    assert_custom(&mut engine, 3);

    engine
        .control_with(
            Message::Request(Request::ProfileUse {
                name: "desk".into(),
                for_ms: Some(7_200_000),
                until: None,
            }),
            CallerKind::Local,
            CallerInfo::default(),
            &serde_json::from_str(r#"{"limits":{"cpu":"50%","memory":"16GiB"}}"#).unwrap(),
        )
        .unwrap();
    control(&mut engine, edit("5"));
    assert_custom(&mut engine, 4);
    sim.tick(&mut engine, 7_200_000);
    assert_custom(&mut engine, 5);
}

#[test]
fn custom_profile_wait_names_the_caller_and_reason() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    engine
        .control_with(
            Message::Request(Request::ProfileUse {
                name: "desk".into(),
                for_ms: None,
                until: None,
            }),
            CallerKind::Local,
            CallerInfo {
                client: Some("aspc".into()),
                pid: Some(4121),
                reason: Some("recording".into()),
                ..CallerInfo::default()
            },
            &serde_json::from_str(r#"{"limits":{"cpu":1}}"#).unwrap(),
        )
        .unwrap();
    let (id, _events) = sim.submit_run(&mut engine, 2, 2);
    sim.tick(&mut engine, 12 * 60 * 1000);

    let entry = &engine.queue()[0];
    assert_eq!(entry.reason, "profile");
    assert!(
        entry
            .detail
            .ends_with("held by aspc (pid 4121) 12 min ago: recording"),
        "{}",
        entry.detail
    );
    assert_eq!(engine.why(id).unwrap().last().unwrap().detail, entry.detail);
}

#[test]
fn zero_max_threads_blocks_new_jobs_and_reports_no_free_threads() {
    let support = CgroupSupport {
        controllers: Controllers {
            cpu: true,
            memory: true,
            pids: true,
        },
        can_create_child: true,
    };
    let sim = Sim::new("[profiles.custom]\nmax_threads=0\n", Some(support));
    let mut engine = sim.open();
    let (running, _events) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    control(
        &mut engine,
        Request::ProfileUse {
            name: "custom".into(),
            for_ms: None,
            until: None,
        },
    );
    assert_eq!(sim.groups.as_ref().unwrap().jobs_limits(), [None, None]);
    let (waiting, _waiting_events) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    assert_custom(&mut engine, 0);
    let status = engine.status();
    assert_eq!(status.running.len(), 1);
    assert_eq!(status.running[0].id, running.as_str());
    assert_eq!(status.queued.len(), 1);
    assert_eq!(status.queued[0].id, waiting.as_str());
    assert_eq!(status.queued[0].reason, "profile");
}
