use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use airspace_model::{JobId, RequestId};
use airspace_proto::{GateResult, Request};
use airspace_store::ledger::{APPLIED, RequestResult};
use airspace_store::{LedgerRecord, StoreError};
use jiff::SignedDuration;
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, RenameFlags, Stat, fchmod, fstat, openat,
    renameat_with, statat, unlinkat,
};
use rustix::io::Errno;

use crate::control::{STARTS, STARTS_TARGET};
use crate::exec::HookAction;
use crate::requests::{RequestState, bad};
use crate::{Engine, EngineError};

const KEPT_FOR: SignedDuration = SignedDuration::from_hours(7 * 24);
/// How long the token of a request that ended starts no second job.
const TOKEN_KEPT_FOR: SignedDuration = SignedDuration::from_hours(30 * 24);
const PASS_EVERY_MS: u64 = 60 * 60 * 1_000;
const MOST_PER_PASS: usize = 50;
/// How long one tick may spend on a pass, since jobs are not followed meanwhile.
const TICK_BUDGET_MS: u64 = 50;
/// Marks a folder whose removal began, so that a part of a run is never read as a run.
const SET_ASIDE: &str = ".pruned-";
/// Every level holds a descriptor open. Nothing airspace writes is nested this far.
const DEEPEST: usize = 64;

#[derive(Default)]
pub(crate) struct Pruning {
    next_ms: u64,
    pass: Option<Pass>,
    /// Run folders of no request in the ledger, at the last pass.
    pub(crate) unexplained: usize,
    /// Set by the first pass, which leaves the ledger alone: a daemon that keeps crashing at its
    /// start would otherwise rewrite the history each time.
    may_compact: bool,
    /// Set until a compaction works again, so that a full disk is reported once.
    compaction_failed: bool,
    /// The profile that each ended request last waited under. Its waits are only on disk.
    pub(crate) last_profiles: BTreeMap<RequestId, String>,
}

struct Pass {
    runs: Runs,
    queue: VecDeque<Item>,
    removed: usize,
}

struct Item {
    id: RequestId,
    set_aside: bool,
}

/// The open `runs/` folder, which every removal starts from.
struct Runs {
    path: PathBuf,
    dir: OwnedFd,
    stat: Stat,
    uid: u32,
}

impl Runs {
    fn open(state_dir: &Path, uid: u32) -> io::Result<Option<Self>> {
        let path = state_dir.join("runs");
        let dir = match openat(CWD, &path, folder_flags(), Mode::empty()) {
            Err(Errno::NOENT) => return Ok(None),
            result => result?,
        };
        let stat = fstat(&dir)?;
        if stat.st_uid != uid {
            return Err(io::Error::other("it belongs to another user"));
        }
        Ok(Some(Self {
            path,
            dir,
            stat,
            uid,
        }))
    }

    /// Whether the folder is gone; false when the time ran out first, and `.pruned-<id>` is left.
    fn remove(&self, item: &Item, out_of_time: &dyn Fn() -> bool) -> Result<bool, String> {
        let aside = format!("{SET_ASIDE}{}", item.id);
        let path = self.path.join(&aside);
        let described = |path: &Path, error: &dyn std::fmt::Display| {
            format!("could not remove {}: {error}", path.display())
        };
        let aside = CString::new(aside).map_err(|error| described(&path, &error))?;
        if !item.set_aside {
            let path = self.path.join(item.id.as_str());
            self.set_aside(&item.id, &aside)
                .map_err(|error| described(&path, &error))?;
        }
        let dir = self
            .open_folder(&self.dir, &aside)
            .map_err(|error| described(&path, &error))?;
        if !self.empty(&dir, &path, 1, out_of_time)? {
            return Ok(false);
        }
        unlinkat(&self.dir, &aside, AtFlags::REMOVEDIR)
            .map_err(|error| described(&path, &error))?;
        Ok(true)
    }

    fn set_aside(&self, id: &RequestId, aside: &CStr) -> io::Result<()> {
        let name = CString::new(id.as_str())?;
        let checked = fstat(self.open_folder(&self.dir, &name)?)?;
        renameat_with(&self.dir, &name, &self.dir, aside, RenameFlags::NOREPLACE)?;
        let moved = statat(&self.dir, aside, AtFlags::SYMLINK_NOFOLLOW)?;
        if (moved.st_dev, moved.st_ino) != (checked.st_dev, checked.st_ino) {
            return Err(io::Error::other("it was replaced meanwhile"));
        }
        Ok(())
    }

