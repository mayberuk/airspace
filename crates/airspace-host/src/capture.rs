use std::ffi::OsString;
use std::io;
use std::os::fd::{AsFd as _, AsRawFd as _, OwnedFd};
use std::path::Path;
use std::process::{Child, Command, ExitStatus};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags};
use rustix::io::Errno;
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
use rustix::pipe::PipeFlags;
use rustix::process::{Pid, PidfdFlags};

use crate::output_log::{CHUNK, Channel, LogWriter};
use crate::protected::ProtectedFile;
use crate::traits::{Capture, HostError};

/// The most a setup may print, which is also what a slot holds.
const MAX_EXPORTS: usize = 64 * 1024;
const CHANNELS: [Channel; 2] = [Channel::Stdout, Channel::Stderr];
const WAITING_OWNERS: i32 = 64;
/// How long the command's end can go unnoticed when the kernel gives no descriptor to wait on.
const EXIT_CHECK: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 100_000_000,
};

/// Connects to the input socket of a shim that captures output. The command's input is sent as
/// frames: a little-endian `u32` length and that many bytes, where length zero ends the input.
///
/// The shim makes the socket only after it has started, so a caller that is early gets `NotFound`.
pub fn connect_input(path: &Path) -> Result<OwnedFd, HostError> {
    let connect = || -> io::Result<OwnedFd> {
        let place = SocketPlace::of(path)?;
        let socket = stream_socket()?;
        // The host's default can be large enough to swallow input the command is not reading.
        rustix::net::sockopt::set_socket_send_buffer_size(&socket, CHUNK)?;
        rustix::net::connect(&socket, &place.address)?;
        rustix::io::ioctl_fionbio(&socket, false)?;
        Ok(socket)
    };
    connect().map_err(|err| HostError::io(path, err))
}

/// Not blocking, because connecting to a socket whose queue is full would otherwise wait for an
/// earlier owner to leave.
fn stream_socket() -> io::Result<OwnedFd> {
    let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
    Ok(rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        flags,
        None,
    )?)
}

/// A socket's name in an open folder. The address goes through `/proc/self/fd` because a socket
/// address holds at most 107 bytes and run folders can be longer.
struct SocketPlace {
    folder: OwnedFd,
    name: OsString,
    address: SocketAddrUnix,
}

impl SocketPlace {
    fn of(path: &Path) -> io::Result<Self> {
        let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        let folder = if folder.as_os_str().is_empty() {
            Path::new(".")
        } else {
            folder
        };
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let folder = rustix::fs::openat(CWD, folder, flags, Mode::empty())?;
        let short = Path::new("/proc/self/fd")
            .join(folder.as_raw_fd().to_string())
            .join(name);
        Ok(Self {
            folder,
            name: name.to_owned(),
            address: SocketAddrUnix::new(&short)?,
        })
    }
}

/// The listening socket, whose name goes away with it.
struct InputSocket {
    listener: OwnedFd,
    place: SocketPlace,
}

impl InputSocket {
    fn listen(path: &Path) -> io::Result<Self> {
        let place = SocketPlace::of(path)?;
        let left_over = rustix::fs::statat(&place.folder, &place.name, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Socket);
        if left_over {
            rustix::fs::unlinkat(&place.folder, &place.name, AtFlags::empty())?;
        }
        let listener = stream_socket()?;
        rustix::net::bind(&listener, &place.address)?;
        let socket = Self { listener, place };
        rustix::net::listen(&socket.listener, WAITING_OWNERS)?;
        Ok(socket)
    }

    fn accept(&self) -> Option<Owner> {
        let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
        let connection = rustix::net::accept_with(&self.listener, flags).ok()?;
        let peer = rustix::net::sockopt::socket_peercred(&connection).ok()?;
        (peer.uid == rustix::process::getuid()).then(|| Owner {
            connection,
            frames: Frames::default(),
        })
    }
}

impl Drop for InputSocket {
    fn drop(&mut self) {
        let _ = rustix::fs::unlinkat(&self.place.folder, &self.place.name, AtFlags::empty());
    }
}

struct Owner {
    connection: OwnedFd,
    frames: Frames,
}

#[derive(Default)]
struct Frames {
    header: Vec<u8>,
    left: usize,
}

