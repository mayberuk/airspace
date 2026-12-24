use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags};
use rustix::io::Errno;

use crate::traits::{
    CgroupLeaf, CgroupSupport, CgroupUsage, Controllers, HostError, LeafId, LeafSettings,
};

const JOBS_GROUP: &str = "jobs";
const SHIMS_GROUP: &str = "shims";
const MOVE_PROBE: &str = "probe";
const REQUEST_PREFIX: &str = "req-";
const PROBE: &str = "airspace-probe";
const PROCS: &str = "cgroup.procs";
const SUBTREE_CONTROL: &str = "cgroup.subtree_control";
const SUBTREE_CONTROLLERS: &str = "+cpu +memory +pids";
const MAX_CPU_WEIGHT: u64 = 10_000;
const MAX_ID: usize = 200;

/// cgroup v2 access confined to the holder's own folder: shims share `jobs/shims`, and every
/// command gets a leaf at `jobs/req-<request>/<job>`.
///
/// The folder stays open and everything is looked up from it without following links, so a group
/// that was replaced gives an error and never another group.
#[derive(Clone, Debug)]
pub struct CgroupFs {
    top: Arc<Folder>,
}

impl CgroupFs {
    pub fn open(root: &Path) -> Result<Self, HostError> {
        Ok(Self {
            top: Arc::new(Folder::at(CWD, root.as_os_str(), root.to_path_buf())?),
        })
    }

    /// Opens the group at `control_group`, a path from systemd that starts at `mount`.
    pub(crate) fn open_group(mount: &Path, control_group: &str) -> Result<Self, HostError> {
        let mut folder = Folder::at(CWD, mount.as_os_str(), mount.to_path_buf())?;
        for part in Path::new(control_group).components() {
            match part {
                Component::RootDir => {}
                Component::Normal(name) => {
                    folder = Folder::at(folder.fd.as_fd(), name, folder.path.join(name))?;
                }
                _ => return Err(HostError::OutsideRoot(PathBuf::from(control_group))),
            }
        }
        Ok(Self {
            top: Arc::new(folder),
        })
    }

