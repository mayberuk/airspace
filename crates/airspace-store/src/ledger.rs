use std::borrow::{Borrow, Cow};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use airspace_model::{JobId, JobSpec, ProfileSource, RequestId};
use airspace_proto::{GateResult, Outcome, PendingProposal, Request, RunResult};
use jiff::Timestamp;
use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;
use serde::de::Error as _;
use serde::{Deserialize, Serialize};
use serde_json::error::Category;

use crate::{
    PendingFile, StoreError, append_line, clear_environments, json_line, parent_dir, private_dir,
    private_file, sync_parent,
};

pub(crate) const LEDGER: &str = "ledger.jsonl";
/// Named apart from the other pending files, which other processes write and which only they may
/// remove. History reads no file of this name.
const PENDING: &str = "ledger.pending";
const MOST_ARCHIVES: usize = 8;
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

/// A profile and the CPU limit it sets.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Pace {
    pub profile: String,
    pub cpu: f64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProfileTime {
    pub profile: String,
    pub ms: u64,
}

/// What a job has used of its time limit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JobTime {
    pub counted_ms: u64,
    /// In force when the job started, which the limit now is compared with.
    pub start: Pace,
    pub now: Pace,
    /// How long the job ran under each profile other than the one it started under.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<ProfileTime>,
}

/// How long at least one job or setup hook of a gate ran, and how long none did.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct GateTime {
    pub ran_ms: u64,
    pub waited_ms: u64,
}

/// The clocks of a job and its gate at one moment, for a later daemon to go on from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TimeSpent {
    pub at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<BootTime>,
    /// Absent for a job that never ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<JobTime>,
    /// Absent for a run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateTime>,
}

/// The run of the job group's unit that a leaf was made under, since a leaf's name alone could mean
/// a group in a later one.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct JobGroup {
    pub path: String,
    pub inode: u64,
    pub invocation: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
    /// Written again, with the same start, when what a second counts for changes while it runs.
    JobStarted {
        ts: Timestamp,
        job: JobId,
        pid: u32,
        start_token: JobStartToken,
        leaf: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<JobGroup>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spent: Option<TimeSpent>,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spent: Option<TimeSpent>,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        custom: Option<airspace_model::Profile>,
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
    requests: HashMap<RequestId, Rows>,
}

#[derive(Debug, Default)]
struct Rows {
    offsets: Vec<u64>,
    finished: bool,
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
        let rows = self.requests.entry(request).or_default();
        rows.offsets.push(offset);
        rows.finished |= matches!(record, LedgerRecord::RequestFinished { .. });
    }
}

#[derive(Debug, Default)]
struct Index {
    /// The last applied control of each operation on each target.
    applied: BTreeMap<(String, String), LedgerRecord>,
    offsets: Offsets,
}

impl Index {
    fn add(&mut self, offset: u64, record: &LedgerRecord) {
        index_control(&mut self.applied, record);
        self.offsets.add(offset, record);
    }
}

/// Where an injected failure ends a compaction.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompactionFailure {
    DiskFull,
    /// The process dies, so nothing is cleaned up.
    DeathAfterWrite,
    DeathAfterLink,
    DeathAfterRename,
}

