use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use airspace_store::{DaemonOwner, read_owner, write_owner};

fn owner(pid: u32, unit: Option<&str>) -> DaemonOwner {
    DaemonOwner {
        pid,
        boot_id: "boot".into(),
        starttime: 99,
        version: "1.2.3".into(),
        unit: unit.map(str::to_owned),
    }
}

#[test]
fn the_owner_file_is_private_replaced_whole_and_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    assert_eq!(read_owner(&state).unwrap(), None);

    write_owner(&state, &owner(1, Some("airspace.service"))).unwrap();
    write_owner(&state, &owner(2, None)).unwrap();

    assert_eq!(read_owner(&state).unwrap(), Some(owner(2, None)));
    let file = state.join("daemon.json");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(&file).unwrap()).unwrap(),
        serde_json::json!({"pid": 2, "boot_id": "boot", "starttime": 99, "version": "1.2.3", "unit": null})
    );
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let names: Vec<_> = fs::read_dir(&state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, ["daemon.json"]);
}

#[test]
fn a_damaged_owner_file_is_an_error_rather_than_no_owner() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("daemon.json"), "{").unwrap();
    assert!(read_owner(dir.path()).is_err());
}
