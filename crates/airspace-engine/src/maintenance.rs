use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use airspace_proto::{BlockLevel, MAX_BLOCK_MS, MaintenanceAction};
use jiff::{SignedDuration, Timestamp};
use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, UTIME_OMIT, utimensat};
use serde::{Deserialize, Serialize};

use crate::engine::{add_ms, timestamp};
use crate::exec::{HookAction, HookProcess, ProcessState, atomic_write};
use crate::requests::bad;
use crate::{Engine, EngineError};

/// What a waiting job shows while the block stops every start.
pub(crate) const UPGRADING: &str = "airspace is being upgraded";
const MARK: &str = "maintenance.json";
const DEFAULT_REASON: &str = "aspc upgrade";

/// The content of `maintenance.json`, which outlives the daemon that wrote it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MaintenanceMark {
    pub owner: String,
    pub reason: String,
    pub boot_id: String,
    pub until: Timestamp,
    pub level: BlockLevel,
}

/// What `maintenance.json` means at one moment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BlockState {
    Open,
    Blocked(Block),
    /// The file is still there but has no effect, for this reason.
    Ended(&'static str),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Block {
    pub until: Timestamp,
    pub level: BlockLevel,
    /// None when the file cannot be read.
    pub mark: Option<MaintenanceMark>,
}

fn mark_path(state_dir: &Path) -> PathBuf {
    state_dir.join(MARK)
}

