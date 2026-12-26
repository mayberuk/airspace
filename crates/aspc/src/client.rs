use std::ffi::OsString;
use std::io::{self, BufRead as _, BufReader, ErrorKind, IoSlice, IoSliceMut, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use airspace_proto::{
    ExitCode, MAX_BLOCK_MS, MAX_LINE_BYTES, MIN_PROTOCOL, Message, PROTOCOL, Request,
    RequestOptions, Response, ServerFacts, read_line, write_line, write_request,
};
#[cfg(target_os = "linux")]
use rustix::net::SocketFlags;
use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketAddrUnix, SocketType,
};

use crate::Failure;

pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn socket_path(explicit: Option<&Path>, get: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    let set = |name| get(name).filter(|value| !value.is_empty());
    if let Some(path) = set("AIRSPACE_SOCKET") {
        return PathBuf::from(path);
    }
    let runtime = set("XDG_RUNTIME_DIR").map_or_else(
        || {
            let uid = std::fs::metadata("/proc/self").map_or(0, |metadata| metadata.uid());
            PathBuf::from(format!("/run/user/{uid}"))
        },
        PathBuf::from,
    );
    runtime.join("airspace/aspc.sock")
}

pub const HELLO_TIMEOUT: Duration = Duration::from_secs(1);
const INITIAL_BACKOFF: Duration = Duration::from_millis(100);
pub const LONGEST_BLOCK: Duration = Duration::from_millis(MAX_BLOCK_MS);
const DRAIN_BUDGET: Duration = Duration::from_millis(50);

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    Ok(rustix::net::sockopt::socket_peercred(stream)?.uid.as_raw())
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    use std::os::fd::AsRawFd as _;

    let (mut uid, mut gid) = (0, 0);
    // The stream owns the descriptor, and both output pointers remain writable for the call.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &raw mut uid, &raw mut gid) } == 0 {
        Ok(uid)
    } else {
        Err(io::Error::last_os_error())
    }
}

pub struct DeadlineStream {
    stream: UnixStream,
    deadline: Option<Instant>,
    interruptible: bool,
    nonblocking: bool,
    /// Descriptors the daemon sent, oldest first, until the message that owns them is read.
    fds: Vec<OwnedFd>,
}

