//! The programs that keep CI runners from taking new jobs during a switch.

use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::process::{Pid, Signal, kill_process_group};

use crate::Failure;
use crate::layout::io_failure;

/// How far ahead a fence ends by itself, for the case that nobody lives to release it.
const LEAD: Duration = Duration::from_secs(20 * 60);
/// A switch that starts with this much left has time to fail and be taken back inside the fence.
const RENEW: Duration = Duration::from_secs(10 * 60);
const BUSY: i32 = 75;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Fence,
    Status,
    Release,
}

impl Action {
    const fn name(self) -> &'static str {
        match self {
            Self::Fence => "fence",
            Self::Status => "status",
            Self::Release => "release",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Answer {
    Exit(i32),
    /// It could not be run, was killed or took too long.
    Failed(String),
}

pub trait Fence {
    /// `until` is in seconds since 1970.
    fn call(&self, program: &Path, action: Action, id: &str, until: u64) -> Answer;
}

/// Runs the program itself, for at most `limit`.
pub struct Programs {
    pub limit: Duration,
}

impl Fence for Programs {
    fn call(&self, program: &Path, action: Action, id: &str, until: u64) -> Answer {
        let failed = |error: std::io::Error| Answer::Failed(error.to_string());
        // Its own group, so that Ctrl-C does not reach it and a timeout ends all it started.
        let spawned = Command::new(program)
            .arg(action.name())
            .env("AIRSPACE_UPGRADE_ID", id)
            .env("AIRSPACE_UPGRADE_UNTIL", until.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .process_group(0)
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => return failed(error),
        };
        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return status
                        .code()
                        .map_or_else(|| Answer::Failed(status.to_string()), Answer::Exit);
                }
                Ok(None) if started.elapsed() < self.limit => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(None) => {
                    let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
                    let _ = child.wait();
                    return Answer::Failed(format!("no answer within {:?}", self.limit));
                }
                Err(error) => return failed(error),
            }
        }
    }
}

/// The fence programs of a folder. One that is not safe to run refuses the whole folder, since
/// leaving it out would leave its runners free to take jobs.
pub fn programs(folder: &Path) -> Result<Vec<PathBuf>, Failure> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_failure(folder, &error)),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| io_failure(folder, &error))?;
        if !entry.file_name().as_encoded_bytes().starts_with(b".") {
            found.push(entry.path());
        }
    }
    found.sort();
    if !found.is_empty() {
        check(folder, true)?;
    }
    for program in &found {
        check(program, false)?;
    }
    Ok(found)
}

fn check(path: &Path, folder: bool) -> Result<(), Failure> {
    let metadata = path
        .symlink_metadata()
        .map_err(|error| io_failure(path, &error))?;
    let refused = if !folder && !metadata.is_file() {
        "is not a regular file"
    } else if metadata.uid() != airspace_host::user_id() {
        "does not belong to this user"
    } else if metadata.mode() & 0o022 != 0 {
        "can be written by group or others"
    } else if metadata.mode() & 0o100 == 0 {
        "is not executable"
    } else {
        return Ok(());
    };
    Err(Failure::usage(format!(
        "fence program: {} {refused}",
        path.display()
    )))
}

#[derive(Clone, Default)]
struct Held {
    until: Option<SystemTime>,
    idle: bool,
}

/// Every fence of one switch. Dropping it releases them, so that no way out can forget to.
pub struct Fences<'a> {
    fence: &'a dyn Fence,
    id: String,
    programs: Vec<(PathBuf, Held)>,
    called: bool,
}

impl<'a> Fences<'a> {
    /// `called` is true for the fences an earlier, interrupted switch left in force.
    pub fn new(fence: &'a dyn Fence, id: &str, programs: Vec<PathBuf>, called: bool) -> Self {
        Self {
            fence,
            id: id.to_owned(),
            programs: programs
                .into_iter()
                .map(|program| (program, Held::default()))
                .collect(),
            called,
        }
    }

    /// Puts up, renews and asks whatever needs it. Gives the reason to wait, or `None` once every
    /// fence is in force and every runner idle.
    pub fn ready(&mut self, now: SystemTime) -> Option<String> {
        self.called = true;
        let mut waiting = None;
        for (program, held) in &mut self.programs {
            let left = held
                .until
                .and_then(|until| until.duration_since(now).ok())
                .filter(|left| !left.is_zero());
            if left.is_none() {
                // Runners were free to take a job since it ended.
                *held = Held::default();
            }
            if left.is_none_or(|left| left <= RENEW) {
                let until = now + LEAD;
                match self
                    .fence
                    .call(program, Action::Fence, &self.id, seconds(until))
                {
                    Answer::Exit(0) => held.until = Some(until),
                    answer => {
                        waiting = Some(describe(program, Action::Fence, &answer));
                        continue;
                    }
                }
            }
            if !held.idle {
                let until = seconds(held.until.unwrap_or(now));
                match self.fence.call(program, Action::Status, &self.id, until) {
                    Answer::Exit(0) => held.idle = true,
                    answer => waiting = Some(describe(program, Action::Status, &answer)),
                }
            }
        }
        waiting
    }

    /// Asks every program for its status again at the next [`Fences::ready`].
    pub fn ask_again(&mut self) {
        for (_, held) in &mut self.programs {
            held.idle = false;
        }
    }

    /// The runners that do not say idle now, for a switch that is already done.
    pub fn not_idle(&self, now: SystemTime) -> Vec<String> {
        self.programs
            .iter()
            .filter_map(|(program, held)| {
                let until = seconds(held.until.unwrap_or(now));
                match self.fence.call(program, Action::Status, &self.id, until) {
                    Answer::Exit(0) => None,
                    answer => Some(describe(program, Action::Status, &answer)),
                }
            })
            .collect()
    }

    /// Returns what could not be released.
    pub fn release(&mut self) -> Vec<String> {
        if !std::mem::take(&mut self.called) {
            return Vec::new();
        }
        self.programs
            .iter()
            .filter_map(|(program, held)| {
                let until = seconds(held.until.unwrap_or(UNIX_EPOCH));
                match self.fence.call(program, Action::Release, &self.id, until) {
                    Answer::Exit(0) => None,
                    answer => Some(describe(program, Action::Release, &answer)),
                }
            })
            .collect()
    }
}

impl Drop for Fences<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

fn seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn describe(program: &Path, action: Action, answer: &Answer) -> String {
    let name = program.file_name().unwrap_or(program.as_os_str());
    let name = name.to_string_lossy();
    match answer {
        Answer::Exit(BUSY) if action == Action::Status => format!("{name}: a runner is busy"),
        Answer::Exit(code) => format!("{name} {}: exit code {code}", action.name()),
        Answer::Failed(why) => format!("{name} {}: {why}", action.name()),
    }
}
