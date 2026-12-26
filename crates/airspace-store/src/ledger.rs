use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use airspace_model::{JobId, JobSpec, ProfileSource, RequestId};
use airspace_proto::{GateResult, Outcome, PendingProposal, Request, RunResult};
use jiff::Timestamp;
use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::{
    PendingFile, StoreError, append_line, json_line, private_dir, private_file, sync_parent,
};

pub(crate) const LEDGER: &str = "ledger.jsonl";
/// The `result` of a control that was not refused.
pub const APPLIED: &str = "applied";

/// Who asked for a control, as far as the daemon can tell.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CallerInfo {
    pub uid: Option<u32>,
    pub pid: Option<u32>,
    pub client: Option<String>,
    pub reason: Option<String>,
}
const VERSION: u32 = 1;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestResult {
    Gate(GateResult),
    Run(RunResult),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct JobStartToken {
    pub boot_id: String,
    pub starttime: u64,
}

/// A moment that a later daemon can place, whatever happened to the wall clock since.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BootTime {
    pub boot_id: String,
    /// Milliseconds since that boot, time asleep included.
    pub ms: u64,
}

/// The run of the job group's unit that a leaf was made under, since a leaf's name alone could mean
/// a group in a later one.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct JobGroup {
    pub path: String,
    pub inode: u64,
    pub invocation: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LedgerRecord {
    DaemonStarted {
        ts: Timestamp,
        pid: u32,
    },
    RequestSubmitted {
        ts: Timestamp,
        id: RequestId,
        request: Box<Request>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fingerprint: Option<String>,
        /// How long the request waits for its client to come back, when the client chose that.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rejoin_ms: Option<u64>,
        /// The name under which the launch inputs are held outside the state folder.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inputs: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        boot: Option<BootTime>,
    },
    JobQueued {
        ts: Timestamp,
        job: Box<JobSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        boot: Option<BootTime>,
    },
    JobStarted {
        ts: Timestamp,
        job: JobId,
        pid: u32,
        start_token: JobStartToken,
        leaf: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<JobGroup>,
    },
    JobFinished {
        ts: Timestamp,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        job: JobId,
        outcome: Outcome,
        exit_code: i32,
        duration_ms: u64,
        peak_bytes: u64,
        /// The reason of the `JobRequeued` that follows, for a daemon that ends between the two.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requeue: Option<String>,
    },
    JobRequeued {
        ts: Timestamp,
        job: JobId,
        reason: String,
    },
    RequestFinished {
        ts: Timestamp,
        result: RequestResult,
    },
    ProfileSet {
        ts: Timestamp,
        name: String,
        source: ProfileSource,
        until: Option<Timestamp>,
    },
    HoldSet {
        ts: Timestamp,
        purpose: String,
        threads: u32,
        until: Option<Timestamp>,
    },
    HoldReleased {
        ts: Timestamp,
        purpose: String,
    },
    LimitSet {
        ts: Timestamp,
        id: RequestId,
        threads: Option<u32>,
    },
    ConfigSet {
        ts: Timestamp,
        key: String,
        value: String,
    },
    ProposalPending {
        ts: Timestamp,
        repo: PathBuf,
        proposal: PendingProposal,
    },
    ProposalResolved {
        ts: Timestamp,
        repo: PathBuf,
        step: String,
        unit: String,
    },
    Control {
        ts: Timestamp,
        op: String,
        caller: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// `applied`, or the error that refused it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<String>,
    },
    InstanceCreated {
        ts: Timestamp,
        repo: PathBuf,
        resource: String,
        name: String,
        /// The job that the instance is set up for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        job: Option<JobId>,
    },
    InstanceDestroyed {
        ts: Timestamp,
        repo: PathBuf,
        resource: String,
        name: String,
    },
    Attached {
        ts: Timestamp,
        id: RequestId,
        /// The client takes the output of a ready run, which ends the wait that `Detached::ready`
        /// began.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        output: bool,
        /// Replaces the rejoin time of the submission.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rejoin_ms: Option<u64>,
    },
    Detached {
        ts: Timestamp,
        id: RequestId,
        /// The client left because it was told that the request is queued, so none is expected back.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        told_queued: bool,
        /// Since when the run could start and waits only for a client.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ready: Option<BootTime>,
    },
}

#[derive(Serialize, Deserialize)]
struct Frame<T> {
    v: u32,
    rec: T,
}

/// Where each request's job and finish records start, so reading one request's costs no more than
/// they do.
#[derive(Debug, Default)]
struct Offsets {
    jobs: HashMap<JobId, RequestId>,
    requests: HashMap<RequestId, Vec<u64>>,
}

