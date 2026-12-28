mod sim_support;

use std::fs;

use airspace_engine::{CallerKind, Engine, EngineError};
use airspace_host::ExitRecord;
use airspace_proto::{Guard, Message, Request, Response, StatusDoc, StatusSection, StatusTotals};
use sim_support::{Sim, control};

const ONE_THREAD: &str = "[profiles.desk]\nmax_threads = 1\n";

fn submit(sim: &Sim, engine: &mut Engine, argv: Vec<String>) -> String {
    let mut request = sim.run(1, 1, false, true);
    let Request::SubmitRun { argv: old, .. } = &mut request else {
        unreachable!()
    };
    *old = argv;
    let id = engine.submit_run(request, sim.stdio()).unwrap();
    engine.attach(id.clone(), None).unwrap();
    sim.tick(engine, 1);
    id.to_string()
}

fn submit_true(sim: &Sim, engine: &mut Engine) -> String {
    submit(sim, engine, vec!["true".into()])
}

fn short(engine: &mut Engine) -> StatusDoc {
    let request = Request::StatusPage {
        section: None,
        after: None,
        limit: 20,
    };
    let Response::Status(doc) = control(engine, request) else {
        panic!("short status")
    };
    *doc
}

fn page(
    engine: &mut Engine,
    section: StatusSection,
    after: Option<&str>,
    limit: u32,
) -> Result<(Vec<String>, Option<String>), EngineError> {
    let request = Request::StatusPage {
        section: Some(section),
        after: after.map(str::to_owned),
        limit,
    };
    let Message::Response(Response::StatusPage {
        section: listed,
        rows,
        next,
    }) = engine.control(Message::Request(request), CallerKind::Local)?
    else {
        panic!("status page")
    };
    assert_eq!(listed, section);
    let key = match section {
        StatusSection::Gates => "id",
        StatusSection::Serial => "repo",
        StatusSection::Running | StatusSection::Queued => "job",
    };
    let rows = rows
        .iter()
        .map(|row| row[key].as_str().unwrap().to_owned())
        .collect();
    Ok((rows, next))
}

fn every_page(engine: &mut Engine, section: StatusSection, limit: u32) -> Vec<Vec<String>> {
    let mut pages = Vec::new();
    let mut after = None;
    loop {
        let (rows, next) = page(engine, section, after.as_deref(), limit).unwrap();
        pages.push(rows);
        let Some(next) = next else {
            return pages;
        };
        after = Some(next);
    }
}

fn queued_jobs(engine: &Engine) -> Vec<String> {
    engine
        .status()
        .queued
        .into_iter()
        .map(|row| row.job)
        .collect()
}

#[test]
fn status_measures_capacity_under_the_gaming_profile() {
    use airspace_host::fake::FakeHost;
    use airspace_host::{CgroupSupport, Controllers};
    use airspace_model::MachineConfig;
    use std::sync::Arc;

    let sim = Sim::new(
        "",
        Some(CgroupSupport {
            controllers: Controllers {
                cpu: true,
                memory: true,
                pids: true,
            },
            can_create_child: true,
        }),
    );
    let groups = sim.groups.as_ref().unwrap();
    groups.set_unit_limits(
        [
            ("airspace.service", "CPUQuotaPerSecUSec=1s"),
            ("airspace-jobs.service", "CPUQuotaPerSecUSec=6s500ms"),
            ("airspace-jobs.service", "AllowedCPUs=4-11"),
            ("airspace-jobs.service", "MemoryMax=8589934592"),
        ]
        .map(|(unit, limit)| (unit.to_owned(), limit.to_owned()))
        .to_vec(),
    );
    let mut facts = Sim::facts();
    facts.threads = 32;
    facts.mem_total = 64 * sim_support::GIB;
    let mut snapshot = Sim::snapshot(0, 32 * sim_support::GIB);
    snapshot.mem_total = facts.mem_total;
    snapshot.cpu_busy = (0..32)
        .map(|cpu| (cpu, if cpu == 5 { 0.5 } else { 0.0 }))
        .collect();
    let host = Arc::new(FakeHost::new(facts.clone(), snapshot));
    let config = MachineConfig::resolve_with_state_dir(
        Some("[cpu]\nheadroom_threads = 1\n[enforcement]\nconflicts = []\n"),
        &facts,
        &sim.state,
    )
    .unwrap();
    let mut engine = Engine::open(airspace_engine::EngineDeps {
        host,
        config,
        ..sim.deps()
    })
    .unwrap();
    control(
        &mut engine,
        Request::ProfileUse {
            name: "gaming".into(),
            for_ms: None,
            until: None,
        },
    );
    sim.tick(&mut engine, 1_000);
    let status = short(&mut engine);
    let cpu = status.facts.cpu.unwrap();
    assert_eq!(
        (
            cpu.total,
            cpu.usable,
            cpu.limit,
            cpu.reserved,
            cpu.used,
            cpu.used_elsewhere,
            cpu.free_to_start,
        ),
        (32.0, 6.5, 8.0, 1.0, 0.0, 0.5, 6.5)
    );
    let memory = status.facts.memory.unwrap();
    assert_eq!(
        [
            memory.total,
            memory.usable,
            memory.limit,
            memory.used,
            memory.used_elsewhere,
            memory.free_to_start
        ],
        [64, 8, 16, 0, 32, 8].map(|gib| gib * sim_support::GIB)
    );
    assert_eq!(status.profile.name, "gaming");
}

