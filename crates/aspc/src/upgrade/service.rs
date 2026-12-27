//! The user manager, the job groups and the process table, as far as a switch needs them.

use std::ffi::OsStr;
use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{fs, thread};

use rustix::io::Errno;

/// systemd gives a service 90 s to stop before it kills it.
const STOP_LIMIT: Duration = Duration::from_secs(100);
const CHANGE_LIMIT: Duration = Duration::from_secs(60);
const QUERY_LIMIT: Duration = Duration::from_secs(10);

pub trait Service {
    fn stop(&self, unit: &str) -> Result<(), String>;
    fn start(&self, unit: &str) -> Result<(), String>;
    fn restart(&self, unit: &str) -> Result<(), String>;
    /// Acts on every service of the account.
    fn reload(&self) -> Result<(), String>;
    fn main_pid(&self, unit: &str) -> Result<Option<u32>, String>;
    /// One property of a unit, empty when it is not set.
    fn show(&self, unit: &str, property: &str) -> Result<String, String>;
    /// Whether a process is left in or below a group. One that does not exist is empty.
    fn populated(&self, group: &str) -> Result<bool, String>;
    /// The processes in and below a group, with their command names but never their arguments,
    /// which can hold secrets.
    fn processes(&self, group: &str) -> Vec<(u32, String)>;
}

/// The account's own systemd, asked through `systemctl --user`.
pub struct Systemd {
    /// Where `ControlGroup` paths start.
    pub mount: PathBuf,
}

impl Systemd {
    fn ask(args: &[&str], limit: Duration) -> Result<String, String> {
        // Its own group, so that Ctrl-C cannot cut a stop or a start short.
        let mut child = Command::new("systemctl")
            .arg("--user")
            .args(args)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(|error| format!("systemctl: {error}"))?;
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if started.elapsed() < limit => thread::sleep(Duration::from_millis(10)),
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("systemctl {} took over {limit:?}", args[0]));
                }
                Err(error) => return Err(format!("systemctl: {error}")),
            }
        };
        let mut text = String::new();
        let read = if status.success() {
            child
                .stdout
                .take()
                .map(|mut out| out.read_to_string(&mut text))
        } else {
            child
                .stderr
                .take()
                .map(|mut err| err.read_to_string(&mut text))
        };
        match read {
            Some(Err(error)) => Err(format!("systemctl: {error}")),
            _ if status.success() => Ok(text),
            _ => Err(format!("systemctl {}: {status}: {}", args[0], text.trim())),
        }
    }

    /// A version that crashes at once uses up the unit's allowed starts, and systemd would then
    /// refuse to start the previous one too. Fails for a unit that was never loaded.
    fn allow_starts(unit: &str) {
        let _ = Self::ask(&["reset-failed", "--", unit], QUERY_LIMIT);
    }

    fn folder(&self, group: &str) -> PathBuf {
        self.mount.join(group.trim_start_matches('/'))
    }
}

impl Service for Systemd {
    fn stop(&self, unit: &str) -> Result<(), String> {
        Self::ask(&["stop", "--", unit], STOP_LIMIT).map(drop)
    }

    fn start(&self, unit: &str) -> Result<(), String> {
        Self::allow_starts(unit);
        Self::ask(&["start", "--", unit], CHANGE_LIMIT).map(drop)
    }

    fn restart(&self, unit: &str) -> Result<(), String> {
        Self::allow_starts(unit);
        Self::ask(&["restart", "--", unit], STOP_LIMIT + CHANGE_LIMIT).map(drop)
    }

    fn reload(&self) -> Result<(), String> {
        Self::ask(&["daemon-reload"], CHANGE_LIMIT).map(drop)
    }

    fn main_pid(&self, unit: &str) -> Result<Option<u32>, String> {
        let text = self.show(unit, "MainPID")?;
        let pid: u32 = text
            .parse()
            .map_err(|_| format!("MainPID of {unit} is {text:?}"))?;
        Ok((pid != 0).then_some(pid))
    }