impl Offsets {
    fn add(&mut self, offset: u64, record: &LedgerRecord) {
        let request = match record {
            LedgerRecord::JobQueued { job, .. } => {
                self.jobs.insert(job.id.clone(), job.request.clone());
                job.request.clone()
            }
            LedgerRecord::JobStarted { job, .. }
            | LedgerRecord::JobFinished { job, .. }
            | LedgerRecord::JobRequeued { job, .. } => match self.jobs.get(job) {
                Some(request) => request.clone(),
                None => return,
            },
            LedgerRecord::RequestFinished { result, .. } => RequestId(match result {
                RequestResult::Gate(gate) => gate.id.clone(),
                RequestResult::Run(run) => run.id.clone(),
            }),
            _ => return,
        };
        self.requests.entry(request).or_default().push(offset);
    }
}

#[derive(Debug)]
pub struct Ledger {
    path: PathBuf,
    file: File,
    torn_lines: u64,
    /// The last applied control of each operation on each target.
    applied: BTreeMap<(String, String), LedgerRecord>,
    offsets: Offsets,
    /// The caller of the control being applied. While set, whoever set it writes the one row, so
    /// the engine's own audit writes none. It lives here to pass callers that take no argument.
    pub requester: Option<CallerInfo>,
    /// Injected failures: a record kind and how many of its appends succeed first.
    failures: Vec<(&'static str, usize)>,
}

impl Ledger {
    /// Opening for replay and repair requires the state directory's exclusive writer lock.
    pub fn open(state_dir: &Path) -> Result<(Self, Vec<LedgerRecord>), StoreError> {
        private_dir(state_dir)?;
        let path = state_dir.join(LEDGER);
        let (file, created) = match private_file()
            .read(true)
            .append(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => (file, true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                (private_file().read(true).append(true).open(&path)?, false)
            }
            Err(error) => return Err(error.into()),
        };
        if created {
            sync_parent(&path)?;
        }

        let mut records = Vec::new();
        let mut applied = BTreeMap::new();
        let mut offsets = Offsets::default();
        let visit = |offset, record| {
            index_control(&mut applied, &record);
            offsets.add(offset, &record);
            records.push(record);
        };
        let torn_lines = if let Some(offset) = scan(&file, visit, Err)? {
            file.set_len(offset)?;
            file.sync_all()?;
            1
        } else {
            0
        };
        Ok((
            Self {
                path,
                file,
                torn_lines,
                applied,
                offsets,
                requester: None,
                failures: Vec::new(),
            },
            records,
        ))
    }

    /// Counts incomplete final frames removed when this instance opened the ledger.
    pub fn torn_lines(&self) -> u64 {
        self.torn_lines
    }

    /// For tests: the next append of a `kind` record fails and writes nothing.
    #[doc(hidden)]
    pub fn fail_next_append(&mut self, kind: &'static str) {
        self.fail_append_after(kind, 0);
    }

    /// For tests: like `fail_next_append`, after `earlier` appends of that kind succeed.
    #[doc(hidden)]
    pub fn fail_append_after(&mut self, kind: &'static str, earlier: usize) {
        self.failures.push((kind, earlier));
    }

    fn injected_failure(&mut self, record: &LedgerRecord) -> Result<(), StoreError> {
        if self.failures.is_empty() {
            return Ok(());
        }
        let value = serde_json::to_value(record)?;
        let Some(index) = self
            .failures
            .iter()
            .position(|(kind, _)| value["type"] == *kind)
        else {
            return Ok(());
        };
        if let Some(earlier) = self.failures[index].1.checked_sub(1) {
            self.failures[index].1 = earlier;
            return Ok(());
        }
        let (kind, _) = self.failures.remove(index);
        Err(io::Error::other(format!("injected append failure for {kind}")).into())
    }

    pub fn append(&mut self, record: impl Borrow<LedgerRecord>) -> Result<(), StoreError> {
        self.injected_failure(record.borrow())?;
        let frame = json_line(&Frame {
            v: VERSION,
            rec: record.borrow(),
        })?;
        let offset = self.file.metadata()?.len();
        append_line(&mut self.file, &frame, |file| file.sync_all())?;
        index_control(&mut self.applied, record.borrow());
        self.offsets.add(offset, record.borrow());
        Ok(())
    }

    /// The request's job records and its finish, in the order they were written.
    pub fn request_records(&self, id: &RequestId) -> Result<Vec<LedgerRecord>, StoreError> {
        // A second handle: a rotated ledger is written at the cursor, which a read here would move.
        let mut reader = BufReader::new(File::open(&self.path)?);
        let mut line = Vec::new();
        let mut records = Vec::new();
        for &offset in self.offsets.requests.get(id).into_iter().flatten() {
            reader.seek(SeekFrom::Start(offset))?;
            line.clear();
            reader.read_until(b'\n', &mut line)?;
            records.push(decode_record(&line)?);
        }
        Ok(records)
    }

    /// The last applied `op` on `target`, a `Control` record.
    pub fn last_applied(&self, op: &str, target: &str) -> Option<&LedgerRecord> {
        self.applied.get(&(op.to_owned(), target.to_owned()))
    }

