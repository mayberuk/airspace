use std::collections::BTreeMap;
use std::path::Path;

use airspace_memory::{DecisionKind, PressureGate, PressureState, PressureUpdate, Victim, Would};
use airspace_model::{
    CpuList, HostFacts, HostSnapshot, JobId, MachineConfig, PressureLine, PressureSample,
};

const GIB: u64 = 1 << 30;
const WINDOW_MS: u64 = 2_000;
const CUSHION: u64 = 4 * GIB;
/// Either side of a third of the 64 GiB, where stalls start to count.
const LOW: u64 = 21 * GIB;
const PLENTY: u64 = 22 * GIB;
const SCARCE: u64 = 3 * GIB;

#[expect(
    clippy::default_trait_access,
    reason = "this crate has no jiff dependency to name the timestamp type"
)]
fn snapshot(mem_available: u64, some_us: u64, full_us: u64) -> HostSnapshot {
    let line = |total_us| {
        Some(PressureLine {
            avg10: 0.0,
            total_us,
        })
    };
    HostSnapshot {
        sampled_at: Default::default(),
        cpu_busy: BTreeMap::new(),
        mem_total: 64 * GIB,
        mem_available,
        psi_memory: PressureSample {
            some: line(some_us),
            full: line(full_us),
        },
        psi_cpu: PressureSample::default(),
    }
}

/// Feeds whole two-second pressure windows; stall shares are in basis points of the window.
struct Feed {
    gate: PressureGate,
    at_ms: u64,
    some_us: u64,
    full_us: u64,
}

impl Feed {
    fn new() -> Self {
        Self::with_mode(Some("memory.mode='shadow'"))
    }

    fn with_mode(raw: Option<&str>) -> Self {
        let host = HostFacts {
            name: "test".into(),
            threads: 32,
            mem_total: 64 * GIB,
            l3_cpu0: CpuList::default(),
        };
        let config =
            MachineConfig::resolve_with_state_dir(raw, &host, Path::new("/nonexistent-state"))
                .expect("default machine config");
        let mut gate = PressureGate::new(&config.pressure, &config.memory);
        gate.set_cushion(CUSHION);
        let initial = gate.update(&snapshot(PLENTY, 0, 0), 0);
        assert_eq!(initial.state, PressureState::Open);
        Self {
            gate,
            at_ms: 0,
            some_us: 0,
            full_us: 0,
        }
    }

    fn window(&mut self, some_bp: u64, full_bp: u64, mem_available: u64) -> PressureUpdate {
        self.at_ms += WINDOW_MS;
        self.some_us += some_bp * WINDOW_MS * 1000 / 10_000;
        self.full_us += full_bp * WINDOW_MS * 1000 / 10_000;
        self.gate.update(
            &snapshot(mem_available, self.some_us, self.full_us),
            self.at_ms,
        )
    }

    fn state(&mut self, some_bp: u64, full_bp: u64, mem_available: u64) -> PressureState {
        self.window(some_bp, full_bp, mem_available).state
    }

    fn missing(&mut self, absent: (bool, bool), mem_available: u64) -> PressureState {
        self.at_ms += WINDOW_MS;
        self.missing_at(self.at_ms, absent, mem_available)
    }

    fn missing_at(
        &mut self,
        at_ms: u64,
        (some, full): (bool, bool),
        mem_available: u64,
    ) -> PressureState {
        let mut host = snapshot(mem_available, self.some_us, self.full_us);
        if some {
            host.psi_memory.some = None;
        }
        if full {
            host.psi_memory.full = None;
        }
        self.gate.update(&host, at_ms).state
    }

    fn paused() -> Self {
        let mut feed = Self::new();
        assert_eq!(feed.state(600, 0, LOW), PressureState::Paused);
        feed
    }

    fn stopping() -> Self {
        let mut feed = Self::new();
        assert_eq!(feed.state(0, 200, LOW), PressureState::Stopping);
        feed
    }
}

fn victim(
    name: &str,
    rerunnable: bool,
    preemptible: bool,
    resident: u64,
    elapsed_ms: u64,
) -> Victim {
    Victim {
        job: JobId(name.into()),
        rerunnable,
        preemptible,
        resident,
        elapsed_ms,
    }
}