    pub(crate) fn fd(&self) -> BorrowedFd<'_> {
        self.top.fd.as_fd()
    }

    pub fn support(&self) -> Result<CgroupSupport, HostError> {
        let controllers = self.top.read("cgroup.controllers")?.unwrap_or_default();
        let has = |name: &str| controllers.split_ascii_whitespace().any(|c| c == name);
        let can_create_child =
            match rustix::fs::mkdirat(&self.top.fd, PROBE, Mode::from_raw_mode(0o755)) {
                Ok(()) | Err(Errno::EXIST) => {
                    self.top.remove(PROBE)?;
                    true
                }
                Err(_) => false,
            };
        Ok(CgroupSupport {
            controllers: Controllers {
                cpu: has("cpu"),
                memory: has("memory"),
                pids: has("pids"),
            },
            can_create_child,
        })
    }

    /// The controllers stay enabled in `jobs/` even when it is empty: systemd may drop a
    /// controller from the holder's top group only while no child group has it enabled.
    pub fn prepare(&self) -> Result<(), HostError> {
        self.top.write(SUBTREE_CONTROL, SUBTREE_CONTROLLERS)?;
        let jobs = self.top.ensure(JOBS_GROUP)?;
        jobs.write(SUBTREE_CONTROL, SUBTREE_CONTROLLERS)?;
        jobs.ensure(SHIMS_GROUP).map(drop)
    }

    /// Hands `move_child` the open `cgroup.procs` of a throwaway group under `jobs/`, because a
    /// group can often be made where the kernel then refuses to move a process.
    pub(crate) fn prove_move(
        &self,
        move_child: &dyn Fn(OwnedFd) -> io::Result<()>,
    ) -> Result<(), HostError> {
        let jobs = self.top.open(JOBS_GROUP)?;
        let probe = jobs.ensure(MOVE_PROBE)?;
        let moved = probe.open_procs().and_then(|procs| {
            move_child(procs).map_err(|err| HostError::io(probe.path.join(PROCS), err))
        });
        let _ = jobs.remove(MOVE_PROBE);
        moved
    }

    pub fn create_leaf(
        &self,
        id: &LeafId,
        settings: &LeafSettings,
    ) -> Result<CgroupLeaf, HostError> {
        let name = LeafName::of(id)?;
        let jobs = self.top.open(JOBS_GROUP)?;
        let request = jobs.ensure(&name.request)?;
        let made = request
            .write(SUBTREE_CONTROL, SUBTREE_CONTROLLERS)
            .and_then(|()| request.ensure(&name.job))
            .and_then(|leaf| {
                shape(&leaf, settings)?;
                share_out(&request)?;
                leaf.open_procs()
            });
        let name = name.to_string();
        match made {
            Ok(procs) => Ok(CgroupLeaf {
                name,
                procs: Arc::new(procs),
            }),
            Err(err) => {
                let _ = self.remove(&name);
                Err(err)
            }
        }
    }

    pub fn usage(&self, name: &str) -> Result<CgroupUsage, HostError> {
        let leaf = self.leaf(name)?;
        let number = |file: &str| -> Result<Option<u64>, HostError> {
            leaf.read(file)?
                .map(|text| {
                    text.trim().parse::<u64>().map_err(|_| {
                        HostError::parse(leaf.path.join(file), "expected a byte count")
                    })
                })
                .transpose()
        };
        let missing =
            |file: &str| HostError::io(leaf.path.join(file), io::ErrorKind::NotFound.into());
        let required = |file: &str| leaf.read(file)?.ok_or_else(|| missing(file));
        let memory_current = number("memory.current")?.ok_or_else(|| missing("memory.current"))?;
        let stat = required("memory.stat")?;
        let events = required("memory.events")?;
        let cpu = required("cpu.stat")?;
        let count = |text: &str, key: &str| keyed(text, key).unwrap_or(0);
        Ok(CgroupUsage {
            memory_current,
            memory_peak: number("memory.peak")?,
            anon: count(&stat, "anon"),
            shmem: count(&stat, "shmem"),
            events_max: count(&events, "max"),
            events_oom: count(&events, "oom"),
            events_oom_kill: count(&events, "oom_kill"),
            cpu_usage_usec: count(&cpu, "usage_usec"),
        })
    }

    pub fn kill(&self, name: &str) -> Result<(), HostError> {
        self.leaf(name)?.write("cgroup.kill", "1")
    }

    pub fn remove(&self, name: &str) -> Result<(), HostError> {
        let name = LeafName::parse(name)?;
        let jobs = self.top.open(JOBS_GROUP)?;
        let request = match jobs.open(&name.request) {
            Err(err) if is_gone(&err) => return Ok(()),
            request => request?,
        };
        match request.open(&name.job) {
            Err(err) if is_gone(&err) => {}
            leaf => {
                leaf?;
                request.remove(&name.job)?;
            }
        }
        match jobs.remove(&name.request) {
            Err(err) if is_occupied(&err) => share_out(&request),
            Err(err) if !is_gone(&err) => Err(err),
            _ => Ok(()),
        }
    }

    /// Whether any process is left under `jobs/`; `None` when that cannot be read. The kernel
    /// removes a group only once it is empty, so a missing one holds no process.
    pub fn populated(&self) -> Option<bool> {
        populated(self.top.open(JOBS_GROUP))
    }

    /// The same question for one job's group.
    pub fn leaf_populated(&self, name: &str) -> Option<bool> {
        populated(self.leaf(name))
    }

    /// Removes the leaves that are not in `keep` and hold no process, and returns their names.
    pub fn sweep(&self, keep: &BTreeSet<String>) -> Result<Vec<String>, HostError> {
        let jobs = self.top.open(JOBS_GROUP)?;
        let mut removed = Vec::new();
        for group in jobs.children()? {
            if !group.starts_with(REQUEST_PREFIX) {
                continue;
            }
            let request = match jobs.open(&group) {
                Err(err) if is_gone(&err) => continue,
                request => request?,
            };
            let mut left = false;
            for job in request.children()? {
                let name = format!("{group}/{job}");
                if keep.contains(&name) {
                    left = true;
                    continue;
                }
                match request.remove(&job) {
                    Ok(()) => removed.push(name),
                    Err(err) if is_occupied(&err) => left = true,
                    Err(err) if is_gone(&err) => {}
                    Err(err) => return Err(err),
                }
            }
            if left {
                share_out(&request)?;
            } else {
                match jobs.remove(&group) {
                    Err(err) if !is_occupied(&err) && !is_gone(&err) => return Err(err),
                    _ => {}
                }
            }
        }
        removed.sort();
        Ok(removed)
    }

    pub fn shim_procs(&self) -> Result<OwnedFd, HostError> {
        self.top.open(JOBS_GROUP)?.ensure(SHIMS_GROUP)?.open_procs()
    }

    /// Every process under `jobs/`, with its command name but never its arguments, which can hold
    /// secrets.
    pub fn leftovers(&self) -> Vec<(u32, String)> {
        let mut found = Vec::new();
        let mut pending: Vec<Folder> = self.top.open(JOBS_GROUP).into_iter().collect();
        while let Some(group) = pending.pop() {
            let procs = group.read(PROCS).ok().flatten().unwrap_or_default();
            for pid in procs.lines().filter_map(|line| line.parse::<u32>().ok()) {
                if let Ok(name) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
                    found.push((pid, name.trim_end().to_owned()));
                }
            }
            let children = group.children().unwrap_or_default();
            pending.extend(children.iter().filter_map(|name| group.open(name).ok()));
        }
        found.sort();
        found
    }

    fn leaf(&self, name: &str) -> Result<Folder, HostError> {
        let name = LeafName::parse(name)?;
        self.top
            .open(JOBS_GROUP)?
            .open(&name.request)?
            .open(&name.job)
    }
}