    /// Refuses a link, a folder of another user and one on another device.
    fn open_folder(&self, parent: &OwnedFd, name: &CStr) -> io::Result<OwnedFd> {
        let dir = match openat(parent, name, folder_flags(), Mode::empty()) {
            Err(Errno::ACCESS) => {
                self.allow_reading(parent, name)?;
                openat(parent, name, folder_flags(), Mode::empty())?
            }
            result => result?,
        };
        self.check(&fstat(&dir)?)?;
        Ok(dir)
    }

    fn check(&self, stat: &Stat) -> io::Result<()> {
        if stat.st_uid != self.uid {
            return Err(io::Error::other("it belongs to another user"));
        }
        if stat.st_dev != self.stat.st_dev {
            return Err(io::Error::other("it is on another device"));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn allow_reading(&self, parent: &OwnedFd, name: &CStr) -> io::Result<()> {
        use std::os::fd::AsRawFd as _;
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let folder = openat(parent, name, flags, Mode::empty())?;
        self.check(&fstat(&folder)?)?;
        // fchmod refuses a path descriptor, and a mode change by name would follow a link.
        let descriptor = format!("/proc/self/fd/{}", folder.as_raw_fd());
        Ok(rustix::fs::chmod(descriptor, Mode::RWXU)?)
    }

    #[cfg(not(target_os = "linux"))]
    fn allow_reading(&self, _parent: &OwnedFd, _name: &CStr) -> io::Result<()> {
        Err(Errno::ACCESS.into())
    }

    fn empty(
        &self,
        dir: &OwnedFd,
        path: &Path,
        depth: usize,
        out_of_time: &dyn Fn() -> bool,
    ) -> Result<bool, String> {
        let failed = |name: &CStr, error: &dyn std::fmt::Display| {
            let path = path.join(OsStr::from_bytes(name.to_bytes()));
            format!("could not remove {}: {error}", path.display())
        };
        if depth > DEEPEST {
            return Err(failed(c"", &"it is nested too deeply"));
        }
        let (files, folders) = Self::contents(dir).map_err(|error| failed(c"", &error))?;
        for name in files {
            unlinkat(dir, &name, AtFlags::empty()).map_err(|error| failed(&name, &error))?;
            if out_of_time() {
                return Ok(false);
            }
        }
        for name in folders {
            let folder = self
                .open_folder(dir, &name)
                .map_err(|error| failed(&name, &error))?;
            let path = path.join(OsStr::from_bytes(name.to_bytes()));
            if !self.empty(&folder, &path, depth + 1, out_of_time)? {
                return Ok(false);
            }
            unlinkat(dir, &name, AtFlags::REMOVEDIR).map_err(|error| failed(&name, &error))?;
            if out_of_time() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The files and the folders, after allowing their removal in a read-only folder.
    fn contents(dir: &OwnedFd) -> io::Result<(Vec<CString>, Vec<CString>)> {
        let mode = Mode::from_raw_mode(fstat(dir)?.st_mode);
        if !mode.contains(Mode::RWXU) {
            fchmod(dir, Mode::RWXU)?;
        }
        let (mut files, mut folders) = (Vec::new(), Vec::new());
        for name in names(dir)? {
            let stat = statat(dir, &name, AtFlags::SYMLINK_NOFOLLOW)?;
            if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
                folders.push(name);
            } else {
                files.push(name);
            }
        }
        Ok((files, folders))
    }
}

fn folder_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn names(dir: &OwnedFd) -> io::Result<Vec<CString>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name != c"." && name != c".." {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

/// The gates whose folder was pruned and whose proposals would be taken for unclaimed ones, since
/// the folder held the note that they were handled. They are marked as written, so that the replay
/// leaves them alone, until [`Engine::settle_pruned`] puts the flag back.
pub(crate) fn mark_pruned(state_dir: &Path, records: &mut [LedgerRecord]) -> Vec<RequestId> {
    let mut pruned = Vec::new();
    for record in records {
        if let LedgerRecord::RequestFinished {
            result: RequestResult::Gate(gate),
            ..
        } = record
            && !gate.serial_written
            && !gate.serial_proposals.is_empty()
            && !state_dir.join("runs").join(&gate.id).exists()
        {
            gate.serial_written = true;
            pruned.push(RequestId(gate.id.clone()));
        }
    }
    pruned
}

impl Engine {
    pub(crate) fn settle_pruned(&mut self, pruned: &[RequestId]) {
        for id in pruned {
            let Some(request) = self.requests.get_mut(id) else {
                continue;
            };
            request.mark_proposals_handled();
            if let Some(RequestResult::Gate(gate)) = &mut request.result {
                gate.serial_written = false;
            }
        }
    }

    /// Says so when a run's folder was removed, rather than that the run is unknown.
    pub fn refuse_pruned_repro(&self, request: &Request) -> Result<(), EngineError> {
        let Request::SubmitRepro { id, .. } = request else {
            return Ok(());
        };
        let id = RequestId(id.clone());
        let ended = self.forgotten.contains_key(&id)
            || self
                .requests
                .get(&id)
                .is_some_and(|request| request.finished.is_some() && request.gate.is_none());
        if ended && !self.run_dir(&id).exists() {
            return Err(bad(format!(
                "the files of {id} are gone, so it cannot be run again; airspace removes a run's \
                 files 7 days after it ends"
            )));
        }
        Ok(())
    }

    /// Once an hour removes old run folders, forgets the requests that lost theirs and compacts the
    /// ledger.
    pub(crate) fn clean_up(&mut self) {
        self.release_history();
        if !self.prune_runs() {
            return;
        }
        self.forget_requests();
        if std::mem::replace(&mut self.pruning.may_compact, true) {
            self.compact_ledger();
        }
    }

    pub(crate) fn drop_ended_waits(&mut self) {
        let (requests, profiles) = (&self.requests, &mut self.pruning.last_profiles);
        self.waits.retain(|id, rows| {
            let ended = requests
                .get(id)
                .is_some_and(|request| request.result.is_some());
            if ended && let Some(last) = rows.pop() {
                profiles.insert(id.clone(), last.mode);
            }
            !ended
        });
    }

    pub(crate) fn release_history(&mut self) {
        self.drop_ended_waits();
        for (id, request) in &mut self.requests {
            if request.expired
                && let Some(RequestResult::Gate(gate)) = &mut request.result
                && (!gate.steps.is_empty() || !gate.serial_proposals.is_empty())
                && self.ledger.holds_finish(id)
            {
                shorten(gate);
            }
        }
    }

    /// Removes old run folders a few at a time, and returns true when a pass is over. A failure is
    /// logged and tried again at the next pass, because no job depends on it.
    fn prune_runs(&mut self) -> bool {
        let mut pass = match self.pruning.pass.take() {
            Some(pass) => pass,
            // The request that a recovered setup belongs to is not known.
            None if self.time.ms < self.pruning.next_ms || !self.recovered_setups.is_empty() => {
                return false;
            }
            None => {
                self.pruning.next_ms = self.time.ms.saturating_add(PASS_EVERY_MS);
                match self.start_pass() {
                    Ok(Some(pass)) => pass,
                    Ok(None) => return true,
                    Err(error) => {
                        eprintln!(
                            "airspace: warning: could not look for old runs in {}: {error}",
                            self.deps.state_dir.join("runs").display()
                        );
                        return true;
                    }
                }
            }
        };
        let clock = self.deps.clock.clone();
        let deadline = clock.now_ms().saturating_add(TICK_BUDGET_MS);
        let out_of_time = move || clock.now_ms() >= deadline;
        let in_use = self.repro_sources(|request| request.finished.is_none());
        while pass.removed < MOST_PER_PASS {
            let Some(mut item) = pass.queue.pop_front() else {
                return true;
            };
            if item.set_aside || self.may_prune(&item.id, &in_use) {
                match pass.runs.remove(&item, &out_of_time) {
                    Ok(true) => pass.removed += 1,
                    Ok(false) => {
                        item.set_aside = true;
                        pass.queue.push_front(item);
                    }
                    Err(error) => eprintln!("airspace: warning: {error}"),
                }
            }
            if out_of_time() {
                self.pruning.pass = Some(pass);
                return false;
            }
        }
        true
    }

    /// Replaces the details of each request that nobody can ask for any more by a stand-in, and
    /// drops the stand-ins that are old enough.
    pub(crate) fn forget_requests(&mut self) {
        // Any request can be the owner of a recovered setup.
        if !self.recovered_setups.is_empty() {
            return;
        }
        let runs = Runs::open(&self.deps.state_dir, airspace_host::user_id());
        let Ok(folders) =
            runs.and_then(|runs| runs.map_or(Ok(Vec::new()), |runs| names(&runs.dir)))
        else {
            return;
        };
        let folders: HashSet<String> = folders
            .iter()
            .map(|name| {
                let name = name.to_string_lossy();
                name.strip_prefix(SET_ASIDE).unwrap_or(&name).to_owned()
            })
            .collect();
        let busy: BTreeSet<_> = self.jobs.values().map(|job| &job.spec.request).collect();
        // A repro can itself be repeated, with the command and environment of the original.
        let repeated = self.repro_sources(|_| true);
        let ids: Vec<_> = self
            .requests
            .iter()
            .filter(|(id, request)| {
                request.expired
                    && request.clients.is_empty()
                    && !folders.contains(id.as_str())
                    && !busy.contains(id)
                    && !repeated.contains(id)
                    && !self.has_stored_inputs(id)
                    // Without its end the next start would take the request up again.
                    && self.ledger.holds_finish(id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            let rows = self.waits.remove(&id).unwrap_or_default();
            let kept = self.pruning.last_profiles.remove(&id);
            let profile = rows.into_iter().next_back().map(|row| row.mode).or(kept);
            let request = self.requests.remove(&id).unwrap();
            if let Some(forgotten) = request.forget(profile) {
                self.forgotten.insert(id.clone(), forgotten);
            }
            self.discard_inputs_of(&id);
            self.grow_broken.retain(|(request, _)| *request != id);
        }

        let (now, submissions) = (self.time.wall, &mut self.submissions);
        self.forgotten.retain(|id, request| {
            let kept = now.duration_since(request.finished) < TOKEN_KEPT_FOR;
            if !kept
                && let Some(token) = &request.token
                // A later request may have the token by now.
                && submissions.get(token) == Some(id)
            {
                submissions.remove(token);
            }
            kept
        });
        self.waits.retain(|id, _| self.requests.contains_key(id));
    }

    /// For tests: how much each of the maps holds that grow with every request.
    #[doc(hidden)]
    pub fn remembered(&self) -> [(&'static str, usize); 5] {
        [
            ("requests", self.requests.len()),
            ("jobs", self.jobs.len()),
            ("waits", self.waits.len()),
            ("submissions", self.submissions.len()),
            ("forgotten", self.forgotten.len()),
        ]
    }

    /// For tests: the wait rows, and the steps of ended gates, that are held in memory.
    #[doc(hidden)]
    pub fn held_history(&self) -> (usize, usize) {
        let results = self.requests.values().flat_map(|request| &request.result);
        let steps = results.map(|result| match result {
            RequestResult::Gate(gate) => gate.steps.len(),
            RequestResult::Run(_) => 0,
        });
        (self.waits.values().map(Vec::len).sum(), steps.sum())
    }

    #[doc(hidden)]
    pub fn held_gate_result(&self, id: &RequestId) -> Option<&GateResult> {
        match self.requests.get(id)?.result.as_ref()? {
            RequestResult::Gate(gate) => Some(gate),
            RequestResult::Run(_) => None,
        }
    }

    /// A failure leaves the ledger as it was, so it is only reported.
    fn compact_ledger(&mut self) {
        match self.try_compact() {
            Ok(Some(_)) => self.pruning.compaction_failed = false,
            Ok(None) => {}
            Err(error) => {
                if !std::mem::replace(&mut self.pruning.compaction_failed, true) {
                    eprintln!(
                        "airspace: warning: the ledger in {} could not be compacted and keeps \
                         growing: {error}",
                        self.deps.state_dir.display()
                    );
                }
            }
        }
    }

    fn try_compact(&mut self) -> Result<Option<PathBuf>, StoreError> {
        if self.ledger.size()? <= self.deps.config.sampler.rotate_bytes {
            return Ok(None);
        }
        let mut sorting = Sorting::new(self);
        self.ledger.visit(|record| sorting.add(&record))?;
        let mut fates = sorting.finish().into_iter();
        self.ledger
            .compact(|record| match fates.next().unwrap_or(Fate::Keep) {
                Fate::Keep => Some(Cow::Borrowed(record)),
                Fate::Slim => Some(Cow::Owned(slim(record.clone()))),
                Fate::Drop => None,
            })
    }

    fn start_pass(&mut self) -> io::Result<Option<Pass>> {
        self.pruning.unexplained = 0;
        let Some(runs) = Runs::open(&self.deps.state_dir, airspace_host::user_id())? else {
            return Ok(None);
        };
        let mut old = Vec::new();
        let mut queue = VecDeque::new();
        for name in names(&runs.dir)? {
            let name = name.to_string_lossy().into_owned();
            let finished = |id: &RequestId| self.requests.get(id).map(|request| request.finished);
            let aside = name.strip_prefix(SET_ASIDE).map(|id| RequestId(id.into()));
            let id = RequestId(name);
            match (finished(&id), aside) {
                (Some(Some(at)), _) if self.time.wall.duration_since(at) >= KEPT_FOR => {
                    old.push((at, id));
                }
                (Some(_), _) => {}
                (None, Some(id)) if finished(&id).flatten().is_some() => queue.push_back(Item {
                    id,
                    set_aside: true,
                }),
                (None, _) => {
                    let folder = statat(&runs.dir, id.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                        .is_ok_and(|stat| {
                            FileType::from_raw_mode(stat.st_mode) == FileType::Directory
                        });
                    self.pruning.unexplained += usize::from(folder);
                }
            }
        }
        old.sort();
        queue.extend(old.into_iter().map(|(_, id)| Item {
            id,
            set_aside: false,
        }));
        Ok(Some(Pass {
            runs,
            queue,
            removed: 0,
        }))
    }

    /// The runs that the chosen `repro` requests repeat, at any distance.
    fn repro_sources(&self, chosen: impl Fn(&RequestState) -> bool) -> BTreeSet<RequestId> {
        let mut sources = BTreeSet::new();
        for request in self.requests.values().filter(|request| chosen(request)) {
            let mut state = Some(request);
            while let Some(Request::SubmitRepro { id, .. }) = state.map(|state| &state.request) {
                let id = RequestId(id.clone());
                state = self.requests.get(&id);
                if !sources.insert(id) {
                    break;
                }
            }
        }
        sources
    }

    fn may_prune(&self, id: &RequestId, in_use: &BTreeSet<RequestId>) -> bool {
        let settled = self
            .requests
            .get(id)
            .is_some_and(|request| request.expired && request.clients.is_empty());
        let cited = self
            .proposals
            .values()
            .flatten()
            .any(|proposal| proposal.gate == id.as_str());
        if !settled
            || cited
            || in_use.contains(id)
            || self.jobs.values().any(|job| job.spec.request == *id)
        {
            return false;
        }
        self.ended_long_ago(id).unwrap_or_else(|error| {
            eprintln!("airspace: warning: kept the files of {id}: {error}");
            false
        })
    }

    fn ended_long_ago(&self, id: &RequestId) -> Result<bool, EngineError> {
        let mut old = false;
        for record in self.ledger.request_records(id)? {
            let in_use = match &record {
                LedgerRecord::JobQueued { job, .. } => self.holds_resources(&job.id),
                LedgerRecord::JobStarted {
                    pid, start_token, ..
                } => {
                    start_token.boot_id == self.boot_id
                        && self
                            .deps
                            .host
                            .start_token(*pid)?
                            .is_some_and(|token| token.starttime == start_token.starttime)
                }
                LedgerRecord::RequestFinished { ts, .. } => {
                    old = self.time.wall.duration_since(*ts) >= KEPT_FOR;
                    false
                }
                _ => false,
            };
            if in_use {
                return Ok(false);
            }
        }
        Ok(old)
    }

    fn holds_resources(&self, id: &JobId) -> bool {
        !self.pools.leased_by(id).is_empty()
            || self
                .hooks
                .iter()
                .any(|hook| matches!(&hook.action, HookAction::Setup { job, .. } if job == id))
    }
}

/// What a compaction does with a record.
#[derive(Clone, Copy)]
enum Fate {
    Drop,
    Keep,
    Slim,
}

enum Standing {
    /// The engine has its details, and may still run it.
    Held,
    Forgotten,
    Gone,
}

struct Pending {
    at: usize,
    of_held_gate: bool,
    /// Older proposals than the engine lists have been pushed out by later ones.
    listed: bool,
}

/// Finds the records that a replay needs to come to the state the engine is in. A record can lose
/// its use to a later one, so all of them are read before any is written.
struct Sorting<'a> {
    engine: &'a Engine,
    fates: Vec<Fate>,
    held_jobs: HashSet<JobId>,
    limits: HashMap<RequestId, usize>,
    profile: Option<usize>,
    holds: HashMap<String, usize>,
    instances: HashMap<String, usize>,
    proposals: HashMap<(PathBuf, String, String), Vec<Pending>>,
    retained_proposals: HashSet<(PathBuf, String, String)>,
    controls: HashMap<(String, String), usize>,
}

impl<'a> Sorting<'a> {
    fn new(engine: &'a Engine) -> Self {
        Self {
            engine,
            fates: Vec::new(),
            held_jobs: HashSet::new(),
            limits: HashMap::new(),
            profile: None,
            holds: HashMap::new(),
            instances: HashMap::new(),
            proposals: HashMap::new(),
            retained_proposals: HashSet::new(),
            controls: HashMap::new(),
        }
    }

    fn standing(&self, id: &RequestId) -> Standing {
        if self.engine.forgotten.contains_key(id) {
            Standing::Forgotten
        } else if self.engine.requests.contains_key(id) {
            Standing::Held
        } else {
            Standing::Gone
        }
    }

    fn if_held(&self, id: &RequestId) -> Fate {
        match self.standing(id) {
            Standing::Held => Fate::Keep,
            Standing::Forgotten | Standing::Gone => Fate::Drop,
        }
    }

    fn of_job(&self, id: &JobId) -> Fate {
        if self.held_jobs.contains(id) {
            Fate::Keep
        } else {
            Fate::Drop
        }
    }

    fn drop_earlier(&mut self, at: Option<usize>) {
        if let Some(at) = at {
            self.fates[at] = Fate::Drop;
        }
    }

    fn finished(&mut self, result: &RequestResult) -> Fate {
        match result {
            RequestResult::Gate(gate) => {
                let id = RequestId(gate.id.clone());
                match self.standing(&id) {
                    Standing::Held => {
                        if !gate.serial_written && self.engine.requests[&id].writes_serial() {
                            self.retained_proposals
                                .extend(gate.serial_proposals.iter().map(|proposal| {
                                    (
                                        PathBuf::from(&gate.repo),
                                        proposal.step.clone(),
                                        proposal.unit.clone(),
                                    )
                                }));
                        }
                        Fate::Keep
                    }
                    Standing::Forgotten => Fate::Slim,
                    Standing::Gone => Fate::Drop,
                }
            }
            RequestResult::Run(run) => match self.standing(&RequestId(run.id.clone())) {
                Standing::Held | Standing::Forgotten => Fate::Keep,
                Standing::Gone => Fate::Drop,
            },
        }
    }

    /// Every kind is named, so that a new one has to be given a place here.
    fn add(&mut self, record: &LedgerRecord) {
        let at = self.fates.len();
        let fate = match record {
            LedgerRecord::RequestSubmitted { id, .. } => match self.standing(id) {
                Standing::Held | Standing::Forgotten => Fate::Keep,
                Standing::Gone => Fate::Drop,
            },
            LedgerRecord::RequestFinished { result, .. } => self.finished(result),
            LedgerRecord::JobQueued { job, .. } => {
                let fate = self.if_held(&job.request);
                if matches!(fate, Fate::Keep) {
                    self.held_jobs.insert(job.id.clone());
                }
                fate
            }
            LedgerRecord::JobStarted { job, .. }
            | LedgerRecord::JobFinished { job, .. }
            | LedgerRecord::JobRequeued { job, .. } => self.of_job(job),
            LedgerRecord::LimitSet { id, .. } => {
                let fate = self.if_held(id);
                if matches!(fate, Fate::Keep) {
                    let earlier = self.limits.insert(id.clone(), at);
                    self.drop_earlier(earlier);
                }
                fate
            }
            LedgerRecord::Attached { id, .. } | LedgerRecord::Detached { id, .. } => {
                self.if_held(id)
            }
            LedgerRecord::ProfileSet { .. } => {
                let earlier = self.profile.replace(at);
                self.drop_earlier(earlier);
                Fate::Keep
            }
            LedgerRecord::HoldSet { purpose, .. } => {
                let earlier = self.holds.insert(purpose.clone(), at);
                self.drop_earlier(earlier);
                Fate::Keep
            }
            LedgerRecord::HoldReleased { purpose, .. } => {
                let set = self.holds.remove(purpose);
                self.drop_earlier(set);
                Fate::Drop
            }
            LedgerRecord::InstanceCreated { name, .. } => {
                let earlier = self.instances.insert(name.clone(), at);
                self.drop_earlier(earlier);
                Fate::Keep
            }
            LedgerRecord::InstanceDestroyed { name, .. } => {
                let created = self.instances.remove(name);
                self.drop_earlier(created);
                Fate::Drop
            }
            LedgerRecord::ProposalPending { repo, proposal, .. } => {
                let gate = RequestId(proposal.gate.clone());
                let pending = Pending {
                    at,
                    of_held_gate: matches!(self.standing(&gate), Standing::Held),
                    listed: self
                        .engine
                        .proposals
                        .get(&*repo.to_string_lossy())
                        .is_some_and(|listed| listed.contains(proposal)),
                };
                let key = (repo.clone(), proposal.step.clone(), proposal.unit.clone());
                self.proposals.entry(key).or_default().push(pending);
                Fate::Keep
            }
            LedgerRecord::ProposalResolved {
                repo, step, unit, ..
            } => {
                let key = (repo.clone(), step.clone(), unit.clone());
                let pending = self.proposals.remove(&key).unwrap_or_default();
                let fate = self.resolve(&pending);
                if self.retained_proposals.remove(&key) {
                    Fate::Keep
                } else {
                    fate
                }
            }
            LedgerRecord::Control {
                op, target, result, ..
            } => self.add_control(at, op, target.as_deref(), result.as_deref()),
            // Replay reads neither.
            LedgerRecord::DaemonStarted { .. } | LedgerRecord::ConfigSet { .. } => Fate::Drop,
        };
        self.fates.push(fate);
    }

    /// A gate that is held keeps its proposals, and then their end has to stay as well.
    fn resolve(&mut self, pending: &[Pending]) -> Fate {
        let mut fate = Fate::Drop;
        for proposal in pending {
            if proposal.of_held_gate {
                fate = Fate::Keep;
            } else {
                self.fates[proposal.at] = Fate::Drop;
            }
        }
        fate
    }

    /// Of the rest of the controls only those that [`airspace_store::Ledger::last_applied`] is asked
    /// for: who cancelled a request, and who set the profile and the holds in force.
    fn add_control(
        &mut self,
        at: usize,
        op: &str,
        target: Option<&str>,
        result: Option<&str>,
    ) -> Fate {
        let Some(target) = target else {
            return Fate::Drop;
        };
        let holds = &self.engine.controls.holds;
        let in_force = match op {
            "cancel" | "limit" | "serial_prove" => match self.standing(&RequestId(target.into())) {
                Standing::Held => return Fate::Keep,
                Standing::Forgotten => op == "cancel",
                Standing::Gone => false,
            },
            "profile_use" => self.engine.controls.active.name == target,
            "hold_starts" => target == STARTS_TARGET && holds.starts.is_some(),
            "hold_threads" => target != STARTS && holds.threads.contains_key(target),
            _ => false,
        };
        if !in_force || result != Some(APPLIED) {
            return Fate::Drop;
        }
        let key = (op.to_owned(), target.to_owned());
        // The first cancel counts, and the last of any other.
        if op == "cancel" && self.controls.contains_key(&key) {
            return Fate::Drop;
        }
        let earlier = self.controls.insert(key, at);
        self.drop_earlier(earlier);
        Fate::Keep
    }

    fn finish(mut self) -> Vec<Fate> {
        for proposal in self.proposals.into_values().flatten() {
            if !proposal.listed {
                self.fates[proposal.at] = Fate::Drop;
            }
        }
        self.fates
    }
}

/// What is kept of the end of a forgotten request.
fn slim(mut record: LedgerRecord) -> LedgerRecord {
    if let LedgerRecord::RequestFinished {
        result: RequestResult::Gate(gate),
        ..
    } = &mut record
    {
        shorten(gate);
    }
    record
}

fn shorten(gate: &mut GateResult) {
    gate.steps = Vec::new();
    gate.serial_proposals = Vec::new();
}

#[cfg(test)]
mod tests {
    use super::{Item, Runs};
    use crate::exec::HookAction;
    use crate::requests::sim_support::Sim;
    use airspace_host::fake::FakeSpawner;
    use airspace_model::RequestId;
    use airspace_proto::Guard;
    use airspace_provision::Hook;
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    fn item(id: &str) -> Item {
        Item {
            id: RequestId(id.into()),
            set_aside: false,
        }
    }

    /// Nothing in the engine leaves either behind, so the state is made by hand.
    #[test]
    fn a_setup_hook_or_a_lease_that_names_an_ended_run_keeps_its_folder() {
        for leased in [false, true] {
            let sim = Sim::new("[resources]\nsetup_timeout = '720h'\n", None);
            sim.declaration(
                "version = 1\n[resources.db]\nsetup = 'make'\nteardown = 'drop'\n\
                 [steps.unit]\nrun = 'unit'\nuses = ['db']\n[gates]\ndefault = ['unit']\n",
            );
            let mut engine = sim.open();
            let (id, _events) = sim.submit_run(&mut engine, 1, 1);
            let job = engine.jobs.keys().next().unwrap().clone();
            sim.tick(&mut engine, 1);
            sim.finish(sim.spawner.spawns()[0].pid, 0);
            sim.tick(&mut engine, 0);
            engine.detach(id.clone()).unwrap();
            if leased {
                let hook = Hook {
                    setup: "make".into(),
                    teardown: Some("drop".into()),
                    pool: 1,
                };
                engine
                    .pools
                    .acquire("/elsewhere", "db", &hook, &job, &BTreeMap::new())
                    .unwrap();
            } else {
                engine.submit_gate(sim.gate(Guard::Off)).unwrap();
                sim.tick(&mut engine, 1);
                let HookAction::Setup { job: holder, .. } = &mut engine.hooks[0].action else {
                    panic!("expected a setup");
                };
                *holder = job;
            }
            sim.tick(&mut engine, 8 * 24 * 60 * 60 * 1000);
            assert!(
                sim.state.join("runs").join(id.as_str()).is_dir(),
                "{leased}"
            );
        }
    }

    #[test]
    fn a_setup_taken_over_at_a_restart_keeps_every_folder_until_it_ends() {
        let sim = Sim::new("[resources]\nsetup_timeout = '720h'\n", None);
        sim.declaration(
            "version = 1\n[resources.db]\nsetup = 'make'\nteardown = 'drop'\n\
             [steps.unit]\nrun = 'unit'\nuses = ['db']\n[gates]\ndefault = ['unit']\n",
        );
        let mut engine = sim.open();
        let (id, _events) = sim.submit_run(&mut engine, 1, 1);
        sim.tick(&mut engine, 1);
        sim.finish(sim.spawner.spawns()[0].pid, 0);
        sim.tick(&mut engine, 0);
        engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        sim.tick(&mut engine, 1);
        let setup = sim.spawner.spawns().pop().unwrap().pid;
        drop(engine);
        let token = FakeSpawner::start_token_for(setup);
        sim.host.set_start_token(setup, Some(token));
        let mut engine = sim.open();
        assert_eq!(engine.recovered_setups.len(), 1);
        let folder = sim.state.join("runs").join(id.as_str());

        sim.tick(&mut engine, 8 * 24 * 60 * 60 * 1000);
        assert!(folder.is_dir());

        sim.finish(setup, 0);
        sim.tick(&mut engine, 1);
        sim.tick(&mut engine, 60 * 60 * 1000);
        assert!(!folder.exists());
    }

    #[test]
    fn a_folder_of_another_user_is_refused() {
        let state = tempfile::tempdir().unwrap();
        let run = state.path().join("runs/r-1");
        fs::create_dir_all(&run).unwrap();
        let uid = airspace_host::user_id();
        assert!(Runs::open(state.path(), uid + 1).is_err());

        let mut runs = Runs::open(state.path(), uid).unwrap().unwrap();
        runs.uid = uid + 1;
        assert_eq!(
            runs.remove(&item("r-1"), &|| false),
            Err(format!(
                "could not remove {}: it belongs to another user",
                run.display()
            ))
        );
        assert!(run.is_dir());
    }

    #[test]
    fn a_folder_on_another_device_is_refused() {
        let state = tempfile::tempdir().unwrap();
        let run = state.path().join("runs/r-1");
        fs::create_dir_all(&run).unwrap();
        let mut runs = Runs::open(state.path(), airspace_host::user_id())
            .unwrap()
            .unwrap();
        runs.stat.st_dev += 1;
        assert_eq!(
            runs.remove(&item("r-1"), &|| false),
            Err(format!(
                "could not remove {}: it is on another device",
                run.display()
            ))
        );
        assert!(run.is_dir());
    }

    #[test]
    fn a_failure_names_the_path_and_a_folder_nobody_can_read_is_removed() {
        let state = tempfile::tempdir().unwrap();
        let runs_dir = state.path().join("runs");
        let locked = runs_dir.join("r-1/locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("log"), "x").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let runs = Runs::open(state.path(), airspace_host::user_id())
            .unwrap()
            .unwrap();
        assert_eq!(runs.remove(&item("r-1"), &|| false), Ok(true));
        assert_eq!(fs::read_dir(&runs_dir).unwrap().count(), 0);

        let error = runs.remove(&item("r-2"), &|| false).unwrap_err();
        assert!(
            error.starts_with(&format!(
                "could not remove {}: ",
                runs_dir.join("r-2").display()
            )),
            "{error}"
        );
    }
}