impl Frames {
    /// Adds the payload in `bytes` to `input`; true once the frame that ends the input is read.
    fn take(&mut self, mut bytes: &[u8], input: &mut Vec<u8>) -> bool {
        while !bytes.is_empty() {
            let wanted = if self.left > 0 {
                self.left
            } else {
                size_of::<u32>() - self.header.len()
            };
            let (part, rest) = bytes.split_at(wanted.min(bytes.len()));
            bytes = rest;
            if self.left > 0 {
                input.extend_from_slice(part);
                self.left -= part.len();
                continue;
            }
            self.header.extend_from_slice(part);
            if let Ok(length) = <[u8; 4]>::try_from(self.header.as_slice()) {
                self.header.clear();
                self.left = usize::try_from(u32::from_le_bytes(length)).unwrap_or(usize::MAX);
                if self.left == 0 {
                    return true;
                }
            }
        }
        false
    }
}

/// The slot of protected memory that takes a command's stdout.
#[derive(Debug)]
pub(crate) struct ExportSlot {
    file: ProtectedFile,
    slot: u32,
}

impl ExportSlot {
    /// Descriptors that name the slot to a shim: a pipe that holds its number, then the file.
    pub(crate) fn describe(file: &ProtectedFile, slot: u32) -> io::Result<[OwnedFd; 2]> {
        let (number, writer) = rustix::pipe::pipe_with(PipeFlags::CLOEXEC)?;
        rustix::io::write(&writer, &slot.to_le_bytes())?;
        Ok([number, file.as_fd().try_clone_to_owned()?])
    }

    /// Reads what [`ExportSlot::describe`] made; `None` when `extra` does not start with it.
    pub(crate) fn find(extra: &[OwnedFd]) -> Option<io::Result<Self>> {
        let number = extra.first()?;
        let stat = rustix::fs::fstat(number).ok()?;
        (FileType::from_raw_mode(stat.st_mode) == FileType::Fifo)
            .then(|| Self::read(number, extra.get(1)))
    }

    fn read(number: &OwnedFd, file: Option<&OwnedFd>) -> io::Result<Self> {
        let file = file.ok_or(io::ErrorKind::InvalidData)?;
        let mut slot = [0; size_of::<u32>()];
        if rustix::io::retry_on_intr(|| rustix::io::read(number, &mut slot[..]))? != slot.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self {
            file: ProtectedFile::from_fd(file.try_clone()?).map_err(io::Error::other)?,
            slot: u32::from_le_bytes(slot),
        })
    }

    /// Leaves the slot complete, or says why not. The reason never quotes the output.
    pub(crate) fn store(&self, exports: &[u8]) -> Result<(), String> {
        if exports.len() > MAX_EXPORTS {
            return Err("the setup printed more than 64 KiB".into());
        }
        self.file
            .write_slot(self.slot, exports)
            .map_err(|err| format!("the setup's output cannot be stored: {err}"))
    }
}

/// Carries a command's stdout into a slot, and nowhere else.
pub(crate) struct Exports {
    slot: io::Result<ExportSlot>,
    stdout: Option<OwnedFd>,
    /// Has its full size from the start, because a buffer that grows leaves copies behind.
    bytes: Box<[u8]>,
    length: usize,
}

impl Exports {
    /// A slot that cannot be used is reported by [`Exports::connect`], as for [`Relay::open`].
    pub(crate) fn open(slot: io::Result<ExportSlot>) -> Self {
        Self {
            slot,
            stdout: None,
            bytes: vec![0; MAX_EXPORTS + 1].into(),
            length: 0,
        }
    }

    fn connect(&mut self, command: &mut Command) -> io::Result<()> {
        if let Err(err) = &self.slot {
            return Err(io::Error::new(err.kind(), err.to_string()));
        }
        let (from_stdout, stdout) = rustix::pipe::pipe_with(PipeFlags::CLOEXEC)?;
        rustix::io::ioctl_fionbio(&from_stdout, true)?;
        command.stdout(stdout);
        self.stdout = Some(from_stdout);
        Ok(())
    }