    fn show(&self, unit: &str, property: &str) -> Result<String, String> {
        Self::ask(
            &["show", "-p", property, "--value", "--", unit],
            QUERY_LIMIT,
        )
        .map(|text| text.trim_end_matches('\n').to_owned())
    }

    fn populated(&self, group: &str) -> Result<bool, String> {
        let events = self.folder(group).join("cgroup.events");
        let text = match fs::read_to_string(&events) {
            Ok(text) => text,
            Err(error) if is_gone(&error) => return Ok(false),
            Err(error) => return Err(format!("{}: {error}", events.display())),
        };
        match text
            .lines()
            .find_map(|line| line.strip_prefix("populated "))
        {
            Some("0") => Ok(false),
            Some("1") => Ok(true),
            _ => Err(format!("{} does not say populated", events.display())),
        }
    }

    fn processes(&self, group: &str) -> Vec<(u32, String)> {
        let mut found = Vec::new();
        let mut folders = vec![self.folder(group)];
        while let Some(folder) = folders.pop() {
            let procs = fs::read_to_string(folder.join("cgroup.procs")).unwrap_or_default();
            for pid in procs.lines().filter_map(|line| line.parse::<u32>().ok()) {
                if let Ok(name) = fs::read_to_string(format!("/proc/{pid}/comm")) {
                    found.push((pid, name.trim_end().to_owned()));
                }
            }
            let below = fs::read_dir(&folder).into_iter().flatten().flatten();
            folders.extend(
                below
                    .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                    .map(|entry| entry.path()),
            );
        }
        found.sort();
        found
    }
}

/// Reading a control file while its group is removed gives `NODEV`.
fn is_gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
        || error.raw_os_error() == Some(Errno::NODEV.raw_os_error())
}

/// The process table. Tests give a folder laid out like `/proc`.
pub struct Processes {
    pub root: PathBuf,
}

impl Processes {
    fn folder(&self, pid: u32) -> PathBuf {
        self.root.join(pid.to_string())
    }

    pub fn boot_id(&self) -> Option<String> {
        let text = fs::read_to_string(self.root.join("sys/kernel/random/boot_id")).ok()?;
        Some(text.trim().to_owned())
    }

    pub fn exe(&self, pid: u32) -> Option<PathBuf> {
        fs::read_link(self.folder(pid).join("exe")).ok()
    }

    /// The running program itself, also when its file was replaced since.
    pub fn open_exe(&self, pid: u32) -> io::Result<fs::File> {
        fs::File::open(self.folder(pid).join("exe"))
    }

    /// Each live process with its parent. One that has exited and waits to be reaped is left out.
    fn parents(&self) -> Vec<(u32, u32)> {
        let entries = fs::read_dir(&self.root).into_iter().flatten().flatten();
        entries
            .filter_map(|entry| {
                let pid = entry.file_name().to_str()?.parse().ok()?;
                let stat = fs::read_to_string(entry.path().join("stat")).ok()?;
                // The command name is in brackets and can itself hold a bracket.
                let (_, fields) = stat.rsplit_once(") ")?;
                let mut fields = fields.split(' ');
                if matches!(fields.next()?, "Z" | "X") {
                    return None;
                }
                Some((pid, fields.next()?.parse().ok()?))
            })
            .collect()
    }

    /// One live child of `pid` with its program name, never its arguments, which can hold secrets.
    pub fn child(&self, pid: u32) -> Option<(u32, String)> {
        let parents = self.parents();
        let child = parents
            .iter()
            .filter(|(_, parent)| *parent == pid)
            .map(|(child, _)| *child)
            .min()?;
        let name = fs::read_to_string(self.folder(child).join("comm")).unwrap_or_default();
        Some((child, name.trim_end().to_owned()))
    }