fn shape(leaf: &Folder, settings: &LeafSettings) -> Result<(), HostError> {
    let weight = (u64::from(settings.threads) * 100).clamp(1, MAX_CPU_WEIGHT);
    leaf.write("cpu.weight", &weight.to_string())?;
    if let Some(memory) = settings.memory {
        leaf.write("memory.max", &memory.max_bytes.to_string())?;
        leaf.write("memory.swap.max", &memory.swap_max_bytes.to_string())?;
        leaf.write("memory.oom.group", "1")?;
    }
    Ok(())
}

/// A leaf's weight counts only against its siblings, so the request's group weighs as much as its
/// leaves together. Jobs of different requests then share the processors by their own weights.
fn share_out(request: &Folder) -> Result<(), HostError> {
    let mut sum = 0_u64;
    for job in request.children()? {
        let weight = request
            .open(&job)
            .and_then(|leaf| leaf.read("cpu.weight"))
            .ok()
            .flatten();
        sum = sum.saturating_add(
            weight
                .and_then(|text| text.trim().parse().ok())
                .unwrap_or(0),
        );
    }
    if sum == 0 {
        return Ok(());
    }
    request.write("cpu.weight", &sum.min(MAX_CPU_WEIGHT).to_string())
}

fn populated(group: Result<Folder, HostError>) -> Option<bool> {
    let events = match group.and_then(|group| group.read("cgroup.events")) {
        Ok(events) => events?,
        Err(err) => return is_gone(&err).then_some(false),
    };
    match keyed(&events, "populated")? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// Reading a control file that was open while its group was removed gives `NODEV`.
pub(crate) fn is_gone(err: &HostError) -> bool {
    matches!(err, HostError::Io { source, .. }
        if source.kind() == io::ErrorKind::NotFound
            || source.raw_os_error() == Some(Errno::NODEV.raw_os_error()))
}

fn is_occupied(err: &HostError) -> bool {
    matches!(err, HostError::Io { source, .. }
        if matches!(source.kind(), io::ErrorKind::ResourceBusy | io::ErrorKind::DirectoryNotEmpty))
}

/// The two folders of a leaf below `jobs/`, always written `req-<request>/<job>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LeafName {
    request: String,
    job: String,
}