    fn wait(&mut self, child: &mut Child) -> io::Result<ExitStatus> {
        let exit = exit_of(child);
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            let watched = [exit.as_ref(), self.stdout.as_ref()];
            let mut fds: Vec<PollFd<'_>> = watched
                .into_iter()
                .flatten()
                .map(|fd| PollFd::new(fd, PollFlags::IN))
                .collect();
            match poll(&mut fds, exit.is_none().then_some(&EXIT_CHECK)) {
                Ok(_) | Err(Errno::INTR) => {}
                Err(err) => return Err(err.into()),
            }
            self.read();
        }
    }

    /// Takes what the pipe holds now. Closing it after too much output ends a command that goes on.
    fn read(&mut self) {
        while let Some(pipe) = &self.stdout {
            let free = &mut self.bytes[self.length..];
            match rustix::io::retry_on_intr(|| rustix::io::read(pipe, &mut *free)) {
                Ok(count) if count > 0 => self.length += count,
                Err(Errno::AGAIN) => return,
                _ => self.stdout = None,
            }
        }
    }

    /// Whether there was too much output, or that of a command that ended well was not stored.
    fn finish(mut self, succeeded: bool) -> bool {
        self.read();
        let printed = &self.bytes[..self.length];
        let stored = match &self.slot {
            Ok(slot) if succeeded || printed.len() > MAX_EXPORTS => slot.store(printed),
            Ok(_) => Ok(()),
            // `connect` has told why.
            Err(_) => return true,
        };
        if let Err(why) = &stored {
            eprintln!("airspace shim: {why}");
        }
        stored.is_err()
    }
}

impl Drop for Exports {
    fn drop(&mut self) {
        self.bytes.fill(0);
        std::hint::black_box(&self.bytes);
    }
}

/// Where a shim puts the output of its command.
pub(crate) enum Sink {
    Log(Box<Relay>),
    Slot(Exports),
}

impl Sink {
    pub(crate) fn connect(&mut self, command: &mut Command) -> io::Result<()> {
        match self {
            Self::Log(relay) => relay.connect(command),
            Self::Slot(exports) => exports.connect(command),
        }
    }

    pub(crate) fn wait(&mut self, child: &mut Child) -> io::Result<ExitStatus> {
        match self {
            Self::Log(relay) => relay.wait(child),
            Self::Slot(exports) => exports.wait(child),
        }
    }

    /// Records a message of the shim's own where the command's stderr goes.
    pub(crate) fn note(&mut self, message: &str) {
        match self {
            Self::Log(relay) => relay.note(&format!("{message}\n")),
            Self::Slot(_) => eprintln!("{message}"),
        }
    }

    /// Returns whether any output was lost.
    pub(crate) fn finish(self, succeeded: bool) -> bool {
        match self {
            Self::Log(relay) => relay.finish(),
            Self::Slot(exports) => exports.finish(succeeded),
        }
    }
}

/// A descriptor that becomes readable when the command ends.
fn exit_of(child: &Child) -> Option<OwnedFd> {
    end_of(child.id())
}

pub(crate) fn end_of(pid: u32) -> Option<OwnedFd> {
    let pid = i32::try_from(pid).ok().and_then(Pid::from_raw)?;
    rustix::process::pidfd_open(pid, PidfdFlags::empty()).ok()
}

/// Carries a command's output into the log and an owner's input to the command.
pub(crate) struct Relay {
    log: LogWriter,
    socket: Option<InputSocket>,
    refusal: Option<io::Error>,
    owner: Option<Owner>,
    outputs: [Option<OwnedFd>; 2],
    stdin: Option<OwnedFd>,
    unsent: Vec<u8>,
    input_ended: bool,
    buffer: Vec<u8>,
}

#[derive(Clone, Copy)]
enum Source {
    Exit,
    Output(usize),
    Socket,
    Owner,
    Stdin,
}

impl Relay {
    /// A socket that cannot be made is reported by [`Relay::connect`], once there is a launch that
    /// can fail.
    pub(crate) fn open(capture: &Capture) -> Self {
        let (socket, refusal) = match InputSocket::listen(&capture.input) {
            Ok(socket) => (Some(socket), None),
            Err(err) => (None, Some(err)),
        };
        let log = LogWriter::open(&capture.log, &capture.index, capture.max_bytes);
        Self::new(log, socket, refusal)
    }

    pub(crate) fn open_merged(log: &Path, max_bytes: u64) -> Self {
        Self::new(LogWriter::open_merged(log, max_bytes), None, None)
    }

    fn new(log: LogWriter, socket: Option<InputSocket>, refusal: Option<io::Error>) -> Self {
        Self {
            log,
            socket,
            refusal,
            owner: None,
            outputs: [None, None],
            stdin: None,
            unsent: Vec::new(),
            input_ended: false,
            buffer: vec![0; CHUNK],
        }
    }