impl DeadlineStream {
    pub fn connect(path: &Path, deadline: Instant) -> io::Result<Self> {
        // A Linux Unix socket with a full listen queue would block a normal connect.
        #[cfg(target_os = "linux")]
        let stream = UnixStream::from(rustix::net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )?);
        #[cfg(target_os = "macos")]
        let stream = {
            let socket = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
            rustix::io::fcntl_setfd(&socket, rustix::io::FdFlags::CLOEXEC)?;
            rustix::net::sockopt::set_socket_nosigpipe(&socket, true)?;
            let stream = UnixStream::from(socket);
            stream.set_nonblocking(true)?;
            stream
        };
        rustix::net::connect(&stream, &SocketAddrUnix::new(path)?)?;
        let uid = peer_uid(&stream).map_err(|error| {
            io::Error::new(
                ErrorKind::PermissionDenied,
                format!("cannot verify daemon UID: {error}"),
            )
        })?;
        let caller = rustix::process::geteuid().as_raw();
        if uid != caller {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!("daemon UID {uid} differs from caller UID {caller}"),
            ));
        }
        stream.set_nonblocking(false)?;
        Ok(Self {
            stream,
            deadline: Some(deadline),
            interruptible: false,
            nonblocking: false,
            fds: Vec::new(),
        })
    }

    fn receive(&mut self, bytes: &mut [u8], flags: RecvFlags) -> io::Result<usize> {
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(3))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        #[cfg(target_os = "linux")]
        let flags = flags | RecvFlags::CMSG_CLOEXEC;
        let received = rustix::net::recvmsg(
            &self.stream,
            &mut [IoSliceMut::new(bytes)],
            &mut control,
            flags,
        )?;
        for message in control.drain() {
            if let RecvAncillaryMessage::ScmRights(rights) = message {
                self.fds.extend(rights);
            }
        }
        if received.flags.contains(ReturnFlags::CTRUNC) {
            return Err(io::Error::other("the daemon sent too many descriptors"));
        }
        Ok(received.bytes)
    }

    fn remaining(&self) -> io::Result<Option<Duration>> {
        let Some(deadline) = self.deadline else {
            return Ok(None);
        };
        deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .map(Some)
            .ok_or_else(|| ErrorKind::TimedOut.into())
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if self.nonblocking {
            return self.receive(bytes, RecvFlags::DONTWAIT);
        }
        loop {
            let mut timeout = self.remaining()?;
            if self.interruptible {
                if crate::interrupt::pending().is_some() {
                    return Err(io::Error::other("interrupted"));
                }
                let poll = Duration::from_millis(50);
                timeout = Some(timeout.unwrap_or(poll).min(poll));
            }
            self.stream.set_read_timeout(timeout)?;
            match self.receive(bytes, RecvFlags::empty()) {
                Err(error)
                    if self.interruptible
                        && matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                result => return result,
            }
        }
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(self.remaining()?)?;
        self.stream.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

pub struct Conn {
    reader: Box<BufReader<DeadlineStream>>,
    partial: Vec<u8>,
    accepted: bool,
    /// Set once `accepted` names something other than a run, which has no log to follow.
    not_a_run: bool,
    pub server_version: String,
    pub pid: u32,
    pub repro_env_guard: bool,
    pub server: ServerFacts,
}

pub enum Connect {
    Ready(Conn),
    Absent,
}

pub fn connect(path: &Path) -> Result<Connect, Failure> {
    connect_until(path, Instant::now() + HELLO_TIMEOUT, true, &mut sleep)
}

/// Does other work while the client waits on the daemon. Returns when the socket is readable or
/// the time has passed.
pub type Idle<'a> = dyn FnMut(Option<BorrowedFd<'_>>, Option<Instant>) + 'a;

/// For a client with nothing else to do: a socket is left to the read that follows.
pub fn sleep(socket: Option<BorrowedFd<'_>>, until: Option<Instant>) {
    if let (None, Some(until)) = (socket, until) {
        std::thread::sleep(until.saturating_duration_since(Instant::now()));
    }
}

fn connect_until(
    path: &Path,
    deadline: Instant,
    interruptible: bool,
    idle: &mut Idle<'_>,
) -> Result<Connect, Failure> {
    let unavailable = || {
        Failure::new(
            ExitCode::DaemonUnreachable,
            format!("daemon handshake failed at {}", path.display()),
        )
    };
    let mut stream = match DeadlineStream::connect(path, deadline) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(Connect::Absent);
        }
        Err(error) => {
            return Err(Failure::new(
                ExitCode::DaemonUnreachable,
                format!("connect {}: {error}", path.display()),
            ));
        }
    };
    stream.interruptible = interruptible;
    let mut conn = Conn {
        reader: Box::new(BufReader::new(stream)),
        partial: Vec::new(),
        accepted: false,
        not_a_run: false,
        server_version: String::new(),
        pid: 0,
        repro_env_guard: false,
        server: ServerFacts::default(),
    };
    let hello = Message::Request(Request::Hello {
        proto: PROTOCOL,
        client: "aspc".into(),
        client_version: CLIENT_VERSION.into(),
    });
    write_line(conn.reader.get_mut(), &hello).map_err(|_| unavailable())?;
    idle(Some(conn.as_fd()), Some(deadline));
    match conn.recv() {
        Ok(Some(Message::Response(Response::Hello {
            proto,
            min_proto,
            submission_tokens,
            submission_fingerprints,
            repro_env_guard,
            server_version,
            pid,
            server,
            ..
        }))) => {
            if !(min_proto..=proto).contains(&PROTOCOL) {
                return Err(skew(&format!(
                    "daemon speaks protocol {min_proto}..={proto}; aspc speaks {PROTOCOL}"
                )));
            }
            if !submission_tokens || !submission_fingerprints {
                return Err(skew("daemon lacks fingerprinted submission tokens"));
            }
            conn.reader.get_mut().deadline = None;
            conn.server_version = server_version;
            conn.pid = pid;
            conn.repro_env_guard = repro_env_guard;
            conn.server = server;
            Ok(Connect::Ready(conn))
        }
        Ok(Some(Message::Response(Response::Error { code, message })))
            if code == "version_skew" =>
        {
            Err(skew(&message))
        }
        _ => Err(unavailable()),
    }
}

