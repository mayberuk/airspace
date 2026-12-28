use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::UnixStream;
use std::sync::Arc;

use airspace_host::{Cgroups, HolderState, HostError};
use airspace_model::EnforcementMode;
use airspace_proto::{ConflictStatus, Enforcement as EnforcementDoc, EnforcementState};

use crate::Engine;
use crate::engine::millis;

/// One leftover holds the holder down, so a few names are enough to act on.
const NAMED_LEFTOVERS: usize = 5;

pub(crate) struct Enforcement {
    pub(crate) doc: EnforcementDoc,
    pub(crate) conflicts: Vec<ConflictStatus>,
    pub(crate) delegated: bool,
    pub(crate) limit_error: Option<String>,
    pub(crate) memory_rule: Arc<std::sync::RwLock<airspace_model::MemoryMode>>,
    pub(crate) next_check: u64,
    /// What the last check saw; another answer brings the next check forward.
    holder: Option<HolderState>,
    /// `doc` came from the holder, and not from the configuration or a conflict.
    from_holder: bool,
    next_start: u64,
    swept: bool,
}

impl Default for Enforcement {
    fn default() -> Self {
        Self {
            doc: EnforcementDoc {
                state: EnforcementState::Advisory,
                reason: String::new(),
            },
            conflicts: Vec::new(),
            delegated: false,
            limit_error: None,
            memory_rule: Arc::new(std::sync::RwLock::new(airspace_model::MemoryMode::Shadow)),
            next_check: 0,
            holder: None,
            from_holder: false,
            next_start: 0,
            swept: false,
        }
    }
}

impl Engine {
    pub(crate) fn recheck_enforcement(&mut self) {
        let groups = self.deps.cgroups.clone().filter(|_| !self.deps.in_process);
        let holder = groups.as_ref().map(|groups| groups.holder());
        let due = self.time.ms >= self.enforcement.next_check;
        if !due && holder == self.enforcement.holder {
            return;
        }
        let config = &self.deps.config.enforcement;
        let recheck = millis(config.recheck);
        if due {
            self.enforcement.next_check = self.time.ms.saturating_add(recheck);
            self.enforcement.conflicts = config
                .conflicts
                .iter()
                .map(|conflict| ConflictStatus {
                    name: conflict.name.clone(),
                    active: conflict_active(&conflict.socket),
                })
                .collect();
        }
        if let Some(groups) = &groups {
            // systemd cannot start a unit whose group still holds a process.
            if holder == Some(HolderState::NotActive)
                && self.time.ms >= self.enforcement.next_start
                && groups.populated() == Some(false)
            {
                self.enforcement.next_start = self.time.ms.saturating_add(recheck);
                groups.start_holder();
            }
            if due {
                groups.refresh();
            }
        }
        self.resolve_enforcement(groups.as_ref(), holder.as_ref());
        self.enforcement.holder = if self.enforcement.doc.state == EnforcementState::Cgroup {
            groups.as_ref().map(|group| group.holder())
        } else {
            holder
        };
        *self
            .enforcement
            .memory_rule
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = self.deps.config.memory.mode;
        self.apply_profile();
        if let Some(groups) = groups {
            self.sweep_leaves(groups.as_ref());
        }
    }

    fn resolve_enforcement(
        &mut self,
        groups: Option<&Arc<dyn Cgroups>>,
        holder: Option<&HolderState>,
    ) {
        let config = &self.deps.config.enforcement;
        let conflict = self.enforcement.conflicts.iter().find(|entry| entry.active);
        let ruled_out = if self.deps.in_process {
            Some("in-process engine".into())
        } else if config.mode == EnforcementMode::Advisory {
            Some("configured advisory".into())
        } else {
            conflict.map(|conflict| format!("conflicting scheduler {} answers", conflict.name))
        };
        if ruled_out.is_none()
            && self.enforcement.from_holder
            && holder == Some(&HolderState::Unknown)
        {
            return;
        }
        let supported = groups
            .filter(|_| config.mode != EnforcementMode::Advisory)
            .map(|groups| groups.support());
        self.enforcement.delegated = supported.as_ref().is_some_and(|support| {
            support
                .as_ref()
                .is_ok_and(airspace_host::CgroupSupport::enforceable)
        });
        self.enforcement.from_holder = ruled_out.is_none() && supported.is_some();
        let resolved = if let Some(reason) = ruled_out {
            Err(reason)
        } else {
            match groups.zip(supported) {
                None => Err("no delegated cgroup subtree".into()),
                Some((_, Err(error))) => Err(error.to_string()),
                Some((_, Ok(support))) if !support.enforceable() => {
                    let missing = [
                        ("cpu", support.controllers.cpu),
                        ("memory", support.controllers.memory),
                        ("pids", support.controllers.pids),
                    ]
                    .into_iter()
                    .filter_map(|(name, present)| (!present).then_some(name))
                    .collect::<Vec<_>>();
                    if missing.is_empty() {
                        Err("cannot create a child cgroup".into())
                    } else {
                        Err(format!(
                            "missing cgroup controllers: {}",
                            missing.join(", ")
                        ))
                    }
                }
                Some((groups, Ok(_))) => groups.prepare().map_err(|error| error.to_string()),
            }
        };
        self.enforcement.doc = match resolved {
            Ok(()) => EnforcementDoc {
                state: EnforcementState::Cgroup,
                reason: "cpu, memory and pids delegated".into(),
            },
            Err(reason) => EnforcementDoc {
                state: EnforcementState::Advisory,
                reason,
            },
        };
    }