    fn connect(&mut self, command: &mut Command) -> io::Result<()> {
        if let Some(refusal) = self.refusal.take() {
            return Err(refusal);
        }
        let pipe = || rustix::pipe::pipe_with(PipeFlags::CLOEXEC);
        let (from_stdout, stdout) = pipe()?;
        rustix::io::ioctl_fionbio(&from_stdout, true)?;
        if self.socket.is_none() {
            // A shared pipe keeps stdout and stderr in write order in the merged log.
            command.stderr(stdout.try_clone()?).stdout(stdout);
            self.outputs[0] = Some(from_stdout);
        } else {
            let ((stdin, to_stdin), (from_stderr, stderr)) = (pipe()?, pipe()?);
            // Each end has its own flags, so the command's ends still block.
            rustix::io::ioctl_fionbio(&to_stdin, true)?;
            rustix::io::ioctl_fionbio(&from_stderr, true)?;
            command.stdin(stdin).stdout(stdout).stderr(stderr);
            self.stdin = Some(to_stdin);
            self.outputs = [Some(from_stdout), Some(from_stderr)];
        }
        Ok(())
    }

    /// Records a message of the shim's own as if the command had written it to stderr.
    fn note(&mut self, message: &str) {
        self.log.append(Channel::Stderr, message.as_bytes());
    }

