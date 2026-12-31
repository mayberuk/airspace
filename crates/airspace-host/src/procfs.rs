use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use airspace_model::{CpuList, HostFacts};

use crate::traits::{CpuTimes, HostError, MemInfo, Pressure, PsiLine, PsiReading, SessionUsage};

/// The `/proc` clock-tick unit (`USER_HZ`), fixed at 100 by the kernel ABI on every architecture
/// airspace targets; rustix's `clock_ticks_per_second` sits behind a feature this crate lacks.
const USER_HZ: u64 = 100;
const USEC_PER_TICK: u64 = 1_000_000 / USER_HZ;

#[derive(Clone, Debug)]
pub(crate) struct ProcFs {
    proc_root: PathBuf,
    sys_root: PathBuf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PidStat {
    pub zombie: bool,
    pub pgrp: u32,
    pub session: u32,
    pub cpu_ticks: u64,
    pub starttime: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PidMemory {
    pub rss_kib: u64,
    pub hwm_kib: u64,
}

impl ProcFs {
    pub fn new(proc_root: impl Into<PathBuf>, sys_root: impl Into<PathBuf>) -> Self {
        Self {
            proc_root: proc_root.into(),
            sys_root: sys_root.into(),
        }
    }

    pub fn facts(&self) -> Result<HostFacts, HostError> {
        let hostname = self.proc_root.join("sys/kernel/hostname");
        let name = read(&hostname)?.trim().to_owned();
        let cpus = self.cpu_times()?;
        let threads = u32::try_from(cpus.len())
            .map_err(|_| HostError::parse(self.proc_root.join("stat"), "too many CPUs"))?;
        Ok(HostFacts {
            name,
            threads,
            mem_total: self.meminfo()?.total,
            l3_cpu0: self.l3_cpu0()?,
        })
    }

    pub fn cpu_times(&self) -> Result<BTreeMap<u32, CpuTimes>, HostError> {
        let path = self.proc_root.join("stat");
        parse_cpu_times(&read(&path)?).map_err(|detail| HostError::parse(&path, detail))
    }

    pub fn meminfo(&self) -> Result<MemInfo, HostError> {
        let path = self.proc_root.join("meminfo");
        parse_meminfo(&read(&path)?).map_err(|detail| HostError::parse(&path, detail))
    }

    pub fn group_meminfo(&self, group: Option<&str>) -> Option<MemInfo> {
        let own;
        let group = if let Some(group) = group {
            group
        } else {
            own = fs::read_to_string(self.proc_root.join("self/cgroup")).ok()?;
            own.lines().find_map(|line| line.strip_prefix("0::"))?
        };
        let mount = self.sys_root.join("fs/cgroup");
        mount
            .join(group.trim_start_matches('/'))
            .ancestors()
            .take_while(|folder| folder.starts_with(&mount))
            .filter_map(group_room)
            .min_by(|a, b| {
                let share = |of: &MemInfo, limit: u64| u128::from(of.available) * u128::from(limit);
                share(a, b.total).cmp(&share(b, a.total))
            })
    }

    /// The disk readings are only advice, so one that cannot be read is absent and never costs
    /// the others.
    pub fn pressure(&self) -> Result<Pressure, HostError> {
        Ok(Pressure {
            memory: self.psi("memory")?,
            cpu: self.psi("cpu")?,
            io: self.psi("io").unwrap_or_default(),
            blocked_tasks: fs::read_to_string(self.proc_root.join("stat"))
                .ok()
                .and_then(|text| parse_blocked_tasks(&text)),
        })
    }

    fn psi(&self, resource: &str) -> Result<PsiReading, HostError> {
        let path = self.proc_root.join("pressure").join(resource);
        match fs::read_to_string(&path) {
            Ok(text) => parse_psi(&text).map_err(|detail| HostError::parse(&path, detail)),
            Err(err) if psi_absent(&err) => Ok(PsiReading::default()),
            Err(err) => Err(HostError::io(path, err)),
        }
    }

    pub fn boot_id(&self) -> Result<String, HostError> {
        let path = self.proc_root.join("sys/kernel/random/boot_id");
        Ok(read(&path)?.trim().to_owned())
    }

    pub fn pid_stat(&self, pid: u32) -> Result<Option<PidStat>, HostError> {
        let path = self.proc_root.join(pid.to_string()).join("stat");
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if process_gone(&err) => return Ok(None),
            Err(err) => return Err(HostError::io(path, err)),
        };
        parse_pid_stat(&text)
            .map(Some)
            .ok_or_else(|| HostError::parse(path, "malformed process stat line"))
    }

    pub fn pid_memory(&self, pid: u32) -> Option<PidMemory> {
        let path = self.proc_root.join(pid.to_string()).join("status");
        fs::read_to_string(path)
            .ok()
            .map(|text| parse_pid_memory(&text))
    }

    /// Processes vanish while the tree is walked, so one that cannot be read is skipped.
    fn processes(&self) -> Result<Vec<(u32, PidStat)>, HostError> {
        let entries =
            fs::read_dir(&self.proc_root).map_err(|err| HostError::io(&self.proc_root, err))?;
        let mut processes = Vec::new();
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            if let Ok(Some(stat)) = self.pid_stat(pid) {
                processes.push((pid, stat));
            }
        }
        Ok(processes)
    }