#[derive(Debug)]
pub struct Ledger {
    path: PathBuf,
    file: File,
    torn_lines: u64,
    index: Index,
    /// The caller of the control being applied. While set, whoever set it writes the one row, so
    /// the engine's own audit writes none. It lives here to pass callers that take no argument.
    pub requester: Option<CallerInfo>,
    /// Injected failures: a record kind and how many of its appends succeed first.
    failures: Vec<(&'static str, usize)>,
    compaction_failure: Option<CompactionFailure>,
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
        // Replay reads the live file alone, so what cannot be removed here must not stop a start.
        let _ = clear_unfinished_compaction(&path);

        let mut records = Vec::new();
        let mut index = Index::default();
        let visit = |offset, record| {
            index.add(offset, &record);
            records.push(record);
        };
        let torn =
            scan(&file, visit, Err).map_err(|error| at_line(&path, records.len() + 1, error))?;
        let torn_lines = if let Some(offset) = torn {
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
                index,
                requester: None,
                failures: Vec::new(),
                compaction_failure: None,
            },
            records,
        ))
    }

    /// Counts incomplete final frames removed when this instance opened the ledger.
    pub fn torn_lines(&self) -> u64 {
        self.torn_lines
    }

    pub fn size(&self) -> Result<u64, StoreError> {
        Ok(self.file.metadata()?.len())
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

    /// For tests: the next compaction that has something to publish ends there.
    #[doc(hidden)]
    pub fn fail_next_compaction(&mut self, at: CompactionFailure) {
        self.compaction_failure = Some(at);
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
        let frame = encode_record(record.borrow())?;
        let offset = self.file.metadata()?.len();
        append_line(&mut self.file, &frame, |file| file.sync_all())?;
        self.index.add(offset, record.borrow());
        Ok(())
    }

    /// Reads every record of the live file, in the order they were written.
    pub fn visit(&self, mut visit: impl FnMut(LedgerRecord)) -> Result<(), StoreError> {
        scan(File::open(&self.path)?, |_, record| visit(record), Err)?;
        Ok(())
    }

    /// The request's job records and its finish, in the order they were written.
    pub fn request_records(&self, id: &RequestId) -> Result<Vec<LedgerRecord>, StoreError> {
        // A second handle: a compacted ledger is written at the cursor, which a read here would move.
        let mut reader = BufReader::new(File::open(&self.path)?);
        let mut line = Vec::new();
        let mut records = Vec::new();
        let rows = self.index.offsets.requests.get(id);
        for &offset in rows.iter().flat_map(|rows| &rows.offsets) {
            reader.seek(SeekFrom::Start(offset))?;
            line.clear();
            reader.read_until(b'\n', &mut line)?;
            records.push(decode_record(&line)?);
        }
        Ok(records)
    }

    /// Whether the live file holds a job or the finish of a request with this id.
    pub fn names_request(&self, id: &RequestId) -> bool {
        self.index.offsets.requests.contains_key(id)
    }

    pub fn names_job(&self, id: &JobId) -> bool {
        self.index.offsets.jobs.contains_key(id)
    }

    /// Whether the live file holds the request's finish.
    pub fn holds_finish(&self, id: &RequestId) -> bool {
        let rows = self.index.offsets.requests.get(id);
        rows.is_some_and(|rows| rows.finished)
    }

    /// The last applied `op` on `target`, a `Control` record.
    pub fn last_applied(&self, op: &str, target: &str) -> Option<&LedgerRecord> {
        let key = (op.to_owned(), target.to_owned());
        self.index.applied.get(&key)
    }

    /// Replaces the ledger by one with only what `keep` returns, in the same order, and returns the
    /// archive that the whole of it is in. A record that `keep` returns as it came is copied byte
    /// for byte. The ledger stays as it is, and there is no archive, when more than half of its
    /// bytes would stay.
    pub fn compact(
        &mut self,
        keep: impl FnMut(&LedgerRecord) -> Option<Cow<'_, LedgerRecord>>,
    ) -> Result<Option<PathBuf>, StoreError> {
        let pending = self.path.with_file_name(PENDING);
        remove_if_there(&pending)?;
        let next = PendingFile::at(pending)?;
        let Some(index) = self.write_kept(&next.file, keep)? else {
            return Ok(None);
        };
        let failure = self.compaction_failure.take();
        if failure == Some(CompactionFailure::DiskFull) {
            return Err(io::Error::from(Errno::NOSPC).into());
        }
        next.file.sync_all()?;
        let new_file = next.file.try_clone()?;
        if failure == Some(CompactionFailure::DeathAfterWrite) {
            return die(next);
        }

        // Publishing the archive first keeps the active path available throughout.
        let archive = self.link_archive()?;
        if failure == Some(CompactionFailure::DeathAfterLink) {
            return die(next);
        }
        if let Err(error) = sync_parent(&self.path).and_then(|()| next.replace(&self.path)) {
            let _ = fs::remove_file(&archive);
            return Err(error.into());
        }
        if failure == Some(CompactionFailure::DeathAfterRename) {
            return die(next);
        }
        self.file = new_file;
        self.index = index;
        sync_parent(&self.path)?;
        // The next compaction or start tries again.
        let _ = remove_old_archives(&self.path);
        Ok(Some(archive))
    }

    /// Writes what is kept, or returns `None` as soon as that is more than half of the ledger.
    fn write_kept(
        &self,
        next: &File,
        mut keep: impl FnMut(&LedgerRecord) -> Option<Cow<'_, LedgerRecord>>,
    ) -> Result<Option<Index>, StoreError> {
        let size = self.size()?;
        if size == 0 {
            return Ok(None);
        }
        let mut frames = Frames::new(File::open(&self.path)?);
        let mut writer = BufWriter::new(next);
        let mut index = Index::default();
        let mut written = 0;
        while let Some((_, line)) = frames.next()? {
            let record = decode_record(line)?;
            let Some(kept) = keep(&record) else {
                continue;
            };
            let line = match &kept {
                Cow::Borrowed(_) => Cow::Borrowed(line),
                Cow::Owned(changed) => Cow::Owned(encode_record(changed)?),
            };
            index.add(written, &kept);
            written += line.len() as u64;
            if written > size / 2 {
                return Ok(None);
            }
            writer.write_all(&line)?;
        }
        writer.flush()?;
        drop(writer);
        Ok(Some(index))
    }

    fn link_archive(&self) -> Result<PathBuf, StoreError> {
        let mut stamp = Timestamp::now().strftime("%Y%m%dT%H%M%S%.9f").to_string();
        let mut sequence = 0u64;
        // The names give the order of the archives, also when the clock went back since the last.
        let newest = archives(&self.path)?.pop();
        if let Some((last, last_sequence)) = newest.as_deref().and_then(archive_order)
            && last >= stamp.as_str()
        {
            last.clone_into(&mut stamp);
            sequence = last_sequence + 1;
        }
        loop {
            let archive = self
                .path
                .with_file_name(format!("ledger.{stamp}.{sequence:010}.jsonl"));
            match fs::hard_link(&self.path, &archive) {
                Ok(()) => return Ok(archive),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => sequence += 1,
                Err(error) => return Err(error.into()),
            }
        }
    }
}