impl LeafName {
    pub(crate) fn of(id: &LeafId) -> Result<Self, HostError> {
        let job = if is_plain(&id.job) && can_name_a_group(&id.job) {
            id.job.clone()
        } else {
            digest(&id.job)?
        };
        let request = if is_plain(&id.request) {
            id.request.clone()
        } else {
            digest(&id.request)?
        };
        Ok(Self {
            request: format!("{REQUEST_PREFIX}{request}"),
            job,
        })
    }

    pub(crate) fn parse(name: &str) -> Result<Self, HostError> {
        name.split_once('/')
            .filter(|(request, job)| {
                request.strip_prefix(REQUEST_PREFIX).is_some_and(is_plain)
                    && is_plain(job)
                    && can_name_a_group(job)
            })
            .map(|(request, job)| Self {
                request: request.to_owned(),
                job: job.to_owned(),
            })
            .ok_or_else(|| HostError::InvalidName(name.to_owned()))
    }
}

impl std::fmt::Display for LeafName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.request, self.job)
    }
}

fn is_plain(id: &str) -> bool {
    (1..=MAX_ID).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// `cgroup.procs` and the like are taken by the kernel's own files in every group.
fn can_name_a_group(job: &str) -> bool {
    const KERNEL: [&str; 11] = [
        "cgroup", "cpu", "cpuset", "dmem", "hugetlb", "io", "irq", "memory", "misc", "pids", "rdma",
    ];
    !matches!(job, "." | "..")
        && job
            .split_once('.')
            .is_none_or(|(prefix, _)| !KERNEL.contains(&prefix))
}

fn digest(id: &str) -> Result<String, HostError> {
    blake3_128(id.as_bytes()).ok_or_else(|| HostError::InvalidName(id.to_owned()))
}

/// The first 32 hex characters of the BLAKE3 sum of at most one 1024-byte chunk, which is all an id
/// can fill. Checked against the `blake3` crate, which this crate does not depend on.
fn blake3_128(input: &[u8]) -> Option<String> {
    const IV: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    const PERMUTATION: [usize; 16] = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];
    const LANES: [[usize; 4]; 8] = [
        [0, 4, 8, 12],
        [1, 5, 9, 13],
        [2, 6, 10, 14],
        [3, 7, 11, 15],
        [0, 5, 10, 15],
        [1, 6, 11, 12],
        [2, 7, 8, 13],
        [3, 4, 9, 14],
    ];
    const CHUNK_START: u32 = 1;
    const CHUNK_END: u32 = 2;
    const ROOT: u32 = 8;
    if input.len() > 1024 {
        return None;
    }
    let mut chain = IV;
    let last = input.len().saturating_sub(1) / 64;
    for index in 0..=last {
        let block = &input[index * 64..input.len().min((index + 1) * 64)];
        let mut words = [0_u32; 16];
        for (at, byte) in block.iter().enumerate() {
            words[at / 4] |= u32::from(*byte) << (8 * (at % 4));
        }
        let mut flags = 0;
        if index == 0 {
            flags |= CHUNK_START;
        }
        if index == last {
            flags |= CHUNK_END | ROOT;
        }
        let mut state = [0_u32; 16];
        state[..8].copy_from_slice(&chain);
        state[8..12].copy_from_slice(&IV[..4]);
        state[14] = u32::try_from(block.len()).ok()?;
        state[15] = flags;
        for round in 0..7 {
            if round > 0 {
                words = PERMUTATION.map(|from| words[from]);
            }
            for (lane, [a, b, c, d]) in LANES.into_iter().enumerate() {
                for (word, turn_d, turn_b) in
                    [(words[lane * 2], 16, 12), (words[lane * 2 + 1], 8, 7)]
                {
                    state[a] = state[a].wrapping_add(state[b]).wrapping_add(word);
                    state[d] = (state[d] ^ state[a]).rotate_right(turn_d);
                    state[c] = state[c].wrapping_add(state[d]);
                    state[b] = (state[b] ^ state[c]).rotate_right(turn_b);
                }
            }
        }
        chain = std::array::from_fn(|at| state[at] ^ state[at + 8]);
    }
    let [a, b, c, d, ..] = chain.map(u32::swap_bytes);
    Some(format!("{a:08x}{b:08x}{c:08x}{d:08x}"))
}

