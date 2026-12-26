use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use airspace_model::DashboardConfig;
use airspace_store::{read_or_mint_token, token_matches, token_path};
use tempfile::tempdir;

#[test]
fn token_path_uses_state_directory_for_automatic_paths() {
    let state = tempdir().unwrap();
    let custom = state.path().join("dashboard/access.token");
    let mut config = DashboardConfig {
        enabled: true,
        listen: "127.0.0.1:7461".parse().unwrap(),
        lan: None,
        token_file: PathBuf::new(),
        session_absolute_timeout: Duration::from_secs(12 * 3600),
        session_idle_timeout: Duration::from_secs(3600),
        hosts: Vec::new(),
    };
    assert_eq!(
        token_path(&config, state.path()),
        state.path().join("dashboard.token")
    );
    config.token_file = "auto".into();
    assert_eq!(
        token_path(&config, state.path()),
        state.path().join("dashboard.token")
    );
    config.token_file.clone_from(&custom);
    assert_eq!(token_path(&config, state.path()), custom);
}

#[test]
fn token_mint_rotation_and_matching_follow_the_file() {
    let state = tempdir().unwrap();
    let path = state.path().join("dashboard.token");
    assert!(!token_matches(&path, ""));
    assert!(!path.exists());
    let first = read_or_mint_token(&path, false).unwrap();
    assert_eq!(first.len(), 64);
    assert!(
        first
            .bytes()
            .all(|byte| b"0123456789abcdef".contains(&byte))
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), first);
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(read_or_mint_token(&path, false).unwrap(), first);
    assert!(token_matches(&path, &first));
    assert!(!token_matches(&path, &first[..63]));
    let malformed = "X".repeat(64);
    fs::write(&path, &malformed).unwrap();
    assert!(!token_matches(&path, &malformed));
    fs::write(&path, &first).unwrap();

    let rotated = read_or_mint_token(&path, true).unwrap();
    assert_ne!(first, rotated);
    assert!(!token_matches(&path, &first));
    assert!(token_matches(&path, &rotated));
    fs::write(&path, "short").unwrap();
    assert!(!token_matches(&path, "short"));
    assert!(read_or_mint_token(&path, false).is_err());
}

#[test]
fn concurrent_creators_read_the_same_minted_token() {
    let state = tempdir().unwrap();
    let path = state.path().join("dashboard.token");
    thread::scope(|scope| {
        let first = scope.spawn(|| read_or_mint_token(&path, false).unwrap());
        let second = scope.spawn(|| read_or_mint_token(&path, false).unwrap());
        assert_eq!(first.join().unwrap(), second.join().unwrap());
    });
}