    pub fn session_members(&self, sid: u32) -> Result<Vec<(u32, PidStat)>, HostError> {
        let mut members = self.processes()?;
        members.retain(|(_, stat)| stat.session == sid);
        Ok(members)
    }

    /// Walks the tree once for all of them: with a walk for each, 30 jobs take longer than the
    /// time between two samples.
    pub fn sessions_cpu(&self, sids: &BTreeSet<u32>) -> Result<BTreeMap<u32, u64>, HostError> {
        let mut used = BTreeMap::new();
        if sids.is_empty() {
            return Ok(used);
        }
        for (_, stat) in self.processes()? {
            if sids.contains(&stat.session) {
                *used.entry(stat.session).or_default() += stat.cpu_ticks * USEC_PER_TICK;
            }
        }
        Ok(used)
    }

    pub fn session_usage(&self, sid: u32) -> Result<SessionUsage, HostError> {
        let mut usage = SessionUsage::default();
        for (pid, stat) in self.session_members(sid)? {
            let memory = self.pid_memory(pid).unwrap_or_default();
            usage.processes += 1;
            usage.rss_bytes += memory.rss_kib * 1024;
            usage.cpu_usec += stat.cpu_ticks * USEC_PER_TICK;
        }
        Ok(usage)
    }

    fn l3_cpu0(&self) -> Result<CpuList, HostError> {
        let cache = self.sys_root.join("devices/system/cpu/cpu0/cache");
        let Ok(entries) = fs::read_dir(&cache) else {
            return Ok(CpuList::default());
        };
        let mut indexes: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("index"))
            })
            .collect();
        indexes.sort();
        for index in indexes {
            let level = fs::read_to_string(index.join("level")).unwrap_or_default();
            if level.trim() == "3" {
                let path = index.join("shared_cpu_list");
                return CpuList::parse(&read(&path)?)
                    .map_err(|err| HostError::parse(&path, err.to_string()));
            }
        }
        Ok(CpuList::default())
    }
}

/// Raises the `oom_score_adj` of `process`, a pid or `self`, to `adj`, and never lowers it. A
/// process that has ended is not an error.
pub(crate) fn raise_oom_score(process: &str, adj: i32) -> Result<(), HostError> {
    let path = Path::new("/proc").join(process).join("oom_score_adj");
    let raised = fs::read_to_string(&path).and_then(|text| {
        if text.trim().parse::<i32>().is_ok_and(|score| score >= adj) {
            return Ok(());
        }
        fs::write(&path, adj.to_string())
    });
    match raised {
        Err(err) if !process_gone(&err) => Err(HostError::io(path, err)),
        _ => Ok(()),
    }
}

fn parse_blocked_tasks(stat: &str) -> Option<u32> {
    let line = stat
        .lines()
        .find_map(|line| line.strip_prefix("procs_blocked "))?;
    line.trim().parse().ok()
}

fn read(path: &Path) -> Result<String, HostError> {
    fs::read_to_string(path).map_err(|err| HostError::io(path, err))
}

fn psi_absent(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound
        || err.raw_os_error() == Some(rustix::io::Errno::OPNOTSUPP.raw_os_error())
}

fn process_gone(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound
        || err.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error())
}

