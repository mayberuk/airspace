//! `aspc upgrade --when-safe`: moves the install to an imported version once nothing can be lost,
//! and back when that version is not healthy.
//!
//! `switch.json` is written before and after each step. Until `Stop` everything is undone when
//! the switch is given up; from then on it is completed or taken back, also by a later command.

pub mod fence;
pub mod health;
pub mod journal;
pub mod service;

use std::cell::RefCell;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use airspace_engine::{MaintenanceMark, read_mark, write_mark};
use airspace_host::Clock;
use airspace_proto::{
    BlockLevel, ExitCode, MAX_BLOCK_MS, MaintenanceAction, Request, Response, StatusDoc,
};
use airspace_store::{StoreError, clear_stored_environments, lock_state_dir, stored_environments};
use rustix::fs::{CWD, FlockOperation, RenameFlags, flock, renameat_with};

use crate::Failure;
use crate::layout::{Layout, Version, sha256_of};
use crate::local::{quarantined_logs, stored_values};
use fence::{Fence, Fences};
use journal::{Journal, Step};
use service::{Processes, Service};

/// For the fences and the wait for accepted work together.
const WAIT_LIMIT: Duration = Duration::from_secs(15 * 60);
const POLL: Duration = Duration::from_secs(5);
/// The daemon closes a connection that sends nothing after 30 s.
const CLOSE_LIMIT: Duration = Duration::from_secs(45);
const CLOSE_POLL: Duration = Duration::from_millis(250);
const EMPTY_LIMIT: Duration = Duration::from_secs(60);
/// How long the process of a stopped daemon may go on holding the state folder.
const LOCK_LIMIT: Duration = Duration::from_secs(5);
const HEALTH_LIMIT: Duration = Duration::from_secs(60);
const HEALTH_POLL: Duration = Duration::from_millis(500);
/// A sleep is cut into these, so that a signal is noticed soon.
const NAP: Duration = Duration::from_millis(250);
const BLOCK: Duration = Duration::from_millis(MAX_BLOCK_MS);
const RENEW_BLOCK: Duration = Duration::from_secs(10 * 60);

/// Nothing was changed, and the same command can be given again.
const NOT_SAFE: ExitCode = ExitCode::Command(75);
/// The previous version runs again.
const TAKEN_BACK: ExitCode = ExitCode::Command(1);
/// The service is down and needs a person.
const DOWN: ExitCode = ExitCode::Internal;

pub trait Timer: Clock {
    fn sleep(&self, time: Duration);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event<'a> {
    Step { step: Step, done: bool },
    Note(&'a str),
}

/// Everything a switch acts on or looks at.
pub struct World<'a> {
    pub layout: &'a Layout,
    pub state_dir: &'a Path,
    pub socket: &'a Path,
    pub processes: Processes,
    pub service: &'a dyn Service,
    pub fence: &'a dyn Fence,
    pub timer: &'a dyn Timer,
    /// True once a signal asks for the end of the command.
    pub interrupted: &'a dyn Fn() -> bool,
    pub tell: &'a dyn Fn(Event<'_>),
}

#[derive(Clone, Debug, Default)]
pub struct Wanted {
    pub to: Option<String>,
    pub no_ci_fence: bool,
    pub in_a_job: bool,
}

#[derive(Debug)]
pub struct Ended {
    pub result: Result<String, Failure>,
    pub from: Option<String>,
    pub to: Option<String>,
    /// Commands that `aspc run` started outside airspace, with their programs. Set only by a
    /// switch during which that could happen.
    pub outside: Option<Vec<(u32, String)>>,
}

pub fn run(world: &World<'_>, wanted: &Wanted) -> Ended {
    let mut ended = Ended {
        result: Ok(String::new()),
        from: None,
        to: None,
        outside: None,
    };
    let mut listing = false;
    ended.result = upgrade(world, wanted, &mut ended, &mut listing);
    if listing {
        let holder = world.layout.holder_unit();
        let runs = world.processes.direct_runs([&world.layout.unit, &holder]);
        ended.outside = Some(runs);
    }
    ended
}

fn upgrade(
    world: &World<'_>,
    wanted: &Wanted,
    ended: &mut Ended,
    listing: &mut bool,
) -> Result<String, Failure> {
    // Before a leftover journal is looked at, because a job would wait for its own group to empty.
    if wanted.in_a_job {
        return Err(Failure::usage(
            "aspc upgrade cannot run inside an airspace job",
        ));
    }
    let layout = world.layout;
    let _lock = lock(&layout.lib)?;
    let mut taken_back = None;
    if let Some(journal) = journal::read(world.state_dir)? {
        (world.tell)(Event::Note(&format!(
            "ending the unfinished switch from {} to {}",
            journal.from, journal.to
        )));
        let mut left = Switch::resume(world, journal)?;
        let recovered = left.recover();
        *listing |= left.listing;
        taken_back = recovered?.map(|failure| (left.to.name.clone(), failure));
    }

    let to = match &wanted.to {
        Some(name) => layout.imported(name)?,
        None => layout
            .newest_import()?
            .ok_or_else(|| Failure::usage("no version is imported; run aspc import first"))?,
    };
    ended.to = Some(to.name.clone());
    let from = layout
        .installed()?
        .ok_or_else(|| Failure::usage("airspace is not installed; run install.sh instead"))?;
    ended.from = Some(from.name.clone());
    if let Some((name, failure)) = taken_back
        && name == to.name
    {
        return Err(failure);
    }
    let programs = if wanted.no_ci_fence {
        Vec::new()
    } else {
        let programs = fence::programs(&layout.fence_dir);
        if matches!(&programs, Ok(found) if found.is_empty()) {
            return Err(Failure::usage(format!(
                "there is no fence program in {}; give --no-ci-fence if no CI runner uses airspace",
                layout.fence_dir.display()
            )));
        }
        programs?
    };
    if to.name == from.name && health::check(world, &to, &health::Expected::default()).is_ok() {
        if let Some(text) = stored_values(world.state_dir) {
            (world.tell)(Event::Note(&text));
        }
        note_quarantined_logs(world);
        return Ok(format!("{} is already running", to.name));
    }
    to.verify()?;
    if let Ok(hello) = health::hello(world.socket)
        && let Some(folder) = hello.server.state_dir
        && !health::same_folder(Path::new(&folder), world.state_dir)
    {
        return Err(Failure::usage(format!(
            "airspaced keeps its state in {folder}, but this command looks in {}; run aspc import \
             or set AIRSPACE_STATE_DIR",
            world.state_dir.display()
        )));
    }

    let mut switch = Switch::new(world, from, to, programs)?;
    let result = switch.run();
    *listing |= switch.listing;
    if result.is_ok() {
        note_quarantined_logs(world);
    }
    result
}