pub fn read_mark(state_dir: &Path) -> Result<Option<MaintenanceMark>, EngineError> {
    match fs::read(mark_path(state_dir)) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Without a mark, removes the one that is there.
pub fn write_mark(state_dir: &Path, mark: Option<&MaintenanceMark>) -> Result<(), EngineError> {
    let path = mark_path(state_dir);
    if let Some(mark) = mark {
        return Ok(atomic_write(&path, &serde_json::to_vec(mark)?)?);
    }
    match fs::remove_file(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    }
    Ok(fs::File::open(state_dir)?.sync_all()?)
}

/// Reads the block without changing it, so that a client can use it while no daemon answers.
pub fn block_state(state_dir: &Path, boot_id: &str, now: Timestamp) -> BlockState {
    let latest = add_ms(now, MAX_BLOCK_MS).unwrap_or(Timestamp::MAX);
    match read_mark(state_dir) {
        Ok(None) => BlockState::Open,
        Ok(Some(mark)) if mark.boot_id != boot_id => {
            BlockState::Ended("it was set before this machine started")
        }
        Ok(Some(mark)) if mark.until <= now => BlockState::Ended("its time is over"),
        Ok(Some(mark)) => BlockState::Blocked(Block {
            until: mark.until.min(latest),
            level: mark.level,
            mark: Some(mark),
        }),
        Err(_) => unreadable_block(&mark_path(state_dir), now, latest),
    }
}

fn changed_at(path: &Path) -> io::Result<Timestamp> {
    Ok(timestamp(fs::symlink_metadata(path)?.modified()?))
}

/// The clock went back, and the block would last until it caught up with the file and 20 minutes more.
fn set_changed(path: &Path, now: Timestamp) -> io::Result<()> {
    let omit = Timespec {
        tv_sec: 0,
        tv_nsec: UTIME_OMIT,
    };
    let times = Timestamps {
        last_access: omit,
        last_modification: Timespec {
            tv_sec: now.as_second(),
            tv_nsec: now.subsec_nanosecond().into(),
        },
    };
    Ok(utimensat(CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW)?)
}

fn unreadable_block(path: &Path, now: Timestamp, latest: Timestamp) -> BlockState {
    let changed = match changed_at(path) {
        Ok(changed) => changed,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return BlockState::Open,
        Err(_) => return BlockState::Ended("it cannot be read"),
    };
    let limit = SignedDuration::from_millis(MAX_BLOCK_MS.cast_signed());
    // A change time far ahead means the clock went back, and must not block for that long.
    if now.duration_since(changed).abs() >= limit {
        return BlockState::Ended("it could not be read for 20 minutes");
    }
    BlockState::Blocked(Block {
        until: changed
            .checked_add(limit)
            .unwrap_or(Timestamp::MAX)
            .min(latest),
        level: BlockLevel::Stop,
        mark: None,
    })
}

impl Engine {
    /// The block in force now. Removes a mark that has ended.
    pub(crate) fn maintenance_block(&mut self) -> Option<Block> {
        let state_dir = self.deps.state_dir.clone();
        let (block, notice) = match block_state(&state_dir, &self.boot_id, self.time.wall) {
            BlockState::Open => (None, None),
            BlockState::Ended(why) => {
                let notice = match write_mark(&state_dir, None) {
                    Ok(()) => format!("the maintenance block was removed: {why}"),
                    Err(error) => format!(
                        "warning: could not remove {}: {error}",
                        mark_path(&state_dir).display()
                    ),
                };
                (None, Some(notice))
            }
            BlockState::Blocked(block) => {
                let notice = match &block.mark {
                    None => {
                        let path = mark_path(&state_dir);
                        let ahead = changed_at(&path).is_ok_and(|changed| changed > self.time.wall);
                        match ahead.then(|| set_changed(&path, self.time.wall)) {
                            Some(Err(error)) => Some(format!(
                                "warning: could not shorten the maintenance block: {error}"
                            )),
                            _ => Some(format!(
                                "warning: {} cannot be read; new work is refused until {:.0}",
                                path.display(),
                                block.until
                            )),
                        }
                    }
                    // The clock went back, and the end would move ahead with every reading.
                    Some(mark) if mark.until > block.until => {
                        let capped = MaintenanceMark {
                            until: block.until,
                            ..mark.clone()
                        };
                        write_mark(&state_dir, Some(&capped)).err().map(|error| {
                            format!("warning: could not shorten the maintenance block: {error}")
                        })
                    }
                    Some(_) => None,
                };
                (Some(block), notice)
            }
        };
        if notice != self.maintenance_notice {
            if let Some(notice) = &notice {
                eprintln!("airspace: {notice}");
            }
            self.maintenance_notice = notice;
        }
        block
    }

    /// Refuses a new submission while the block is set, before it takes a token or a place.
    pub fn refuse_during_maintenance(&mut self) -> Result<(), EngineError> {
        self.refresh_time();
        match self.maintenance_block() {
            Some(block) => Err(EngineError::Maintenance { until: block.until }),
            None => Ok(()),
        }
    }

    pub(crate) fn starts_stopped(&mut self) -> bool {
        self.maintenance_block()
            .is_some_and(|block| block.level == BlockLevel::Stop)
    }

    pub(crate) fn set_maintenance(
        &mut self,
        action: MaintenanceAction,
        level: Option<BlockLevel>,
        owner: String,
        reason: Option<String>,
        for_ms: Option<u64>,
    ) -> Result<String, EngineError> {
        let present = self.maintenance_block();
        if action == MaintenanceAction::Show {
            return Ok(present.map_or_else(|| "open".into(), |block| describe(&block)));
        }
        if let Some(block) = &present
            && block.mark.as_ref().is_none_or(|mark| mark.owner != owner)
        {
            return Err(EngineError::BlockedBy {
                owner: block.mark.as_ref().map(|mark| mark.owner.clone()),
                until: block.until,
            });
        }
        let state_dir = self.deps.state_dir.clone();
        if action == MaintenanceAction::Open {
            write_mark(&state_dir, None)?;
            return Ok("open".into());
        }
        let present = present.and_then(|block| block.mark);
        let level = level
            .or_else(|| present.as_ref().map(|mark| mark.level))
            .ok_or_else(|| bad("a maintenance block needs a level, drain or stop"))?;
        let mark = MaintenanceMark {
            owner,
            reason: reason
                .or_else(|| present.map(|mark| mark.reason))
                .unwrap_or_else(|| DEFAULT_REASON.into()),
            boot_id: self.boot_id.clone(),
            until: add_ms(self.time.wall, for_ms.unwrap_or(MAX_BLOCK_MS))
                .ok_or_else(|| bad("the end of the maintenance block is out of range"))?,
            level,
        };
        write_mark(&state_dir, Some(&mark))?;
        Ok(describe(&Block {
            until: mark.until,
            level,
            mark: Some(mark),
        }))
    }

    pub(crate) fn maintenance_note(&self) -> Option<String> {
        match block_state(&self.deps.state_dir, &self.boot_id, self.time.wall) {
            BlockState::Blocked(block) => Some(format!("{UPGRADING}: {}", describe(&block))),
            BlockState::Open | BlockState::Ended(_) => None,
        }
    }

    /// Takes out each setup whose end would start a job or another hook; the caller puts them back.
    pub(crate) fn park_finished_setups(&mut self) -> Result<Vec<HookProcess>, EngineError> {
        let mut parked = Vec::new();
        let mut hooks = std::mem::take(&mut self.hooks).into_iter();
        let mut result = Ok(());
        for mut hook in hooks.by_ref() {
            let waits =
                if matches!(hook.action, HookAction::Setup { .. }) && hook.running.stop.is_none() {
                    self.process_state(&mut hook.running).map(|state| {
                        matches!(state, ProcessState::Finished(Some(exit))
                        if exit.not_launched || exit.exit_code == Some(0))
                    })
                } else {
                    Ok(false)
                };
            match waits {
                Ok(true) => parked.push(hook),
                Ok(false) => self.hooks.push(hook),
                Err(error) => {
                    self.hooks.push(hook);
                    result = Err(error);
                    break;
                }
            }
        }
        self.hooks.extend(hooks);
        if let Err(error) = result {
            self.hooks.append(&mut parked);
            return Err(error);
        }
        Ok(parked)
    }
}

fn describe(block: &Block) -> String {
    let level = match block.level {
        BlockLevel::Drain => "no new work is accepted",
        BlockLevel::Stop => "nothing new is accepted or started",
    };
    let by = block.mark.as_ref().map_or_else(
        || "maintenance.json cannot be read".into(),
        |mark| format!("set by {}: {}", mark.owner, mark.reason),
    );
    format!("{level} until {:.0}; {by}", block.until)
}
