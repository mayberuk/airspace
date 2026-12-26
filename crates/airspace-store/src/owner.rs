use std::path::Path;
use std::{fs, io};

use serde::{Deserialize, Serialize};

use crate::{StoreError, private_dir, write_json};

const OWNER: &str = "daemon.json";

/// The daemon that claimed a state folder. The file outlives the process, because the queue does.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DaemonOwner {
    pub pid: u32,
    pub boot_id: String,
    pub starttime: u64,
    pub version: String,
    /// The systemd service the daemon ran in, when it ran in one.
    pub unit: Option<String>,
}

pub fn read_owner(state_dir: &Path) -> Result<Option<DaemonOwner>, StoreError> {
    match fs::read(state_dir.join(OWNER)) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn write_owner(state_dir: &Path, owner: &DaemonOwner) -> Result<(), StoreError> {
    private_dir(state_dir)?;
    write_json(&state_dir.join(OWNER), owner)
}