#[test]
fn hold_pauses_even_under_urgent_pressure_and_never_picks_a_victim() {
    let mut feed = Feed::with_mode(None);
    let update = feed.window(0, 200, LOW);
    assert_eq!(update.state, PressureState::Paused);
    let decision = update.decision.unwrap();
    assert_eq!(decision.would, Would::Pause);
    assert!(decision.enforced);
    assert_eq!(
        feed.gate
            .pick_victim(&[victim("a", true, true, GIB, 1)], WINDOW_MS),
        None
    );
}

#[test]
fn full_meeting_urgent_full_moves_to_stopping() {
    let mut feed = Feed::new();
    let update = feed.window(0, 200, LOW);
    assert_eq!(update.state, PressureState::Stopping);
    assert_eq!(feed.gate.state(), PressureState::Stopping);
}

#[test]
fn full_below_urgent_full_with_low_some_stays_open() {
    let mut feed = Feed::new();
    assert_eq!(feed.state(100, 199, LOW), PressureState::Open);
}

#[test]
fn some_at_pause_some_stays_open_and_above_pauses() {
    let mut feed = Feed::new();
    assert_eq!(feed.state(500, 0, LOW), PressureState::Open);

    let update = feed.window(501, 0, LOW);
    assert_eq!(update.state, PressureState::Paused);
    let decision = update.decision.expect("a pause decision");
    assert_eq!(decision.kind, DecisionKind::Pause);
    assert_eq!(decision.would, Would::Pause);
    assert_eq!(decision.ts_ms, 4_000);
    assert_eq!(decision.job, None);
    assert!(!decision.enforced);
    assert_eq!(decision.mem_available, LOW);
    assert_eq!(decision.cushion, CUSHION);
    assert!((decision.psi_some - 5.01).abs() < 1e-9);
    assert!(decision.psi_full.abs() < 1e-9);
}

#[test]
fn stalls_with_a_third_of_the_memory_available_stop_no_start_and_no_job() {
    for mode in ["hold", "enforce"] {
        let mut feed = Feed::with_mode(Some(&format!("memory.mode='{mode}'")));
        for _ in 0..3 {
            let update = feed.window(5_000, 5_000, PLENTY);
            assert_eq!(update.state, PressureState::Open, "{mode}");
            assert_eq!(update.decision, None, "{mode}");
        }
        assert_ne!(feed.state(5_000, 5_000, LOW), PressureState::Open, "{mode}");
    }
}

#[test]
fn a_pause_ends_once_a_third_of_the_memory_is_available_for_the_resume_windows() {
    let mut feed = Feed::paused();
    assert_eq!(feed.state(600, 300, PLENTY), PressureState::Paused);
    assert_eq!(feed.state(600, 300, PLENTY), PressureState::Open);
}

#[test]
fn stalls_count_while_a_group_around_the_jobs_is_short_whatever_the_host_has() {
    for (limit, available, state) in [
        (16 * GIB, 5 * GIB, PressureState::Paused),
        (16 * GIB, 6 * GIB, PressureState::Open),
    ] {
        let mut feed = Feed::with_mode(None);
        let update = feed
            .gate
            .update_in(&snapshot(PLENTY, 200_000, 100_000), WINDOW_MS, || {
                Some((limit, available))
            });
        assert_eq!(update.state, state, "{available} available");
    }
}

#[test]
fn a_cushion_above_a_third_of_the_memory_is_where_stalls_start_to_count() {
    let mut feed = Feed::with_mode(None);
    feed.gate.set_cushion(30 * GIB);
    assert_eq!(feed.state(600, 0, 30 * GIB), PressureState::Open);
    assert_eq!(feed.state(600, 0, 29 * GIB), PressureState::Paused);
}

#[test]
fn an_unchanged_state_reports_no_decision() {
    let mut feed = Feed::paused();
    assert_eq!(feed.window(600, 0, LOW).decision, None);
}

#[test]
fn updates_inside_a_window_do_not_evaluate_it() {
    let mut feed = Feed::new();
    let early = feed.gate.update(&snapshot(LOW, 0, 1_000_000), 1_999);
    assert_eq!(early.state, PressureState::Open);
    let due = feed.gate.update(&snapshot(LOW, 0, 1_000_000), 2_000);
    assert_eq!(due.state, PressureState::Stopping);
}