fn note_quarantined_logs(world: &World<'_>) {
    if let Some(text) = quarantined_logs(world.state_dir) {
        (world.tell)(Event::Note(&text));
    }
}

/// Two upgrades at once would each take the other's journal for a leftover.
pub struct Lock(pub File);

impl Drop for Lock {
    fn drop(&mut self) {
        // Closing alone keeps the lock while a child between fork and exec holds a copy.
        let _ = flock(&self.0, FlockOperation::Unlock);
    }
}

pub fn lock(lib: &Path) -> Result<Lock, Failure> {
    let folder = File::open(lib).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => Failure::usage("no version is imported; run aspc import first"),
        _ => crate::layout::io_failure(lib, &error),
    })?;
    match flock(&folder, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Lock(folder)),
        Err(rustix::io::Errno::WOULDBLOCK) => {
            Err(Failure::new(NOT_SAFE, "another aspc upgrade is running"))
        }
        Err(error) => Err(crate::layout::io_failure(lib, &error.into())),
    }
}

fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

struct Switch<'a> {
    world: &'a World<'a>,
    journal: Journal,
    from: Version,
    to: Version,
    fences: Fences<'a>,
    /// On the timer's clock.
    deadline_ms: u64,
    /// The block the daemon holds for this switch, and when it ends on the timer's clock.
    block: Option<(BlockLevel, u64)>,
    /// The service was down from the start, so there is no daemon to wait for.
    down: bool,
    listing: bool,
    told: RefCell<String>,
}

impl<'a> Switch<'a> {
    fn new(
        world: &'a World<'a>,
        from: Version,
        to: Version,
        programs: Vec<PathBuf>,
    ) -> Result<Self, Failure> {
        let seconds = world
            .timer
            .wall()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let id = format!("up-{seconds:x}-{:x}", std::process::id());
        let boot_id = world
            .processes
            .boot_id()
            .ok_or_else(|| Failure::new(ExitCode::Internal, "the boot id cannot be read"))?;
        let previous = world.layout.previous().ok().flatten();
        let mut switch = Self {
            fences: Fences::new(world.fence, &id, programs, false),
            journal: Journal {
                id,
                from: from.name.clone(),
                to: to.name.clone(),
                previous: previous.map(|version| version.name),
                boot_id,
                old_pid: None,
                step: Step::Fence,
                done: false,
                back: false,
                safe: false,
                fenced: false,
                blocked: false,
                socket: world.socket.to_path_buf(),
                moved: None,
                own_jobs: None,
                holder_jobs: None,
                before: None,
            },
            world,
            from,
            to,
            deadline_ms: world.timer.now_ms() + millis(WAIT_LIMIT),
            block: None,
            down: false,
            listing: false,
            told: RefCell::default(),
        };
        switch.journal.old_pid = switch.pid()?;
        switch.find_groups()?;
        Ok(switch)
    }

    fn resume(world: &'a World<'a>, journal: Journal) -> Result<Self, Failure> {
        let programs = if journal.fenced {
            fence::programs(&world.layout.fence_dir).unwrap_or_else(|failure| {
                (world.tell)(Event::Note(&format!(
                    "the fences are left to end by themselves: {}",
                    failure.message
                )));
                Vec::new()
            })
        } else {
            Vec::new()
        };
        let from = world.layout.version(&journal.from)?;
        let to = world.layout.version(&journal.to)?;
        Ok(Self {
            fences: Fences::new(world.fence, &journal.id, programs, journal.fenced),
            listing: journal.moved.is_some()
                || (journal.step >= Step::Stop && !from.manifest.restart_safe),
            world,
            journal,
            from,
            to,
            deadline_ms: world.timer.now_ms() + millis(WAIT_LIMIT),
            block: None,
            down: false,
            told: RefCell::default(),
        })
    }

    fn unit(&self) -> &str {
        &self.world.layout.unit
    }

    fn note(&self, text: &str) {
        (self.world.tell)(Event::Note(text));
    }

    fn pid(&self) -> Result<Option<u32>, Failure> {
        self.world
            .service
            .main_pid(self.unit())
            .map_err(|why| Failure::new(ExitCode::Internal, why))
    }

    /// Writes the journal, then says so. The journal is what a later command goes by, so a switch
    /// that cannot write it does not begin.
    fn record(&mut self, step: Step, done: bool) -> Result<(), Failure> {
        self.write_step(step, done)?;
        (self.world.tell)(Event::Step { step, done });
        Ok(())
    }

