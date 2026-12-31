use airspace_proto::{
    DailyWait, Enforcement, EnforcementState, GateResult, GuardResult, GuardSkip, HeldWindow,
    HistoryDoc, HistoryGates, HistoryMemory, HoldsStatus, HostStatus, HourlyUse, JobKind,
    MemoryMode, MemoryStop, Need, NeedKind, Outcome, PressureState, ProfileSource, ProfileStatus,
    QueueEntry, Response, RunningEntry, SerialSummary, ShardState, SlowUnit, StartsHold, StatusDoc,
    StatusFacts, StepResult,
};
use airspace_term::progress::render_guard_skip;
use airspace_term::{
    Level, LineInput, Role, paint, render_board, render_board_with_headroom, render_connecting,
    render_guard, render_line, render_offline, render_progress, render_report,
};
use insta::assert_snapshot;

const GIB: u64 = 1 << 30;

fn running(id: &str, repo: &str, started_at: &str, threads: u32, mem_tenths: u64) -> RunningEntry {
    RunningEntry {
        id: id.into(),
        job: id.into(),
        kind: JobKind::Run,
        repo: Some(format!("/work/{repo}")),
        gate: None,
        step: None,
        shard: None,
        of: None,
        threads,
        started_at: started_at.into(),
        mem_current: mem_tenths * GIB / 10,
        label: None,
        argv: vec!["cargo".into(), "test".into(), "--workspace".into()],
    }
}

fn as_shard(mut row: RunningEntry, gate: &str, step: &str, shard: u32, of: u32) -> RunningEntry {
    row.kind = JobKind::Shard;
    row.gate = Some(gate.into());
    row.step = Some(step.into());
    row.shard = Some(shard);
    row.of = Some(of);
    row
}

fn need(kind: NeedKind, demand: u64, free: u64, total: u64) -> Need {
    Need {
        kind,
        name: None,
        need: Some(demand),
        free: Some(free),
        total: Some(total),
        holder: None,
        eta_ms: None,
    }
}

fn queue_entries() -> Vec<QueueEntry> {
    vec![
        QueueEntry {
            position: 1,
            id: "g-91c0".into(),
            job: "g-91c0-go-6".into(),
            kind: JobKind::Shard,
            repo: Some("/work/tools".into()),
            gate: Some("unit".into()),
            step: Some("go".into()),
            shard: Some(6),
            since: "2026-12-11T16:59:55Z".into(),
            reason: "cpu".into(),
            detail: String::new(),
            need: need(NeedKind::Threads, 2, 1, 32),
            label: None,
            command: Vec::new(),
            threads: None,
        },
        QueueEntry {
            position: 2,
            id: "g-a210".into(),
            job: "g-a210-check".into(),
            kind: JobKind::Shard,
            repo: Some("/work/webapp".into()),
            gate: Some("check".into()),
            step: None,
            shard: None,
            since: "2026-12-11T16:59:00Z".into(),
            reason: "resource:mysql".into(),
            detail: String::new(),
            need: Need {
                name: Some("mysql".into()),
                ..need(NeedKind::Resource, 1, 0, 4)
            },
            label: None,
            command: Vec::new(),
            threads: None,
        },
    ]
}

fn status() -> StatusDoc {
    let mut check = running("r-0c22", "api", "2026-12-11T16:59:09Z", 8, 26);
    check.label = Some("check:changed".into());
    StatusDoc {
        server_version: "0.1.0".into(),
        proto: 1,
        mode: "desk".into(),
        enforcement: Enforcement {
            state: EnforcementState::Cgroup,
            reason: String::new(),
        },
        memory_model: MemoryMode::Shadow,
        pressure: PressureState::Open,
        host: HostStatus {
            name: "workstation".into(),
            threads: 32,
            busy_threads: 21.0,
            mem_total: 60 * GIB,
            mem_available: 216 * GIB / 10,
            mem_used: 341 * GIB / 10,
            psi_mem_some_avg10: Some(0.8),
            psi_mem_full_avg10: None,
        },
        running: vec![
            as_shard(
                running("g-7f3a", "webapp", "2026-12-11T16:57:46Z", 6, 31),
                "final",
                "e2e",
                2,
                4,
            ),
            as_shard(
                running("g-7f3a", "webapp", "2026-12-11T16:58:58Z", 4, 22),
                "final",
                "system",
                1,
                2,
            ),
            as_shard(
                running("g-91c0", "tools", "2026-12-11T16:59:22Z", 4, 14),
                "unit",
                "go",
                5,
                9,
            ),
            check,
        ],
        queued: queue_entries(),
        conflicts: vec![],
        sampled_at: "2026-12-11T17:00:00Z".into(),
        free_threads: 9,
        kept_threads: 0,
        margin_bytes: 42 * GIB / 10,
        profile: ProfileStatus {
            name: "desk".into(),
            source: ProfileSource::Default,
            until: None,
        },
        holds: HoldsStatus {
            starts: None,
            threads: vec![],
        },
        gates: vec![],
        serial: vec![
            SerialSummary {
                repo: "/work/webapp".into(),
                entries: 2,
                proposals: vec![],
            },
            SerialSummary {
                repo: "/work/tools".into(),
                entries: 1,
                proposals: vec![],
            },
        ],
        facts: StatusFacts::default(),
    }
}