    /// Once in the engine's life, after recovery has told which leaves are still in use.
    fn sweep_leaves(&mut self, groups: &dyn Cgroups) {
        if self.enforcement.swept || !matches!(groups.holder(), HolderState::Ready(_)) {
            return;
        }
        let keep: BTreeSet<String> = self
            .jobs
            .values()
            .filter_map(|job| job.running.as_ref())
            .chain(self.hooks.iter().map(|hook| &hook.running))
            .chain(self.recovered_setups.values())
            .filter_map(|running| running.leaf.clone())
            .collect();
        match groups.sweep(&keep) {
            Err(HostError::NoHolder(_)) => return,
            Err(error) => eprintln!("airspace: warning: old job groups stay: {error}"),
            Ok(_) => {}
        }
        self.enforcement.swept = true;
    }

    /// The state of the holder and what ends it, or `None` while there is nothing to act on.
    pub(crate) fn holder_note(&self) -> Option<String> {
        if self.enforcement.doc.state == EnforcementState::Cgroup {
            return None;
        }
        let groups = self.deps.cgroups.as_ref()?;
        let from_holder = self.enforcement.from_holder;
        let state = self.enforcement.holder.as_ref()?;
        let effect = if from_holder {
            "running jobs keep their limits and new jobs start without them"
        } else {
            "new jobs start without a group of their own"
        };
        let reason = if from_holder {
            self.enforcement.doc.reason.as_str()
        } else {
            "the job group cannot be used"
        };
        let fix = match state {
            HolderState::Unknown if from_holder => "it is asked again shortly".into(),
            HolderState::Ready(_) | HolderState::Absent | HolderState::Unknown => return None,
            HolderState::Refused(_) => "it is used again once that is put right".into(),
            HolderState::NotActive => match groups.populated() {
                Some(false) => "it is started again at the next check".into(),
                None => "it is not started, because its processes cannot be read".into(),
                Some(true) => leftovers(&groups.leftovers()),
            },
        };
        Some(format!("{reason}; {effect}; {fix}"))
    }

    /// What each limit set on the daemon's unit or the holder's does to jobs.
    pub(crate) fn unit_limit_notes(&self) -> Vec<String> {
        let groups = self.deps.cgroups.as_ref();
        groups
            .map(|groups| groups.unit_limits())
            .unwrap_or_default()
            .into_iter()
            .map(|(unit, limit)| {
                let effect = if unit.ends_with("-jobs.service") {
                    "it binds all jobs together"
                } else {
                    "it no longer reaches jobs, only the daemon"
                };
                format!("{unit} has {limit}; {effect}")
            })
            .collect()
    }
}

fn leftovers(left: &[(u32, String)]) -> String {
    if left.is_empty() {
        return "it starts again when the processes in it end".into();
    }
    let named = left
        .iter()
        .take(NAMED_LEFTOVERS)
        .map(|(pid, name)| format!("{pid} {name}"))
        .collect::<Vec<_>>()
        .join(", ");
    let more = match left.len().saturating_sub(NAMED_LEFTOVERS) {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    format!("it starts again when these end: {named}{more}")
}

fn conflict_active(socket: &str) -> bool {
    let Some(path) = socket.strip_prefix("$XDG_RUNTIME_DIR/") else {
        return UnixStream::connect(socket).is_ok();
    };
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::fs::metadata("/proc/self")
                .ok()
                .map(|metadata| std::path::PathBuf::from(format!("/run/user/{}", metadata.uid())))
        });
    runtime.is_some_and(|runtime| UnixStream::connect(runtime.join(path)).is_ok())
}
