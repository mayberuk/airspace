use std::collections::{BTreeSet, VecDeque};
use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use airspace_model::{JobId, RequestId};
use airspace_proto::Request;
use airspace_store::LedgerRecord;
use airspace_store::ledger::RequestResult;
use jiff::SignedDuration;
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, RenameFlags, Stat, fchmod, fstat, openat,
    renameat_with, statat, unlinkat,
};
use rustix::io::Errno;

use crate::exec::HookAction;
use crate::requests::bad;
use crate::{Engine, EngineError};

const KEPT_FOR: SignedDuration = SignedDuration::from_hours(7 * 24);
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
        let ended = self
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

    /// Removes old run folders a few at a time. A failure is logged and tried again at the next
    /// pass, because no job depends on it.
    pub(crate) fn prune_runs(&mut self) {
        let mut pass = match self.pruning.pass.take() {
            Some(pass) => pass,
            // The request that a recovered setup belongs to is not known.
            None if self.time.ms < self.pruning.next_ms || !self.recovered_setups.is_empty() => {
                return;
            }
            None => {
                self.pruning.next_ms = self.time.ms.saturating_add(PASS_EVERY_MS);
                match self.start_pass() {
                    Ok(Some(pass)) => pass,
                    Ok(None) => return,
                    Err(error) => {
                        eprintln!(
                            "airspace: warning: could not look for old runs in {}: {error}",
                            self.deps.state_dir.join("runs").display()
                        );
                        return;
                    }
                }
            }
        };
        let clock = self.deps.clock.clone();
        let deadline = clock.now_ms().saturating_add(TICK_BUDGET_MS);
        let out_of_time = move || clock.now_ms() >= deadline;
        let in_use = self.repro_sources();
        while pass.removed < MOST_PER_PASS {
            let Some(mut item) = pass.queue.pop_front() else {
                return;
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
                return;
            }
        }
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

    /// The runs that a `repro` in progress repeats, at any distance.
    fn repro_sources(&self) -> BTreeSet<RequestId> {
        let mut sources = BTreeSet::new();
        for request in self.requests.values().filter(|r| r.finished.is_none()) {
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
