mod sim_support;

use airspace_host::{CgroupSupport, Controllers, HolderState, fake::fake_holder_id};
use airspace_proto::{Guard, MemoryMode, Request, Response};
use sim_support::{GIB, Sim, control};

const DELEGATED: CgroupSupport = CgroupSupport {
    controllers: Controllers {
        cpu: true,
        memory: true,
        pids: true,
    },
    can_create_child: true,
};

fn switch(name: &str) -> Request {
    Request::ProfileUse {
        name: name.into(),
        for_ms: None,
        until: None,
    }
}

#[test]
fn switching_a_full_gate_only_changes_the_group() {
    let sim = Sim::new("", Some(DELEGATED));
    let groups = sim.groups.as_ref().unwrap();
    let mut engine = sim.open();
    sim.declaration("version = 1\n[steps.a]\nrun='true'\nthreads=4\n[steps.b]\nrun='true'\nthreads=3\n[gates]\ndefault=['a','b']\n");
    engine.submit_gate(sim.gate(Guard::Off)).unwrap();
    sim.tick(&mut engine, 1);
    let running = sim.spawner.running();
    assert_eq!(running.len(), 2);
    let leaves = groups.leaves();
    assert_eq!(leaves.values().map(|leaf| leaf.threads).sum::<u32>(), 7);
    control(&mut engine, switch("gaming"));
    assert_eq!(groups.jobs_limits(), [None, Some(2.0)]);
    let row = engine.status().facts.profile.unwrap();
    assert_eq!(
        (
            row.cpu,
            row.memory_bytes,
            row.keep_free_cpu,
            row.built_in,
            row.enforced
        ),
        (2.0, 4 * GIB, 1, true, true)
    );
    sim.tick(&mut engine, 1);
    assert_eq!(sim.spawner.running(), running);
    assert_eq!(groups.leaves(), leaves);
    assert_eq!(groups.leaf_limits().len(), 0);
    assert_eq!(groups.request_limits().len(), 0);
    control(&mut engine, switch("desk"));
    assert_eq!(groups.jobs_limits(), [None, Some(2.0), None]);
    assert_eq!(sim.spawner.running(), running);
    assert_eq!(groups.kills(), [] as [String; 0]);
    assert_eq!(sim.spawner.signals(), []);
}

#[test]
fn a_failed_group_write_and_an_absent_group_still_limit_starts() {
    for support in [Some(DELEGATED), None] {
        let sim = Sim::new("", support);
        let mut engine = sim.open();
        if let Some(groups) = &sim.groups {
            groups.set_holder(HolderState::NotActive);
        }
        control(&mut engine, switch("gaming"));
        let status = engine.status();
        assert_eq!(status.mode, "gaming");
        assert_eq!(status.free_threads, 2);
        assert!(!status.facts.profile.unwrap().enforced);
        if let Some(groups) = &sim.groups {
            assert_eq!(
                status.facts.notes,
                ["limits starts only: fake holder: NotActive"]
            );
            sim.tick(&mut engine, 1);
            groups.set_holder(HolderState::Ready(fake_holder_id()));
            sim.tick(&mut engine, 1);
            assert_eq!(groups.jobs_limits().last(), Some(&Some(2.0)));
            let status = engine.status();
            assert!(status.facts.profile.unwrap().enforced);
            assert_eq!(status.facts.notes, [] as [String; 0]);
            control(
                &mut engine,
                Request::ConfigSet {
                    key: "profiles.gaming.cpu".into(),
                    value: "1.5".into(),
                },
            );
            assert_eq!(groups.jobs_limits().last(), Some(&Some(1.5)));
        } else {
            assert_eq!(status.facts.notes, ["limits starts only"]);
        }
        let (id, _events) = sim.submit_run(&mut engine, 1, 8);
        sim.tick(&mut engine, 1);
        let status = engine.status();
        assert_eq!(status.running.len(), 1);
        assert_eq!(status.running[0].id, id.as_str());
        assert_eq!(
            status.running[0].threads,
            if support.is_some() { 1 } else { 2 }
        );
    }
}