    fn write_step(&mut self, step: Step, done: bool) -> Result<(), Failure> {
        self.journal.step = step;
        self.journal.done = done;
        journal::write(self.world.state_dir, &self.journal)
    }

    /// As [`Switch::record`] once the service is touched, when stopping half-way would be worse
    /// than an older journal.
    fn record_or_note(&mut self, step: Step, done: bool) {
        if let Err(failure) = self.record(step, done) {
            self.note(&failure.message);
        }
    }

    fn record_forward(&mut self, step: Step, done: bool) {
        if (step, done) >= (self.journal.step, self.journal.done)
            && let Err(failure) = self.write_step(step, done)
        {
            self.note(&failure.message);
        }
        (self.world.tell)(Event::Step { step, done });
    }

    fn run(&mut self) -> Result<String, Failure> {
        match self.prepare() {
            Ok(()) => self.switch(),
            Err(failure) => {
                self.undo();
                Err(failure)
            }
        }
    }

    /// Everything up to the moment the service is touched.
    fn prepare(&mut self) -> Result<(), Failure> {
        self.journal.fenced = true;
        self.record(Step::Fence, false)?;
        self.wait_until("the CI runners are idle", Self::fences_wait)?;
        self.record(Step::Fence, true)?;

        self.journal.blocked = true;
        self.record(Step::Block, false)?;
        if self.journal.old_pid.is_none() {
            self.prepare_without_daemon()?;
        } else {
            self.wait_until("airspaced answers", |switch| {
                health::status(switch.world.socket).err()
            })?;
            let hello = health::hello(self.world.socket).map_err(not_safe)?;
            if !hello.server.maintenance {
                self.close_socket()?;
            } else if self.is_safe(hello.server.commit.as_deref())? {
                self.journal.safe = true;
                self.hold_block(BlockLevel::Stop)?;
            } else {
                self.drain()?;
            }
        }
        if !self.down {
            let doc = health::status(&self.socket_now()).map_err(not_safe)?;
            self.journal.before = Some(health::before(&doc));
        }
        self.record(self.journal.step, true)?;

        self.record(Step::Save, false)?;
        self.world.layout.save_active(&self.from)?;
        self.write_block().map_err(not_safe)?;
        self.record(Step::Save, true)?;
        self.check_signal()
    }

    /// Queued work waits in the service manager and jobs in the holder, so two versions that agree
    /// on both formats can be exchanged while the service is down. Otherwise accepted work could
    /// never finish. A captured version keeps nothing over a stop, so there is nothing to lose.
    fn prepare_without_daemon(&mut self) -> Result<(), Failure> {
        self.down = true;
        self.journal.safe = self.compatible();
        if self.journal.safe {
            return Ok(());
        }
        if !self.from.is_legacy() {
            return Err(Failure::new(
                NOT_SAFE,
                format!(
                    "{} is not running, so work it accepted cannot finish; start it with: {}",
                    self.unit(),
                    self.start_command()
                ),
            ));
        }
        self.wait_until("the job group is empty", |switch| switch.leftovers())
    }

    fn compatible(&self) -> bool {
        let (from, to) = (&self.from.manifest, &self.to.manifest);
        from.restart_safe
            && to.restart_safe
            && from.state_epoch == to.state_epoch
            && from.shim_proto == to.shim_proto
            && from.inputs_format == to.inputs_format
    }

    /// Whether running and queued work can stay through the switch.
    fn is_safe(&self, running_commit: Option<&str>) -> Result<bool, Failure> {
        if !self.compatible() || running_commit != Some(self.from.manifest.commit.as_str()) {
            return Ok(false);
        }
        let doc = health::status(self.world.socket).map_err(not_safe)?;
        let holder = self.world.layout.holder_unit();
        let state = self.world.service.show(&holder, "ActiveState");
        let state = state.map_err(not_safe)?;
        let fault = health::store_fault(&doc)
            .map(|why| format!("queued work would not survive ({why})"))
            .or_else(|| (state != "active").then(|| format!("{holder} is {state}")));
        if let Some(fault) = &fault {
            self.note(&format!("{fault}, so accepted work finishes first"));
        }
        Ok(fault.is_none())
    }

    /// Lets accepted work finish while nothing new comes in, and ends with nothing able to start.
    fn drain(&mut self) -> Result<(), Failure> {
        loop {
            self.hold_block(BlockLevel::Drain)?;
            self.wait_until("accepted work has finished", Self::busy)?;
            self.hold_block(BlockLevel::Stop)?;
            if self.busy().is_none() {
                self.wait_until("the job group is empty", |switch| switch.leftovers())?;
                self.fences.ask_again();
                return self.wait_until("the CI runners are idle", Self::fences_wait);
            }
            self.pause()?;
        }
    }

    /// For a daemon that cannot be blocked: hides its socket while it is idle, so that no request
    /// can arrive between the last look and the stop.
    fn close_socket(&mut self) -> Result<(), Failure> {
        loop {
            self.wait_until("accepted work has finished", |switch| {
                switch.busy().or_else(|| switch.leftovers())
            })?;
            self.fences.ask_again();
            self.wait_until("the CI runners are idle", Self::fences_wait)?;
            let name = format!(".{}", self.journal.id);
            let hidden = self.world.socket.with_file_name(name);
            self.journal.moved = Some(hidden.clone());
            self.listing = true;
            self.record(Step::CloseSocket, false)?;
            rename_new(self.world.socket, &hidden)
                .map_err(|error| crate::layout::io_failure(self.world.socket, &error))?;
            self.record(Step::CloseSocket, true)?;
            if self.closed_and_idle()? {
                return Ok(());
            }
            self.show_socket()?;
            self.record(Step::CloseSocket, true)?;
            self.pause()?;
        }
    }