fn skew(message: &str) -> Failure {
    Failure::new(
        ExitCode::VersionSkew,
        format!(
            "{message} (client protocol {MIN_PROTOCOL}..={PROTOCOL}), upgrade airspace and restart airspaced"
        ),
    )
}

impl Conn {
    pub fn warn_version(&self) {
        if self.server_version != CLIENT_VERSION {
            eprintln!(
                "aspc: daemon version {} differs from client version {CLIENT_VERSION}",
                self.server_version
            );
        }
    }

    pub fn send(&mut self, message: &Message) -> io::Result<()> {
        write_line(self.reader.get_mut(), message)
    }

    // No command sets an option yet.
    #[allow(dead_code)]
    pub fn supports(&self, option: &str) -> bool {
        self.server.options.iter().any(|name| name == option)
    }

    /// Refuses, without sending, an option the daemon does not list: dropping it would change
    /// what the caller asked for. Ask [`Conn::supports`] first.
    pub fn send_request(&mut self, request: &Request, options: &RequestOptions) -> io::Result<()> {
        if let Some(name) = options.set_names().iter().find(|name| !self.supports(name)) {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                format!("the daemon does not support the option {name}"),
            ));
        }
        write_request(self.reader.get_mut(), request, options)
    }

    /// Sends one request with the three descriptors attached to the same `sendmsg`, as the
    /// server reads them from the message that carries the request's first byte.
    pub fn send_with_stdio(
        &mut self,
        message: &Message,
        stdio: [BorrowedFd<'_>; 3],
    ) -> io::Result<()> {
        let mut line = Vec::new();
        write_line(&mut line, message)?;
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(3))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        if !control.push(SendAncillaryMessage::ScmRights(&stdio)) {
            return Err(io::Error::other("descriptor buffer too small"));
        }
        let socket = self.reader.get_mut();
        #[cfg(target_os = "linux")]
        let flags = SendFlags::NOSIGNAL;
        #[cfg(target_os = "macos")]
        let flags = SendFlags::empty();
        let sent = loop {
            socket.stream.set_write_timeout(socket.remaining()?)?;
            match rustix::net::sendmsg(
                socket.stream.as_fd(),
                &[IoSlice::new(&line)],
                &mut control,
                flags,
            ) {
                Ok(sent) => break sent,
                Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        };
        socket.write_all(&line[sent..])
    }

    pub fn recv(&mut self) -> io::Result<Option<Message>> {
        let remaining = MAX_LINE_BYTES + 1 - self.partial.len();
        (&mut self.reader)
            .take(remaining as u64)
            .read_until(b'\n', &mut self.partial)?;
        let message = read_line(&mut self.partial.as_slice());
        self.partial.clear();
        if let Ok(Some(Message::Response(Response::Accepted { run, .. }))) = &message {
            self.accepted = true;
            self.not_a_run = !run;
        }
        message
    }

    /// As [`Conn::recv`], failing with `WouldBlock` when no whole message has arrived.
    pub fn try_recv(&mut self) -> io::Result<Option<Message>> {
        self.reader.get_mut().nonblocking = true;
        let received = self.recv();
        self.reader.get_mut().nonblocking = false;
        received
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.reader.get_ref().stream.as_fd()
    }

    pub fn accepted(&self) -> bool {
        self.accepted
    }

    /// The oldest `count` descriptors received, or `None` when fewer arrived.
    pub fn take_fds(&mut self, count: usize) -> Option<Vec<OwnedFd>> {
        let fds = &mut self.reader.get_mut().fds;
        (fds.len() >= count).then(|| fds.drain(..count).collect())
    }

    fn pending_terminal(&mut self) -> Option<Response> {
        let until = Instant::now() + DRAIN_BUDGET;
        let stream = self.reader.get_mut();
        stream.interruptible = false;
        stream.deadline = Some(until);
        while Instant::now() < until {
            match self.recv() {
                Ok(Some(Message::Response(Response::Error { code, message })))
                    if self.accepted
                        && matches!(
                            code.as_str(),
                            "internal" | "unknown_id" | "daemon_unreachable"
                        ) =>
                {
                    return Some(Response::Error {
                        code: "outcome_unknown".into(),
                        message,
                    });
                }
                Ok(Some(Message::Response(reply))) if reply.ends_follow() => return Some(reply),
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        None
    }
}

/// Sends one non-streaming request and returns its single reply.
pub fn round_trip(conn: &mut Conn, request: Request) -> Result<Response, Failure> {
    write_line(conn.reader.get_mut(), &Message::Request(request)).map_err(|error| lost(&error))?;
    match conn.recv() {
        Ok(Some(Message::Response(response))) => Ok(response),
        Ok(Some(Message::Request(_))) => Err(Failure::new(
            ExitCode::OutcomeUnknown,
            "daemon sent a request instead of a reply",
        )),
        Ok(None) => Err(Failure::new(
            ExitCode::OutcomeUnknown,
            "daemon closed the connection without a reply",
        )),
        Err(error) => Err(lost(&error)),
    }
}

pub fn lost(error: &io::Error) -> Failure {
    Failure::new(
        ExitCode::OutcomeUnknown,
        format!("daemon connection: {error}"),
    )
}

pub fn error_failure(code: &str, message: &str) -> Failure {
    let exit = match ExitCode::for_error_code(code) {
        ExitCode::DaemonUnreachable => ExitCode::OutcomeUnknown,
        other => other,
    };
    Failure::new(exit, message.to_owned())
}

/// Turns an `error` reply into a failure; every other reply passes through.
pub fn check(response: Response) -> Result<Response, Failure> {
    match response {
        Response::Error { code, message } => Err(error_failure(&code, &message)),
        other => Ok(other),
    }
}

pub struct Recovery {
    grace: Duration,
    /// The wait for a submission that got no answer, and whether this loss is of one.
    unanswered_grace: Duration,
    unanswered: bool,
    /// Whether an upgrade is keeping the daemon away, which takes longer than a restart.
    upgrading: Box<dyn Fn() -> bool>,
    started: Option<Instant>,
    retry_after: Option<Instant>,
    backoff: Duration,
    /// Since when a followed run's current connection has had an answer that repeats on every
    /// attach.
    serving: Option<Instant>,
}

impl Recovery {
    pub fn new(grace: Duration) -> Self {
        Self {
            grace,
            unanswered_grace: grace,
            unanswered: false,
            upgrading: Box::new(|| false),
            started: None,
            retry_after: None,
            backoff: INITIAL_BACKOFF,
            serving: None,
        }
    }

    pub fn unanswered_for(mut self, grace: Duration) -> Self {
        self.unanswered_grace = grace;
        self
    }

    pub fn longer_while(mut self, upgrading: impl Fn() -> bool + 'static) -> Self {
        self.upgrading = Box::new(upgrading);
        self
    }

    pub fn unanswered(&mut self, unanswered: bool) {
        self.unanswered = unanswered;
    }

    /// Counts the time since an earlier loss, for a submission that is sent again.
    pub fn lost_since(&mut self, lost: Option<Instant>) {
        self.started = lost;
    }

    /// Acceptance and output files come with every attach, and a waiting run may bring nothing
    /// else, so only a connection that then lasts shows that the daemon is serving.
    pub fn attached(&mut self) {
        self.serving.get_or_insert_with(Instant::now);
    }

    pub fn lost(&mut self) {
        if let Some(since) = self.serving.take()
            && since.elapsed() >= HELLO_TIMEOUT
        {
            self.progressed();
        }
    }

    /// A replacement connection that has delivered anything beyond `accepted` proves the daemon
    /// is serving the stream; a later disconnect starts a fresh budget. Until then the budget
    /// stays spent so a daemon that accepts and drops cannot hold the client in a loop.
    pub fn progressed(&mut self) {
        self.started = None;
        self.retry_after = None;
        self.backoff = INITIAL_BACKOFF;
    }

    fn next_deadline(&mut self, idle: &mut Idle<'_>) -> Option<Instant> {
        let now = Instant::now();
        let started = *self.started.get_or_insert(now);
        let grace = if self.unanswered {
            self.unanswered_grace
        } else {
            self.grace
        };
        let grace = if (self.upgrading)() {
            grace.max(LONGEST_BLOCK)
        } else {
            grace
        };
        let limit = started
            .checked_add(grace)
            .unwrap_or_else(|| now + HELLO_TIMEOUT);
        if let Some(retry_after) = self.retry_after {
            idle(None, Some(retry_after.min(limit)));
            // Returning early for a signal leaves the caller to act on it.
            if Instant::now() >= limit {
                return None;
            }
        }
        let now = Instant::now();
        self.retry_after = Some(now + self.backoff);
        self.backoff = (self.backoff * 2).min(HELLO_TIMEOUT);
        let hello = now + HELLO_TIMEOUT;
        Some(if grace.is_zero() {
            hello
        } else {
            hello.min(limit)
        })
    }
}

/// A daemon from before an attach could carry descriptors for any id refuses them for a gate. It
/// does so before recording anything, so the same attach can be sent again without them.
pub fn attach_without_stdio(
    reply: &Response,
    request: &Request,
    path: &Path,
    deadline: Instant,
    idle: &mut Idle<'_>,
) -> Option<Result<Conn, Failure>> {
    let refused = matches!(request, Request::Attach { .. })
        && matches!(reply, Response::Error { code, message }
            if code == "bad_request" && message == "gate attach takes no stdio");
    refused.then(|| match connect_until(path, deadline, true, idle)? {
        Connect::Ready(mut conn) => {
            conn.send(&Message::Request(request.clone()))
                .map_err(|error| lost(&error))?;
            Ok(conn)
        }
        Connect::Absent => Err(Failure::new(
            ExitCode::OutcomeUnknown,
            "lost the daemon during attach",
        )),
    })
}

/// How to ask again for a request whose connection was lost.
pub struct Rejoin<'a, 'b> {
    pub stdio: Option<[BorrowedFd<'a>; 3]>,
    pub options: RequestOptions,
    /// Set until a daemon has accepted the request. An unknown id then answers an attach the
    /// caller asked for, and tells a client that submitted to send its submission again.
    pub unknown_is_final: bool,
    /// Set while a followed request has not been handed its log yet.
    pub awaiting_log: bool,
    pub idle: &'a mut Idle<'b>,
}

pub fn recover(
    original: &mut Conn,
    path: &Path,
    request: &Request,
    recovery: &mut Recovery,
    rejoin: Rejoin<'_, '_>,
) -> Result<Message, Failure> {
    let Rejoin {
        stdio,
        options,
        unknown_is_final,
        awaiting_log,
        idle,
    } = rejoin;
    let cancelling = matches!(request, Request::CancelSubmission { .. });
    while let Some(deadline) = recovery.next_deadline(idle) {
        if !cancelling {
            crate::interrupt::check()?;
        }
        if let Ok(Connect::Ready(mut conn)) = connect_until(path, deadline, !cancelling, idle) {
            let sent = if let Some(stdio) = stdio {
                conn.send_with_stdio(&Message::Request(request.clone()), stdio)
            } else {
                // A daemon rolled back since the request began may list less. The rejoin time is a
                // hint, and `follow` matters only while a run's log is still to come.
                let mut options = options.clone();
                options.rejoin_ms = options.rejoin_ms.filter(|_| conn.supports("rejoin_ms"));
                options.follow &= conn.supports("follow") || (awaiting_log && !original.not_a_run);
                conn.send_request(request, &options)
            };
            let mut answer = None;
            if sent.is_ok() {
                idle(Some(conn.as_fd()), None);
                answer = conn.recv().ok().flatten();
                if stdio.is_some()
                    && let Some(Message::Response(reply)) = &answer
                    && let Some(again) = attach_without_stdio(reply, request, path, deadline, idle)
                {
                    answer = again.ok().and_then(|again| {
                        conn = again;
                        conn.recv().ok().flatten()
                    });
                }
            }
            if let Some(Message::Response(reply)) = answer {
                match reply {
                    Response::Accepted { run, .. } if !cancelling => {
                        if options.follow && run {
                            recovery.attached();
                        }
                        *original = conn;
                        return Ok(Message::Response(reply));
                    }
                    Response::Error { ref code, .. }
                        if code == "unknown_id" && !unknown_is_final => {}
                    Response::Error { ref code, .. } if code == "result_truncated" => {
                        return Ok(Message::Response(reply));
                    }
                    Response::Error { code, message } => {
                        if !cancelling {
                            return Err(error_failure(&code, &message));
                        }
                        if let Some(reply) = original.pending_terminal() {
                            return Ok(Message::Response(reply));
                        }
                        if code == "submission_conflict" && !original.accepted {
                            return Err(error_failure(&code, &message));
                        }
                        return Err(Failure::new(ExitCode::OutcomeUnknown, message));
                    }
                    reply if reply.ends_follow() => return Ok(Message::Response(reply)),
                    _ => break,
                }
            }
        }
        if cancelling && let Some(reply) = original.pending_terminal() {
            return Ok(Message::Response(reply));
        }
    }
    if cancelling && let Some(reply) = original.pending_terminal() {
        return Ok(Message::Response(reply));
    }
    let action = if cancelling { "cancel" } else { "reattach" };
    Err(Failure::new(
        ExitCode::OutcomeUnknown,
        format!("could not confirm {action} with the daemon"),
    ))
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use super::*;

    #[test]
    fn an_option_goes_out_only_when_the_daemon_lists_it() {
        let follow = RequestOptions {
            follow: true,
            ..RequestOptions::default()
        };
        let framed = concat!(
            r#"{"type":"with_options","options":{"follow":true},"#,
            r#""request":{"type":"status"}}"#,
            "\n"
        );
        for (server, supported) in [
            (None, false),
            (Some(r#"{"options":["reason"]}"#), false),
            (Some(r#"{"options":["follow"]}"#), true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let daemon = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                reader.read_line(&mut String::new()).unwrap();
                let server = server.map_or_else(String::new, |s| format!(r#","server":{s}"#));
                writeln!(
                    stream,
                    r#"{{"type":"hello","proto":1,"min_proto":1,"submission_tokens":true,"submission_fingerprints":true,"server_version":"0.1.0","pid":1{server}}}"#
                )
                .unwrap();
                let mut rest = String::new();
                reader.read_to_string(&mut rest).unwrap();
                rest
            });
            let Ok(Connect::Ready(mut conn)) = connect(&socket) else {
                panic!("no daemon");
            };
            assert_eq!(conn.supports("follow"), supported, "{server:?}");
            let sent = conn.send_request(&Request::Status {}, &follow);
            if supported {
                sent.unwrap();
            } else {
                let error = sent.unwrap_err();
                assert_eq!(error.kind(), ErrorKind::Unsupported);
                assert!(error.to_string().ends_with("option follow"), "{error}");
            }
            drop(conn);
            let wrote = daemon.join().unwrap();
            assert_eq!(wrote, if supported { framed } else { "" }, "{server:?}");
        }
    }
}
