use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{JobId, RequestId, ThreadRange};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Run,
    Shard,
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct ClassKey {
    pub tool: String,
    pub repo: String,
}

pub fn class_key_for(argv: &[String], repo: &str) -> ClassKey {
    let tool = argv
        .first()
        .and_then(|arg| Path::new(arg).file_name())
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default()
        .to_owned();
    ClassKey {
        tool,
        repo: repo.into(),
    }
}

pub fn fingerprint(repo: &str, argv: &[String]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;
    std::iter::once(repo)
        .chain(argv.iter().map(String::as_str))
        .flat_map(|part| part.bytes().chain(std::iter::once(0)))
        .fold(OFFSET, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(PRIME)
        })
}

/// Processors and memory, each stated or not.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Amounts {
    /// In hardware threads, always positive and finite.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu: Option<f64>,
    /// In bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<u64>,
}

impl Amounts {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct JobSpec {
    pub id: JobId,
    pub request: RequestId,
    pub kind: JobKind,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub threads: ThreadRange,
    pub mem_bytes: Option<u64>,
    pub preemptible: bool,
    pub rerunnable: bool,
    pub label: Option<String>,
    pub client: Option<String>,
    pub repo: Option<PathBuf>,
    pub repo_name: Option<String>,
    pub gate: Option<String>,
    pub step: Option<String>,
    pub shard: Option<u32>,
    pub seed: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ManifestShard {
    pub step: String,
    pub shard: u32,
    pub of: u32,
    pub units: Vec<String>,
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub generated_env_only: bool,
    pub port_blocks: BTreeMap<String, u16>,
    pub threads: ThreadRange,
    pub seed: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WaitReason {
    Cpu,
    Memory,
    Resource(String),
    Profile,
    Hold,
    Held,
    GateLimit,
    Pressure,
    StartBurst,
    AgeLimit,
    Reconciling,
    EngineBusy,
    NotAttached,
}

impl WaitReason {
    pub fn code(&self) -> Cow<'static, str> {
        let code = match self {
            Self::Cpu => "cpu",
            Self::Memory => "memory",
            Self::Resource(name) => return Cow::Owned(format!("resource:{name}")),
            Self::Profile => "profile",
            Self::Hold => "hold",
            Self::Held => "held",
            Self::GateLimit => "gate_limit",
            Self::Pressure => "pressure",
            Self::StartBurst => "start_burst",
            Self::AgeLimit => "age_limit",
            Self::Reconciling => "reconciling",
            Self::EngineBusy => "engine_busy",
            Self::NotAttached => "not_attached",
        };
        Cow::Borrowed(code)
    }
}

impl fmt::Display for WaitReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.code())
    }
}