#[derive(Debug)]
struct Folder {
    fd: OwnedFd,
    path: PathBuf,
}

impl Folder {
    fn at(
        parent: BorrowedFd<'_>,
        name: &std::ffi::OsStr,
        path: PathBuf,
    ) -> Result<Self, HostError> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        match rustix::fs::openat(parent, name, flags, Mode::empty()) {
            Ok(fd) => Ok(Self { fd, path }),
            Err(err) => {
                let link = matches!(err, Errno::LOOP | Errno::NOTDIR)
                    && rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(
                        |stat| FileType::from_raw_mode(stat.st_mode) == FileType::Symlink,
                    );
                Err(if link {
                    HostError::OutsideRoot(path)
                } else {
                    HostError::io(path, err.into())
                })
            }
        }
    }

    fn open(&self, name: &str) -> Result<Self, HostError> {
        Self::at(self.fd.as_fd(), name.as_ref(), self.path.join(name))
    }

    fn ensure(&self, name: &str) -> Result<Self, HostError> {
        match rustix::fs::mkdirat(&self.fd, name, Mode::from_raw_mode(0o755)) {
            Ok(()) | Err(Errno::EXIST) => self.open(name),
            Err(err) => Err(HostError::io(self.path.join(name), err.into())),
        }
    }

    fn remove(&self, name: &str) -> Result<(), HostError> {
        rustix::fs::unlinkat(&self.fd, name, AtFlags::REMOVEDIR)
            .map_err(|err| HostError::io(self.path.join(name), err.into()))
    }

    fn children(&self) -> Result<Vec<String>, HostError> {
        let failed = |err: Errno| HostError::io(&self.path, err.into());
        let mut names = Vec::new();
        for entry in Dir::read_from(&self.fd).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            if entry.file_type() == FileType::Directory
                && let Ok(name) = entry.file_name().to_str()
                && !matches!(name, "." | "..")
            {
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }

    /// `NOFOLLOW` keeps a control file that is really a symlink from redirecting the write.
    /// `CREATE` is harmless on cgroupfs, where interface files already exist and new ones cannot be
    /// made, and lets a plain directory stand in for cgroupfs in tests.
    fn open_control(&self, file: &str) -> Result<OwnedFd, HostError> {
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        rustix::fs::openat(&self.fd, file, flags, Mode::from_raw_mode(0o644))
            .map_err(|err| HostError::io(self.path.join(file), err.into()))
    }

    fn open_procs(&self) -> Result<OwnedFd, HostError> {
        self.open_control(PROCS)
    }

    fn write(&self, file: &str, value: &str) -> Result<(), HostError> {
        File::from(self.open_control(file)?)
            .write_all(value.as_bytes())
            .map_err(|err| HostError::io(self.path.join(file), err))
    }

    fn read(&self, file: &str) -> Result<Option<String>, HostError> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = match rustix::fs::openat(&self.fd, file, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(err) => return Err(HostError::io(self.path.join(file), err.into())),
        };
        let mut text = String::new();
        File::from(fd)
            .read_to_string(&mut text)
            .map_err(|err| HostError::io(self.path.join(file), err))?;
        Ok(Some(text))
    }
}

fn keyed(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let (name, value) = line.split_once(' ')?;
        (name == key).then(|| value.trim().parse::<u64>().ok())?
    })
}
