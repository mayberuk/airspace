#![deny(unsafe_code)]

#[cfg(test)]
extern crate self as airspace_engine;

mod control;
mod enforce;
mod engine;
mod exec;
mod grow;
mod inputs;
mod legacy;
mod maintenance;
mod prune;
mod reconcile;
mod requests;
mod sampler;
mod views;
mod waker;

use std::fmt;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Arc;

use airspace_decl::GoLister;
use airspace_host::{Cgroups, Clock, HostProbe, PortProbe, Spawner};
use airspace_model::{IdSource, MachineConfig, RequestId};
use airspace_proto::Outcome;
use jiff::{Timestamp, tz::TimeZone};

pub use airspace_store::ledger::CallerInfo;
pub use control::HistorySource;
pub use engine::Engine;
pub use exec::relay::FollowFiles;
pub use inputs::{
    HookCommands, InputError, InputStore, LaunchInputs, ProvePlan, ReproEnv, ServiceStore,
    ShardTemplate, slots_needed,
};
pub use maintenance::{Block, BlockState, MaintenanceMark, block_state, read_mark, write_mark};
pub use requests::{Follower, GateLint};
pub use waker::Waker;

pub type Stdio = [OwnedFd; 3];

pub struct EngineDeps {
    pub state_dir: PathBuf,
    pub config_path: PathBuf,
    /// Where the temp folders of jobs and gates are made.
    pub temp_root: PathBuf,
    pub config: MachineConfig,
    pub clock: Arc<dyn Clock>,
    pub host: Arc<dyn HostProbe>,
    pub cgroups: Option<Arc<dyn Cgroups>>,
    pub spawner: Arc<dyn Spawner>,
    pub ports: Arc<dyn PortProbe>,
    pub ids: Arc<dyn IdSource>,
    pub go: Arc<dyn GoLister + Send + Sync>,
    pub in_process: bool,
    pub zone: TimeZone,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallerKind {
    Local,
    Remote,
}

impl CallerKind {
    const fn name(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

#[derive(Debug)]
pub enum EngineError {
    EngineBusy,
    UnknownId(RequestId),
    /// The request is known, but not the step or shard named with it; the text says which.
    UnknownShard(String),
    /// The log was written and its file has been removed since.
    LogGone(RequestId),
    SubmissionConflict,
    LintUnknown,
    TooLate(Outcome),
    UnknownProfile(String),
    BadRequest(String),
    /// The file store has no room for another request's launch inputs.
    InputsFull,
    DeclInvalid(String),
    Forbidden,
    /// Nothing was accepted; the maintenance block ends then at the latest.
    Maintenance {
        until: Timestamp,
    },
    /// Another owner holds the maintenance block; without a name, its file cannot be read.
    BlockedBy {
        owner: Option<String>,
        until: Timestamp,
    },
    /// A local engine met a state folder that a daemon has claimed.
    DaemonOwned {
        state_dir: PathBuf,
        unit: Option<String>,
    },
    Internal(String),
}

impl EngineError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::EngineBusy => "engine_busy",
            Self::UnknownId(_) => "unknown_id",
            Self::UnknownShard(_) => "unknown_shard",
            Self::LogGone(_) => "log_gone",
            Self::SubmissionConflict => "submission_conflict",
            Self::LintUnknown => "lint_unknown",
            Self::TooLate(_) => "too_late",
            Self::UnknownProfile(_) => "unknown_profile",
            Self::BadRequest(_) => "bad_request",
            Self::InputsFull => "inputs_full",
            Self::DeclInvalid(_) => "decl_invalid",
            Self::Forbidden | Self::BlockedBy { .. } => "forbidden",
            Self::Maintenance { .. } => "maintenance",
            Self::DaemonOwned { .. } => "daemon_owned",
            Self::Internal(_) => "internal",
        }
    }
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EngineBusy => f.write_str("another engine owns the state directory"),
            Self::UnknownId(id) => write!(f, "unknown request or shard {id}"),
            Self::UnknownShard(what) => f.write_str(what),
            Self::LogGone(id) => write!(f, "the log of {id} is gone; its file was removed"),
            Self::SubmissionConflict => {
                f.write_str("submission token does not match the original request")
            }
            Self::LintUnknown => f.write_str("untracked lint verdict unavailable for this gate"),
            Self::TooLate(outcome) => {
                let outcome = serde_json::to_value(outcome).map_err(|_| fmt::Error)?;
                write!(
                    f,
                    "request already finished ({})",
                    outcome.as_str().unwrap_or_default()
                )
            }
            Self::UnknownProfile(name) => write!(f, "unknown profile {name:?}"),
            Self::Forbidden => f.write_str("request is forbidden for remote callers"),
            Self::Maintenance { until } => write!(
                f,
                "airspace is being upgraded and accepts no new work until {until:.0} at the latest"
            ),
            Self::BlockedBy { owner, until } => {
                match owner {
                    Some(owner) => write!(f, "the maintenance block belongs to {owner}")?,
                    None => f.write_str(
                        "maintenance.json cannot be read, so the owner of the block is unknown",
                    )?,
                }
                write!(f, "; it ends at {until:.0}")
            }
            Self::InputsFull => f.write_str(
                "airspace cannot keep more queued work safe; try again when some has finished",
            ),
            Self::DaemonOwned { state_dir, unit } => {
                write!(
                    f,
                    "the airspace daemon owns {} and is not answering; ",
                    state_dir.display()
                )?;
                match unit {
                    Some(unit) => write!(f, "start it with: systemctl --user start {unit}"),
                    None => f.write_str("start airspaced"),
                }
            }
            Self::BadRequest(message) | Self::DeclInvalid(message) | Self::Internal(message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for EngineError {}

impl From<airspace_store::StoreError> for EngineError {
    fn from(error: airspace_store::StoreError) -> Self {
        if matches!(error, airspace_store::StoreError::EngineBusy) {
            Self::EngineBusy
        } else {
            Self::Internal(error.to_string())
        }
    }
}

macro_rules! error_from {
    ($variant:ident: $($error:ty),+ $(,)?) => {
        $(impl From<$error> for EngineError {
            fn from(error: $error) -> Self { Self::$variant(error.to_string()) }
        })+
    };
}

error_from!(Internal: std::io::Error, rustix::io::Errno, serde_json::Error, airspace_host::HostError);
error_from!(DeclInvalid: airspace_decl::DeclError, airspace_model::ConfigError);
