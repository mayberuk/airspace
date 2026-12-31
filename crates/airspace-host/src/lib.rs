#![deny(unsafe_code)]

mod capture;
mod cgroup;
pub mod fake;
mod fd_store;
mod held;
mod holder;
mod output_log;
mod own_tree;
mod procfs;
mod protected;
mod shim;
mod spawn;
mod traits;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::{Mutex, PoisonError};

use airspace_model::HostFacts;

pub use capture::connect_input;
pub use cgroup::CgroupFs;
pub use fd_store::{FdStore, StoreFdError, take_listen_fds};
pub use held::HeldShim;
pub use holder::{
    HolderGroups, HolderHost, HolderId, HolderState, ManagerError, Systemctl, UnitFacts,
    UnitManager, own_service,
};
pub use output_log::{Channel, IndexRecord, LogFollower};
pub use protected::{ProtectedError, ProtectedFile, Slot, Zeroing, protected_memory};
pub use shim::{shim_main, stop_marker};
pub use spawn::{FileLimit, prepare_helper, raise_file_limit};
pub use traits::*;

#[must_use]
pub fn user_id() -> u32 {
    rustix::process::getuid().as_raw()
}

use procfs::ProcFs;

/// The real host: [`HostProbe`] over `/proc` and `/sys`, [`Spawner`] through the shim, and
/// [`PortProbe`] by binding.
#[derive(Debug)]
pub struct LinuxHost {
    procfs: ProcFs,
    shim: ShimProgram,
    /// Spawned shims are kept until they exit so they are reaped rather than left as zombies.
    children: Mutex<Vec<Child>>,
}

impl LinuxHost {
    pub fn new() -> io::Result<Self> {
        Ok(Self::with_roots(
            "/proc",
            "/sys",
            ShimProgram::current_exe()?,
        ))
    }

    pub fn with_roots(
        proc_root: impl Into<PathBuf>,
        sys_root: impl Into<PathBuf>,
        shim: ShimProgram,
    ) -> Self {
        Self {
            procfs: ProcFs::new(proc_root, sys_root),
            shim,
            children: Mutex::new(Vec::new()),
        }
    }

    pub fn group_active(&self, session: u32, group: u32) -> Result<bool, HostError> {
        Ok(self
            .procfs
            .session_members(session)?
            .iter()
            .any(|(_, stat)| stat.pgrp == group && !stat.zombie))
    }

    fn reap(&self) {
        self.children
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    }
}

impl HostProbe for LinuxHost {
    fn facts(&self) -> Result<HostFacts, HostError> {
        self.procfs.facts()
    }

    fn cpu_times(&self) -> Result<BTreeMap<u32, CpuTimes>, HostError> {
        self.procfs.cpu_times()
    }

    fn meminfo(&self) -> Result<MemInfo, HostError> {
        self.procfs.meminfo()
    }

    fn group_meminfo(&self, group: Option<&str>) -> Option<MemInfo> {
        self.procfs.group_meminfo(group)
    }

    fn create_own_tree(&self, dir: &Path) -> bool {
        own_tree::create_own_tree(dir)
    }

    fn pressure(&self) -> Result<Pressure, HostError> {
        self.procfs.pressure()
    }

    fn start_token(&self, pid: u32) -> Result<Option<StartToken>, HostError> {
        let Some(stat) = self.procfs.pid_stat(pid)? else {
            return Ok(None);
        };
        Ok(Some(StartToken {
            boot_id: self.procfs.boot_id()?,
            starttime: stat.starttime,
        }))
    }

    fn boot_id(&self) -> Result<String, HostError> {
        self.procfs.boot_id()
    }

    fn session_usage(&self, sid: u32) -> Result<SessionUsage, HostError> {
        self.procfs.session_usage(sid)
    }

    fn sessions_cpu(&self, sids: &BTreeSet<u32>) -> Result<BTreeMap<u32, u64>, HostError> {
        self.procfs.sessions_cpu(sids)
    }
}
