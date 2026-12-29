use std::collections::BTreeMap;
use std::fs;
use std::time::Duration;

use airspace_model::ClassKey;
use airspace_store::{Estimates, StoredTime};
use tempfile::tempdir;

fn class(tool: &str) -> ClassKey {
    ClassKey {
        tool: tool.into(),
        repo: "/repo".into(),
    }
}

#[test]
fn newest_peaks_are_bounded_independently_by_class_and_fingerprint() {
    let state = tempdir().unwrap();
    let cargo = class("cargo");
    let bun = class("bun");
    let mut estimates = Estimates::load_with_history_runs(state.path(), 2).unwrap();
    assert_eq!(estimates.peaks(&cargo), [] as [u64; 0]);
    estimates.record_peak(&cargo, 1, 90);
    estimates.record_peak(&cargo, 1, 10);
    assert_eq!(estimates.peaks(&cargo), [90, 10]);
    estimates.record_peak(&cargo, 2, 30);
    assert_eq!(estimates.peaks(&cargo), [10, 30]);
    estimates.record_peak(&bun, 1, 5);
    estimates.record_peak(&cargo, 1, 10);
    assert_eq!(estimates.peaks(&cargo), [30, 10]);
    assert_eq!(estimates.fingerprint_peaks(&cargo, 1), [10, 10]);
    assert_eq!(estimates.fingerprint_peaks(&cargo, 2), [30]);
    assert_eq!(estimates.fingerprint_peaks(&bun, 1), [5]);
    estimates.record_unit_duration("/repo", "test", "a", 100);
    estimates.record_unit_duration("/repo", "test", "a", 500);
    estimates.record_unit_duration("/repo", "lint", "a", 8);
    estimates.record_unit_duration("/repo", "test", "b", 20);
    estimates.record_unit_duration("/other", "test", "a", 40);
    estimates.save().unwrap();

    let estimates = Estimates::load_with_history_runs(state.path(), 2).unwrap();
    assert_eq!(estimates.peaks(&cargo), [30, 10]);
    assert_eq!(estimates.peaks(&bun), [5]);
    assert_eq!(estimates.fingerprint_peaks(&cargo, 1), [10, 10]);
    let estimates = Estimates::load_with_history_runs(state.path(), 1).unwrap();
    assert_eq!(estimates.peaks(&cargo), [10]);
    assert_eq!(estimates.fingerprint_peaks(&cargo, 1), [10]);
    assert_eq!(estimates.unit_duration("/repo", "test", "a"), Some(200));
    assert_eq!(estimates.unit_duration("/repo", "lint", "a"), Some(8));
    assert_eq!(estimates.unit_duration("/repo", "test", "b"), Some(20));
    assert_eq!(estimates.unit_duration("/other", "test", "a"), Some(40));
    assert_eq!(estimates.unit_duration("/other", "lint", "a"), None);
}

#[test]
fn zero_limit_keeps_no_peaks() {
    let state = tempdir().unwrap();
    let mut estimates = Estimates::load_with_history_runs(state.path(), 0).unwrap();
    let cargo = class("cargo");
    estimates.record_peak(&cargo, 1, 99);
    assert_eq!(estimates.peaks(&cargo), [] as [u64; 0]);
    assert_eq!(estimates.fingerprint_peaks(&cargo, 1), [] as [u64; 0]);
    estimates.save().unwrap();
    assert_eq!(
        Estimates::load(state.path()).unwrap().peaks(&cargo),
        [] as [u64; 0]
    );
}

