//! systemd's file descriptor store (`sd_notify(3)`), which holds files open across a restart of
//! the service.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, IoSlice, Read as _};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd as _, BorrowedFd, IntoRawFd as _, OwnedFd};
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
use rustix::pipe::{PipeFlags, pipe_with};

use crate::shim::inherited;
use crate::spawn::keep_starting_file_limit;

/// The first passed descriptor (`SD_LISTEN_FDS_START`).
const FIRST_LISTEN_FD: i32 = 3;
/// 2048 names of this length, with separators, fit the 128 KiB of one environment string.
const MAX_NAME: usize = 26;
const BARRIER_LIMIT: Duration = Duration::from_secs(2);
const TOOL_LIMIT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum StoreFdError {
    /// A name is 1 to 26 characters of `[a-z0-9-]`.
    BadName,
    Full,
    Refused,
    /// Why it is not known whether the file is stored; to be treated as not stored.
    Unconfirmed(String),
    Send(io::Error),
}

impl fmt::Display for StoreFdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadName => f.write_str("not a name for a stored file"),
            Self::Full => f.write_str("systemd's file store is full"),
            Self::Refused => f.write_str("systemd did not keep the file"),
            Self::Unconfirmed(why) => write!(f, "systemd's file store is unconfirmed: {why}"),
            Self::Send(err) => write!(f, "cannot write to the notify socket: {err}"),
        }
    }
}

impl std::error::Error for StoreFdError {}

/// The file store of the service this process is the main process of.
#[derive(Debug)]
pub struct FdStore {
    socket: SocketAddr,
    capacity: u32,
    /// `None` when `PATH` has no `systemd-analyze`.
    tool: Option<PathBuf>,
}

impl FdStore {
    /// `None` unless the service has a notify socket and a file store.
    pub fn from_env(get: impl Fn(&str) -> Option<OsString>) -> Option<Self> {
        let socket = get("NOTIFY_SOCKET")?;
        let socket = match socket.as_bytes() {
            [b'@', name @ ..] => SocketAddr::from_abstract_name(name).ok()?,
            [b'/', ..] => SocketAddr::from_pathname(&socket).ok()?,
            _ => return None,
        };
        let capacity = get("FDSTORE")?.to_str()?.parse().ok().filter(|&n| n > 0)?;
        let path = get("PATH").unwrap_or_else(|| "/usr/bin".into());
        let tool = std::env::split_paths(&path)
            .map(|dir| dir.join("systemd-analyze"))
            .find(|tool| tool.is_file());
        Some(Self {
            socket,
            capacity,
            tool,
        })
    }

    pub fn capacity(&self) -> u32 {
        self.capacity
    }

    /// The program that confirms a stored file, when `PATH` does not have it.
    pub fn missing_tool(&self) -> Option<&'static str> {
        self.tool.is_none().then_some("systemd-analyze")
    }

    /// Succeeds only once systemd lists `name` with `inode`.
    pub fn store(&self, name: &str, fd: BorrowedFd<'_>, inode: u64) -> Result<(), StoreFdError> {
        check_name(name)?;
        // Secret memory cannot be polled, so systemd is told not to try.
        self.send(&format!("FDSTORE=1\nFDPOLL=0\nFDNAME={name}"), Some(fd))?;
        self.barrier()?;
        // The barrier shows that the message was read; a full store drops the file silently.
        let table = self.table()?;
        let entries = entries(&table)
            .ok_or_else(|| StoreFdError::Unconfirmed("unknown table from systemd".into()))?;
        if entries.contains(&(name, inode)) {
            Ok(())
        } else if entries.len() >= self.capacity as usize {
            Err(StoreFdError::Full)
        } else {
            Err(StoreFdError::Refused)
        }
    }

    pub fn remove(&self, name: &str) -> Result<(), StoreFdError> {
        check_name(name)?;
        self.send(&format!("FDSTOREREMOVE=1\nFDNAME={name}"), None)?;
        self.barrier()
    }

    pub fn notify_ready(&self) -> Result<(), StoreFdError> {
        self.send("READY=1", None)
    }

    fn send(&self, message: &str, fd: Option<BorrowedFd<'_>>) -> Result<(), StoreFdError> {
        let send = || -> io::Result<()> {
            let socket = UnixDatagram::unbound()?;
            socket.connect_addr(&self.socket)?;
            socket.set_write_timeout(Some(BARRIER_LIMIT))?;
            let fds: Vec<BorrowedFd<'_>> = fd.into_iter().collect();
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = SendAncillaryBuffer::new(&mut space);
            if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(&fds)) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            sendmsg(
                &socket,
                &[IoSlice::new(message.as_bytes())],
                &mut control,
                SendFlags::NOSIGNAL,
            )?;
            Ok(())
        };
        send().map_err(|err| match err.kind() {
            // The write timeout: the manager is not reading its socket.
            io::ErrorKind::WouldBlock => {
                StoreFdError::Unconfirmed("systemd took no message in time".into())
            }
            _ => StoreFdError::Send(err),
        })
    }

    /// Returns once systemd has read every message sent before this one.
    fn barrier(&self) -> Result<(), StoreFdError> {
        let unconfirmed =
            |err: Errno| StoreFdError::Unconfirmed(format!("barrier: {}", io::Error::from(err)));
        let (read, write) = pipe_with(PipeFlags::CLOEXEC).map_err(unconfirmed)?;
        // The message before this one is already queued, so its fate is unknown, not unsent.
        self.send("BARRIER=1", Some(write.as_fd()))
            .map_err(|err| match err {
                StoreFdError::Send(err) => StoreFdError::Unconfirmed(format!("barrier: {err}")),
                other => other,
            })?;
        drop(write);
        if wait_readable(read.as_fd(), Instant::now() + BARRIER_LIMIT).map_err(unconfirmed)? {
            Ok(())
        } else {
            Err(StoreFdError::Unconfirmed(
                "systemd did not answer the barrier in time".into(),
            ))
        }
    }

    /// What `systemd-analyze fdstore` prints for this process's unit.
    fn table(&self) -> Result<String, StoreFdError> {
        let failed = |why: String| StoreFdError::Unconfirmed(why);
        let tool = self
            .tool
            .as_ref()
            .ok_or_else(|| failed("systemd-analyze is not on PATH".into()))?;
        let unit = own_unit().ok_or_else(|| failed("this process is in no unit".into()))?;
        let mut command = Command::new(tool);
        command
            .args(["--user", "fdstore", &unit])
            .env("LC_ALL", "C")
            .env("SYSTEMD_COLORS", "0")
            // It would cut the columns to fit.
            .env_remove("COLUMNS")
            .env_remove("NOTIFY_SOCKET")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        keep_starting_file_limit(&mut command);
        let mut child = command
            .spawn()
            .map_err(|err| failed(format!("cannot run systemd-analyze: {err}")))?;
        let answer = answer_within(&mut child, Instant::now() + TOOL_LIMIT);
        if answer.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        answer.map_err(|why| failed(format!("systemd-analyze: {why}")))
    }
}

