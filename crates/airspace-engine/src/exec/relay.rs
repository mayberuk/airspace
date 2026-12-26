use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Write as _};
use std::os::fd::{AsFd, AsRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use airspace_host::{Channel, HostError, LogFollower, connect_input};
use airspace_model::RequestId;
use airspace_proto::{Message, Response};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{MemfdFlags, OFlags, fcntl_getfl, fcntl_setfl, memfd_create};
use rustix::io::Errno;

use crate::Stdio;

const CHUNK: usize = 4096;
const ROUNDS: usize = 64;
/// The most that [`LogFollower::next_chunk`] gives at once.
const LOG_CHUNK: usize = 64 << 10;
/// Output read from the log that a slow client has not taken yet.
const MAX_UNWRITTEN: usize = 1 << 20;
/// More than an input connection holds, so once this much was sent the shim has read some of it,
/// which it does only for a command that runs.
const MAX_UNREAD: usize = 256 << 10;

/// What a client reads a run's output from.
#[derive(Debug)]
pub struct FollowFiles {
    pub log: OwnedFd,
    pub index: OwnedFd,
    /// Takes the frames described at [`airspace_host::connect_input`].
    pub input: Option<OwnedFd>,
}

pub(crate) struct OutputFiles {
    log: OwnedFd,
    index: OwnedFd,
}

impl OutputFiles {
    pub(crate) fn open(log: &Path) -> io::Result<Self> {
        let index = match File::open(index_path(log)) {
            Ok(index) => index,
            Err(error) if error.kind() == io::ErrorKind::NotFound => whole_log_index(log)?,
            Err(error) => return Err(error),
        };
        Ok(Self {
            log: File::open(log)?.into(),
            index: index.into(),
        })
    }

    fn share(&self, input: Option<OwnedFd>) -> io::Result<FollowFiles> {
        Ok(FollowFiles {
            log: self.log.try_clone()?,
            index: self.index.try_clone()?,
            input,
        })
    }
}

pub(crate) fn index_path(log: &Path) -> PathBuf {
    log.with_extension("idx")
}

/// A log without an index was written by a daemon that has since ended, so it does not grow. One
/// record credits all of it to stdout.
fn whole_log_index(log: &Path) -> io::Result<File> {
    let length = log.metadata()?.len();
    let mut index = File::from(memfd_create("airspace-index", MemfdFlags::CLOEXEC)?);
    if length > 0 {
        let mut record = [0; 16];
        record[0] = 1;
        record[8..].copy_from_slice(&length.to_le_bytes());
        index.write_all(&record)?;
    }
    File::open(format!("/proc/self/fd/{}", index.as_raw_fd()))
}

/// The run a client is attached to.
#[derive(Clone, Copy)]
pub(crate) struct RunOf<'a> {
    pub(crate) id: &'a RequestId,
    pub(crate) job: &'a str,
}

/// One attached client. The first one that wants input has it.
pub(crate) struct Client {
    pub(crate) id: u64,
    /// `None` for a submission whose events nobody has asked for yet.
    pub(crate) events: Option<Sender<Message>>,
    /// Whether the request is detached once this client leaves.
    pub(crate) counted: bool,
    pub(crate) output: Output,
}

pub(crate) enum Output {
    /// The client gets events only.
    None,
    /// The descriptors of a client whose run has not started.
    Waiting(Stdio),
    Relayed(Box<Relay>),
    Followed(Follow),
}

pub(crate) struct Follow {
    to: Sender<FollowFiles>,
    files: Option<OutputFiles>,
    input: FollowInput,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum FollowInput {
    Wanted,
    Given,
    Refused,
}

impl Follow {
    pub(crate) fn new(to: Sender<FollowFiles>) -> Self {
        Self {
            to,
            files: None,
            input: FollowInput::Wanted,
        }
    }
}

impl Client {
    pub(crate) fn send(&self, message: Message) -> bool {
        self.events
            .as_ref()
            .is_some_and(|events| events.send(message).is_ok())
    }

    pub(crate) fn takes_output(&self) -> bool {
        !matches!(self.output, Output::None)
    }

    pub(crate) fn follows(&self) -> bool {
        matches!(self.output, Output::Followed(_))
    }

    pub(crate) fn needs_files(&self) -> bool {
        match &self.output {
            Output::None | Output::Relayed(_) => false,
            Output::Waiting(_) => true,
            Output::Followed(follow) => follow.files.is_none(),
        }
    }

