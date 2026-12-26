//! `switch.json`: what an unfinished switch was doing, so that the next upgrade can end it.

use std::path::{Path, PathBuf};
use std::{fs, io};

use airspace_proto::EnforcementState;
use serde::{Deserialize, Serialize};

use crate::Failure;
use crate::layout::{io_failure, replace_file, sync_dir};

const JOURNAL: &str = "switch.json";

/// In the order a switch takes them. Up to `Stop` a switch can simply be undone.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Fence,
    Block,
    CloseSocket,
    Save,
    Stop,
    Replace,
    Start,
    Health,
    Open,
}

impl Step {
    pub const fn describe(self) -> &'static str {
        match self {
            Self::Fence => "keeping CI runners from taking new jobs",
            Self::Block => "closing airspace to new work",
            Self::CloseSocket => "hiding the socket of the idle daemon",
            Self::Save => "saving the active unit and settings",
            Self::Stop => "taking the service over",
            Self::Replace => "replacing the units and links",
            Self::Start => "starting the service",
            Self::Health => "checking that it is healthy",
            Self::Open => "opening airspace to new work",
        }
    }
}

/// What the daemon held before the switch, which the next one has to account for.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Before {
    pub enforcement: EnforcementState,
    pub running: Vec<Job>,
    /// Request ids.
    pub queued: Vec<String>,
    /// Whether queued work was safe from a restart.
    pub store: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub name: String,
    /// Set for a gate's shard, not for a run.
    pub step: Option<String>,
    pub shard: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct Journal {
    /// Names this switch to the fence programs and owns the maintenance block.
    pub id: String,
    pub from: String,
    pub to: String,
    /// What `previous` named before, which a rollback puts back.
    pub previous: Option<String>,
    pub boot_id: String,
    /// The daemon's process before the switch.
    pub old_pid: Option<u32>,
    pub step: Step,
    /// False from before the step acts until it has acted.
    pub done: bool,
    /// Set once the switch is being taken back.
    pub back: bool,
    /// Running and queued work stays, as both versions can hand it over.
    pub safe: bool,
    pub fenced: bool,
    pub blocked: bool,
    pub socket: PathBuf,
    /// Where the socket file is, or is about to be, while it is not at `socket`.
    pub moved: Option<PathBuf>,
    /// The job group under the service itself, recorded because systemd forgets it on a stop.
    pub own_jobs: Option<String>,
    pub holder_jobs: Option<String>,
    pub before: Option<Before>,
}

pub fn path(state_dir: &Path) -> PathBuf {
    state_dir.join(JOURNAL)
}

pub fn read(state_dir: &Path) -> Result<Option<Journal>, Failure> {
    let path = path(state_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_failure(&path, &error)),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| io_failure(&path, &error.into()))
}

pub fn write(state_dir: &Path, journal: &Journal) -> Result<(), Failure> {
    let path = path(state_dir);
    serde_json::to_vec(journal)
        .map_err(io::Error::from)
        .and_then(|bytes| replace_file(&path, &bytes, 0o600))
        .map_err(|error| io_failure(&path, &error))
}

pub fn clear(state_dir: &Path) -> Result<(), Failure> {
    let path = path(state_dir);
    match fs::remove_file(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result,
    }
    .and_then(|()| sync_dir(state_dir))
    .map_err(|error| io_failure(&path, &error))
}