    /// Keeps the previous ledger and returns its path when the size exceeds the limit.
    pub fn rotate_if_over(
        &mut self,
        bytes: u64,
        live_records: &[LedgerRecord],
    ) -> Result<Option<PathBuf>, StoreError> {
        if self.file.metadata()?.len() <= bytes {
            return Ok(None);
        }

        let mut next = PendingFile::create(&self.path)?;
        let mut offsets = Offsets::default();
        let mut offset = 0;
        for record in live_records {
            let frame = json_line(&Frame {
                v: VERSION,
                rec: record,
            })?;
            next.file.write_all(&frame)?;
            offsets.add(offset, record);
            offset += frame.len() as u64;
        }
        next.file.sync_all()?;
        let new_file = next.file.try_clone()?;

        // Publishing the archive first keeps the active path available throughout rotation.
        let stamp = Timestamp::now().strftime("%Y%m%dT%H%M%S%.9f");
        let mut sequence = 0u64;
        let archive = loop {
            let archive = self
                .path
                .with_file_name(format!("ledger.{stamp}.{sequence:010}.jsonl"));
            match fs::hard_link(&self.path, &archive) {
                Ok(()) => break archive,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => sequence += 1,
                Err(error) => return Err(error.into()),
            }
        };
        if let Err(error) = sync_parent(&self.path).and_then(|()| next.replace(&self.path)) {
            let _ = fs::remove_file(&archive);
            return Err(error.into());
        }
        self.file = new_file;
        self.offsets = offsets;
        sync_parent(&self.path)?;
        Ok(Some(archive))
    }
}

fn index_control(applied: &mut BTreeMap<(String, String), LedgerRecord>, record: &LedgerRecord) {
    if let LedgerRecord::Control {
        op,
        target: Some(target),
        result: Some(result),
        ..
    } = record
        && result == APPLIED
    {
        let key = (op.clone(), target.clone());
        // A later cancel of a run already stopping changes nothing, so the first names who did it.
        if op == "cancel" {
            applied.entry(key).or_insert_with(|| record.clone());
        } else {
            applied.insert(key, record.clone());
        }
    }
}

fn scan(
    file: impl io::Read,
    mut visit: impl FnMut(u64, LedgerRecord),
    mut invalid_frame: impl FnMut(StoreError) -> Result<(), StoreError>,
) -> Result<Option<u64>, StoreError> {
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut offset = 0;
    loop {
        line.clear();
        let size = reader.read_until(b'\n', &mut line)?;
        if size == 0 {
            return Ok(None);
        }
        if line.last() != Some(&b'\n') {
            return Ok(Some(offset));
        }
        match decode_record(&line) {
            Ok(record) => visit(offset, record),
            Err(error) => invalid_frame(error)?,
        }
        offset += size as u64;
    }
}

fn decode_record(line: &[u8]) -> Result<LedgerRecord, StoreError> {
    let Frame { v, rec } = serde_json::from_slice(line)?;
    if v != VERSION {
        return Err(StoreError::LedgerVersion(v));
    }
    Ok(rec)
}

pub(crate) fn visit_history_records(
    file: impl io::Read,
    mut visit: impl FnMut(LedgerRecord),
) -> Result<(), StoreError> {
    scan(file, |_, record| visit(record), |_| Ok(()))?;
    Ok(())
}

#[derive(Debug)]
#[must_use = "the state directory is locked only while the guard is held"]
pub struct StateDirLock {
    file: File,
}

impl Drop for StateDirLock {
    fn drop(&mut self) {
        // Closing alone keeps the lock while a child between fork and exec holds a copy of the file.
        let _ = flock(&self.file, FlockOperation::Unlock);
    }
}

pub fn lock_state_dir(state_dir: &Path) -> Result<StateDirLock, StoreError> {
    lock(state_dir, FlockOperation::NonBlockingLockExclusive)
}

pub fn lock_state_dir_blocking(state_dir: &Path) -> Result<StateDirLock, StoreError> {
    lock(state_dir, FlockOperation::LockExclusive)
}

fn lock(state_dir: &Path, operation: FlockOperation) -> Result<StateDirLock, StoreError> {
    private_dir(state_dir)?;
    let file = private_file()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state_dir.join("engine.lock"))?;
    loop {
        match flock(&file, operation) {
            Ok(()) => return Ok(StateDirLock { file }),
            Err(Errno::INTR) => {}
            Err(Errno::WOULDBLOCK) => return Err(StoreError::EngineBusy),
            Err(error) => return Err(io::Error::from(error).into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::lock_state_dir;

    #[test]
    fn a_dropped_lock_is_free_while_a_copy_of_its_descriptor_is_open() {
        let state = tempfile::tempdir().unwrap();
        let lock = lock_state_dir(state.path()).unwrap();
        let _inherited = lock.file.try_clone().unwrap();
        drop(lock);
        drop(lock_state_dir(state.path()).unwrap());
    }
}