    /// Starts the output of a run whose files exist now.
    pub(crate) fn start(&mut self, run: RunOf<'_>, files: OutputFiles) -> io::Result<()> {
        match std::mem::replace(&mut self.output, Output::None) {
            Output::Waiting(stdio) => {
                self.output = Output::Relayed(Box::new(Relay::new(stdio, files)));
            }
            Output::Followed(mut follow) => {
                let shared = files.share(None)?;
                follow.files = Some(files);
                self.hand_over(&follow, run, shared);
                self.output = Output::Followed(follow);
            }
            output => self.output = output,
        }
        Ok(())
    }

    /// The files go first, so that whoever reads the event finds them.
    fn hand_over(&self, follow: &Follow, run: RunOf<'_>, files: FollowFiles) {
        let input = files.input.is_some();
        let _ = follow.to.send(files);
        self.send(Message::Response(Response::Output {
            id: run.id.to_string(),
            job: run.job.into(),
            input,
        }));
    }

    /// The command has ended, so its log is complete and it takes no more input.
    pub(crate) fn finish(&mut self) {
        if let Output::Relayed(relay) = &mut self.output {
            relay.finishing = true;
        }
    }

    /// The command did not run after all and another shim will be started for it.
    pub(crate) fn relaunch(&mut self) {
        match &mut self.output {
            Output::Relayed(relay) => relay.input.reset(),
            Output::Followed(follow) => follow.input = FollowInput::Wanted,
            Output::None | Output::Waiting(_) => {}
        }
    }

    /// Closes the descriptors of a run whose command never ran. No job is left to pump them, so the
    /// client could not otherwise be answered.
    pub(crate) fn abandon(&mut self) {
        if let Output::Relayed(_) = self.output {
            self.output = Output::None;
        }
    }

    /// Whether a finished run's client has all its output.
    pub(crate) fn drained(&self) -> bool {
        match &self.output {
            Output::Relayed(relay) => relay.drained(),
            _ => true,
        }
    }

    fn pump(&mut self, run: RunOf<'_>, input: Option<&InputSocket<'_>>) -> bool {
        match &mut self.output {
            Output::Relayed(relay) => relay.pump(input).unwrap_or_else(|_| {
                self.output = Output::None;
                true
            }),
            Output::Followed(follow) if follow.input == FollowInput::Wanted => {
                let Some(input) = input.filter(|input| (input.command_entered)()) else {
                    return false;
                };
                let connection = match connect(input.path) {
                    Ok(Some(connection)) => connection,
                    Ok(None) => return false,
                    Err(_) => {
                        follow.input = FollowInput::Refused;
                        return true;
                    }
                };
                let shared = follow
                    .files
                    .as_ref()
                    .and_then(|files| files.share(Some(connection)).ok());
                follow.input = if shared.is_some() {
                    FollowInput::Given
                } else {
                    FollowInput::Refused
                };
                if let (Some(files), Output::Followed(follow)) = (shared, &self.output) {
                    self.hand_over(follow, run, files);
                }
                true
            }
            _ => false,
        }
    }

    /// Adds what to wait for; false when nothing will happen to this client on its own.
    fn poll_fds<'a>(&'a self, takes_input: bool, fds: &mut Vec<PollFd<'a>>) -> bool {
        match &self.output {
            Output::Relayed(relay) => {
                relay.poll_fds(takes_input, fds);
                true
            }
            Output::Followed(follow) => takes_input && follow.input == FollowInput::Wanted,
            Output::None | Output::Waiting(_) => false,
        }
    }
}

/// Where the shim of a released command takes input.
pub(crate) struct InputSocket<'a> {
    pub(crate) path: &'a Path,
    /// False while the command may still be refused by its group. A client that got the connection
    /// then would lose what it sent.
    pub(crate) command_entered: &'a dyn Fn() -> bool,
}

pub(crate) fn pump_clients(
    clients: &mut [Client],
    run: RunOf<'_>,
    input: Option<&InputSocket<'_>>,
) -> bool {
    let owner = clients.iter().position(Client::takes_output);
    let mut progress = false;
    for (index, client) in clients.iter_mut().enumerate() {
        progress |= client.pump(run, input.filter(|_| Some(index) == owner));
    }
    progress
}

pub(crate) fn poll_clients<'a>(
    clients: &'a [Client],
    takes_input: bool,
    fds: &mut Vec<PollFd<'a>>,
) -> bool {
    let owner = clients.iter().position(Client::takes_output);
    let mut busy = false;
    for (index, client) in clients.iter().enumerate() {
        busy |= client.poll_fds(takes_input && Some(index) == owner, fds);
    }
    busy
}