    /// True once every client is gone from the hidden socket and a last look finds no work.
    fn closed_and_idle(&mut self) -> Result<bool, Failure> {
        if self.busy().is_some() {
            return Ok(false);
        }
        let now = self.world.timer.now_ms();
        let until = self.deadline_ms.min(now + millis(CLOSE_LIMIT));
        while self.world.processes.connections(self.world.socket) != Some(0) {
            self.check_signal()?;
            if self.world.timer.now_ms() >= until {
                return Ok(false);
            }
            self.world.timer.sleep(CLOSE_POLL);
        }
        Ok(self.busy().is_none() && self.leftovers().is_none() && self.fences_wait().is_none())
    }

    fn socket_now(&self) -> PathBuf {
        let moved = self.journal.moved.as_ref().filter(|path| path.exists());
        moved.map_or_else(|| self.world.socket.to_path_buf(), Clone::clone)
    }

    /// Puts a hidden socket back if a daemon still listens on it, and removes its file if not.
    fn show_socket(&mut self) -> Result<(), Failure> {
        let Some(hidden) = self.journal.moved.clone() else {
            return Ok(());
        };
        if std::os::unix::net::UnixStream::connect(&hidden).is_ok() {
            rename_new(&hidden, &self.journal.socket)
        } else {
            fs::remove_file(&hidden)
        }
        .or_else(|error| match error.kind() {
            io::ErrorKind::NotFound => Ok(()),
            _ => Err(error),
        })
        .map_err(|error| crate::layout::io_failure(&hidden, &error))?;
        self.journal.moved = None;
        Ok(())
    }

    /// What the daemon still has to do, or `None` when it is idle.
    fn busy(&mut self) -> Option<String> {
        let pid = match self.world.service.main_pid(self.unit()) {
            Ok(Some(pid)) => pid,
            Ok(None) => return Some(format!("{} is not running", self.unit())),
            Err(why) => return Some(why),
        };
        let doc = match health::status(&self.socket_now()) {
            Ok(doc) => doc,
            Err(why) => return Some(why),
        };
        if let Some(why) = waiting_for(&doc) {
            return Some(why);
        }
        // No list shows a teardown hook, and without job groups its process is the only trace.
        self.world.processes.child(pid).map(|(child, program)| {
            format!("airspaced still runs a command of its own: {child} {program}")
        })
    }

    fn fences_wait(&mut self) -> Option<String> {
        self.fences.ready(self.world.timer.wall())
    }

    /// Renews what would end during a wait. A block that cannot be renewed is a reason to wait.
    fn tend(&mut self) -> Option<String> {
        let waiting = self.fences_wait();
        if let Some((level, until)) = self.block
            && until.saturating_sub(self.world.timer.now_ms()) <= millis(RENEW_BLOCK)
            && let Err(why) = self.set_block(level)
        {
            return Some(why);
        }
        waiting
    }

    /// Looks every few seconds until nothing is left to wait for.
    fn wait_until(
        &mut self,
        what: &str,
        mut left: impl FnMut(&mut Self) -> Option<String>,
    ) -> Result<(), Failure> {
        loop {
            self.check_signal()?;
            let why = self.tend();
            let Some(why) = why.or_else(|| left(self)) else {
                return Ok(());
            };
            if self.world.timer.now_ms() >= self.deadline_ms {
                return Err(Failure::new(
                    NOT_SAFE,
                    format!("not safe within 15 minutes, nothing was changed: {why}"),
                ));
            }
            let text = format!("waiting until {what}: {why}");
            if self.told.replace(text.clone()) != text {
                self.note(&text);
            }
            self.pause()?;
        }
    }

    fn pause(&self) -> Result<(), Failure> {
        let until = self.world.timer.now_ms() + millis(POLL);
        while self.world.timer.now_ms() < until {
            self.check_signal()?;
            self.world.timer.sleep(NAP);
        }
        Ok(())
    }

    fn check_signal(&self) -> Result<(), Failure> {
        if (self.world.interrupted)() {
            return Err(Failure::new(ExitCode::Cancelled, "interrupted"));
        }
        Ok(())
    }

    fn find_groups(&mut self) -> Result<(), Failure> {
        let group = |unit: &str| {
            self.world
                .service
                .show(unit, "ControlGroup")
                .map(|group| Some(group).filter(|group| !group.is_empty()))
                .map_err(|why| Failure::new(ExitCode::Internal, why))
        };
        let holder_unit = self.world.layout.holder_unit();
        let own = group(self.unit())?;
        // systemd names no group for a unit that never ran; the holder is always beside the service.
        let holder = group(&holder_unit)?.or_else(|| {
            let (parent, _) = own.as_deref()?.rsplit_once('/')?;
            Some(format!("{parent}/{holder_unit}"))
        });
        self.journal.own_jobs = own.map(|group| format!("{group}/jobs"));
        self.journal.holder_jobs = holder.map(|group| format!("{group}/jobs"));
        Ok(())
    }

    fn groups(&self, from: &Version) -> Vec<String> {
        let own = self.journal.own_jobs.clone().filter(|_| !from.has_holder());
        own.into_iter()
            .chain(self.journal.holder_jobs.clone())
            .collect()
    }