    /// The connections of the daemon that bound `socket`, accepted or still waiting, or `None`
    /// when its listener is not in the table. The kernel shows both under the address the
    /// listener was bound to, whatever its file is called now.
    pub fn connections(&self, socket: &Path) -> Option<usize> {
        const LISTENING: u32 = 0x0001_0000;
        let table = fs::read(self.root.join("net/unix")).ok()?;
        let mut listening = false;
        let mut connections = 0;
        for line in table.split(|byte| *byte == b'\n').skip(1) {
            let Some((fields, path)) = unix_row(line) else {
                continue;
            };
            if path != socket.as_os_str() {
                continue;
            }
            if u32::from_str_radix(fields, 16).is_ok_and(|flags| flags & LISTENING != 0) {
                listening = true;
            } else {
                connections += 1;
            }
        }
        listening.then_some(connections)
    }

    /// The commands that `aspc run` started itself because no daemon answered: each such client
    /// of this user with the program it runs. A client that a daemon serves has no child process,
    /// and one inside a job sits in that job's group.
    pub fn direct_runs(&self, units: [&str; 2]) -> Vec<(u32, String)> {
        let parents = self.parents();
        let mut found: Vec<(u32, String)> = parents
            .iter()
            .filter(|(pid, _)| self.is_own_run(*pid) && !self.in_a_job(*pid, units))
            .filter_map(|(pid, _)| {
                parents
                    .iter()
                    .filter(|(_, parent)| parent == pid)
                    .filter(|(child, _)| self.args(*child).get(1).is_none_or(|arg| arg != OBSERVER))
                    .find_map(|(child, _)| {
                        let name = fs::read_to_string(self.folder(*child).join("comm")).ok()?;
                        Some((*pid, name.trim_end().to_owned()))
                    })
            })
            .collect();
        found.sort();
        found
    }

    fn args(&self, pid: u32) -> Vec<String> {
        let bytes = fs::read(self.folder(pid).join("cmdline")).unwrap_or_default();
        bytes
            .split(|byte| *byte == 0)
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect()
    }

    fn is_own_run(&self, pid: u32) -> bool {
        let own = self
            .folder(pid)
            .metadata()
            .is_ok_and(|metadata| metadata.uid() == airspace_host::user_id());
        let args = self.args(pid);
        let Some((program, rest)) = args.split_first() else {
            return false;
        };
        let mut rest = rest.iter();
        let mut verb = rest.next();
        while let Some(option) = verb.filter(|arg| arg.starts_with('-')) {
            if option == "--socket" {
                rest.next();
            }
            verb = rest.next();
        }
        own && Path::new(program).file_name() == Some(OsStr::new("aspc"))
            && verb.is_some_and(|verb| verb == "run")
    }

    fn in_a_job(&self, pid: u32, units: [&str; 2]) -> bool {
        let text = fs::read_to_string(self.folder(pid).join("cgroup")).unwrap_or_default();
        text.lines()
            .filter_map(|line| line.strip_prefix("0::"))
            .any(|group| {
                units
                    .iter()
                    .any(|unit| group.contains(&format!("/{unit}/jobs/")))
            })
    }
}

/// What a direct run under a terminal starts beside its command.
const OBSERVER: &str = "__tty_observer";

/// The flags and the path of one row of `/proc/net/unix`. The path is the rest of the line, as it
/// can hold spaces.
fn unix_row(line: &[u8]) -> Option<(&str, &OsStr)> {
    const FLAGS: usize = 3;
    const INODE: usize = 6;
    let mut flags = None;
    let mut rest = line;
    for column in 0..=INODE {
        let start = rest.iter().position(|byte| *byte != b' ')?;
        rest = &rest[start..];
        let end = rest.iter().position(|byte| *byte == b' ')?;
        if column == FLAGS {
            flags = std::str::from_utf8(&rest[..end]).ok();
        }
        rest = &rest[end..];
    }
    Some((flags?, OsStr::from_bytes(rest.strip_prefix(b" ")?)))
}
