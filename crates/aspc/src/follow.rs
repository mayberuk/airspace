//! Prints a run's output from its log and feeds its input, for a daemon that hands over the files.

use std::io::{self, IsTerminal as _};
use std::os::fd::{AsFd, AsRawFd as _, BorrowedFd, OwnedFd};
use std::time::{Duration, Instant};

use airspace_host::{Channel, LogFollower};
use airspace_proto::{ExitCode, Message};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{FileType, Mode, OFlags, fstat, open, tell};
use rustix::io::{Errno, pread};
use rustix::net::{SendFlags, send, sockopt::set_socket_send_buffer_size};
use rustix::process::getpgrp;
use rustix::termios::tcgetpgrp;

use crate::Failure;
use crate::client::Conn;
use crate::output::print_err;

/// The longest wait between looks at the log, for a mount namespace where the watch fails.
const BACKSTOP: Duration = Duration::from_millis(250);
/// How long an interrupted client waits for a reader that takes nothing.
const STALL: Duration = Duration::from_secs(1);
/// With the socket's send buffer of the same size, which the kernel doubles, at most 64 KiB of
/// input is ever read ahead of the command's shim.
const FRAME: usize = 16 << 10;
/// POSIX's smallest `PIPE_BUF`: a writable pipe takes a write this short without waiting.
const SHORT_WRITE: usize = 512;
#[cfg(target_os = "linux")]
const SEND_FLAGS: SendFlags = SendFlags::DONTWAIT.union(SendFlags::NOSIGNAL);
#[cfg(not(target_os = "linux"))]
const SEND_FLAGS: SendFlags = SendFlags::DONTWAIT;

#[derive(Default)]
pub struct Follower {
    source: Option<Source>,
    chunk: Vec<u8>,
    written: usize,
    channel: Option<Channel>,
    /// Channels whose reader has gone, stdout first.
    closed: [bool; 2],
    sinks: [Option<Sink>; 2],
    input: Input,
    warned: bool,
}

struct Source {
    log: LogFollower,
    identity: [(u64, u64); 2],
    watch: Option<OwnedFd>,
    broken: bool,
}

#[derive(Default)]
struct Input {
    to: Option<OwnedFd>,
    /// Takes over only when `to` fails: it goes straight to the shim, so it outlives a daemon.
    next: Option<OwnedFd>,
    frame: Vec<u8>,
    sent: usize,
    ended: bool,
    /// How far a regular file was read, once it is known to be one.
    position: Option<u64>,
}

/// How to write to stdout or stderr without blocking. Their status flags are shared with every
/// process on the same pipe or terminal, so setting `O_NONBLOCK` there would race the others.
enum Sink {
    Socket,
    /// A non-blocking description of its own on the same pipe or terminal.
    Own(OwnedFd),
    /// The descriptor as it is, with the longest write to give it.
    Shared(usize),
}

impl Sink {
    fn open(output: BorrowedFd<'_>) -> Self {
        match fstat(output).map(|stat| FileType::from_raw_mode(stat.st_mode)) {
            Ok(FileType::Socket) => Self::Socket,
            Ok(FileType::Fifo | FileType::CharacterDevice) => {
                let path = format!("/proc/self/fd/{}", output.as_raw_fd());
                let flags = OFlags::WRONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
                open(path, flags, Mode::empty()).map_or(Self::Shared(SHORT_WRITE), Self::Own)
            }
            _ => Self::Shared(usize::MAX),
        }
    }

    fn write(&self, output: BorrowedFd<'_>, bytes: &[u8]) -> Result<usize, Errno> {
        match self {
            Self::Socket => send(output, bytes, SEND_FLAGS),
            Self::Own(own) => rustix::io::write(own, bytes),
            Self::Shared(limit) => rustix::io::write(output, &bytes[..bytes.len().min(*limit)]),
        }
    }
}

#[derive(Clone, Copy)]
enum Waiting {
    Socket,
    Output,
    Stdin,
    Input,
    Watch,
}

impl Follower {
    /// Takes the files of an `output` event. A later one must name the same files, so that the
    /// position already reached still means the same bytes.
    pub fn attach(
        &mut self,
        log: OwnedFd,
        index: OwnedFd,
        input: Option<OwnedFd>,
    ) -> Result<(), Failure> {
        let refused = |detail: String| Failure::new(ExitCode::OutcomeUnknown, detail);
        let identity = [identity(&log), identity(&index)];
        let [Ok(log_identity), Ok(index_identity)] = identity else {
            return Err(refused("cannot inspect the run's output files".into()));
        };
        let identity = [log_identity, index_identity];
        match &self.source {
            Some(source) if source.identity != identity => {
                return Err(refused(
                    "the daemon offered different output files after the rejoin".into(),
                ));
            }
            Some(_) => {}
            None => {
                self.source = Some(Source {
                    watch: watch(&index),
                    log: LogFollower::new(log, index),
                    identity,
                    broken: false,
                });
            }
        }
        if let Some(connection) = input {
            self.input.offer(connection);
        }
        Ok(())
    }