/// Leaves the pending file, as a process that dies does.
fn die(next: PendingFile) -> Result<Option<PathBuf>, StoreError> {
    std::mem::forget(next);
    Err(io::Error::other("injected death during compaction").into())
}

fn remove_if_there(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// The stamp and the sequence number in the name of a file that `link_archive` made. Any other name
/// is a file that somebody put there.
fn archive_order(path: &Path) -> Option<(&str, u64)> {
    let name = path.file_name()?.to_str()?;
    let (stamp, sequence) = name
        .strip_prefix("ledger.")?
        .strip_suffix(".jsonl")?
        .rsplit_once('.')?;
    let (second, nanos) = stamp.split_once('.')?;
    let (day, time) = second.split_once('T')?;
    let digits =
        |text: &str, length| text.len() == length && text.bytes().all(|byte| byte.is_ascii_digit());
    (digits(day, 8) && digits(time, 6) && digits(nanos, 9) && digits(sequence, 10))
        .then(|| Some((stamp, sequence.parse().ok()?)))?
}

/// The archives that compaction made, oldest first.
fn archives(ledger: &Path) -> io::Result<Vec<PathBuf>> {
    let mut archives = Vec::new();
    for entry in fs::read_dir(parent_dir(ledger))? {
        let path = entry?.path();
        if archive_order(&path).is_some() {
            archives.push(path);
        }
    }
    archives.sort_unstable();
    Ok(archives)
}

fn remove_old_archives(ledger: &Path) -> io::Result<()> {
    let mut archives = archives(ledger)?;
    archives.truncate(archives.len().saturating_sub(MOST_ARCHIVES));
    archives.iter().try_for_each(fs::remove_file)
}

/// Removes what a compaction left when its process died: the pending file, and the archive that is
/// still the live file itself.
fn clear_unfinished_compaction(ledger: &Path) -> io::Result<()> {
    remove_if_there(&ledger.with_file_name(PENDING))?;
    let identity = |path: &Path| fs::symlink_metadata(path).map(|file| (file.dev(), file.ino()));
    let live = identity(ledger)?;
    for archive in archives(ledger)? {
        if identity(&archive)? == live {
            fs::remove_file(&archive)?;
        }
    }
    remove_old_archives(ledger)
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

/// Reads committed frames, which end with a newline.
struct Frames<R> {
    reader: BufReader<R>,
    line: Vec<u8>,
    offset: u64,
}

impl<R: io::Read> Frames<R> {
    fn new(file: R) -> Self {
        Self {
            reader: BufReader::new(file),
            line: Vec::new(),
            offset: 0,
        }
    }

    /// The next frame and where it starts.
    fn next(&mut self) -> io::Result<Option<(u64, &[u8])>> {
        self.offset += self.line.len() as u64;
        self.line.clear();
        self.reader.read_until(b'\n', &mut self.line)?;
        Ok((self.line.last() == Some(&b'\n')).then_some((self.offset, &self.line)))
    }

    /// Once there is no next frame: where an incomplete one starts.
    fn torn(&self) -> Option<u64> {
        (!self.line.is_empty()).then_some(self.offset)
    }
}

fn scan(
    file: impl io::Read,
    mut visit: impl FnMut(u64, LedgerRecord),
    mut invalid_frame: impl FnMut(StoreError) -> Result<(), StoreError>,
) -> Result<Option<u64>, StoreError> {
    let mut frames = Frames::new(file);
    while let Some((offset, line)) = frames.next()? {
        match decode_record(line) {
            Ok(record) => visit(offset, record),
            Err(error) => invalid_frame(error)?,
        }
    }
    Ok(frames.torn())
}

fn encode_record(rec: &LedgerRecord) -> Result<Vec<u8>, StoreError> {
    Ok(json_line(&Frame { v: VERSION, rec })?)
}

fn decode_record(line: &[u8]) -> Result<LedgerRecord, StoreError> {
    let Frame { v, rec } = serde_json::from_slice(line).map_err(|error| without_values(&error))?;
    if v != VERSION {
        return Err(StoreError::LedgerVersion(v));
    }
    Ok(rec)
}

/// The parser's own message can quote a stored value, so only the kind of fault is kept.
fn without_values(error: &serde_json::Error) -> serde_json::Error {
    serde_json::Error::custom(match error.classify() {
        Category::Syntax | Category::Eof => "invalid JSON",
        Category::Data | Category::Io => "not a ledger record",
    })
}

fn at_line(path: &Path, line: usize, error: StoreError) -> StoreError {
    match error {
        StoreError::Json(error) => StoreError::Json(serde_json::Error::custom(format!(
            "{}: line {line} does not decode: {error}",
            path.display()
        ))),
        other => other,
    }
}

pub(crate) fn visit_history_records(
    file: impl io::Read,
    mut visit: impl FnMut(LedgerRecord),
) -> Result<(), StoreError> {
    scan(file, |_, record| visit(record), |_| Ok(()))?;
    Ok(())
}

/// The records that hold environment values, as older versions wrote them, and the files they are
/// in.
pub fn stored_environments(state_dir: &Path) -> Result<(u64, u64), StoreError> {
    let (files, _) = ledger_files(state_dir)?;
    let (mut records, mut holding, mut failed) = (0, 0, Vec::new());
    for path in files {
        match copy_without_environments(&path, &mut io::sink()) {
            Ok(0) => {}
            Ok(found) => {
                records += found;
                holding += 1;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => failed.push(format!("{}: {error}", path.display())),
        }
    }
    if failed.is_empty() {
        Ok((records, holding))
    } else {
        Err(io::Error::other(failed.join("; ")).into())
    }
}

/// Clears those values and returns the same two counts. A file that cannot be read in full stays
/// as it is and is named in the error. The caller holds the state folder's lock.
pub fn clear_stored_environments(state_dir: &Path) -> Result<(u64, u64), StoreError> {
    let (files, twins) = ledger_files(state_dir)?;
    let (mut records, mut holding, mut failed) = (0, 0, Vec::new());
    for path in files {
        let linked_archives = if path.ends_with(LEDGER) {
            twins.as_slice()
        } else {
            &[]
        };
        match rewrite_without_environments(&path, linked_archives) {
            Ok(0) => {}
            Ok(found) => {
                records += found;
                holding += 1;
            }
            Err(error) => failed.extend(
                std::iter::once(&path)
                    .chain(linked_archives)
                    .map(|file| format!("{}: {error}", file.display())),
            ),
        }
    }
    if failed.is_empty() {
        Ok((records, holding))
    } else {
        Err(io::Error::other(format!(
            "cleared {records} records in {holding} files; left unchanged: {}",
            failed.join("; ")
        ))
        .into())
    }
}

/// The ledger files, and the archive names that are the live file itself.
fn ledger_files(state_dir: &Path) -> io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let entries = match fs::read_dir(state_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(error) => return Err(error),
    };
    let identity = |path: &Path| fs::symlink_metadata(path).map(|file| (file.dev(), file.ino()));
    let live = identity(&state_dir.join(LEDGER)).ok();
    let (mut files, mut twins) = (Vec::new(), Vec::new());
    for entry in entries {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let rotated =
            name.starts_with("ledger.") && path.extension().is_some_and(|end| end == "jsonl");
        if !(rotated || name == LEDGER || name == "ledger.jsonl.1") {
            continue;
        }
        if archive_order(&path).is_some() && live.is_some() && identity(&path).ok() == live {
            twins.push(path);
        } else {
            files.push(path);
        }
    }
    files.sort_unstable();
    Ok((files, twins))
}

/// Writes the file to `out` with its environment values cleared, and returns how many records held
/// some. Every other frame, and a torn last line, stay byte for byte.
fn copy_without_environments(path: &Path, out: &mut impl Write) -> io::Result<u64> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut frames = Frames::new(File::open(path)?);
    let (mut found, mut number) = (0, 0u64);
    while let Some((_, line)) = frames.next()? {
        number += 1;
        // The parser's own message can quote a value.
        let unreadable = || io::Error::other(format!("line {number} does not decode"));
        decode_record(line).map_err(|_| unreadable())?;
        let mut frame: serde_json::Value =
            serde_json::from_slice(line).map_err(|_| unreadable())?;
        if clear_environments(&mut frame) {
            found += 1;
            serde_json::to_writer(&mut *out, &frame)?;
            out.write_all(b"\n")?;
        } else {
            out.write_all(line)?;
        }
    }
    out.write_all(&frames.line)?;
    Ok(found)
}

fn rewrite_without_environments(path: &Path, linked_archives: &[PathBuf]) -> io::Result<u64> {
    let mut found = copy_without_environments(path, &mut io::sink())?;
    let replacement = if found == 0 {
        None
    } else {
        let next = PendingFile::create(path)?;
        let mut writer = BufWriter::new(&next.file);
        found = copy_without_environments(path, &mut writer)?;
        writer.flush()?;
        drop(writer);
        next.file
            .set_permissions(fs::metadata(path)?.permissions())?;
        next.file.sync_all()?;
        Some(next)
    };
    // An interrupted compaction can leave archive names linked to the old live inode.
    for archive in linked_archives {
        fs::remove_file(archive)?;
    }
    if let Some(next) = replacement {
        next.replace(path)?;
        sync_parent(path)?;
    }
    Ok(found)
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
