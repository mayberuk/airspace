use super::*;

#[test]
fn check_prefers_repository_times_and_falls_back_per_file() {
    let repo = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let mut estimates = airspace_store::Estimates::load(state.path()).unwrap();
    let path = repo.path().to_string_lossy();
    let key = airspace_decl::repo_key(repo.path());
    estimates.record_exact(&path, "unit", "a.case", 1_000);
    estimates.record_exact(&path, "unit", "b.case", 4_000);
    estimates.record_exact(&key, "unit", "a.case", 36_000);
    estimates.mark_alone(&key, "unit", "a.case");
    estimates.save().unwrap();

    let lookup = check_durations(repo.path(), state.path());
    assert_eq!(
        lookup("unit", "a.case"),
        Some(UnitTime {
            time: Duration::from_secs(36),
            alone: true,
        })
    );
    assert_eq!(
        lookup("unit", "b.case"),
        Some(UnitTime {
            time: Duration::from_secs(4),
            alone: false,
        })
    );
    assert_eq!(lookup("unit", "c.case"), None);
}