#[test]
fn corrupt_estimates_are_archived_before_starting_an_empty_store() {
    let state = tempdir().unwrap();
    let path = state.path().join("estimates.json");
    fs::write(&path, b"{broken").unwrap();
    let mut estimates = Estimates::load_with_history_runs(state.path(), 2).unwrap();
    let cargo = class("cargo");
    assert_eq!(estimates.peaks(&cargo), [] as [u64; 0]);
    assert_eq!(estimates.fingerprint_peaks(&cargo, 1), [] as [u64; 0]);
    assert!(!path.exists());
    let archived: Vec<_> = fs::read_dir(state.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(archived.len(), 1);
    assert!(
        archived[0]
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("estimates.json.corrupt-")
    );
    assert_eq!(fs::read(&archived[0]).unwrap(), b"{broken");
    estimates.record_peak(&cargo, 1, 99);
    estimates.save().unwrap();
    assert_eq!(Estimates::load(state.path()).unwrap().peaks(&cargo), [99]);
}

#[test]
fn a_file_from_the_previous_release_loads_every_time_in_it() {
    let state = tempdir().unwrap();
    fs::write(
        state.path().join("estimates.json"),
        br#"{"peaks":{"/repo":{"cargo":{"all":[7,9],"fingerprints":{"3":[9]}}}},"unit_ms":{"/repo":{"test":{"a":100,"b":20}},"/other":{"lint":{"a":8}}},"a_later_field":{"x":1}}"#,
    )
    .unwrap();
    let estimates = Estimates::load(state.path()).unwrap();
    assert_eq!(estimates.peaks(&class("cargo")), [7, 9]);
    assert_eq!(estimates.fingerprint_peaks(&class("cargo"), 3), [9]);
    for (repo, step, unit, ms) in [
        ("/repo", "test", "a", 100),
        ("/repo", "test", "b", 20),
        ("/other", "lint", "a", 8),
    ] {
        assert_eq!(
            estimates.stored_unit(repo, step, unit),
            Some(StoredTime {
                time: Duration::from_millis(ms),
                alone: false
            })
        );
    }
    assert_eq!(estimates.stored_unit("/repo", "test", "c"), None);
}

#[test]
fn a_mark_stays_through_averaging_and_an_exact_time_replaces_both() {
    let state = tempdir().unwrap();
    let mut estimates = Estimates::load(state.path()).unwrap();
    let stored = |ms, alone| {
        Some(StoredTime {
            time: Duration::from_millis(ms),
            alone,
        })
    };
    estimates.mark_alone("/repo", "test", "unmeasured");
    assert_eq!(estimates.stored_unit("/repo", "test", "unmeasured"), None);
    estimates.record_unit_duration("/repo", "test", "a", 5_000);
    estimates.record_unit_duration("/repo", "test", "b", 100);
    estimates.mark_alone("/repo", "test", "a");
    estimates.mark_alone("/repo", "test", "b");
    estimates.record_unit_duration("/repo", "test", "b", 500);
    assert_eq!(
        estimates.stored_unit("/repo", "test", "b"),
        stored(200, true)
    );
    estimates.save().unwrap();

    let mut estimates = Estimates::load(state.path()).unwrap();
    assert_eq!(
        estimates.stored_unit("/repo", "test", "a"),
        stored(5_000, true)
    );
    estimates.record_exact("/repo", "test", "a", 40_000);
    estimates.record_exact("/repo", "test", "new", 7);
    assert_eq!(
        estimates.stored_unit("/repo", "test", "a"),
        stored(40_000, false)
    );
    assert_eq!(
        estimates.stored_unit("/repo", "test", "new"),
        stored(7, false)
    );
    assert_eq!(
        estimates.stored_unit("/repo", "test", "b"),
        stored(200, true)
    );
    estimates.save().unwrap();
    assert_eq!(
        fs::read(state.path().join("estimates.json")).unwrap(),
        estimates.to_bytes().unwrap()
    );
    let estimates = Estimates::load(state.path()).unwrap();
    assert_eq!(
        estimates.stored_unit("/repo", "test", "a"),
        stored(40_000, false)
    );
    assert_eq!(estimates.stored_unit("/repo", "test", "unmeasured"), None);
}

#[test]
fn the_previous_release_reads_every_time_from_a_file_with_marks() {
    #[derive(serde::Deserialize)]
    struct PreviousPeaks {
        all: Vec<u64>,
    }
    #[derive(serde::Deserialize)]
    struct Previous {
        peaks: BTreeMap<String, BTreeMap<String, PreviousPeaks>>,
        unit_ms: BTreeMap<String, BTreeMap<String, BTreeMap<String, u64>>>,
    }

    let state = tempdir().unwrap();
    let mut estimates = Estimates::load(state.path()).unwrap();
    estimates.record_peak(&class("cargo"), 1, 9);
    estimates.record_exact("/repo", "test", "a", 100);
    estimates.record_exact("/repo", "test", "b", 20);
    estimates.mark_alone("/repo", "test", "a");
    let previous: Previous = serde_json::from_slice(&estimates.to_bytes().unwrap()).unwrap();
    assert_eq!(previous.peaks["/repo"]["cargo"].all, [9]);
    assert_eq!(
        previous.unit_ms["/repo"]["test"],
        BTreeMap::from([("a".to_owned(), 100), ("b".to_owned(), 20)])
    );
}
