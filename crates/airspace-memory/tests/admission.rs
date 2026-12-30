use std::collections::BTreeMap;
use std::path::Path;

use airspace_memory::{
    Confidence, DecisionKind, Estimate, Growth, MemVerdict, MemoryModel, PressureState, Usage,
    Would,
};
use airspace_model::{
    CpuList, HostFacts, HostSnapshot, JobId, MachineConfig, PressureLine, PressureSample,
    WaitReason,
};

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;
const PLENTY: u64 = 48 * GIB;

fn machine(raw: &str) -> MachineConfig {
    let host = HostFacts {
        name: "test".into(),
        threads: 32,
        mem_total: 64 * GIB,
        l3_cpu0: CpuList::default(),
    };
    MachineConfig::resolve_with_state_dir(Some(raw), &host, Path::new("/nonexistent-state"))
        .expect("valid machine config")
}

fn model_from(raw: &str) -> MemoryModel {
    let config = machine(raw);
    let mut model = MemoryModel::new(&config.memory, &config.pressure);
    model.set_cushion(4 * GIB);
    model
}

fn model() -> MemoryModel {
    model_from("[memory]\nlarge_cutoff = \"8GiB\"\n")
}

#[expect(
    clippy::default_trait_access,
    reason = "this crate has no jiff dependency to name the timestamp type"
)]
fn host_with_psi(mem_available: u64, some_us: u64, full_us: u64) -> HostSnapshot {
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

fn host(mem_available: u64) -> HostSnapshot {
    host_with_psi(mem_available, 0, 0)
}

fn job(name: &str) -> JobId {
    JobId(name.into())
}

fn known(bytes: u64) -> Estimate {
    Estimate {
        bytes,
        confidence: Confidence::High,
        large: false,
    }
}

fn large(bytes: u64) -> Estimate {
    Estimate {
        bytes,
        confidence: Confidence::High,
        large: true,
    }
}

fn unknown(bytes: u64) -> Estimate {
    Estimate {
        bytes,
        confidence: Confidence::Low,
        large: false,
    }
}

fn growing(learned: u64) -> Vec<Growth> {
    vec![Growth {
        job: job("j-running"),
        learned,
    }]
}

fn verdict(
    model: &MemoryModel,
    estimate: &Estimate,
    host: &HostSnapshot,
    running: &[Growth],
    pending: &[Estimate],
    now_ms: u64,
) -> MemVerdict {
    model
        .assess(
            &job("j-candidate"),
            estimate,
            host,
            running,
            pending,
            now_ms,
        )
        .verdict
}

fn reason(verdict: &MemVerdict) -> Option<WaitReason> {
    match verdict {
        MemVerdict::Admit => None,
        MemVerdict::Wait { reason, .. } => Some(reason.clone()),
    }
}

#[test]
fn worked_example_admits_the_first_and_waits_the_second_in_one_plan() {
    let model = model();
    let first = known(6 * GIB);
    let host = host(17 * GIB);
    let running = growing(3 * GIB);

    let admitted = model.assess(&job("j-first"), &first, &host, &running, &[], 0);
    assert_eq!(admitted.verdict, MemVerdict::Admit);
    let decision = admitted.decision;
    assert_eq!(decision.kind, DecisionKind::Admit);
    assert_eq!(decision.would, Would::Admit);
    assert_eq!(decision.job, Some(job("j-first")));
    assert_eq!(decision.mem_available, 17 * GIB);
    assert_eq!(decision.cushion, 4 * GIB);
    assert_eq!(decision.growth_sum, 3 * GIB);
    assert_eq!(decision.estimate, 6 * GIB);
    assert!(decision.enforced);

    let second = model.assess(
        &job("j-second"),
        &known(6 * GIB),
        &host,
        &running,
        &[first],
        0,
    );
    assert_eq!(reason(&second.verdict), Some(WaitReason::Memory));
    assert_eq!(second.decision.would, Would::Wait);
    assert!(second.decision.enforced);
    assert_eq!(
        second.decision.detail,
        "memory: needs 6 GiB, 4 GiB free after the 4 GiB kept"
    );
    assert_eq!(second.decision.job, Some(job("j-second")));
}

#[test]
fn worked_example_second_waits_once_the_first_is_charged() {
    let mut model = model();
    model.charge(&job("j-first"), &known(6 * GIB), 0);
    assert_eq!(model.debits(), 6 * GIB);
    let second = verdict(
        &model,
        &known(6 * GIB),
        &host(17 * GIB),
        &growing(3 * GIB),
        &[],
        0,
    );
    assert_eq!(reason(&second), Some(WaitReason::Memory));
}

#[test]
fn an_exact_fit_admits_and_one_byte_more_waits() {
    let model = model();
    let host = host(17 * GIB);
    let running = growing(3 * GIB);
    assert_eq!(
        verdict(&model, &large(10 * GIB), &host, &running, &[], 0),
        MemVerdict::Admit
    );
    assert_eq!(
        reason(&verdict(
            &model,
            &large(10 * GIB + 1),
            &host,
            &running,
            &[],
            0
        )),
        Some(WaitReason::Memory)
    );
}

#[test]
fn memory_below_the_cushion_waits() {
    let model = model();
    assert_eq!(
        reason(&verdict(
            &model,
            &known(1),
            &host(3 * GIB),
            &growing(0),
            &[],
            0
        )),
        Some(WaitReason::Memory)
    );
}

#[test]
fn hold_allows_only_the_first_start_without_room() {
    let mut model = model();
    model.set_profile("gaming", GIB);
    let first = large(64 * GIB);
    let start = model.assess(&job("first"), &first, &host(0), &[], &[], 0);
    assert_eq!(start.verdict, MemVerdict::Admit);
    assert_eq!(
        start.decision.detail,
        "starting one job because none is running"
    );
    assert_eq!(
        reason(&verdict(&model, &known(1), &host(PLENTY), &[], &[first], 0)),
        Some(WaitReason::Memory)
    );
    model.charge(&job("first"), &first, 0);
    assert_eq!(
        reason(&verdict(&model, &known(1), &host(PLENTY), &[], &[], 0)),
        Some(WaitReason::Memory)
    );
}

#[test]
fn profile_counts_resident_and_only_the_unseen_part_of_each_start() {
    let mut model = model();
    model.set_profile("gaming", 16 * GIB);
    let running = growing(2 * GIB);
    model.charge(&job("j-running"), &known(10 * GIB), 0);
    model.observe(&job("j-running"), Usage::Session { rss: 7 * GIB }, 250);
    let pending = [known(2 * GIB)];
    let check = |bytes| {
        verdict(
            &model,
            &known(bytes),
            &host(PLENTY),
            &running,
            &pending,
            250,
        )
    };
    assert_eq!(check(4 * GIB), MemVerdict::Admit);
    assert_eq!(
        check(4 * GIB + 1),
        MemVerdict::Wait {
            reason: WaitReason::Memory,
            detail: "the gaming profile allows 16 GiB, 7 GiB in use, 5 GiB reserved for starts"
                .into(),
        }
    );
    assert_eq!(
        verdict(
            &model,
            &known(2 * GIB + GIB / 10),
            &host(10 * GIB + GIB * 4 / 10),
            &running,
            &[],
            250
        ),
        MemVerdict::Wait {
            reason: WaitReason::Memory,
            detail: "memory: needs 2.1 GiB, 1.4 GiB free after the 4 GiB kept".into()
        }
    );
}

#[test]
fn the_cushion_follows_set_cushion() {
    let mut model = model();
    model.set_cushion(2 * GIB);
    assert_eq!(model.cushion(), 2 * GIB);
    let verdict = verdict(
        &model,
        &known(6 * GIB),
        &host(17 * GIB),
        &growing(3 * GIB),
        &[known(6 * GIB)],
        0,
    );
    assert_eq!(verdict, MemVerdict::Admit);
}

#[test]
fn the_default_cushion_is_desktop_cushion() {
    let config = machine("[memory]\ndesktop_cushion = \"3GiB\"\n");
    let model = MemoryModel::new(&config.memory, &config.pressure);
    assert_eq!(model.cushion(), 3 * GIB);
}

#[test]
fn growth_forecast_takes_recent_positive_growth_over_learned() {
    let mut model = model();
    model.observe(&job("j-running"), Usage::Session { rss: GIB }, 0);
    model.observe(&job("j-running"), Usage::Session { rss: 4 * GIB }, 1_000);
    let host = host(17 * GIB);
    let running = growing(GIB);

    let first = model.assess(
        &job("j-first"),
        &known(6 * GIB),
        &host,
        &running,
        &[],
        1_000,
    );
    assert_eq!(first.decision.growth_sum, 3 * GIB);
    assert_eq!(first.verdict, MemVerdict::Admit);
    assert_eq!(
        reason(&verdict(
            &model,
            &known(6 * GIB),
            &host,
            &running,
            &[known(6 * GIB)],
            1_000
        )),
        Some(WaitReason::Memory)
    );
}

#[test]
fn growth_counts_only_the_last_two_seconds() {
    let mut model = model();
    model.observe(&job("j-running"), Usage::Session { rss: GIB }, 0);
    model.observe(&job("j-running"), Usage::Session { rss: 4 * GIB }, 500);
    let host = host(PLENTY);
    let running = growing(GIB);

    let at_edge = model.assess(&job("j-c"), &known(GIB), &host, &running, &[], 2_000);
    assert_eq!(at_edge.decision.growth_sum, 3 * GIB);
    let past_edge = model.assess(&job("j-c"), &known(GIB), &host, &running, &[], 2_001);
    assert_eq!(past_edge.decision.growth_sum, GIB);
}

#[test]
fn shrinking_memory_is_not_growth() {
    let mut model = model();
    model.observe(&job("j-running"), Usage::Session { rss: 4 * GIB }, 0);
    model.observe(&job("j-running"), Usage::Session { rss: GIB }, 250);
    let assessed = model.assess(
        &job("j-c"),
        &known(GIB),
        &host(PLENTY),
        &growing(0),
        &[],
        250,
    );
    assert_eq!(assessed.decision.growth_sum, 0);
}

#[test]
fn growth_sums_every_running_job() {
    let model = model();
    let running = [
        Growth {
            job: job("j-a"),
            learned: GIB,
        },
        Growth {
            job: job("j-b"),
            learned: 2 * GIB,
        },
    ];
    let assessed = model.assess(&job("j-c"), &known(GIB), &host(PLENTY), &running, &[], 0);
    assert_eq!(assessed.decision.growth_sum, 3 * GIB);
}

#[test]
fn a_debit_shrinks_by_anon_plus_shmem_and_never_grows_back() {
    let mut model = model();
    model.charge(&job("j-a"), &known(6 * GIB), 0);
    model.observe(
        &job("j-a"),
        Usage::Leaf {
            anon: 1536 * MIB,
            shmem: 512 * MIB,
        },
        250,
    );
    assert_eq!(model.debits(), 4 * GIB);
    model.observe(
        &job("j-a"),
        Usage::Leaf {
            anon: GIB,
            shmem: 0,
        },
        500,
    );
    assert_eq!(model.debits(), 4 * GIB);
}

#[test]
fn a_debit_shrinks_by_session_rss_in_advisory_mode() {
    let mut model = model();
    model.charge(&job("j-a"), &known(6 * GIB), 0);
    model.observe(&job("j-a"), Usage::Session { rss: 2 * GIB }, 250);
    assert_eq!(model.debits(), 4 * GIB);
}

#[test]
fn a_debit_is_released_after_settle_and_two_fresh_samples() {
    let mut model = model();
    model.charge(&job("j-a"), &known(6 * GIB), 1_000);
    model.observe(&job("j-a"), Usage::Session { rss: 0 }, 2_999);
    model.observe(&job("j-a"), Usage::Session { rss: 0 }, 3_000);
    assert_eq!(model.debits(), 6 * GIB);
    model.observe(&job("j-a"), Usage::Session { rss: 0 }, 3_250);
    assert_eq!(model.debits(), 0);
}

#[test]
fn release_drops_the_debit() {
    let mut model = model();
    model.charge(&job("j-a"), &known(6 * GIB), 0);
    model.charge(&job("j-b"), &known(GIB), 0);
    model.release(&job("j-a"));
    assert_eq!(model.debits(), GIB);
}

#[test]
fn decisions_are_enforced_in_enforce_mode() {
    let model = model_from("[memory]\nmode = \"enforce\"\n");
    let assessed = model.assess(&job("j-a"), &known(GIB), &host(PLENTY), &[], &[], 0);
    assert!(assessed.decision.enforced);
}

#[test]
fn an_unobserved_large_start_holds_the_next_bursty_start() {
    let mut model = model();
    model.charge(&job("j-big"), &large(8 * GIB), 0);
    let host = host(PLENTY);

    let next_large = verdict(&model, &large(8 * GIB), &host, &[], &[], 0);
    let MemVerdict::Wait {
        reason: why,
        detail,
    } = next_large
    else {
        panic!("expected a wait, got {next_large:?}");
    };
    assert_eq!(why, WaitReason::StartBurst);
    assert!(detail.starts_with("start_burst"), "{detail}");

    assert_eq!(
        reason(&verdict(&model, &unknown(GIB), &host, &[], &[], 0)),
        Some(WaitReason::StartBurst)
    );
    assert_eq!(
        verdict(&model, &known(GIB), &host, &[], &[], 0),
        MemVerdict::Admit
    );
}

#[test]
fn an_unobserved_low_confidence_start_holds_a_large_start() {
    let mut model = model();
    model.charge(&job("j-new"), &unknown(GIB), 0);
    assert_eq!(
        reason(&verdict(
            &model,
            &large(8 * GIB),
            &host(PLENTY),
            &[],
            &[],
            0
        )),
        Some(WaitReason::StartBurst)
    );
}

#[test]
fn an_unobserved_known_small_start_holds_nothing() {
    let mut model = model();
    model.charge(&job("j-small"), &known(GIB), 0);
    assert_eq!(
        verdict(&model, &large(8 * GIB), &host(PLENTY), &[], &[], 0),
        MemVerdict::Admit
    );
}

#[test]
fn a_bursty_start_earlier_in_the_plan_holds_the_next() {
    let model = model();
    let host = host(PLENTY);
    assert_eq!(
        reason(&verdict(
            &model,
            &unknown(GIB),
            &host,
            &[],
            &[large(8 * GIB)],
            0
        )),
        Some(WaitReason::StartBurst)
    );
    assert_eq!(
        verdict(&model, &unknown(GIB), &host, &[], &[known(GIB)], 0),
        MemVerdict::Admit
    );
}

#[test]
fn a_bursty_start_frees_the_slot_once_observed() {
    let mut model = model();
    model.charge(&job("j-big"), &large(8 * GIB), 0);
    let host = host(PLENTY);
    model.observe(&job("j-big"), Usage::Session { rss: GIB }, 2_000);
    assert_eq!(
        reason(&verdict(&model, &large(8 * GIB), &host, &[], &[], 2_000)),
        Some(WaitReason::StartBurst)
    );
    model.observe(&job("j-big"), Usage::Session { rss: GIB }, 2_250);
    assert_eq!(
        verdict(&model, &large(8 * GIB), &host, &[], &[], 2_250),
        MemVerdict::Admit
    );
}

#[test]
fn a_bursty_start_frees_the_slot_when_released() {
    let mut model = model();
    model.charge(&job("j-big"), &large(8 * GIB), 0);
    model.release(&job("j-big"));
    assert_eq!(
        verdict(&model, &large(8 * GIB), &host(PLENTY), &[], &[], 0),
        MemVerdict::Admit
    );
}

struct Psi {
    at_ms: u64,
    some_us: u64,
    full_us: u64,
}

impl Psi {
    fn window(&mut self, model: &mut MemoryModel, some_bp: u64, full_bp: u64) -> PressureState {
        self.at_ms += 2_000;
        self.some_us += some_bp * 200;
        self.full_us += full_bp * 200;
        model
            .pressure_mut()
            .update(
                &host_with_psi(20 * GIB, self.some_us, self.full_us),
                self.at_ms,
            )
            .state
    }
}

fn psi(model: &mut MemoryModel) -> Psi {
    model.pressure_mut().update(&host_with_psi(PLENTY, 0, 0), 0);
    Psi {
        at_ms: 0,
        some_us: 0,
        full_us: 0,
    }
}

#[test]
fn paused_or_stopping_pressure_holds_every_start() {
    let mut model = model_from("[memory]\nmode='enforce'");
    let mut psi = psi(&mut model);
    assert_eq!(psi.window(&mut model, 600, 0), PressureState::Paused);
    assert_eq!(
        reason(&verdict(&model, &known(GIB), &host(PLENTY), &[], &[], 0)),
        Some(WaitReason::Pressure)
    );
    assert_eq!(psi.window(&mut model, 0, 300), PressureState::Stopping);
    assert_eq!(
        reason(&verdict(&model, &known(GIB), &host(PLENTY), &[], &[], 0)),
        Some(WaitReason::Pressure)
    );
}

#[test]
fn resuming_reopens_with_one_start_until_it_is_observed() {
    let mut model = model();
    let mut psi = psi(&mut model);
    assert_eq!(psi.window(&mut model, 600, 0), PressureState::Paused);
    assert_eq!(psi.window(&mut model, 0, 0), PressureState::Paused);
    assert_eq!(psi.window(&mut model, 0, 0), PressureState::Open);
    let host = host(PLENTY);
    let first = known(GIB);

    assert_eq!(
        verdict(&model, &first, &host, &[], &[], 6_000),
        MemVerdict::Admit
    );
    assert_eq!(
        reason(&verdict(&model, &known(GIB), &host, &[], &[first], 6_000)),
        Some(WaitReason::Pressure)
    );

    model.charge(&job("j-first"), &first, 6_000);
    assert_eq!(
        reason(&verdict(&model, &known(GIB), &host, &[], &[], 6_000)),
        Some(WaitReason::Pressure)
    );

    model.observe(&job("j-first"), Usage::Session { rss: GIB }, 8_000);
    model.observe(&job("j-first"), Usage::Session { rss: GIB }, 8_250);
    assert_eq!(
        verdict(&model, &known(GIB), &host, &[], &[], 8_250),
        MemVerdict::Admit
    );
    assert_eq!(
        verdict(&model, &known(GIB), &host, &[], &[known(GIB)], 8_250),
        MemVerdict::Admit
    );
}

#[test]
fn an_open_gate_that_never_paused_does_not_limit_starts() {
    let model = model();
    assert_eq!(
        verdict(
            &model,
            &known(GIB),
            &host(PLENTY),
            &[],
            &[known(GIB), known(GIB)],
            0
        ),
        MemVerdict::Admit
    );
}
