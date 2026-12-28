#![deny(unsafe_code)]

pub mod estimates;
pub mod history;
pub mod junit;
pub mod ledger;
pub mod logs;
pub mod manifest;
pub mod owner;
pub mod token;

pub use estimates::{Estimates, StoredTime};
pub use history::summarise;
pub use junit::read_junit;
pub use ledger::{
    JobStartToken, Ledger, LedgerRecord, RequestResult, StateDirLock, clear_stored_environments,
    lock_state_dir, lock_state_dir_blocking, stored_environments,
};
pub use logs::AppendLog;
pub use manifest::RunManifest;
pub use owner::{DaemonOwner, read_owner, write_owner};
pub use token::{read_or_mint_token, token_matches, token_path};

use std::error::Error;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

#[derive(Debug)]
pub enum StoreError {
    Io(io::Error),
    Json(serde_json::Error),
    EngineBusy,
    LedgerVersion(u32),
    Report(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(formatter),
            Self::Json(error) => error.fmt(formatter),
            Self::EngineBusy => formatter.write_str("another engine owns the state directory"),
            Self::LedgerVersion(version) => {
                write!(formatter, "unsupported ledger version {version}")
            }
            Self::Report(reason) => write!(formatter, "invalid test report: {reason}"),
        }
    }
}

impl Error for StoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Json(error) => Some(error),
            Self::EngineBusy | Self::LedgerVersion(_) | Self::Report(_) => None,
        }
    }
}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

fn private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

fn private_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.mode(0o600);
    options
}

fn ensure_file_name(name: &str) -> io::Result<()> {
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(component)), None) if component == name => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a single file name",
        )),
    }
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

struct PendingFile {
    path: PathBuf,
    file: File,
}

impl PendingFile {
    fn create(destination: &Path) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);

        let dir = parent_dir(destination);
        loop {
            let next = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(".airspace-{}-{next}.tmp", std::process::id()));
            if path.file_name() == destination.file_name() {
                continue;
            }
            match Self::at(path) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                result => return result,
            }
        }
    }

    fn at(path: PathBuf) -> io::Result<Self> {
        let file = private_file().append(true).create_new(true).open(&path)?;
        Ok(Self { path, file })
    }

    fn replace(&self, destination: &Path) -> io::Result<()> {
        fs::rename(&self.path, destination)
    }
}

impl Drop for PendingFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn sync_parent(path: &Path) -> io::Result<()> {
    File::open(parent_dir(path))?.sync_all()
}

/// Empties every `env` map of values in `value`, and says whether one held any.
fn clear_environments(value: &mut serde_json::Value) -> bool {
    match value {
        serde_json::Value::Array(items) => items
            .iter_mut()
            .fold(false, |held, item| clear_environments(item) | held),
        serde_json::Value::Object(fields) => {
            fields.iter_mut().fold(false, |held, (name, field)| {
                if name == "env"
                    && let Some(map) = field.as_object_mut()
                    && map.values().all(serde_json::Value::is_string)
                {
                    let values = !map.is_empty();
                    map.clear();
                    values | held
                } else {
                    clear_environments(field) | held
                }
            })
        }
        _ => false,
    }
}

pub fn record_bytes(value: &impl Serialize) -> serde_json::Result<Vec<u8>> {
    let mut record = serde_json::to_value(value)?;
    clear_environments(&mut record);
    serde_json::to_vec(&record)
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), StoreError> {
    let mut pending = PendingFile::create(path)?;
    pending.file.write_all(&record_bytes(value)?)?;
    pending.file.sync_all()?;
    pending.replace(path)?;
    sync_parent(path)?;
    Ok(())
}

fn json_line(value: &impl Serialize) -> Result<Vec<u8>, serde_json::Error> {
    let mut bytes = record_bytes(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn append_line(
    file: &mut File,
    line: &[u8],
    sync: fn(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let start = file.metadata()?.len();
    let result = file.write_all(line).and_then(|()| sync(file));
    if result.is_err() {
        // A retry must start at a frame boundary after a short write.
        file.set_len(start)?;
    }
    result
}