#[test]
fn gaming_holds_stated_memory_and_starts_a_plain_run() {
    let sim = Sim::new("[profile]\ndefault='gaming'\n", Some(DELEGATED));
    let mut engine = sim.open();
    let mut heavy = sim.run(1, 1, false, true);
    let Request::SubmitRun { mem_bytes, .. } = &mut heavy else {
        panic!()
    };
    *mem_bytes = Some(256 << 20);
    let held = engine.submit_run(heavy, sim.stdio()).unwrap();
    let _events = engine.attach(held.clone(), None).unwrap();
    let (plain, _plain_events) = sim.submit_run(&mut engine, 1, 1);
    sim.tick(&mut engine, 1);
    let status = engine.status();
    assert_eq!(status.running.len(), 1);
    assert_eq!(status.running[0].id, plain.as_str());
    assert_eq!(status.queued.len(), 1);
    assert_eq!(status.queued[0].id, held.as_str());
    assert_eq!(status.queued[0].reason, "profile");
    let refusal = engine
        .submit_run(sim.run(9, 9, false, true), sim.stdio())
        .unwrap_err();
    assert_eq!(
        refusal.to_string(),
        "9 threads can never be free here: this machine gives a job at most 8"
    );
}

#[test]
fn a_partial_custom_switch_preserves_the_base_and_honors_until() {
    use airspace_engine::{CallerInfo, CallerKind};
    use airspace_proto::{Message, RequestOptions};
    let sim = Sim::new("[profile]\ndefault='server'", Some(DELEGATED));
    let mut engine = sim.open();
    for (limits, expected) in [
        (
            serde_json::json!({"memory":"12.5%"}),
            (2.0, 2 * GIB, Some(2.0)),
        ),
        (
            serde_json::json!({"cpu":"auto","memory":"auto"}),
            (7.0, 14 * GIB, None),
        ),
        (serde_json::json!({"cpu":1.5}), (1.5, 4 * GIB, Some(1.5))),
    ] {
        let options: RequestOptions =
            serde_json::from_value(serde_json::json!({"limits":limits})).unwrap();
        engine
            .control_with(
                Message::Request(Request::ProfileUse {
                    name: "gaming".into(),
                    for_ms: None,
                    until: Some("01:00".into()),
                }),
                CallerKind::Local,
                CallerInfo::default(),
                &options,
            )
            .unwrap();
        let status = engine.status();
        assert_eq!(
            status.profile.until.as_deref(),
            Some("2026-12-11T01:00:00Z")
        );
        let row = status.facts.profile.unwrap();
        assert_eq!(row.name, "custom");
        assert!(!row.built_in);
        assert_eq!(row.new_work, airspace_proto::NewWork::HoldHeavy);
        assert_eq!(
            (
                row.cpu,
                row.memory_bytes,
                sim.groups
                    .as_ref()
                    .unwrap()
                    .jobs_limits()
                    .last()
                    .copied()
                    .unwrap()
            ),
            expected
        );
    }
    sim.tick(&mut engine, 3_600_000);
    assert_eq!(engine.status().mode, "server");
    assert_eq!(
        sim.groups.as_ref().unwrap().jobs_limits().last(),
        Some(&Some(8.0))
    );
}

#[test]
fn old_profile_rows_without_custom_values_replay() {
    let sim = Sim::new("", Some(DELEGATED));
    std::fs::create_dir_all(&sim.state).unwrap();
    std::fs::write(sim.state.join("ledger.jsonl"),concat!(r#"{"v":1,"rec":{"type":"profile_set","ts":"2026-12-11T00:00:00Z","name":"gaming","source":"set","until":null}}"#,"\n")).unwrap();
    let engine = sim.open();
    assert_eq!(engine.status().mode, "gaming");
    assert_eq!(sim.groups.as_ref().unwrap().jobs_limits(), [Some(2.0)]);
}

#[test]
fn the_wire_keeps_the_old_memory_model_beside_the_machine_rule() {
    for (mode, legacy) in [
        ("shadow", MemoryMode::Shadow),
        ("enforce", MemoryMode::Enforce),
    ] {
        let sim = Sim::new(&format!("[memory]\nmode='{mode}'"), None);
        let mut engine = sim.open();
        let status = engine.status();
        assert_eq!(status.memory_model, legacy);
        assert_eq!(status.facts.memory_rule.as_deref(), Some(mode));
        let Response::History(history) = control(&mut engine, Request::History { days: 1 }) else {
            panic!()
        };
        assert_eq!(history.memory_rule.as_deref(), Some(mode));
        let source = engine.history_source();
        assert_eq!(
            source.read(1, None).unwrap().memory_rule.as_deref(),
            Some(mode)
        );
        let changed = if mode == "shadow" {
            "enforce"
        } else {
            "shadow"
        };
        control(
            &mut engine,
            Request::ConfigSet {
                key: "memory.mode".into(),
                value: changed.into(),
            },
        );
        assert_eq!(
            source.read(1, None).unwrap().memory_rule.as_deref(),
            Some(changed)
        );
    }
}