    fn wait(&mut self, child: &mut Child) -> io::Result<ExitStatus> {
        let exit = exit_of(child);
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            for source in self.ready(exit.as_ref())? {
                match source {
                    Source::Exit => {}
                    Source::Output(channel) => {
                        self.read_output(channel);
                    }
                    Source::Socket => {
                        self.owner = self.socket.as_ref().and_then(InputSocket::accept);
                    }
                    Source::Owner => self.read_owner(),
                    Source::Stdin => self.write_stdin(),
                }
            }
        }
    }

    /// Watches the owner only while nothing waits for the command, which holds a fast owner back,
    /// and the socket only while there is no owner, which keeps the next one waiting.
    fn ready(&self, exit: Option<&OwnedFd>) -> io::Result<Vec<Source>> {
        let stdin = self.stdin.as_ref().filter(|_| !self.unsent.is_empty());
        let owner = self.owner.as_ref().filter(|_| self.unsent.is_empty());
        let socket = self.socket.as_ref().filter(|_| self.owner.is_none());
        let watched = [
            (Source::Exit, exit, PollFlags::IN),
            (Source::Output(0), self.outputs[0].as_ref(), PollFlags::IN),
            (Source::Output(1), self.outputs[1].as_ref(), PollFlags::IN),
            (
                Source::Socket,
                socket.map(|socket| &socket.listener),
                PollFlags::IN,
            ),
            (
                Source::Owner,
                owner.map(|owner| &owner.connection),
                PollFlags::IN,
            ),
            (Source::Stdin, stdin, PollFlags::OUT),
        ];
        let (sources, mut fds): (Vec<Source>, Vec<PollFd<'_>>) = watched
            .into_iter()
            .filter_map(|(source, fd, events)| Some((source, PollFd::new(fd?, events))))
            .unzip();
        let timeout = exit.is_none().then_some(&EXIT_CHECK);
        match poll(&mut fds, timeout) {
            Ok(_) => {}
            Err(Errno::INTR) => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        }
        Ok(sources
            .into_iter()
            .zip(&fds)
            .filter(|(_, fd)| !fd.revents().is_empty())
            .map(|(source, _)| source)
            .collect())
    }

    /// Stores what one read gives; `None` when the pipe is empty or closed.
    fn read_output(&mut self, channel: usize) -> Option<usize> {
        let pipe = self.outputs[channel].as_ref()?;
        match rustix::io::retry_on_intr(|| rustix::io::read(pipe, &mut self.buffer[..])) {
            Ok(count) if count > 0 => {
                self.log.append(CHANNELS[channel], &self.buffer[..count]);
                Some(count)
            }
            Err(Errno::AGAIN) => None,
            _ => {
                self.outputs[channel] = None;
                None
            }
        }
    }

    fn read_owner(&mut self) {
        let Some(owner) = &mut self.owner else {
            return;
        };
        match rustix::io::read(&owner.connection, &mut self.buffer[..]) {
            Ok(count) if count > 0 => {
                let ended = owner.frames.take(&self.buffer[..count], &mut self.unsent);
                self.input_ended |= ended;
                if self.stdin.is_none() {
                    self.unsent.clear();
                }
                self.close_ended_stdin();
            }
            Err(Errno::AGAIN | Errno::INTR) => {}
            _ => self.owner = None,
        }
    }

    fn write_stdin(&mut self) {
        let Some(stdin) = &self.stdin else {
            return;
        };
        match rustix::io::write(stdin, &self.unsent) {
            Ok(count) => {
                self.unsent.drain(..count);
            }
            Err(Errno::AGAIN | Errno::INTR) => {}
            Err(_) => {
                self.stdin = None;
                self.unsent.clear();
            }
        }
        self.close_ended_stdin();
    }

    fn close_ended_stdin(&mut self) {
        if self.input_ended && self.unsent.is_empty() {
            self.stdin = None;
        }
    }

    /// Stores what the command left in its pipes and returns whether any output was lost. A pipe
    /// holds no more than its size, so reading that much is enough, and a background child that
    /// keeps writing cannot hold up the exit record.
    fn finish(mut self) -> bool {
        for channel in 0..self.outputs.len() {
            let size = self.outputs[channel]
                .as_ref()
                .and_then(|pipe| rustix::pipe::fcntl_getpipe_size(pipe).ok())
                .unwrap_or(CHUNK);
            let mut read = 0;
            while read < size
                && let Some(count) = self.read_output(channel)
            {
                read += count;
            }
        }
        self.log.lost()
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};

    use super::{ExportSlot, Exports, MAX_EXPORTS, ProtectedFile, Relay, Sink};

    const PRINTER: &str = "AIRSPACE_TEST_PRINTER";

    #[test]
    fn merged_output_keeps_write_order_and_drains_past_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("job.log");
        std::fs::write(&log, b"previous\n").unwrap();
        let mut sink = Sink::Log(Relay::open_merged(&log, 16).into());
        let mut shell = Command::new("/bin/sh");
        shell
            .args([
                "-c",
                "if read -r line; then exit 99; fi; printf out; printf err >&2; printf Z; \
                 head -c 65536 /dev/zero; exit 3",
            ])
            .stdin(Stdio::null())
            .env("AIRSPACE_STATE_DIR", dir.path().join("state"))
            .env("AIRSPACE_SOCKET", dir.path().join("socket"))
            .env("AIRSPACE_CONFIG", dir.path().join("machine.toml"));
        sink.connect(&mut shell).unwrap();
        let mut child = shell.spawn().unwrap();
        drop(shell);
        let status = sink.wait(&mut child).unwrap();
        assert_eq!(status.code(), Some(3));
        assert!(sink.finish(status.success()));
        assert_eq!(
            std::fs::read(&log).unwrap(),
            b"previous\nouterrZ\nairspace: log cut at 16; the job keeps running and later output is dropped\n"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_failed_setup_does_not_show_what_it_printed() {
        let too_much = format!("printf private-value; head -c {MAX_EXPORTS} /dev/zero");
        for (command, slot, why) in [
            (too_much.as_str(), 0, "the setup printed more than 64 KiB"),
            (
                "printf private-value",
                1,
                "the setup's output cannot be stored: ",
            ),
        ] {
            // In a process of its own, because the message goes to the real stderr.
            let printer = Command::new(std::env::current_exe().unwrap())
                .args(["capture::tests::print_into_a_slot", "--exact"])
                .args(["--nocapture", "--test-threads=1"])
                .env(PRINTER, format!("{slot} {command}"))
                .output()
                .unwrap();
            assert!(printer.status.success(), "{printer:?}");
            let shown = String::from_utf8_lossy(&printer.stderr);
            assert!(
                shown.contains(&format!("airspace shim: {why}")),
                "{shown:?}"
            );
            for output in [&printer.stderr, &printer.stdout] {
                assert!(!String::from_utf8_lossy(output).contains("private-value"));
            }
        }
    }

    /// Does nothing unless the test above starts it.
    #[test]
    fn print_into_a_slot() {
        let Ok(printer) = std::env::var(PRINTER) else {
            return;
        };
        let (slot, command) = printer.split_once(' ').unwrap();
        let slot = ExportSlot {
            file: ProtectedFile::create(b"", 1).unwrap(),
            slot: slot.parse().unwrap(),
        };
        let mut sink = Sink::Slot(Exports::open(Ok(slot)));
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", command]).env_remove(PRINTER);
        sink.connect(&mut shell).unwrap();
        let mut child = shell.spawn().unwrap();
        drop(shell);
        let status = sink.wait(&mut child).unwrap();
        assert!(sink.finish(status.success()), "nothing was lost");
    }
}