    /// Whether the log is in hand, so that printing needs no daemon.
    pub fn has_log(&self) -> bool {
        self.source.is_some()
    }

    pub fn incomplete(&mut self, detail: &str) {
        if !std::mem::replace(&mut self.warned, true) {
            print_err(format_args!("aspc: the output log is incomplete: {detail}"));
        }
    }

    /// The daemon's next message, printing output and passing input on while there is none.
    pub fn receive(&mut self, conn: &mut Conn) -> io::Result<Option<Message>> {
        loop {
            match conn.try_recv() {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if crate::interrupt::pending().is_some() {
                        return Err(io::Error::other("interrupted"));
                    }
                    self.idle(Some(conn.as_fd()), None);
                }
                received => return received,
            }
        }
    }

    /// Returns once `socket` is readable, `until` has passed or a signal is pending.
    pub fn idle(&mut self, socket: Option<BorrowedFd<'_>>, until: Option<Instant>) {
        loop {
            if self.step(socket, until)
                || until.is_some_and(|until| Instant::now() >= until)
                || crate::interrupt::pending().is_some()
            {
                return;
            }
        }
    }

    /// Prints what the log holds now. `limit` bounds it for a job that may still be writing.
    pub fn drain(&mut self, limit: Option<Duration>) {
        let end = limit.map(|limit| Instant::now() + limit);
        let mut progressed = Instant::now();
        while self.fill() {
            if end.is_some_and(|end| Instant::now() >= end)
                || (crate::interrupt::pending().is_some() && progressed.elapsed() >= STALL)
            {
                return;
            }
            let Some(channel) = self.pending() else {
                continue;
            };
            let ready = {
                let (stdout, stderr) = (io::stdout(), io::stderr());
                let output = match channel {
                    Channel::Stdout => stdout.as_fd(),
                    Channel::Stderr => stderr.as_fd(),
                };
                let mut fds = [PollFd::from_borrowed_fd(output, PollFlags::OUT)];
                matches!(poll(&mut fds, Some(&timespec(BACKSTOP))), Ok(1..))
            };
            if ready && self.write(channel) {
                progressed = Instant::now();
            }
        }
    }

    fn pending(&self) -> Option<Channel> {
        self.channel.filter(|_| self.written < self.chunk.len())
    }

    /// Loads the next bytes of the log once the last ones are written. False when there are none.
    fn fill(&mut self) -> bool {
        if self.pending().is_some() {
            return true;
        }
        let Some(source) = self.source.as_mut().filter(|source| !source.broken) else {
            return false;
        };
        self.written = 0;
        match source.log.next_chunk(&mut self.chunk) {
            Ok(Some(channel)) => {
                self.channel = Some(channel);
                if self.closed[slot(channel)] {
                    self.chunk.clear();
                }
                true
            }
            Ok(None) => false,
            Err(error) => {
                source.broken = true;
                self.incomplete(&error.to_string());
                false
            }
        }
    }

    /// Writes what it can of the pending bytes without blocking. False when nothing moved.
    fn write(&mut self, channel: Channel) -> bool {
        let (stdout, stderr) = (io::stdout(), io::stderr());
        let output = match channel {
            Channel::Stdout => stdout.as_fd(),
            Channel::Stderr => stderr.as_fd(),
        };
        let sink = self.sinks[slot(channel)].get_or_insert_with(|| Sink::open(output));
        match sink.write(output, &self.chunk[self.written..]) {
            Ok(written) => {
                self.written += written;
                written > 0
            }
            Err(Errno::AGAIN | Errno::INTR) => false,
            Err(_) => {
                self.closed[slot(channel)] = true;
                self.chunk.clear();
                true
            }
        }
    }

    /// One wait and whatever it makes possible. True when `socket` is readable.
    fn step(&mut self, socket: Option<BorrowedFd<'_>>, until: Option<Instant>) -> bool {
        let more = self.fill();
        let channel = self.pending();
        let (stdin, stdout, stderr) = (io::stdin(), io::stdout(), io::stderr());
        let mut fds = Vec::with_capacity(5);
        let mut kinds = Vec::with_capacity(5);
        let mut add = |fd, flags, kind| {
            fds.push(PollFd::from_borrowed_fd(fd, flags));
            kinds.push(kind);
        };
        if let Some(socket) = socket {
            add(socket, PollFlags::IN, Waiting::Socket);
        }
        if let Some(channel) = channel {
            let output = match channel {
                Channel::Stdout => stdout.as_fd(),
                Channel::Stderr => stderr.as_fd(),
            };
            add(output, PollFlags::OUT, Waiting::Output);
        }
        // Ahead of stdin: a failed send moves to the next connection, which these events are not about.
        if let Some(to) = &self.input.to {
            let flags = if self.input.unsent() {
                PollFlags::OUT
            } else {
                PollFlags::empty()
            };
            add(to.as_fd(), flags, Waiting::Input);
        }
        if self.input.wants_read() {
            add(stdin.as_fd(), PollFlags::IN, Waiting::Stdin);
        }
        if let Some(watch) = self
            .source
            .as_ref()
            .and_then(|source| source.watch.as_ref())
        {
            add(watch.as_fd(), PollFlags::IN, Waiting::Watch);
        }
        // Bytes dropped for a closed reader leave nothing to wait for, but more may follow them.
        let timeout = if more && channel.is_none() {
            Duration::ZERO
        } else {
            until.map_or(BACKSTOP, |until| {
                until
                    .saturating_duration_since(Instant::now())
                    .min(BACKSTOP)
            })
        };
        if poll(&mut fds, Some(&timespec(timeout))).is_err() {
            return false;
        }
        let ready: Vec<(Waiting, PollFlags)> = kinds
            .into_iter()
            .zip(&fds)
            .map(|(kind, fd)| (kind, fd.revents()))
            .filter(|(_, events)| !events.is_empty())
            .collect();
        drop(fds);
        let mut readable = false;
        for (kind, events) in ready {
            match kind {
                Waiting::Socket => readable = true,
                Waiting::Output => {
                    if let Some(channel) = channel {
                        self.write(channel);
                    }
                }
                Waiting::Stdin => self.input.read(stdin.as_fd()),
                Waiting::Input if events.intersects(PollFlags::HUP | PollFlags::ERR) => {
                    self.input.fail();
                }
                Waiting::Input => self.input.write(),
                Waiting::Watch => self.clear_watch(),
            }
        }
        readable
    }

    fn clear_watch(&self) {
        if let Some(watch) = self
            .source
            .as_ref()
            .and_then(|source| source.watch.as_ref())
        {
            let mut events = [0; 4096];
            while matches!(rustix::io::read(watch, &mut events), Ok(1..)) {}
        }
    }
}