fn check_name(name: &str) -> Result<(), StoreFdError> {
    let allowed = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
    if (1..=MAX_NAME).contains(&name.len()) && name.bytes().all(allowed) {
        Ok(())
    } else {
        Err(StoreFdError::BadName)
    }
}

/// False when nothing can be read, and no other end has closed, by `deadline`.
fn wait_readable(fd: BorrowedFd<'_>, deadline: Instant) -> Result<bool, Errno> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let timeout = Timespec::try_from(left).map_err(|_| Errno::INVAL)?;
        match poll(&mut [PollFd::new(&fd, PollFlags::IN)], Some(&timeout)) {
            Err(Errno::INTR) => {}
            result => return Ok(result? > 0),
        }
    }
}

/// The child's output, read while it runs because a full store's table is larger than a pipe.
fn answer_within(child: &mut Child, deadline: Instant) -> Result<String, String> {
    const LATE: &str = "no answer in time";
    let mut stdout = child.stdout.take().ok_or("no output")?;
    let mut answer = Vec::new();
    let mut chunk = [0; 16 * 1024];
    loop {
        if !wait_readable(stdout.as_fd(), deadline).map_err(|err| err.to_string())? {
            return Err(LATE.into());
        }
        match stdout.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => answer.extend_from_slice(&chunk[..read]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err.to_string()),
        }
    }
    let status = loop {
        match child.try_wait().map_err(|err| err.to_string())? {
            Some(status) => break status,
            None if Instant::now() >= deadline => return Err(LATE.into()),
            None => thread::sleep(Duration::from_millis(5)),
        }
    };
    if !status.success() {
        return Err(status.to_string());
    }
    String::from_utf8(answer).map_err(|err| err.to_string())
}

/// The name and inode of each row, or `None` for text that is not the table. An empty store prints
/// nothing. Only the first four columns are read, since a path can hold spaces.
fn entries(table: &str) -> Option<Vec<(&str, u64)>> {
    let mut lines = table.lines().filter(|line| !line.trim().is_empty());
    let Some(header) = lines.next() else {
        return Some(Vec::new());
    };
    let columns = header.split_whitespace().take(4);
    if !columns.eq(["FDNAME", "TYPE", "DEVNO", "INODE"]) {
        return None;
    }
    lines
        .map(|line| {
            let mut columns = line.split_whitespace();
            Some((columns.next()?, columns.nth(2)?.parse().ok()?))
        })
        .collect()
}

/// The last part of this process's control group, which for a service is the unit's name.
fn own_unit() -> Option<String> {
    let groups = fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = groups.lines().find_map(|line| line.strip_prefix("0::"))?;
    let name = path.rsplit('/').next()?;
    (!name.is_empty()).then(|| name.to_owned())
}

/// The descriptors the service manager passed to process `pid`, with their names, each marked
/// close-on-exec. Gives nothing when the count and the names disagree. Call it once, before
/// anything else opens a descriptor, and then remove the variables.
pub fn take_listen_fds(pid: u32, get: impl Fn(&str) -> Option<OsString>) -> Vec<(String, OwnedFd)> {
    let text = |name: &str| get(name)?.into_string().ok();
    let number = |name: &str| text(name)?.parse::<u32>().ok();
    if number("LISTEN_PID") != Some(pid) {
        return Vec::new();
    }
    let count = number("LISTEN_FDS").unwrap_or_default() as usize;
    let names = text("LISTEN_FDNAMES").unwrap_or_default();
    let names: Vec<&str> = names.split(':').collect();
    let fds: Vec<OwnedFd> = (FIRST_LISTEN_FD..)
        .take(count)
        .map_while(|fd| inherited(fd).ok())
        .collect();
    if fds.len() != count || names.len() != count {
        // Left open: a count that is wrong cannot say which descriptors are safe to close.
        for fd in fds {
            let _ = fd.into_raw_fd();
        }
        return Vec::new();
    }
    names.into_iter().map(str::to_owned).zip(fds).collect()
}