    /// Names the processes left in the job groups. A finished job can leave some behind.
    fn left_in(&self, groups: &[String]) -> Option<String> {
        let mut names = Vec::new();
        for group in groups {
            match self.world.service.populated(group) {
                Ok(false) => continue,
                Ok(true) => {}
                Err(why) => return Some(why),
            }
            let left = self.world.service.processes(group);
            if left.is_empty() {
                names.push(format!("one in {group}"));
            }
            names.extend(left.iter().map(|(pid, name)| format!("{pid} ({name})")));
        }
        (!names.is_empty())
            .then(|| format!("processes left in the job group: {}", names.join(", ")))
    }

    fn leftovers(&self) -> Option<String> {
        self.left_in(&self.groups(&self.from))
    }

    /// Waits after a stop, whatever signal arrives.
    fn wait_empty(&self, groups: &[String]) -> Option<String> {
        let until = self.world.timer.now_ms() + millis(EMPTY_LIMIT);
        loop {
            let left = self.left_in(groups)?;
            if self.world.timer.now_ms() >= until {
                return Some(left);
            }
            self.world.timer.sleep(HEALTH_POLL);
        }
    }

    fn hold_block(&mut self, level: BlockLevel) -> Result<(), Failure> {
        self.wait_until("airspaced takes no new work", |switch| {
            switch.set_block(level).err()
        })
    }

    fn set_block(&mut self, level: BlockLevel) -> Result<(), String> {
        let request = Request::Maintenance {
            action: MaintenanceAction::Block,
            level: Some(level),
            owner: self.journal.id.clone(),
            reason: Some(self.reason()),
            for_ms: Some(MAX_BLOCK_MS),
        };
        let now = self.world.timer.now_ms();
        match health::ask(self.world.socket, &request)? {
            Response::Applied { .. } => {
                self.block = Some((level, now + millis(BLOCK)));
                Ok(())
            }
            _ => Err("airspaced did not confirm the block".into()),
        }
    }

    fn reason(&self) -> String {
        format!("aspc upgrade to {}", self.journal.to)
    }

    /// Writes the block itself, for clients to wait on while no daemon runs and for the next
    /// daemon to start with.
    fn write_block(&self) -> Result<(), String> {
        let wall: SystemTime = self.world.timer.wall() + BLOCK;
        // Not the journal's: a switch ended after a restart of the machine would write a block
        // that everyone ignores.
        let boot_id = self.world.processes.boot_id();
        let mark = MaintenanceMark {
            owner: self.journal.id.clone(),
            reason: self.reason(),
            boot_id: boot_id.ok_or("the boot id cannot be read")?,
            until: jiff::Timestamp::try_from(wall).map_err(|error| error.to_string())?,
            level: BlockLevel::Stop,
        };
        write_mark(self.world.state_dir, Some(&mark)).map_err(|error| error.to_string())
    }

    /// Lets `version` accept work again. One from before the block has no request for it, and for
    /// the clients the file is the block.
    fn open(&mut self, version: &Version) {
        self.block = None;
        let request = Request::Maintenance {
            action: MaintenanceAction::Open,
            level: None,
            owner: self.journal.id.clone(),
            reason: None,
            for_ms: None,
        };
        if !version.is_legacy()
            && matches!(
                health::ask(self.world.socket, &request),
                Ok(Response::Applied { .. })
            )
        {
            return;
        }
        let ours = match read_mark(self.world.state_dir) {
            Ok(mark) => mark.is_some_and(|mark| mark.owner == self.journal.id),
            Err(_) => true,
        };
        if ours && let Err(error) = write_mark(self.world.state_dir, None) {
            self.note(&format!(
                "the block could not be removed and ends by itself within 20 minutes: {error}"
            ));
        }
    }

    fn release(&mut self) {
        for why in self.fences.release() {
            self.note(&format!(
                "a fence was not released and ends by itself: {why}"
            ));
        }
    }

    /// Opens, releases and forgets the switch.
    fn close(&mut self, version: &Version) {
        self.open(version);
        self.release();
        if let Err(failure) = journal::clear(self.world.state_dir) {
            self.note(&failure.message);
        }
    }

    /// Gives up a switch that has not touched the service.
    fn undo(&mut self) {
        let shown = self.show_socket();
        if self.journal.blocked {
            let from = self.from.clone();
            self.open(&from);
        }
        self.release();
        // The journal names the hidden socket, so it stays as long as the socket does.
        if let Err(failure) = shown.and_then(|()| journal::clear(self.world.state_dir)) {
            self.note(&failure.message);
        }
    }

    /// From here on a signal is only noted, and every way out leaves one version running.
    fn switch(&mut self) -> Result<String, Failure> {
        self.listing |= !self.from.manifest.restart_safe;
        let values = self.may_store_values();
        self.record_or_note(Step::Stop, false);
        if !self.journal.safe {
            let stopped = self.world.service.stop(self.unit());
            match (stopped, self.pid()) {
                (Ok(()), Ok(None)) => {}
                (Err(why), _) => return Err(self.stay(&why)),
                _ => return Err(self.stay(&format!("{} did not stop", self.unit()))),
            }
            if let Err(failure) = self.show_socket() {
                self.note(&failure.message);
            }
            if let Some(left) = self.wait_empty(&self.groups(&self.from)) {
                return Err(self.stay(&left));
            }
        }
        self.record_or_note(Step::Stop, true);
        self.replace(values)
    }

    /// Only reads, so that a daemon with nothing to clear is restarted without a pause.
    fn may_store_values(&self) -> bool {
        !matches!(stored_environments(self.world.state_dir), Ok((0, _)))
    }

    /// Removes the environment values that older versions saved, and only says so when it cannot:
    /// a service that stays down is worse than values that stay.
    fn clear_values(&self) {
        match self.try_clear_values() {
            Ok((0, _)) => {}
            Ok((records, files)) => self.note(&format!(
                "removed environment values that an older version saved in plain text: \
                 {records} records in {files} files"
            )),
            Err(why) => self.note(&format!(
                "could not remove every environment value that an older version saved in plain \
                 text: {why}; see aspc doctor"
            )),
        }
    }

