mod sim_support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use airspace_engine::{Engine, EngineDeps, EngineError};
use airspace_host::StartToken;
use sim_support::Sim;

type Snapshot = BTreeMap<PathBuf, Option<Vec<u8>>>;

fn snapshot(root: &Path) -> Snapshot {
    let mut found = Snapshot::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.insert(path.clone(), None);
                pending.push(path);
            } else if let Some(bytes) = sim_support::read_listed(&path) {
                found.insert(path.clone(), Some(bytes));
            }
        }
    }
    found
}

fn local(sim: &Sim) -> Result<Engine, EngineError> {
    Engine::open(EngineDeps {
        in_process: true,
        ..sim.deps()
    })
}

/// The torn ledger tail is something an unguarded open would truncate.
fn claimed(sim: &Sim, owner: &str) {
    fs::create_dir_all(sim.state.join("runs/r-1")).unwrap();
    fs::write(sim.state.join("runs/r-1/manifest.json"), "not json").unwrap();
    fs::write(sim.state.join("ledger.jsonl"), "{torn").unwrap();
    fs::write(sim.state.join("daemon.json"), owner).unwrap();
}

#[test]
fn a_claimed_folder_is_refused_without_changing_a_byte_of_it() {
    for (name, owner, start) in [
        (
            "with a unit",
            r#"{"pid":1,"boot_id":"b","starttime":2,"version":"0","unit":"airspace-x.service"}"#,
            "start it with: systemctl --user start airspace-x.service",
        ),
        (
            "without a unit",
            r#"{"pid":1,"boot_id":"b","starttime":2,"version":"0","unit":null}"#,
            "start airspaced",
        ),
        ("damaged", "{", "start airspaced"),
    ] {
        let sim = Sim::new("", None);
        claimed(&sim, owner);
        let before = snapshot(&sim.state);

        let error = local(&sim).err().expect(name);

        assert_eq!(error.code(), "daemon_owned", "{name}: {error}");
        assert_eq!(
            error.to_string(),
            format!(
                "the airspace daemon owns {} and is not answering; {start}",
                sim.state.display()
            ),
            "{name}"
        );
        assert_eq!(snapshot(&sim.state), before, "{name}");
    }
}

#[test]
fn the_refusal_comes_before_the_lock_of_a_running_owner() {
    let sim = Sim::new("", None);
    let running = sim.open();
    let before = snapshot(&sim.state);

    let error = local(&sim).err().unwrap();

    assert_eq!(error.code(), "daemon_owned", "{error}");
    assert_eq!(snapshot(&sim.state), before);
    drop(running);
}

#[test]
fn a_daemon_claims_its_folder_and_can_reopen_it() {
    let sim = Sim::new("", None);
    let pid = std::process::id();
    sim.host.set_start_token(
        pid,
        Some(StartToken {
            boot_id: "fake-boot".into(),
            starttime: 4242,
        }),
    );
    drop(sim.open());
    drop(sim.open());

    let owner: serde_json::Value =
        serde_json::from_slice(&fs::read(sim.state.join("daemon.json")).unwrap()).unwrap();
    assert_eq!(owner["pid"], pid);
    assert_eq!(owner["boot_id"], "fake-boot");
    assert_eq!(owner["starttime"], 4242);
    assert_eq!(owner["version"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn the_claim_is_written_before_the_ledger_is_opened() {
    let sim = Sim::new("", None);
    fs::create_dir_all(&sim.state).unwrap();
    fs::write(
        sim.state.join("ledger.jsonl"),
        "{\"v\":99,\"rec\":{\"type\":\"daemon_started\",\"ts\":\"2026-12-11T00:00:00Z\",\"pid\":1}}\n",
    )
    .unwrap();

    assert!(sim.try_open().is_err());

    assert!(sim.state.join("daemon.json").is_file());
}

#[test]
fn an_unclaimed_folder_opens_in_process_and_stays_unclaimed() {
    let sim = Sim::new("", None);
    drop(local(&sim).unwrap());
    drop(local(&sim).unwrap());
    assert!(!sim.state.join("daemon.json").exists());
}