fn parse_cpu_times(text: &str) -> Result<BTreeMap<u32, CpuTimes>, String> {
    let mut cpus = BTreeMap::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("cpu") else {
            continue;
        };
        if rest.starts_with(char::is_whitespace) {
            continue;
        }
        let mut fields = rest.split_ascii_whitespace();
        let id = fields
            .next()
            .and_then(|id| id.parse::<u32>().ok())
            .ok_or_else(|| format!("bad CPU line {line:?}"))?;
        let values = fields
            .take(8)
            .map(str::parse::<u64>)
            .collect::<Result<Vec<u64>, _>>()
            .map_err(|_| format!("bad CPU line {line:?}"))?;
        if values.len() < 4 {
            return Err(format!("short CPU line {line:?}"));
        }
        let field = |index: usize| values.get(index).copied().unwrap_or(0);
        cpus.insert(
            id,
            CpuTimes {
                user: field(0),
                nice: field(1),
                system: field(2),
                idle: field(3),
                iowait: field(4),
                irq: field(5),
                softirq: field(6),
                steal: field(7),
            },
        );
    }
    if cpus.is_empty() {
        return Err("no per-CPU lines".into());
    }
    Ok(cpus)
}

fn parse_meminfo(text: &str) -> Result<MemInfo, String> {
    let field = |key: &str| -> Result<u64, String> {
        let line = text
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))
            .ok_or_else(|| format!("missing {key}"))?;
        line.trim()
            .strip_suffix("kB")
            .and_then(|value| value.trim().parse::<u64>().ok())
            .and_then(|kib| kib.checked_mul(1024))
            .ok_or_else(|| format!("bad {key} value {line:?}"))
    };
    Ok(MemInfo {
        total: field("MemTotal")?,
        available: field("MemAvailable")?,
    })
}

/// `None` for a group without a limit, whose files hold the word `max`.
fn group_room(folder: &Path) -> Option<MemInfo> {
    let read = |file: &str| fs::read_to_string(folder.join(file)).ok();
    let bytes = |file| read(file)?.trim().parse::<u64>().ok();
    let limits = [bytes("memory.max"), bytes("memory.high")];
    let limit = limits.into_iter().flatten().min()?;
    let stat = read("memory.stat")?;
    let cache: u64 = stat
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(name, _)| matches!(*name, "active_file" | "inactive_file"))
        .filter_map(|(_, bytes)| bytes.parse::<u64>().ok())
        .sum();
    let used = bytes("memory.current")?.saturating_sub(cache);
    Some(MemInfo {
        total: limit,
        available: limit.saturating_sub(used),
    })
}

fn parse_psi(text: &str) -> Result<PsiReading, String> {
    let mut reading = PsiReading::default();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let mut parts = line.split_ascii_whitespace();
        let kind = parts.next().unwrap_or_default();
        let mut values = BTreeMap::new();
        for part in parts {
            let (key, value) = part
                .split_once('=')
                .ok_or_else(|| format!("bad pressure field {part:?}"))?;
            values.insert(key, value);
        }
        let float = |key: &str| -> Result<f64, String> {
            values
                .get(key)
                .and_then(|value| value.parse::<f64>().ok())
                .ok_or_else(|| format!("missing or bad {key} in {line:?}"))
        };
        let parsed = PsiLine {
            avg10: float("avg10")?,
            avg60: float("avg60")?,
            avg300: float("avg300")?,
            total_us: values
                .get("total")
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or_else(|| format!("missing or bad total in {line:?}"))?,
        };
        match kind {
            "some" => reading.some = Some(parsed),
            "full" => reading.full = Some(parsed),
            other => return Err(format!("unknown pressure line kind {other:?}")),
        }
    }
    Ok(reading)
}

/// The command name in field 2 may hold spaces and parentheses, so fields are counted from the
/// last `)`.
fn parse_pid_stat(text: &str) -> Option<PidStat> {
    let after = &text[text.rfind(')')? + 1..];
    let fields: Vec<&str> = after.split_ascii_whitespace().collect();
    let field = |number: usize| fields.get(number - 3)?.parse::<u64>().ok();
    let pid_field = |number: usize| u32::try_from(field(number)?).ok();
    Some(PidStat {
        zombie: *fields.first()? == "Z",
        pgrp: pid_field(5)?,
        session: pid_field(6)?,
        // Fields 16 and 17 gain an exited child only as it is reaped, so a sum over live
        // processes holds each time once.
        cpu_ticks: field(14)? + field(15)? + field(16)? + field(17)?,
        starttime: field(22)?,
    })
}

fn parse_pid_memory(text: &str) -> PidMemory {
    let kib = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))
            .and_then(|value| value.trim().strip_suffix("kB")?.trim().parse::<u64>().ok())
            .unwrap_or(0)
    };
    PidMemory {
        rss_kib: kib("VmRSS"),
        hwm_kib: kib("VmHWM"),
    }
}