#[test]
fn some_at_stop_some_for_stop_windows_with_scarce_memory_stops() {
    let mut feed = Feed::new();
    assert_eq!(feed.state(1000, 0, SCARCE), PressureState::Paused);
    assert_eq!(feed.state(1000, 0, SCARCE), PressureState::Stopping);
}

#[test]
fn high_some_with_memory_at_the_cushion_only_pauses() {
    let mut feed = Feed::new();
    for _ in 0..4 {
        assert_eq!(feed.state(2000, 0, CUSHION), PressureState::Paused);
    }
}

#[test]
fn high_some_windows_must_be_consecutive() {
    let mut feed = Feed::new();
    assert_eq!(feed.state(1000, 0, SCARCE), PressureState::Paused);
    assert_eq!(feed.state(999, 0, SCARCE), PressureState::Paused);
    assert_eq!(feed.state(1000, 0, SCARCE), PressureState::Paused);
    assert_eq!(feed.state(1000, 0, SCARCE), PressureState::Stopping);
}

#[test]
fn resumes_after_resume_windows_calm_windows() {
    let mut feed = Feed::paused();
    assert_eq!(feed.state(199, 0, LOW), PressureState::Paused);
    let update = feed.window(199, 0, LOW);
    assert_eq!(update.state, PressureState::Open);
    let decision = update.decision.expect("a resume decision");
    assert_eq!(decision.kind, DecisionKind::Resume);
    assert_eq!(decision.would, Would::Resume);
}

#[test]
fn full_stall_at_resume_full_resets_the_calm_count() {
    let mut feed = Feed::paused();
    assert_eq!(feed.state(100, 99, LOW), PressureState::Paused);
    assert_eq!(feed.state(100, 100, LOW), PressureState::Paused);
    assert_eq!(feed.state(100, 99, LOW), PressureState::Paused);
    assert_eq!(feed.state(100, 99, LOW), PressureState::Open);
}

/// Which lines of a memory pressure reading are absent.
const ABSENT: [(bool, bool); 3] = [(true, false), (false, true), (true, true)];

#[test]
fn a_missing_reading_restarts_the_calm_count_from_a_fresh_baseline() {
    for absent in ABSENT {
        let mut feed = Feed::paused();
        assert_eq!(feed.state(100, 0, LOW), PressureState::Paused);
        assert_eq!(feed.missing(absent, LOW), PressureState::Paused);
        assert_eq!(feed.state(100, 0, LOW), PressureState::Paused, "baseline");
        assert_eq!(feed.state(100, 0, LOW), PressureState::Paused, "one calm");
        assert_eq!(feed.state(100, 0, LOW), PressureState::Open, "{absent:?}");

        let mut feed = Feed::paused();
        assert_eq!(feed.state(100, 0, LOW), PressureState::Paused);
        assert_eq!(
            feed.missing_at(feed.at_ms + 250, absent, LOW),
            PressureState::Paused
        );
        assert_eq!(
            feed.state(100, 0, LOW),
            PressureState::Paused,
            "baseline after a gap inside a window, {absent:?}"
        );
        assert_eq!(feed.state(100, 0, LOW), PressureState::Paused, "one calm");
        assert_eq!(feed.state(100, 0, LOW), PressureState::Open, "{absent:?}");
    }
}

#[test]
fn a_missing_reading_breaks_a_run_of_high_windows() {
    for absent in ABSENT {
        let mut feed = Feed::new();
        assert_eq!(feed.state(1000, 0, SCARCE), PressureState::Paused);
        assert_eq!(feed.missing(absent, SCARCE), PressureState::Paused);
        assert_eq!(feed.state(1000, 0, SCARCE), PressureState::Paused);
        assert_eq!(feed.state(1000, 0, SCARCE), PressureState::Paused);
        assert_eq!(feed.state(1000, 0, SCARCE), PressureState::Stopping);
    }
}

#[test]
fn some_at_resume_some_is_not_calm() {
    let mut feed = Feed::paused();
    for _ in 0..3 {
        assert_eq!(feed.state(200, 0, LOW), PressureState::Paused);
    }
}