impl Input {
    fn offer(&mut self, connection: OwnedFd) {
        // A larger buffer only lets more input run ahead of the command; failing to shrink it
        // costs nothing else.
        let _ = set_socket_send_buffer_size(&connection, FRAME);
        if self.to.is_none() {
            self.to = Some(connection);
        } else {
            self.next = Some(connection);
        }
    }

    fn unsent(&self) -> bool {
        self.sent < self.frame.len()
    }

    fn fail(&mut self) {
        self.to = self.next.take();
        if self.unsent() {
            self.sent = 0;
        }
    }

    /// A background job leaves its terminal alone: reading it would stop the whole client.
    fn wants_read(&self) -> bool {
        let stdin = io::stdin();
        self.to.is_some()
            && !self.ended
            && !self.unsent()
            && (!stdin.is_terminal() || tcgetpgrp(&stdin).map_or(true, |group| group == getpgrp()))
    }

    fn read(&mut self, stdin: BorrowedFd<'_>) {
        let mut bytes = [0; FRAME];
        // The caller shares the offset, as a loop does that reads the list of its commands here.
        self.position = self.position.or_else(|| file_offset(stdin));
        let read = match self.position {
            Some(position) => pread(stdin, &mut bytes, position),
            None => rustix::io::read(stdin, &mut bytes),
        };
        let read = match read {
            Ok(read) => read,
            Err(Errno::AGAIN | Errno::INTR) => return,
            Err(_) => 0,
        };
        self.position = self.position.map(|position| position + read as u64);
        self.ended = read == 0;
        self.frame.clear();
        self.frame
            .extend_from_slice(&u32::try_from(read).unwrap_or(0).to_le_bytes());
        self.frame.extend_from_slice(&bytes[..read]);
        self.sent = 0;
        self.write();
    }

    fn write(&mut self) {
        let Some(to) = &self.to else { return };
        if !self.unsent() {
            return;
        }
        match send(to, &self.frame[self.sent..], SEND_FLAGS) {
            Ok(sent) => self.sent += sent,
            Err(Errno::AGAIN | Errno::INTR) => {}
            Err(_) => self.fail(),
        }
    }
}

fn file_offset(stdin: BorrowedFd<'_>) -> Option<u64> {
    let stat = fstat(stdin).ok()?;
    (FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile)
        .then(|| tell(stdin).ok())
        .flatten()
}

fn slot(channel: Channel) -> usize {
    match channel {
        Channel::Stdout => 0,
        Channel::Stderr => 1,
    }
}

fn identity(file: &OwnedFd) -> io::Result<(u64, u64)> {
    let stat = fstat(file)?;
    #[allow(clippy::useless_conversion)]
    Ok((u64::from(stat.st_dev), u64::from(stat.st_ino)))
}

#[cfg(target_os = "linux")]
fn watch(index: &OwnedFd) -> Option<OwnedFd> {
    use rustix::fs::inotify;

    let watch =
        inotify::init(inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC).ok()?;
    let path = format!("/proc/self/fd/{}", index.as_raw_fd());
    inotify::add_watch(&watch, path, inotify::WatchFlags::MODIFY).ok()?;
    Some(watch)
}

#[cfg(not(target_os = "linux"))]
fn watch(_: &OwnedFd) -> Option<OwnedFd> {
    None
}

fn timespec(duration: Duration) -> Timespec {
    Timespec {
        tv_sec: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: duration.subsec_nanos().into(),
    }
}