    /// Clearing replaces the ledger files, and a daemon that has one open would go on writing to
    /// the old one.
    fn try_clear_values(&self) -> Result<(u64, u64), String> {
        let service = self.world.service;
        if service.main_pid(self.unit())?.is_some() {
            service.stop(self.unit())?;
            if service.main_pid(self.unit())?.is_some() {
                return Err(format!("{} did not stop", self.unit()));
            }
        }
        let until = self.world.timer.now_ms() + millis(LOCK_LIMIT);
        let _lock = loop {
            match lock_state_dir(self.world.state_dir) {
                Err(StoreError::EngineBusy) if self.world.timer.now_ms() < until => {
                    self.world.timer.sleep(NAP);
                }
                result => break result.map_err(|error| error.to_string())?,
            }
        };
        clear_stored_environments(self.world.state_dir).map_err(|error| error.to_string())
    }

    /// Starts the old version again after a stop that did not lead to a switch.
    fn stay(&mut self, why: &str) -> Failure {
        if let Err(error) = self.world.service.start(self.unit()) {
            self.note(&error);
        }
        if let Err(failure) = self.show_socket() {
            self.note(&failure.message);
        }
        let from = self.from.clone();
        match self.wait_healthy(true, None) {
            Ok(()) => {
                self.close(&from);
                Failure::new(
                    NOT_SAFE,
                    format!("not safe, {} is running again: {why}", from.name),
                )
            }
            Err(fault) => {
                let left = self.leftovers().filter(|left| left != why);
                let left = left.map_or_else(String::new, |left| format!("; {left}"));
                self.give_up(&format!(
                    "{why}{left}; {} did not start: {fault}",
                    from.name
                ))
            }
        }
    }

    fn start_command(&self) -> String {
        format!("systemctl --user start {}", self.unit())
    }

    /// Leaves a service that is down to a person. The block runs out by itself, and the journal
    /// stays, so that the next upgrade goes on from here.
    fn give_up(&mut self, why: &str) -> Failure {
        self.release();
        Failure::new(
            DOWN,
            format!(
                "{why}\n{unit} needs a person\n  previous version: {}\n  new version: {}\n  \
                 unit: {}\n  start it with: {}\n  journal: {}",
                self.from.dir.display(),
                self.to.dir.display(),
                self.world.layout.units.join(self.unit()).display(),
                self.start_command(),
                journal::path(self.world.state_dir).display(),
                unit = self.unit(),
            ),
        )
    }

    /// Moves the files and links and starts the new version from them, after clearing `values`
    /// that an older version stored.
    fn replace(&mut self, values: bool) -> Result<String, Failure> {
        self.record_forward(Step::Replace, false);
        let to = self.to.clone();
        let layout = self.world.layout;
        let previous = if to.name == self.from.name {
            self.journal.previous.as_deref()
        } else {
            Some(self.from.name.as_str())
        };
        let replaced = layout
            .install_units(&to)
            .map_err(|failure| ("installing the units of", failure.message))
            .and_then(|()| {
                layout
                    .activate(&to.name, previous)
                    .map_err(|failure| ("moving the links to", failure.message))
            })
            .and_then(|()| {
                let reloaded = self.world.service.reload();
                reloaded.map_err(|why| ("reloading systemd for", why))
            });
        if let Err((step, why)) = replaced {
            return Err(self.go_back(&format!("{step} {} failed", to.name), &why));
        }
        self.record_forward(Step::Replace, true);
        self.record_forward(Step::Start, false);
        if values {
            self.clear_values();
        }
        self.start(&to);
        self.record_forward(Step::Start, true);
        self.judge()
    }

    /// Whether it worked is for the health check to say.
    fn start(&self, version: &Version) {
        let service = self.world.service;
        let holder = self.world.layout.holder_unit();
        let holder_up = service.show(&holder, "ActiveState").as_deref() == Ok("active");
        if version.has_holder()
            && !holder_up
            && let Err(why) = service.start(&holder)
        {
            self.note(&why);
        }
        let started = if matches!(service.main_pid(self.unit()), Ok(None)) {
            service.start(self.unit())
        } else {
            service.restart(self.unit())
        };
        if let Err(why) = started {
            self.note(&why);
        }
    }

    /// Waits for the new version, or for the previous one on the way `back`.
    fn wait_healthy(&self, back: bool, replaced: Option<u32>) -> Result<(), String> {
        let version = if back { &self.from } else { &self.to };
        let expected = health::Expected {
            before: self.journal.before.as_ref(),
            replaced,
            back,
        };
        let until = self.world.timer.now_ms() + millis(HEALTH_LIMIT);
        loop {
            let why = match health::check(self.world, version, &expected) {
                Ok(tolerated) => {
                    for what in tolerated {
                        self.note(&format!("{} is running, but {what}", version.name));
                    }
                    return Ok(());
                }
                Err(why) => why,
            };
            let state = self.world.service.show(self.unit(), "ActiveState");
            let over = matches!(state.as_deref(), Ok("failed" | "inactive"));
            if over || self.world.timer.now_ms() >= until {
                return Err(why);
            }
            self.world.timer.sleep(HEALTH_POLL);
        }
    }