/// `None` when the shim has not made its socket yet or other owners wait for it.
fn connect(path: &Path) -> io::Result<Option<OwnedFd>> {
    match connect_input(path) {
        Ok(connection) => Ok(Some(connection)),
        Err(HostError::Io { source, .. })
            if matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::WouldBlock
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(io::Error::other(error)),
    }
}

/// Carries a run's output and input for a client that passed its own descriptors.
pub(crate) struct Relay {
    stdio: Stdio,
    log: Option<LogFollower>,
    chunk: Vec<u8>,
    unwritten: [VecDeque<u8>; 2],
    input: RelayInput,
    finishing: bool,
}

impl Relay {
    fn new(stdio: Stdio, files: OutputFiles) -> Self {
        Self {
            stdio,
            log: Some(LogFollower::new(files.log, files.index)),
            chunk: Vec::new(),
            unwritten: [VecDeque::new(), VecDeque::new()],
            input: RelayInput::default(),
            finishing: false,
        }
    }

    fn unwritten(&self) -> usize {
        self.unwritten.iter().map(VecDeque::len).sum()
    }

    fn drained(&self) -> bool {
        self.finishing && self.log.is_none() && self.unwritten() == 0
    }

    /// An error means that the client's descriptors are of no use any more.
    fn pump(&mut self, input: Option<&InputSocket<'_>>) -> io::Result<bool> {
        let mut moved = false;
        for _ in 0..ROUNDS {
            let mut progress = self.read_log();
            progress |= self.write_output(0)?;
            progress |= self.write_output(1)?;
            if let Some(input) = input {
                progress |= self.input.pump(&self.stdio[0], input.path)?;
            }
            if !progress {
                break;
            }
            moved = true;
        }
        Ok(moved)
    }

    fn read_log(&mut self) -> bool {
        if self.unwritten() + LOG_CHUNK > MAX_UNWRITTEN {
            return false;
        }
        let Some(log) = &mut self.log else {
            return false;
        };
        match log.next_chunk(&mut self.chunk) {
            Ok(Some(channel)) => {
                let channel = match channel {
                    Channel::Stdout => 0,
                    Channel::Stderr => 1,
                };
                self.unwritten[channel].extend(&self.chunk);
                return true;
            }
            Ok(None) if !self.finishing => {}
            Ok(None) => self.log = None,
            Err(error) => {
                eprintln!("airspace: warning: a run's output cannot be read: {error}");
                self.log = None;
            }
        }
        false
    }

    fn write_output(&mut self, channel: usize) -> io::Result<bool> {
        let fd = &self.stdio[channel + 1];
        let unwritten = &mut self.unwritten[channel];
        if unwritten.is_empty() || !ready(fd, PollFlags::OUT)? {
            return Ok(false);
        }
        let (bytes, _) = unwritten.as_slices();
        let bytes = &bytes[..bytes.len().min(CHUNK)];
        let written = match with_nonblocking(fd, || rustix::io::write(fd, bytes)) {
            Ok(written) => written,
            Err(Errno::AGAIN | Errno::INTR) => 0,
            Err(error) => return Err(error.into()),
        };
        unwritten.drain(..written);
        Ok(written > 0)
    }

    fn poll_fds<'a>(&'a self, takes_input: bool, fds: &mut Vec<PollFd<'a>>) {
        for (unwritten, fd) in self.unwritten.iter().zip(&self.stdio[1..]) {
            if !unwritten.is_empty() {
                fds.push(PollFd::new(fd, PollFlags::OUT));
            }
        }
        if let Some(connection) = self.input.connection.as_ref().filter(|_| takes_input) {
            if !self.input.unsent.is_empty() {
                fds.push(PollFd::new(connection, PollFlags::OUT));
            } else if !self.input.ended {
                fds.push(PollFd::new(&self.stdio[0], PollFlags::IN));
            }
        }
    }
}

/// A client's input on its way to the shim, as the frames the shim reads.
#[derive(Default)]
struct RelayInput {
    connection: Option<UnixStream>,
    unsent: VecDeque<u8>,
    /// What was sent while the shim may not have read any of it.
    unread: Vec<u8>,
    read: bool,
    ended: bool,
    closed: bool,
}