#[test]
fn the_short_form_cuts_each_list_and_counts_it_in_full() {
    for queued in [0_u32, 20, 21] {
        let sim = Sim::new(ONE_THREAD, None);
        let mut engine = sim.open();
        for _ in 0..=queued {
            submit_true(&sim, &mut engine);
        }
        let full = engine.status();
        assert_eq!(full.queued.len(), queued as usize);
        assert_eq!(full.facts.totals, None);

        let mut expected = full.clone();
        expected.queued.truncate(20);
        expected.facts.queued_jobs = expected
            .queued
            .iter()
            .map(|row| {
                let shown = airspace_proto::QueuedJobStatus {
                    label: None,
                    argv: vec!["true".into()],
                    threads: 1,
                };
                (row.job.clone(), shown)
            })
            .collect();
        expected.facts.totals = Some(StatusTotals {
            running: 1,
            queued,
            gates: 0,
            serial: 0,
        });
        assert_eq!(short(&mut engine), expected, "{queued} queued");
    }
}

#[test]
fn the_short_form_cuts_long_arguments_on_a_character_boundary() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    let mut argv = vec![
        "x".repeat(200),
        "y".repeat(201),
        "é".repeat(150),
        format!("{}é{}", "z".repeat(196), "z".repeat(9)),
    ];
    argv.extend((4..13).map(|index| index.to_string()));
    submit(&sim, &mut engine, argv.clone());

    let mut cut = vec![
        "x".repeat(200),
        format!("{}…", "y".repeat(197)),
        format!("{}…", "é".repeat(98)),
        format!("{}…", "z".repeat(196)),
    ];
    cut.extend((4..12).map(|index| index.to_string()));
    assert_eq!(short(&mut engine).running[0].argv, cut);
    assert_eq!(engine.status().running[0].argv, argv);
}

#[test]
fn running_rows_come_newest_first_and_a_page_survives_the_row_it_follows() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    for _ in 0..4 {
        submit_true(&sim, &mut engine);
    }
    let newest_first = ["j-0008", "j-0006", "j-0004", "j-0002"];
    assert_eq!(
        short(&mut engine)
            .running
            .iter()
            .map(|row| row.job.as_str())
            .collect::<Vec<_>>(),
        newest_first
    );
    assert_eq!(
        every_page(&mut engine, StatusSection::Running, 3),
        [newest_first[..3].to_vec(), newest_first[3..].to_vec()]
    );

    let (first, next) = page(&mut engine, StatusSection::Running, None, 2).unwrap();
    assert_eq!(
        (first.as_slice(), next.as_deref()),
        (
            &["j-0008".to_owned(), "j-0006".to_owned()][..],
            Some("j-0006")
        )
    );
    sim.finish(1002, 0);
    sim.tick(&mut engine, 1);
    assert_eq!(
        page(&mut engine, StatusSection::Running, Some("j-0006"), 2).unwrap(),
        (vec!["j-0004".to_owned(), "j-0002".to_owned()], None)
    );
}

#[test]
fn a_running_page_continues_after_a_row_that_went_back_to_the_queue() {
    let sim = Sim::new("", None);
    let mut engine = sim.open();
    for _ in 0..4 {
        submit_true(&sim, &mut engine);
    }
    let (_, next) = page(&mut engine, StatusSection::Running, None, 2).unwrap();
    assert_eq!(next.as_deref(), Some("j-0006"));

    let not_launched = ExitRecord {
        exit_code: None,
        signal: None,
        ended_at: sim_support::EPOCH.parse().unwrap(),
        max_rss_kib: 0,
        launch_error: None,
        not_launched: true,
        output_lost: false,
    };
    assert!(sim.spawner.finish(1002, not_launched));
    sim.host.set_start_token(1002, None);
    sim.tick(&mut engine, 1);
    assert_eq!(queued_jobs(&engine), ["j-0006"]);

    let rest = (vec!["j-0004".to_owned(), "j-0002".to_owned()], None);
    assert_eq!(
        page(&mut engine, StatusSection::Running, next.as_deref(), 2).unwrap(),
        rest
    );
    drop(engine);
    assert_eq!(
        page(&mut sim.open(), StatusSection::Running, next.as_deref(), 2).unwrap(),
        rest
    );
}