    /// Opens the new version if it is healthy, and goes back if it is not.
    fn judge(&mut self) -> Result<String, Failure> {
        self.record_forward(Step::Health, false);
        let to = self.to.clone();
        if let Err(why) = self.wait_healthy(false, self.old_pid()) {
            let failed = format!("{} failed its health check", to.name);
            return Err(self.go_back(&failed, &why));
        }
        self.record_forward(Step::Health, true);
        for why in self.fences.not_idle(self.world.timer.wall()) {
            self.note(&format!("{} is serving, although {why}", to.name));
        }
        self.record_forward(Step::Open, false);
        self.close(&to);
        Ok(format!("switched from {} to {}", self.from.name, to.name))
    }

    /// The old process, unless a restart of the machine may have given its number away.
    fn old_pid(&self) -> Option<u32> {
        self.journal.old_pid.filter(|_| self.same_boot())
    }

    fn same_boot(&self) -> bool {
        self.world.processes.boot_id().as_ref() == Some(&self.journal.boot_id)
    }

    fn restore(&self) -> Result<(), String> {
        let layout = self.world.layout;
        layout
            .restore_unit(&self.from)
            .and_then(|()| layout.activate(&self.from.name, self.journal.previous.as_deref()))
            .map_err(|failure| failure.message)
            .and_then(|()| self.world.service.reload())
    }

    /// Puts the previous version back after the new one failed.
    fn go_back(&mut self, failed: &str, why: &str) -> Failure {
        self.note(&format!("going back to {}: {why}", self.from.name));
        self.journal.back = true;
        self.record_or_note(Step::Stop, false);
        if let Err(error) = self.write_block() {
            self.note(&error);
        }
        let failed = format!("{failed}: {why}");
        let failed_pid = self.pid().ok().flatten();
        if let Err(error) = self.world.service.stop(self.unit()) {
            self.note(&error);
        }
        if !self.journal.safe {
            let groups = self.groups(&self.to);
            if let Some(left) = self.wait_empty(&groups) {
                return self.give_up(&format!("{failed}; {left}"));
            }
        }
        self.record_or_note(Step::Replace, false);
        if let Err(error) = self.restore() {
            return self.give_up(&format!("{failed}; {error}"));
        }
        self.record_or_note(Step::Start, false);
        let from = self.from.clone();
        self.start(&from);
        self.judge_back(&failed, failed_pid)
    }

    fn judge_back(&mut self, failed: &str, failed_pid: Option<u32>) -> Failure {
        self.record_or_note(Step::Health, false);
        let from = self.from.clone();
        if let Err(why) = self.wait_healthy(true, failed_pid) {
            return self.give_up(&format!("{failed}; {} failed too: {why}", from.name));
        }
        self.record_or_note(Step::Open, false);
        self.close(&from);
        Failure::new(TAKEN_BACK, format!("{failed}; {} is running", from.name))
    }

    /// Whether process `pid` was started from `version`.
    fn runs(&self, version: &Version, pid: u32) -> bool {
        let processes = &self.world.processes;
        let dir = version.dir.canonicalize();
        if let (Some(exe), Ok(dir)) = (processes.exe(pid), dir)
            && exe.starts_with(dir)
        {
            return true;
        }
        // A plain install runs from the binary folder, where its file may be replaced since.
        version.is_legacy()
            && processes.open_exe(pid).is_ok_and(|file| {
                let sum = sha256_of(file, Path::new("airspaced")).ok();
                sum.is_some() && sum.as_deref() == version.daemon_sum()
            })
    }

    /// Whether a job that is missing now was lost in the switch. The new version takes no work
    /// while the switch's block lasts; later, or after a reboot, jobs end for other reasons.
    fn block_lasts(&self) -> bool {
        let world = self.world;
        let now = jiff::Timestamp::try_from(world.timer.wall());
        // The mark alone does not tell: a command after a restart writes it with the new boot id.
        self.same_boot()
            && read_mark(world.state_dir)
                .ok()
                .flatten()
                .is_some_and(|mark| {
                    mark.owner == self.journal.id
                        && mark.boot_id == self.journal.boot_id
                        && now.is_ok_and(|now| mark.until > now)
                })
    }

    fn replacement_may_have_run(&self) -> bool {
        let step = self.journal.step;
        let rebooted = self
            .world
            .processes
            .boot_id()
            .is_some_and(|boot_id| boot_id != self.journal.boot_id);
        // A reboot can launch the installed target before the completion record was written.
        let launchable =
            step > Step::Replace || (step == Step::Replace && (self.journal.done || rebooted));
        // An interrupted recovery can have put the old files back under a later journal step.
        launchable && self.world.layout.has_daemon_files(&self.to)
    }

    /// Ends what an earlier command left, going by what runs now. Returns why the new version was
    /// taken back, if it was.
    fn recover(&mut self) -> Result<Option<Failure>, Failure> {
        let pid = self.pid()?;
        if self.journal.step < Step::Stop {
            self.undo();
            return Ok(None);
        }
        if !self.block_lasts()
            && let Some(before) = &mut self.journal.before
        {
            before.running.clear();
            before.queued.clear();
        }
        if let Err(failure) = self.show_socket() {
            self.note(&failure.message);
        }
        let result = match pid {
            _ if self.journal.back => Err(self.recover_back(pid)?),
            Some(pid) if self.old_pid() != Some(pid) && self.runs(&self.to, pid) => self.judge(),
            Some(_) => {
                if self.journal.step >= Step::Replace {
                    self.record(Step::Replace, false)?;
                    self.restore()
                        .map_err(|why| Failure::new(ExitCode::Internal, why))?;
                }
                self.undo();
                return Ok(None);
            }
            None => {
                if !self.journal.safe
                    && !self.replacement_may_have_run()
                    && let Some(left) = self.wait_empty(&self.groups(&self.from))
                {
                    return Err(self.give_up(&left));
                }
                // The renewed block would make a discarded job snapshot look current again.
                if let Err(failure) = journal::write(self.world.state_dir, &self.journal) {
                    self.note(&failure.message);
                }
                if let Err(why) = self.write_block() {
                    self.note(&why);
                }
                self.replace(self.may_store_values())
            }
        };
        match result {
            Ok(_) => Ok(None),
            Err(failure) if failure.code == TAKEN_BACK => Ok(Some(failure)),
            Err(failure) => Err(failure),
        }
    }