impl RelayInput {
    fn pump(&mut self, stdin: &OwnedFd, socket: &Path) -> io::Result<bool> {
        if self.closed || self.connection.is_none() && !self.connect(socket) {
            return Ok(false);
        }
        let mut progress = false;
        if self.unsent.is_empty() && !self.ended && ready(stdin, PollFlags::IN)? {
            let mut bytes = [0; CHUNK];
            match with_nonblocking(stdin, || rustix::io::read(stdin, &mut bytes)) {
                Ok(count) => {
                    self.ended = count == 0;
                    let length = u32::try_from(count).expect("a chunk fits a frame");
                    self.unsent.extend(length.to_le_bytes());
                    self.unsent.extend(&bytes[..count]);
                    progress = true;
                }
                Err(Errno::AGAIN | Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(self.send() || progress)
    }

    fn connect(&mut self, socket: &Path) -> bool {
        let connection = connect(socket).and_then(|connection| {
            let connection = connection.map(UnixStream::from);
            if let Some(connection) = &connection {
                connection.set_nonblocking(true)?;
            }
            Ok(connection)
        });
        self.closed = connection.is_err();
        self.connection = connection.unwrap_or_default();
        self.connection.is_some()
    }

    fn send(&mut self) -> bool {
        let (bytes, _) = self.unsent.as_slices();
        let Some(mut connection) = self.connection.as_ref().filter(|_| !bytes.is_empty()) else {
            return false;
        };
        match connection.write(bytes) {
            Ok(count) => {
                let sent = self.unsent.drain(..count);
                self.read |= self.unread.len() + count > MAX_UNREAD;
                if self.read {
                    self.unread = Vec::new();
                } else {
                    self.unread.extend(sent);
                }
                count > 0
            }
            Err(error) => {
                self.closed = !matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                );
                self.closed
            }
        }
    }

    /// Sends it all again to the shim of the next launch.
    fn reset(&mut self) {
        self.connection = None;
        self.closed = false;
        let mut again = VecDeque::from(std::mem::take(&mut self.unread));
        again.append(&mut self.unsent);
        self.unsent = again;
    }
}

fn ready(fd: impl AsFd, want: PollFlags) -> io::Result<bool> {
    let mut fds = [PollFd::new(&fd, want)];
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    match poll(&mut fds, Some(&timeout)) {
        Ok(_) => Ok(fds[0]
            .revents()
            .intersects(want | PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL)),
        Err(Errno::INTR) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn with_nonblocking(
    fd: &OwnedFd,
    operation: impl FnOnce() -> rustix::io::Result<usize>,
) -> rustix::io::Result<usize> {
    let flags = fcntl_getfl(fd)?;
    if flags.contains(OFlags::NONBLOCK) {
        return operation();
    }
    // Passed descriptors share their file status flags with the caller.
    fcntl_setfl(fd, flags | OFlags::NONBLOCK)?;
    let result = operation();
    fcntl_setfl(fd, flags)?;
    result
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Read as _;

    use super::*;

    #[test]
    fn a_client_that_reads_nothing_holds_back_at_most_one_mebibyte_and_loses_none_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("job.log");
        let text =
            |from: u32| -> Vec<u8> { (from..from + 400_000).flat_map(u32::to_le_bytes).collect() };
        let (first, last) = (text(0), text(1 << 20));
        fs::write(&log, [&first[..], b"err", &last].concat()).unwrap();
        let ends = [first.len(), first.len() + 3, 2 * first.len() + 3];
        let mut index = Vec::new();
        for (channel, end) in [1_u32, 2, 1].into_iter().zip(ends) {
            index.extend(channel.to_le_bytes());
            index.extend([0; 4]);
            index.extend(u64::try_from(end).unwrap().to_le_bytes());
        }
        fs::write(dir.path().join("job.idx"), index).unwrap();
        let (mut stdout, writer) = io::pipe().unwrap();
        let stderr = File::create(dir.path().join("stderr")).unwrap();
        let empty = File::open("/dev/null").unwrap();
        let passed = [empty.into(), writer.into(), stderr.into()];
        let mut relay = Relay::new(passed, OutputFiles::open(&log).unwrap());

        while relay.pump(None).unwrap() {}
        let held = relay.unwritten();
        assert!((1 << 19..=1 << 20).contains(&held), "{held}");

        relay.finishing = true;
        let reader = std::thread::spawn(move || {
            let mut read = Vec::new();
            stdout.read_to_end(&mut read).unwrap();
            read
        });
        while !relay.drained() {
            relay.pump(None).unwrap();
            assert!(relay.unwritten() <= 1 << 20);
            std::thread::yield_now();
        }
        drop(relay);
        let complete = reader.join().unwrap() == [first, last].concat();
        assert!(complete);
        assert_eq!(fs::read(dir.path().join("stderr")).unwrap(), b"err");
    }
}