#[test]
fn board_matches_the_identity_sheet_for_a_full_width_frame() {
    assert_snapshot!(render_board(&status(), 80, Level::None), @r"
    airspace · workstation · 32 threads · 60 GiB · desk · cgroup
    cpu  ■■■■■■■■■■■■■■■■■■■■■···········  21/32 busy · 9 idle after 2 headroom
    mem  █████████████████░░░░░░░░░░░┃░  34.1G used · 21.6G avail · psi 0.8%

    running
      ▶ g-7f3a  webapp      final  e2e     shard 2/4  6 thr  3.1G  2m14s
      ▶ g-7f3a  webapp      final  system  shard 1/2  4 thr  2.2G  1m02s
      ▶ g-91c0  tools       unit   go      shard 5/9  4 thr  1.4G    38s
      ▶ r-0c22  api         run    check:changed      8 thr  2.6G    51s
    queued
      … g-91c0  tools       unit   go      shard 6/9  wait cpu: needs 2, 1 idle
      … g-a210  webapp      check                     wait mysql: 4/4 in use
    serial lane  webapp 2 units · tools 1 unit
    ");
}

#[test]
fn argv_never_becomes_a_column_or_a_label() {
    let mut doc = status();
    doc.running[0].argv = vec!["different".into(), "\x1b[48;5;2m\ninjected".into()];
    doc.running[3].argv.clear();
    let board = render_board(&doc, 80, Level::None);
    assert_eq!(
        board.lines().nth(5),
        Some("  ▶ g-7f3a  webapp      final  e2e     shard 2/4  6 thr  3.1G  2m14s")
    );
    assert_eq!(
        board.lines().nth(8),
        Some("  ▶ r-0c22  api         run    check:changed      8 thr  2.6G    51s")
    );
    assert!(!board.contains("different"));
    assert!(!board.contains("injected"));
}

#[test]
fn board_clips_at_zero_one_exact_width_and_one_past() {
    let doc = status();
    assert_eq!(render_board(&doc, 0, Level::None), "");
    assert_eq!(render_board(&doc, 1, Level::None).lines().next(), Some("a"));
    let at_boundary = "cpu  ■■■■■■■■■■■■■■■■■■■■■···········  21/32 busy · 9 idle after 2 headroom";
    for width in [75, 76] {
        let board = render_board(&doc, width, Level::None);
        assert_eq!(board.lines().nth(1), Some(at_boundary));
    }
    let board = render_board(&doc, 74, Level::None);
    assert_eq!(
        board.lines().nth(1),
        Some("cpu  ■■■■■■■■■■■■■■■■■■■■■···········  21/32 busy · 9 idle after 2 headroo")
    );
    assert!(board.lines().all(|row| row.chars().count() <= 74));
}

#[test]
fn board_handles_absent_sections_and_an_empty_host_reading() {
    let mut doc = status();
    doc.host.threads = 0;
    doc.host.busy_threads = f64::NAN;
    doc.host.mem_total = 0;
    doc.host.mem_used = 0;
    doc.host.mem_available = 0;
    doc.host.psi_mem_some_avg10 = None;
    doc.margin_bytes = 0;
    doc.free_threads = 0;
    doc.running.clear();
    doc.queued.clear();
    doc.serial.clear();
    assert_eq!(
        render_board(&doc, usize::MAX, Level::None),
        concat!(
            "airspace · workstation · 0 threads · 0 B · desk · cgroup\n",
            "cpu    0/0 busy · 0 idle after 0 headroom\n",
            "mem  ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░  0.0G used · 0.0G avail · psi —\n\n",
            "running\nqueued\nserial lane  0 units"
        )
    );
}

#[test]
fn board_bounds_cpu_cells_and_uses_the_current_sample_each_time() {
    let mut doc = status();
    doc.host.threads = 3;
    for (busy, expected) in [
        (-1.0, "cpu  ···  0/3 busy · 9 idle after 1 headroom"),
        (1.6, "cpu  ■■·  2/3 busy · 9 idle after 1 headroom"),
        (3.0, "cpu  ■■■  3/3 busy · 9 idle after 1 headroom"),
        (4.0, "cpu  ■■■  3/3 busy · 9 idle after 1 headroom"),
    ] {
        doc.host.busy_threads = busy;
        assert_eq!(
            render_board(&doc, 80, Level::None).lines().nth(1),
            Some(expected)
        );
    }
    doc.host.threads = u32::MAX;
    doc.host.busy_threads = f64::INFINITY;
    assert_eq!(
        render_board(&doc, 8, Level::None).lines().nth(1),
        Some("cpu  ···")
    );
}

#[test]
fn elapsed_time_uses_the_wire_timestamp_and_handles_missing_or_future_starts() {
    let mut doc = status();
    doc.running[0].started_at = "2026-12-11T11:57:46-05:00".into();
    doc.running[1].started_at = "bad".into();
    doc.running[2].started_at = String::new();
    doc.running[3].started_at = "2026-12-11T17:00:01Z".into();
    let board = render_board(&doc, 80, Level::None);
    for (row, suffix) in [(5, "2m14s"), (6, "    —"), (7, "    —"), (8, "   0s")] {
        assert!(board.lines().nth(row).unwrap().ends_with(suffix));
    }
}

#[test]
fn palette_keeps_every_glyph_and_exact_foreground_at_each_level() {
    for (role, glyph, foreground_256, foreground_16) in [
        (Role::Passed, "✓", 151, 32),
        (Role::Running, "▶", 114, 92),
        (Role::Waiting, "…", 222, 33),
        (Role::Preempted, "↺", 216, 35),
        (Role::Failed, "✗", 174, 31),
        (Role::Idle, "·", 65, 90),
        (Role::Cushion, "┃", 109, 36),
        (Role::Label, "", 245, 90),
    ] {
        assert_eq!(role.glyph(), glyph);
        let text = if glyph.is_empty() { "label" } else { glyph };
        assert_eq!(paint(text, role, Level::None), text);
        assert_eq!(
            paint(text, role, Level::Sixteen),
            format!("\x1b[{foreground_16}m{text}\x1b[39m")
        );
        assert_eq!(
            paint(text, role, Level::Ansi256),
            format!("\x1b[38;5;{foreground_256}m{text}\x1b[39m")
        );
    }
    assert_eq!(paint("", Role::Running, Level::Ansi256), "");
}

#[test]
fn supplied_text_cannot_insert_a_control_sequence_or_a_new_row() {
    let mut doc = status();
    doc.host.name = "a\x1b[48;5;1m\nb".into();
    let plain = render_board(&doc, 80, Level::None);
    assert_eq!(
        plain.lines().next(),
        Some("airspace · a�[48;5;1m�b · 32 threads · 60 GiB · desk · cgroup")
    );
    assert!(!plain.contains('\x1b'));
    only_foreground(&render_board(&doc, 80, Level::Ansi256));
}

#[test]
fn ansi_board_paints_busy_idle_labels_queue_and_cushion_without_background() {
    let board = render_board(&status(), 80, Level::Ansi256);
    for span in [
        "\x1b[38;5;114m■■■■■■■■■■■■■■■■■■■■■\x1b[39m",
        "\x1b[38;5;65m···········\x1b[39m",
        "\x1b[38;5;245mcpu\x1b[39m",
        "\x1b[38;5;114m█████████████████\x1b[39m",
        "\x1b[38;5;65m░░░░░░░░░░░\x1b[39m",
        "\x1b[38;5;109m┃\x1b[39m",
        "\x1b[38;5;114m▶\x1b[39m",
        "\x1b[38;5;222m…\x1b[39m",
        "\x1b[38;5;222mwait cpu: needs 2, 1 idle\x1b[39m",
    ] {
        assert!(board.contains(span), "{span:?}");
    }
    only_foreground(&board);
    assert_eq!(
        render_board(&status(), 1, Level::Ansi256).lines().next(),
        Some("\x1b[38;5;245ma\x1b[39m")
    );
}

fn only_foreground(text: &str) {
    for code in text.split('\x1b').skip(1) {
        let (sgr, _) = code.split_once('m').expect("complete SGR");
        assert!(
            matches!(
                sgr,
                "[39"
                    | "[38;5;151"
                    | "[38;5;114"
                    | "[38;5;222"
                    | "[38;5;216"
                    | "[38;5;174"
                    | "[38;5;65"
                    | "[38;5;109"
                    | "[38;5;245"
            ),
            "unexpected SGR {sgr:?}"
        );
    }
}

fn status_line(doc: &StatusDoc, default_profile: &str, level: Level) -> String {
    render_line(
        LineInput::Status {
            status: doc,
            default_profile,
        },
        level,
    )
}

#[test]
fn line_renders_off_skew_idle_and_busy_with_first_wait_reason() {
    assert_snapshot!(render_line(LineInput::Off, Level::None), @"airspace off");
    assert_snapshot!(render_line(LineInput::Skew, Level::None), @"airspace skew");
    let mut doc = status();
    assert_snapshot!(status_line(&doc, "desk", Level::None), @"9 idle · 4 running · 2 queued (cpu)");
    doc.running.clear();
    assert_eq!(
        status_line(&doc, "desk", Level::None),
        "9 idle · 2 queued (cpu)"
    );
    doc.queued.clear();
    doc.free_threads = 0;
    assert_snapshot!(status_line(&doc, "desk", Level::None), @"0 idle");
    doc.running.push(status().running.remove(0));
    assert_eq!(status_line(&doc, "desk", Level::None), "0 idle · 1 running");
}

#[test]
fn line_checks_the_configured_default_and_start_hold_independently() {
    let mut doc = status();
    doc.profile.source = ProfileSource::Set;
    assert_eq!(
        status_line(&doc, "desk", Level::None),
        "9 idle · 4 running · 2 queued (cpu)"
    );
    doc.holds.starts = Some(StartsHold { until: None });
    assert_snapshot!(
        status_line(&doc, "work", Level::None),
        @"9 idle · 4 running · 2 queued (cpu) · desk · hold"
    );
}

#[test]
fn line_clips_at_sixty_columns_without_splitting_a_wide_character() {
    let mut doc = status();
    doc.running.clear();
    doc.queued.clear();
    doc.profile.name = format!("{}界x", "a".repeat(49));
    assert_eq!(
        status_line(&doc, "desk", Level::None),
        "9 idle · aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa界"
    );
    doc.profile.name.insert(0, 'a');
    assert_eq!(
        status_line(&doc, "desk", Level::None),
        "9 idle · aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
}

#[test]
fn status_line_and_connection_headers_use_foreground_only() {
    let doc = status();
    assert_eq!(
        status_line(&doc, "desk", Level::Ansi256),
        "\x1b[38;5;65m9 idle\x1b[39m · \x1b[38;5;114m4 running\x1b[39m · \x1b[38;5;222m2 queued (cpu)\x1b[39m"
    );
    assert_eq!(
        render_offline(14, Some("17:00:00"), Level::None),
        "Offline · 14 s · last reading 17:00:00"
    );
    assert_eq!(render_offline(0, None, Level::None), "Offline · 0 s");
    assert_eq!(render_connecting(Level::None), "airspace · Connecting…");
    assert_eq!(
        render_offline(14, None, Level::Ansi256),
        "\x1b[38;5;222mOffline · 14 s\x1b[39m"
    );
    assert_eq!(
        render_connecting(Level::Ansi256),
        "\x1b[38;5;245mairspace · Connecting…\x1b[39m"
    );
    assert_eq!(
        render_line(LineInput::Off, Level::Ansi256),
        "\x1b[38;5;65mairspace off\x1b[39m"
    );
    assert_eq!(
        render_line(LineInput::Skew, Level::Ansi256),
        "\x1b[38;5;222mairspace skew\x1b[39m"
    );
}

fn shard_event(shard: u32, state: ShardState, duration_ms: Option<u64>) -> Response {
    Response::Shard {
        id: "g-91c0".into(),
        step: "unit".into(),
        shard,
        of: 9,
        state,
        units: vec![],
        log: String::new(),
        duration_ms,
        exit_code: None,
        reason: None,
    }
}

fn gate_finished() -> Response {
    Response::GateFinished {
        id: "g-91c0".into(),
        result: Box::new(GateResult {
            proto: 1,
            id: "g-91c0".into(),
            repo: "/work/tools".into(),
            gate: "unit".into(),
            outcome: Outcome::Passed,
            exit_code: 0,
            submitted_at: "2026-12-11T16:00:00Z".into(),
            finished_at: "2026-12-11T16:04:07Z".into(),
            wall_ms: 247_000,
            waited_ms: 0,
            serial_written: true,
            steps: vec![StepResult {
                step: "unit".into(),
                outcome: Outcome::Passed,
                needs: vec![],
                wall_ms: 247_000,
                shards: vec![],
                guard: vec![],
                guard_skips: vec![],
            }],
            serial_proposals: vec![],
            lint: vec![],
            resource_interruptions: vec![],
        }),
    }
}

#[test]
fn progress_matches_the_identity_sheet_for_each_event_in_order() {
    let events = [
        Response::Queued {
            id: "g-91c0".into(),
            position: 2,
            of: 3,
            reason: "cpu".into(),
            detail: String::new(),
        },
        Response::Started {
            id: "g-91c0".into(),
            job: "job".into(),
            pid: 123,
        },
        shard_event(1, ShardState::Passed, Some(41_000)),
        shard_event(6, ShardState::Failed, Some(72_000)),
    ];
    let mut lines: Vec<_> = events
        .iter()
        .map(|event| render_progress(event, Level::None).unwrap())
        .collect();
    assert_eq!(
        render_progress(&events[0], Level::Ansi256).as_deref(),
        Some(
            "\x1b[38;5;245maspc:\x1b[39m g-91c0 \x1b[38;5;222mqueued\x1b[39m — position 2 of 3, waiting for cpu"
        )
    );
    assert_eq!(
        render_progress(&events[1], Level::Ansi256).as_deref(),
        Some("\x1b[38;5;245maspc:\x1b[39m g-91c0 \x1b[38;5;114mstarted\x1b[39m")
    );
    lines.push(render_guard(
        "g-91c0",
        &GuardResult {
            unit: "./internal/wave".into(),
            failed_in_parallel: true,
            passed_alone: true,
        },
        true,
        Level::None,
    ));
    lines.push(render_guard_skip(
        "unit",
        &GuardSkip {
            shard: 6,
            units: 48,
            reason: "guard budget of 32 re-runs used up; 48 units not checked".into(),
        },
        Level::None,
    ));
    lines.push(render_progress(&gate_finished(), Level::None).unwrap());
    assert_snapshot!(lines.join("\n"), @r"
    aspc: g-91c0 queued — position 2 of 3, waiting for cpu
    aspc: g-91c0 started
    aspc: gate g-91c0 unit 1/9 passed 41s
    aspc: gate g-91c0 unit 6/9 failed 1m12s
    aspc: gate g-91c0 guard ./internal/wave alone → passed (serial proposal)
    guard: unit shard 6: guard budget of 32 re-runs used up; 48 units not checked
    aspc: gate g-91c0 passed — 1/1 steps passed in 4m07s
    ");
}

#[test]
fn progress_maps_each_shard_state_even_without_a_duration() {
    for (state, word, index) in [
        (ShardState::Queued, "queued", 222),
        (ShardState::Provisioning, "provisioning", 114),
        (ShardState::Running, "running", 114),
        (ShardState::Passed, "passed", 151),
        (ShardState::Failed, "failed", 174),
        (ShardState::Interrupted, "interrupted", 216),
        (ShardState::Retrying, "retrying", 216),
        (ShardState::Guard, "guard", 114),
    ] {
        let event = shard_event(1, state, None);
        assert_eq!(
            render_progress(&event, Level::None).unwrap(),
            format!("aspc: gate g-91c0 unit 1/9 {word}")
        );
        let ansi = render_progress(&event, Level::Ansi256).unwrap();
        assert_eq!(
            ansi,
            format!(
                "\x1b[38;5;245maspc:\x1b[39m gate g-91c0 unit 1/9 \x1b[38;5;{index}m{word}\x1b[39m"
            )
        );
        only_foreground(&ansi);
    }
}

#[test]
fn progress_preserves_guard_outcome_and_marks_only_actual_proposals() {
    for (failed_in_parallel, passed_alone, expected) in [
        (true, false, "aspc: gate g-91c0 guard ./unit alone → failed"),
        (true, true, "aspc: gate g-91c0 guard ./unit alone → passed"),
        (false, true, "aspc: gate g-91c0 guard ./unit alone → passed"),
        (
            false,
            false,
            "aspc: gate g-91c0 guard ./unit alone → failed",
        ),
    ] {
        assert_eq!(
            render_guard(
                "g-91c0",
                &GuardResult {
                    unit: "./unit".into(),
                    failed_in_parallel,
                    passed_alone,
                },
                false,
                Level::None
            ),
            expected
        );
    }
    assert_eq!(
        render_guard(
            "g-91c0",
            &GuardResult {
                unit: "./unit".into(),
                failed_in_parallel: true,
                passed_alone: true,
            },
            true,
            Level::Ansi256
        ),
        "\x1b[38;5;245maspc:\x1b[39m gate g-91c0 guard ./unit alone → \x1b[38;5;151mpassed\x1b[39m \x1b[38;5;245m(serial proposal)\x1b[39m"
    );
    let skip = GuardSkip {
        shard: 2,
        units: 1,
        reason: "not re-run: the shard timed out".into(),
    };
    assert_eq!(
        render_guard_skip("unit", &skip, Level::Ansi256),
        "\x1b[38;5;245mguard:\x1b[39m unit shard 2: not re-run: the shard timed out"
    );
}

#[test]
fn progress_counts_passed_steps_and_ignores_nonprogress_replies() {
    let mut event = gate_finished();
    let Response::GateFinished { result, .. } = &mut event else {
        unreachable!()
    };
    result.outcome = Outcome::Failed;
    result.wall_ms = 0;
    let mut failed = result.steps[0].clone();
    failed.outcome = Outcome::Failed;
    result.steps.push(failed);
    assert_eq!(
        render_progress(&event, Level::Ansi256).unwrap(),
        "\x1b[38;5;245maspc:\x1b[39m gate g-91c0 \x1b[38;5;174mfailed\x1b[39m — 1/2 steps passed in 0s"
    );
    assert_eq!(
        render_progress(&Response::Queue { entries: vec![] }, Level::None),
        None
    );
    assert_eq!(
        render_progress(
            &Response::Preempted {
                id: "r-abc".into(),
                reason: "pressure".into()
            },
            Level::Ansi256
        )
        .unwrap(),
        "\x1b[38;5;245maspc:\x1b[39m r-abc \x1b[38;5;216mpreempted\x1b[39m — pressure"
    );
}

#[test]
fn progress_reports_final_outcomes_with_their_own_state_colour() {
    for (outcome, word, index) in [
        (Outcome::Passed, "passed", 151),
        (Outcome::Failed, "failed", 174),
        (Outcome::Queued, "queued", 222),
        (Outcome::Preempted, "preempted", 216),
        (Outcome::ResourceInterrupted, "resource_interrupted", 216),
        (Outcome::Cancelled, "cancelled", 216),
        (Outcome::Deadline, "deadline", 174),
        (Outcome::Skipped, "skipped", 65),
        (Outcome::Error, "error", 174),
    ] {
        let mut event = gate_finished();
        let Response::GateFinished { result, .. } = &mut event else {
            unreachable!()
        };
        result.outcome = outcome;
        result.steps.clear();
        assert_eq!(
            render_progress(&event, Level::None).unwrap(),
            format!("aspc: gate g-91c0 {word} — 0/0 steps passed in 4m07s")
        );
        assert_eq!(
            render_progress(&event, Level::Ansi256).unwrap(),
            format!(
                "\x1b[38;5;245maspc:\x1b[39m gate g-91c0 \x1b[38;5;{index}m{word}\x1b[39m — 0/0 steps passed in 4m07s"
            )
        );
    }
}

fn report_doc() -> HistoryDoc {
    HistoryDoc {
        memory_rule: None,
        refused_calls: vec![],
        suggested_values: vec![],
        from: "2026-12-10T00:00:00Z".into(),
        to: "2026-12-12T00:00:00Z".into(),
        days: 2,
        gates: HistoryGates {
            count: 2,
            wall_ms: 41_000,
            one_at_a_time_ms: 72_000,
        },
        hourly: vec![
            HourlyUse {
                hour: "2026-12-11T00:00:00Z".into(),
                threads: 8,
                busy_avg: 4.0,
                held_avg: 0.0,
                idle_waiting_ms: None,
                idle_waiting_thread_ms: None,
                missed_starts: None,
                corrected: None,
            },
            HourlyUse {
                hour: "2026-12-10T23:00:00Z".into(),
                threads: 8,
                busy_avg: 8.0,
                held_avg: 0.0,
                idle_waiting_ms: None,
                idle_waiting_thread_ms: None,
                missed_starts: None,
                corrected: None,
            },
            HourlyUse {
                hour: "bad date".into(),
                threads: 8,
                busy_avg: 8.0,
                held_avg: 0.0,
                idle_waiting_ms: None,
                idle_waiting_thread_ms: None,
                missed_starts: None,
                corrected: None,
            },
        ],
        held_windows: vec![
            HeldWindow {
                purpose: "build".into(),
                threads: 2,
                from: "10:00".into(),
                to: Some("11:00".into()),
            },
            HeldWindow {
                purpose: "edit".into(),
                threads: 1,
                from: "11:30".into(),
                to: None,
            },
        ],
        waiting_per_day: vec![DailyWait {
            day: "2026-12-10".into(),
            waited_ms: 3_100,
            by_reason: [("cpu".into(), 1_900), ("hold".into(), 1_200)].into(),
        }],
        slowest_units: vec![SlowUnit {
            repo: "/work/project".into(),
            step: "unit".into(),
            unit: "./pkg".into(),
            median_ms: 41_000,
            runs: 2,
        }],
        memory: HistoryMemory {
            mode: MemoryMode::Shadow,
            days_recorded: 2,
            days_required: 7,
            paused_starts: 1,
            waited_starts: 3,
            shadow_paused_starts: None,
            shadow_waited_starts: None,
            shadow_stops: None,
            stops: vec![MemoryStop {
                ts: "11:00".into(),
                repo: None,
                step: None,
                job: "r-abc".into(),
                bytes: 2 * GIB,
            }],
        },
    }
}

#[test]
fn report_lists_measured_totals_and_pads_hours_across_days() {
    let mut doc = report_doc();
    assert_snapshot!(render_report(&doc, Level::None), @r"
    gates  2 · 41s with airspace · 1m12s one at a time
    hourly use (UTC)
      2026-12-10  ·······················█
      2026-12-11  ▄·······················
    idle while waiting  no samples
    held windows  2
      build  2 thr  10:00 → 11:00
      edit  1 thr  11:30 → ongoing
    waiting per day (UTC)
      2026-12-10  3.1s · cpu 1.9s · hold 1.2s
    slowest units
      project  unit  ./pkg  41s median · 2 runs
    memory model
      shadow · 2 days recorded (7 needed) · 1 paused · 3 waited · 1 stopped
      11:00  r-abc  2.0G
    ");
    let ansi = render_report(&doc, Level::Ansi256);
    assert!(ansi.contains("\x1b[38;5;245mhourly use (UTC)\x1b[39m"));
    assert!(ansi.contains("\x1b[38;5;114m█\x1b[39m"));
    assert!(ansi.contains("\x1b[38;5;65m·······················\x1b[39m"));
    only_foreground(&ansi);
    doc.hourly.clear();
    assert_eq!(
        render_report(&doc, Level::None).lines().nth(2),
        Some("  2026-12-10  ························")
    );
}

#[test]
fn report_prints_idle_waiting_hours_and_shadow_decisions() {
    let mut doc = report_doc();
    // 18 000 ms is the least that shows as a hundredth of an hour.
    for (hour, ms, thread_ms) in [(0, 900_000, 2_700_000), (1, 17_999, 18_000)] {
        doc.hourly[hour].idle_waiting_ms = Some(ms);
        doc.hourly[hour].idle_waiting_thread_ms = Some(thread_ms);
    }
    doc.memory.shadow_paused_starts = Some(2);
    doc.memory.shadow_waited_starts = Some(1);
    doc.memory.shadow_stops = Some(3);
    let report = render_report(&doc, Level::None);
    assert_eq!(
        report.lines().skip(4).take(4).collect::<Vec<_>>(),
        [
            "idle while waiting  0.25 h · 0.76 thread-hours · data for 2 hours of 2 days",
            "  2026-12-11T00:00:00Z  0.25 h · 0.75 thread-hours",
            "  2026-12-10T23:00:00Z  <0.01 h · 0.01 thread-hours",
            "held windows  2",
        ]
    );
    assert!(report.ends_with(
        "\n  11:00  r-abc  2.0G\
         \n  would have paused starts 2 times (shadow)\
         \n  would have made 1 job wait (shadow)\
         \n  would have stopped 3 jobs (shadow)"
    ));

    doc.hourly[1].missed_starts = Some([("cpu".into(), 17_000)].into());
    doc.hourly[1].corrected = Some(airspace_proto::IdleWaiting {
        idle_waiting_ms: 360_000,
        idle_waiting_thread_ms: 1_080_000,
        missed_starts: [("cpu".into(), 5_000)].into(),
    });
    let report = render_report(&doc, Level::None);
    assert_eq!(
        report.lines().skip(4).take(6).collect::<Vec<_>>(),
        [
            "idle while waiting  0.25 h · 0.76 thread-hours · data for 2 hours of 2 days",
            "  corrected  0.10 h · 0.30 thread-hours · data for 1 of those hours",
            "  2026-12-11T00:00:00Z  0.25 h · 0.75 thread-hours",
            "  2026-12-10T23:00:00Z  <0.01 h · 0.01 thread-hours",
            "    corrected  0.10 h · 0.30 thread-hours",
            "missed starts  2026-12-10T23:00:00Z  17s (corrected 5s) · top reason cpu",
        ]
    );
    doc.hourly[1].missed_starts = None;

    for hour in &mut doc.hourly {
        hour.corrected = None;
        hour.idle_waiting_ms = Some(0);
        hour.idle_waiting_thread_ms = Some(0);
    }
    doc.hourly.truncate(1);
    doc.days = 1;
    doc.memory.shadow_paused_starts = Some(1);
    doc.memory.shadow_waited_starts = Some(0);
    doc.memory.shadow_stops = Some(1);
    let report = render_report(&doc, Level::None);
    assert!(report.contains(
        "\nidle while waiting  0.00 h · 0.00 thread-hours · data for 1 hour of 1 day\nheld windows"
    ));
    assert!(report.ends_with(
        "\n  11:00  r-abc  2.0G\
         \n  would have paused starts 1 time (shadow)\
         \n  would have stopped 1 job (shadow)"
    ));
}

#[test]
fn measured_capacity_and_gate_progress_fit_at_both_terminal_widths() {
    use airspace_proto::{GateProgress, ResourceUse};

    let mut doc = status();
    doc.profile.name = "gaming".into();
    doc.facts.cpu = Some(ResourceUse {
        total: 32.0,
        usable: 24.0,
        limit: 8.0,
        reserved: 2.0,
        used: 0.4,
        used_elsewhere: 11.0,
        free_to_start: 7.0,
    });
    doc.facts.memory = Some(ResourceUse {
        total: 32 * GIB,
        usable: 24 * GIB,
        limit: 8 * GIB,
        reserved: 2 * GIB,
        used: GIB,
        used_elsewhere: 11 * GIB,
        free_to_start: 7 * GIB,
    });
    doc.facts.memory_rule = Some("hold".into());
    let mut job = doc.running[0].clone();
    job.threads = 1;
    job.repo = Some(format!("/work/{}", "wide-repo".repeat(10)));
    doc.running = vec![job];
    doc.facts
        .running_cpu
        .insert(doc.running[0].job.clone(), 0.4);
    doc.facts.gate_progress.insert(
        "g-1".into(),
        GateProgress {
            running: 8,
            remaining_ms: Some(22_000),
        },
    );
    doc.facts.gate_progress.insert(
        "g-2".into(),
        GateProgress {
            running: 1,
            remaining_ms: None,
        },
    );
    let narrow = render_board(&doc, 80, Level::None);
    let snapshot = narrow
        .lines()
        .skip(1)
        .take(5)
        .collect::<Vec<_>>()
        .join("\n");
    assert_snapshot!(snapshot, @r"
    cpu  32 total · 24 usable · 8 limit (gaming)
      2 reserved · 0.4 used · 11 used elsewhere · 7 free to start
    memory  32.0G total · 24.0G usable · 8.0G limit (gaming)
      2.0G reserved · 1.0G used · 11.0G used elsewhere · 7.0G free to start
    memory rule hold
    ");
    for width in [80, 120] {
        let plain = render_board(&doc, width, Level::None);
        assert_eq!(
            plain.lines().skip(1).take(5).collect::<Vec<_>>().join("\n"),
            snapshot
        );
        assert!(plain.contains("0.4 of 1"), "{plain}");
        assert!(
            plain.contains(
                "▶ g-1 · 8 batches running, 0 waiting\n  the longest has 22 s left as planned"
            ),
            "{plain}"
        );
        assert!(
            plain.contains(
                "▶ g-2 · 1 batch running, 0 waiting\n  progress inside the command is not known"
            ),
            "{plain}"
        );
        let colour = render_board(&doc, width, Level::Ansi256);
        only_foreground(&colour);
        assert!(colour.contains("\u{1b}[38;5;114m▶\u{1b}[39m"));
    }
}

#[test]
fn board_accepts_measured_headroom_without_changing_the_idle_count() {
    for (headroom, suffix) in [
        (0, "9 idle after 0 headroom"),
        (7, "9 idle after 7 headroom"),
    ] {
        let board = render_board_with_headroom(&status(), 80, Level::None, headroom);
        assert!(board.lines().nth(1).unwrap().ends_with(suffix));
    }
}

#[test]
fn board_keeps_memory_at_thirty_cells_and_places_the_margin_marker() {
    let mut doc = status();
    doc.host.mem_total = GIB;
    doc.host.mem_used = u64::MAX;
    doc.margin_bytes = 0;
    let board = render_board(&doc, 80, Level::None);
    assert_eq!(
        &board.lines().nth(2).unwrap()[5..95],
        "██████████████████████████████"
    );

    doc.host.mem_used = 0;
    doc.margin_bytes = u64::MAX;
    let board = render_board(&doc, 80, Level::None);
    assert_eq!(
        &board.lines().nth(2).unwrap()[5..95],
        "┃░░░░░░░░░░░░░░░░░░░░░░░░░░░░░"
    );
}

#[test]
fn line_accounts_for_wide_emoji_and_emoji_presentation_at_the_boundary() {
    let mut doc = status();
    doc.running.clear();
    doc.queued.clear();
    for glyph in ["⚡", "✈️", "1️⃣"] {
        doc.profile.name = format!("{}{glyph}x", "a".repeat(49));
        assert_eq!(
            status_line(&doc, "desk", Level::None),
            format!("9 idle · aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa{glyph}")
        );
        doc.profile.name.insert(0, 'a');
        assert_eq!(
            status_line(&doc, "desk", Level::None),
            "9 idle · aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
    }
}

#[test]
fn queue_keeps_reason_and_unknown_shard_total_after_running_rows_disappear() {
    let mut doc = status();
    doc.running.clear();
    doc.queued[1].need.total = None;
    doc.queued[1].need.free = None;
    doc.queued[1].need.need = None;
    doc.queued[1].detail = "pool setup".into();
    let board = render_board(&doc, 80, Level::None);
    assert_eq!(
        board.lines().nth(6),
        Some("  … g-91c0  tools       unit   go      shard 6    wait cpu: needs 2, 1 idle")
    );
    assert_eq!(
        board.lines().nth(7),
        Some("  … g-a210  webapp      check                     wait mysql: pool setup")
    );
}

#[test]
fn a_hold_on_all_starts_reads_as_paused_without_a_thread_count() {
    let mut history = report_doc();
    history.held_windows = vec![HeldWindow {
        purpose: "starts".into(),
        threads: 0,
        from: "10:00".into(),
        to: Some("11:00".into()),
    }];
    history.memory.days_recorded = 6;
    let report = render_report(&history, Level::None);
    assert!(
        report.contains("\nheld windows  1\n  new starts paused  10:00 → 11:00\n"),
        "{report}"
    );
    assert!(!report.contains("thr "), "{report}");
    assert!(report.contains("6 days recorded (7 needed)"), "{report}");
}

#[test]
fn a_running_part_says_why_the_rest_start_wide() {
    let mut event = shard_event(2, ShardState::Running, None);
    if let Response::Shard { reason, .. } = &mut event {
        *reason = Some("cannot grow: no worker joined".into());
    }
    assert_eq!(
        render_progress(&event, Level::None).as_deref(),
        Some("aspc: gate g-91c0 unit 2/9 running — cannot grow: no worker joined")
    );
}
