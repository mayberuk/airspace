use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags};
use rustix::io::Errno;

use crate::procfs::raise_oom_score;
use crate::traits::{
    CgroupLeaf, CgroupSupport, CgroupUsage, Controllers, GroupLimits, HostError, LeafId,
    LeafSettings, MemoryLimits,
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
const REQUEST_WEIGHT: u64 = 100;
const CPU_PERIOD_USEC: u32 = 100_000;
/// The kernel takes no smaller `cpu.max` quota.
const MIN_CPU_QUOTA_USEC: f64 = 1000.0;
const MAX_ID: usize = 200;
const MAX_HASHED_ID: usize = 1024;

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

    pub fn limit_jobs(&self, cpus: Option<f64>) -> Result<(), HostError> {
        limit_cpus(&self.top.open(JOBS_GROUP)?, cpus)
    }

    pub fn limit_request(&self, request: &str, limits: &GroupLimits) -> Result<(), HostError> {
        let group = LeafName::request_group(request)?;
        limit(&self.top.open(JOBS_GROUP)?.open(&group)?, limits)
    }

    pub fn limit_leaf(&self, name: &str, limits: &GroupLimits) -> Result<(), HostError> {
        limit(&self.leaf(name)?, limits)
    }

    /// A process that cannot be changed does not keep the others from being changed; the first
    /// such failure is returned.
    pub fn prefer_for_oom(&self, name: &str, adj: i32) -> Result<(), HostError> {
        let leaf = self.leaf(name)?;
        let procs = leaf
            .read(PROCS)?
            .ok_or_else(|| HostError::io(leaf.path.join(PROCS), io::ErrorKind::NotFound.into()))?;
        let mut outcome = Ok(());
        for pid in procs.lines().filter_map(|line| line.parse::<u32>().ok()) {
            outcome = outcome.and(raise_oom_score(&pid.to_string(), adj));
        }
        outcome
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
    weigh(leaf, u64::from(settings.threads) * 100)?;
    if let Some(memory) = settings.memory {
        limit_memory(leaf, memory)?;
    }
    Ok(())
}

/// Requests share the processors equally, however many jobs each one runs.
fn share_out(request: &Folder) -> Result<(), HostError> {
    weigh(request, REQUEST_WEIGHT)
}

fn limit(group: &Folder, limits: &GroupLimits) -> Result<(), HostError> {
    limit_cpus(group, limits.cpus)?;
    if let Some(memory) = limits.memory {
        limit_memory(group, memory)?;
    }
    match limits.weight {
        Some(weight) => weigh(group, weight.into()),
        None => Ok(()),
    }
}

fn limit_cpus(group: &Folder, cpus: Option<f64>) -> Result<(), HostError> {
    let quota = match cpus {
        None => "max".to_owned(),
        Some(cpus) if cpus.is_finite() => {
            let usec = (cpus * f64::from(CPU_PERIOD_USEC)).round();
            format!("{:.0}", usec.max(MIN_CPU_QUOTA_USEC))
        }
        Some(cpus) => {
            return Err(HostError::InvalidRequest(format!(
                "a limit of {cpus} CPUs is no number"
            )));
        }
    };
    let value = format!("{quota} {CPU_PERIOD_USEC}");
    group.set("cpu.max", &value, &value)
}

fn limit_memory(group: &Folder, memory: MemoryLimits) -> Result<(), HostError> {
    let page = rustix::param::page_size() as u64;
    for (file, bytes) in [
        ("memory.max", memory.max_bytes),
        ("memory.swap.max", memory.swap_max_bytes),
    ] {
        // The kernel keeps a memory limit in whole pages.
        let kept = (bytes / page * page).to_string();
        group.set(file, &bytes.to_string(), &kept)?;
    }
    group.set("memory.oom.group", "1", "1")
}

fn weigh(group: &Folder, weight: u64) -> Result<(), HostError> {
    let weight = weight.clamp(1, MAX_CPU_WEIGHT).to_string();
    group.set("cpu.weight", &weight, &weight)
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
    pub(crate) fn request_group(request: &str) -> Result<String, HostError> {
        let request = if is_plain(request) {
            request.to_owned()
        } else {
            digest(request)?
        };
        Ok(format!("{REQUEST_PREFIX}{request}"))
    }

    pub(crate) fn of(id: &LeafId) -> Result<Self, HostError> {
        let job = if is_plain(&id.job) && can_name_a_group(&id.job) {
            id.job.clone()
        } else {
            digest(&id.job)?
        };
        Ok(Self {
            request: Self::request_group(&id.request)?,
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
    if id.len() > MAX_HASHED_ID {
        return Err(HostError::InvalidName(id.to_owned()));
    }
    Ok(blake3::hash(id.as_bytes()).to_hex()[..32].to_owned())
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

    /// Writes a setting and reads it back, so that one the kernel did not take is never believed.
    /// `kept` is what the kernel shows once it has taken `value`.
    fn set(&self, file: &str, value: &str, kept: &str) -> Result<(), HostError> {
        self.write(file, value)?;
        let text = self.read(file)?.unwrap_or_default();
        let read = text.trim_end();
        if read == kept {
            Ok(())
        } else {
            Err(HostError::parse(
                self.path.join(file),
                format!("wrote {value:?} but read back {read:?}"),
            ))
        }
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