#[test]
fn queued_pages_return_each_row_once_in_queue_order() {
    let sim = Sim::new(ONE_THREAD, None);
    let mut engine = sim.open();
    let requests: Vec<_> = (0..6).map(|_| submit_true(&sim, &mut engine)).collect();
    let queued = queued_jobs(&engine);
    assert_eq!(queued.len(), 5);
    for limit in [1, 2, 5, 6] {
        let pages = every_page(&mut engine, StatusSection::Queued, limit);
        assert_eq!(pages.concat(), queued, "limit {limit}");
        assert_eq!(pages.len(), 5_usize.div_ceil(limit as usize));
    }

    // The row the next page follows leaves the queue between the two pages.
    let (_, next) = page(&mut engine, StatusSection::Queued, None, 2).unwrap();
    assert_eq!(next.as_ref(), Some(&queued[1]));
    control(
        &mut engine,
        Request::Cancel {
            id: requests[2].clone(),
        },
    );
    sim.tick(&mut engine, 1);
    assert_eq!(
        page(&mut engine, StatusSection::Queued, next.as_deref(), 2).unwrap(),
        (queued[2..4].to_vec(), Some(queued[3].clone()))
    );

    for unknown in ["j-9999", "nonsense"] {
        let error = page(&mut engine, StatusSection::Queued, Some(unknown), 2).unwrap_err();
        assert_eq!(error.code(), "bad_request", "{unknown}");
    }
}

#[test]
fn a_queued_page_keeps_every_row_when_an_earlier_job_of_its_request_starts() {
    for cursor_gone in [false, true] {
        let sim = Sim::new(ONE_THREAD, None);
        sim.declaration(
            "version = 1\n[steps.unit]\nrun = 'test {units}'\nunits = ['*.case']\nshards = 3\n\
             [gates]\ndefault = ['unit']\n",
        );
        for unit in ["a.case", "b.case", "c.case"] {
            fs::write(sim.repo.join(unit), "").unwrap();
        }
        let mut engine = sim.open();
        submit_true(&sim, &mut engine);
        let gates: Vec<_> = (0..2)
            .map(|_| {
                let id = engine.submit_gate(sim.gate(Guard::Off)).unwrap();
                sim.tick(&mut engine, 1);
                id.to_string()
            })
            .collect();
        let queued = queued_jobs(&engine);
        assert_eq!(queued.len(), 6);

        let (first, next) = page(&mut engine, StatusSection::Queued, None, 2).unwrap();
        assert_eq!(first, queued[..2]);
        // The blocker ends, so the first gate's first shard starts.
        sim.finish(1000, 0);
        sim.tick(&mut engine, 1);
        let expected = if cursor_gone {
            control(
                &mut engine,
                Request::Cancel {
                    id: gates[1].clone(),
                },
            );
            sim.tick(&mut engine, 1);
            vec![queued[2].clone(), queued[4].clone()]
        } else {
            queued[2..].to_vec()
        };
        assert_eq!(
            page(&mut engine, StatusSection::Queued, next.as_deref(), 10).unwrap(),
            (expected, None),
            "cursor gone: {cursor_gone}"
        );
    }
}

#[test]
fn gate_and_serial_pages_follow_the_last_id_and_repository() {
    let sim = Sim::new(ONE_THREAD, None);
    sim.declaration("version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n");
    let mut engine = sim.open();
    let mut gates = Vec::new();
    for _ in 0..3 {
        gates.push(
            engine
                .submit_gate(sim.gate(Guard::Off))
                .unwrap()
                .to_string(),
        );
        sim.tick(&mut engine, 1);
    }
    assert_eq!(
        every_page(&mut engine, StatusSection::Gates, 2),
        [gates[..2].to_vec(), gates[2..].to_vec()]
    );
    control(
        &mut engine,
        Request::Cancel {
            id: gates[1].clone(),
        },
    );
    sim.tick(&mut engine, 1);
    assert_eq!(
        page(&mut engine, StatusSection::Gates, Some(&gates[1]), 2).unwrap(),
        (vec![gates[2].clone()], None)
    );

    // A repository shows in the serial list once it has run a gate.
    for name in ["a", "b", "c"] {
        let repo = sim.dir.path().join(name);
        fs::create_dir(&repo).unwrap();
        fs::copy(sim.repo.join("airspace.toml"), repo.join("airspace.toml")).unwrap();
        let mut request = sim.gate(Guard::Off);
        let Request::SubmitGate { repo: at, .. } = &mut request else {
            unreachable!()
        };
        *at = repo.display().to_string();
        engine.submit_gate(request).unwrap();
    }
    let repos: Vec<_> = engine
        .status()
        .serial
        .into_iter()
        .map(|row| row.repo)
        .collect();
    assert_eq!(repos.len(), 4);
    assert_eq!(
        every_page(&mut engine, StatusSection::Serial, 2),
        [repos[..2].to_vec(), repos[2..].to_vec()]
    );

    let full = engine.status();
    assert!(full.gates.len() > 1);
    let cut = Request::StatusPage {
        section: None,
        after: None,
        limit: 1,
    };
    let Response::Status(cut) = control(&mut engine, cut) else {
        panic!("short status")
    };
    assert_eq!(cut.gates, full.gates[..1]);
    assert_eq!(cut.serial, full.serial[..1]);
    let totals = cut.facts.totals.unwrap();
    assert_eq!(
        (totals.gates as usize, totals.serial),
        (full.gates.len(), 4)
    );
}