#[test]
fn victim_is_the_cheapest_rerunnable_preemptible_job_holding_memory() {
    let mut feed = Feed::stopping();
    let running = [
        victim("j-not-rerunnable", false, true, 8 * GIB, 1),
        victim("j-not-preemptible", true, false, 8 * GIB, 2),
        victim("j-empty", true, true, 0, 3),
        victim("j-long", true, true, 2 * GIB, 60_000),
        victim("j-short", true, true, GIB, 30_000),
    ];

    let stop = feed.gate.pick_victim(&running, 6_500).expect("a victim");

    assert_eq!(stop.job, JobId("j-short".into()));
    assert_eq!(stop.decision.kind, DecisionKind::Stop);
    assert_eq!(stop.decision.would, Would::Stop);
    assert_eq!(stop.decision.job, Some(JobId("j-short".into())));
    assert_eq!(stop.decision.estimate, GIB);
    assert_eq!(stop.decision.ts_ms, 6_500);
}

#[test]
fn equal_elapsed_prefers_the_larger_resident_job() {
    let mut feed = Feed::stopping();
    let running = [
        victim("j-a", true, true, GIB, 5_000),
        victim("j-b", true, true, 3 * GIB, 5_000),
    ];
    let stop = feed.gate.pick_victim(&running, 0).expect("a victim");
    assert_eq!(stop.job, JobId("j-b".into()));
}

#[test]
fn never_picks_a_job_that_is_not_preemptible_or_not_rerunnable() {
    let mut feed = Feed::stopping();
    let running = [
        victim("j-not-rerunnable", false, true, 8 * GIB, 1),
        victim("j-not-preemptible", true, false, 8 * GIB, 1),
        victim("j-neither", false, false, 8 * GIB, 1),
    ];
    assert_eq!(feed.gate.pick_victim(&running, 0), None);
}

#[test]
fn no_victim_outside_stopping() {
    let running = [victim("j-a", true, true, GIB, 1)];
    let mut open = Feed::new();
    assert_eq!(open.gate.pick_victim(&running, 0), None);
    let mut paused = Feed::paused();
    assert_eq!(paused.gate.pick_victim(&running, 0), None);
}

#[test]
fn one_stop_at_a_time_until_exit_and_a_fresh_window() {
    let mut feed = Feed::stopping();
    let running = [
        victim("j-first", true, true, GIB, 1_000),
        victim("j-second", true, true, GIB, 2_000),
    ];
    let first = feed.gate.pick_victim(&running, 0).expect("a victim");
    assert_eq!(first.job, JobId("j-first".into()));
    assert_eq!(feed.gate.pick_victim(&running[1..], 0), None);

    assert_eq!(feed.state(0, 500, LOW), PressureState::Stopping);
    assert_eq!(feed.gate.pick_victim(&running[1..], 0), None);

    feed.gate.victim_exited(&JobId("j-second".into()));
    assert_eq!(feed.gate.pick_victim(&running[1..], 0), None);

    feed.gate.victim_exited(&first.job);
    assert_eq!(feed.gate.pick_victim(&running[1..], 0), None);
    assert_eq!(feed.state(0, 500, LOW), PressureState::Stopping);
    assert_eq!(feed.gate.pick_victim(&running[1..], 0), None);
    assert_eq!(feed.state(0, 500, LOW), PressureState::Stopping);

    let second = feed
        .gate
        .pick_victim(&running[1..], 0)
        .expect("a second victim");
    assert_eq!(second.job, JobId("j-second".into()));
}

#[test]
fn a_calm_read_after_the_stop_pauses_then_resumes() {
    let mut feed = Feed::stopping();
    let running = [victim("j-a", true, true, GIB, 1)];
    let stop = feed.gate.pick_victim(&running, 0).expect("a victim");
    feed.gate.victim_exited(&stop.job);
    assert_eq!(feed.state(0, 0, LOW), PressureState::Stopping);

    let update = feed.window(100, 0, LOW);
    assert_eq!(update.state, PressureState::Paused);
    assert_eq!(
        update.decision.map(|decision| decision.kind),
        Some(DecisionKind::Pause)
    );
    assert_eq!(feed.state(100, 0, LOW), PressureState::Open);
}
