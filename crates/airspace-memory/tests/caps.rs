use std::path::Path;

use airspace_memory::{
    Confidence, DecisionKind, Estimate, MemoryModel, Would, cap_for, retry_allowed, retry_estimate,
};
use airspace_model::{CpuList, HostFacts, JobId, MachineConfig};

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;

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

fn known(bytes: u64) -> Estimate {
    Estimate {
        bytes,
        confidence: Confidence::High,
        large: false,
    }
}

#[test]
fn cap_adds_the_percent_margin_when_it_exceeds_the_minimum() {
    let config = machine("").memory;
    assert_eq!(
        cap_for(&known(4 * GIB), &config, 64 * GIB, 4 * GIB),
        5 * GIB
    );
}

#[test]
fn cap_adds_the_minimum_margin_for_small_estimates() {
    let config = machine("").memory;
    assert_eq!(
        cap_for(&known(GIB), &config, 64 * GIB, 4 * GIB),
        GIB + 512 * MIB
    );
}

#[test]
fn cap_is_bounded_by_ram_minus_cushion() {
    let config = machine("").memory;
    assert_eq!(
        cap_for(&known(12 * GIB), &config, 16 * GIB, 4 * GIB),
        12 * GIB
    );
    assert_eq!(
        cap_for(&known(8 * GIB), &config, 16 * GIB, 4 * GIB),
        10 * GIB
    );
}

#[test]
fn retry_is_retry_factor_times_the_larger_of_cap_and_peak() {
    let config = machine("").memory;
    assert_eq!(
        retry_estimate(4 * GIB, 4 * GIB + 512 * MIB, &config),
        5 * GIB + 640 * MIB
    );
    assert_eq!(retry_estimate(8 * GIB, 4 * GIB, &config), 10 * GIB);
}

#[test]
fn retry_follows_a_configured_factor() {
    let config = machine("[memory]\nretry_factor = 2.0\n").memory;
    assert_eq!(retry_estimate(3 * GIB, GIB, &config), 6 * GIB);
    assert_eq!(retry_estimate(GIB, 3 * GIB, &config), 6 * GIB);
}

#[test]
fn retries_stop_after_cap_retries() {
    let one = machine("").memory;
    assert!(retry_allowed(0, &one));
    assert!(!retry_allowed(1, &one));

    let none = machine("[memory]\ncap_retries = 0\n").memory;
    assert!(!retry_allowed(0, &none));

    let two = machine("[memory]\ncap_retries = 2\n").memory;
    assert!(retry_allowed(1, &two));
    assert!(!retry_allowed(2, &two));
}

#[test]
fn model_cap_uses_the_active_cushion_and_reports_a_cap_decision() {
    let config = machine("");
    let mut model = MemoryModel::new(&config.memory, &config.pressure);
    model.set_cushion(8 * GIB);
    let job = JobId("j-0001".into());

    let cap = model.cap(&job, &known(12 * GIB), 16 * GIB, 42);

    assert_eq!(cap.bytes, 8 * GIB);
    assert_eq!(cap.decision.ts_ms, 42);
    assert_eq!(cap.decision.kind, DecisionKind::Cap);
    assert_eq!(cap.decision.would, Would::Admit);
    assert_eq!(cap.decision.job, Some(job));
    assert_eq!(cap.decision.estimate, 12 * GIB);
    assert_eq!(cap.decision.cushion, 8 * GIB);
    assert_eq!(config.memory.mode, airspace_model::MemoryMode::Hold);
    assert!(!cap.decision.enforced);
}

#[test]
fn model_cap_decision_is_enforced_in_enforce_mode() {
    let config = machine("[memory]\nmode = \"enforce\"\n");
    let model = MemoryModel::new(&config.memory, &config.pressure);
    let cap = model.cap(&JobId("j-0001".into()), &known(GIB), 64 * GIB, 0);
    assert!(cap.decision.enforced);
}