    fn recover_back(&mut self, pid: Option<u32>) -> Result<Failure, Failure> {
        let failed = format!("the switch to {} failed", self.to.name);
        let why = "the switch back was interrupted";
        let Some(pid) = pid else {
            return Ok(self.go_back(&failed, why));
        };
        if self.runs(&self.from, pid) && !self.runs(&self.to, pid) {
            return Ok(self.judge_back(&failed, None));
        }
        // Its block may have run out since, and work it took must not be stranded by a stop.
        let groups = self.groups(&self.to);
        if !self.journal.safe
            && let Some(left) = self.left_in(&groups)
        {
            self.release();
            return Err(Failure::new(
                NOT_SAFE,
                format!("cannot go back to {} yet: {left}", self.from.name),
            ));
        }
        Ok(self.go_back(&failed, why))
    }
}

fn not_safe(why: String) -> Failure {
    Failure::new(NOT_SAFE, why)
}

/// Renames a socket file and never over another one, which a second daemon may have bound.
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(io::Error::from)
}

/// The work a daemon still has, with enough names for a person to find it.
fn waiting_for(doc: &StatusDoc) -> Option<String> {
    const NAMED: usize = 3;
    let (running, queued, gates) = (doc.running.len(), doc.queued.len(), doc.gates.len());
    let all = running + queued + gates;
    if all == 0 {
        return None;
    }
    let jobs = doc.running.iter().take(NAMED).map(|row| match &row.label {
        Some(label) => format!("{} ({label})", row.job),
        None => row.job.clone(),
    });
    let waiting = doc.queued.iter().take(NAMED);
    let open = doc.gates.iter().take(NAMED);
    let names: Vec<String> = jobs
        .chain(waiting.map(|row| format!("queued {}", row.job)))
        .chain(open.map(|row| format!("gate {}", row.id)))
        .collect();
    let more = match all - names.len() {
        0 => String::new(),
        left => format!(" and {left} more"),
    };
    Some(format!(
        "{running} jobs running, {queued} queued, {gates} gates open: {}{more}",
        names.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::waiting_for;

    fn doc(running: &[Value], queued: &[&str], gates: &[&str]) -> airspace_proto::StatusDoc {
        let queued: Vec<Value> = queued
            .iter()
            .map(|job| {
                json!({"position": 1, "id": "r", "job": job, "kind": "run", "repo": null,
                    "gate": null, "step": null, "shard": null, "since": "", "reason": "threads",
                    "detail": "", "need": {"kind": "threads", "name": null, "need": 1, "free": 0,
                    "total": 1, "holder": null, "eta_ms": null}})
            })
            .collect();
        let gates: Vec<Value> = gates
            .iter()
            .map(|id| {
                json!({"id": id, "repo": "/r", "gate": "default", "label": null, "client": null,
                    "state": "running", "submitted_at": "", "started_at": null, "threads": 1,
                    "limit": null, "mem_current": 0, "steps": []})
            })
            .collect();
        serde_json::from_value(
            json!({"type": "status", "server_version": "0.1.0", "proto": 1,
            "mode": "day", "enforcement": {"state": "cgroup", "reason": ""},
            "memory_model": "shadow", "pressure": "open",
            "host": {"name": "h", "threads": 4, "busy_threads": 0.0, "mem_total": 1,
                "mem_available": 1, "mem_used": 0, "psi_mem_some_avg10": null,
                "psi_mem_full_avg10": null},
            "running": running, "queued": queued, "conflicts": [], "sampled_at": "",
            "free_threads": 4, "kept_threads": 0, "margin_bytes": 0,
            "profile": {"name": "day", "source": "default", "until": null},
            "holds": {"starts": null, "threads": []}, "gates": gates, "serial": []}),
        )
        .unwrap()
    }

    fn running(job: &str, label: Option<&str>) -> Value {
        json!({"id": "r", "job": job, "kind": "run", "repo": null, "gate": null, "step": null,
            "shard": null, "of": null, "threads": 1, "started_at": "", "mem_current": 0,
            "label": label, "argv": ["sh", "-c", "TOKEN=s3cret"]})
    }

    #[test]
    fn what_holds_a_switch_back_is_named_up_to_three_of_each_kind() {
        let jobs = [
            running("j-1", Some("unit tests")),
            running("j-2", None),
            running("j-3", None),
            running("j-4", Some("lint")),
        ];
        for (name, doc, expected) in [
            ("idle", doc(&[], &[], &[]), None),
            (
                "one gate",
                doc(&[], &[], &["g-1"]),
                Some("0 jobs running, 0 queued, 1 gates open: gate g-1"),
            ),
            (
                "too many to name",
                doc(&jobs, &["q-1", "q-2", "q-3", "q-4", "q-5"], &["g-1"]),
                Some(
                    "4 jobs running, 5 queued, 1 gates open: j-1 (unit tests), j-2, j-3, \
                     queued q-1, queued q-2, queued q-3, gate g-1 and 3 more",
                ),
            ),
        ] {
            assert_eq!(waiting_for(&doc).as_deref(), expected, "{name}");
        }
    }
}
