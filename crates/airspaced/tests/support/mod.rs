//! A real `airspaced` in its own temporary folder, under a stand-in for the parts of systemd that
//! a restart uses, so no test needs a user manager.

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead as _, BufReader, IoSliceMut, Write as _};
use std::mem::{ManuallyDrop, MaybeUninit};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, poll};
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
use rustix::process::{Pid, Signal, getsid, kill_process};

// The daemon reads this machine, whose memory and disk pressure would hold the test's jobs.
const MACHINE: &str = "[memory]
mode = 'shadow'
[disk]
full = '100%'
blocked = 100000
[cpu]
headroom_threads = 0
[dashboard]
enabled = false
[enforcement]
mode = 'advisory'
conflicts = []
";

/// The most descriptors one message can carry (`SCM_MAX_FD`).
const MAX_FDS: usize = 253;
const FIRST_LISTEN_FD: i32 = 3;
const HANG: Duration = Duration::from_secs(30);

/// The folders, settings and stand-in manager that every process of one test shares.
pub struct Scope(Arc<Inner>);

struct Inner {
    // Before `_dir`: dropping the manager needs its socket file to still exist.
    manager: FakeManager,
    _dir: tempfile::TempDir,
    root: PathBuf,
    state: PathBuf,
    socket: PathBuf,
    sessions: Mutex<Vec<Pid>>,
}

impl Scope {
    pub fn new() -> Self {
        let dir = tempfile::Builder::new().prefix("asp-").tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for name in ["repo", "home", "tmp", "bin"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        fs::write(root.join("machine.toml"), MACHINE).unwrap();
        let manager = FakeManager::start(&root);
        Self(Arc::new(Inner {
            state: root.join("state"),
            socket: root.join("aspc.sock"),
            manager,
            sessions: Mutex::default(),
            _dir: dir,
            root,
        }))
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.0.root.join(name)
    }

    pub fn repo(&self) -> PathBuf {
        self.path("repo")
    }

    pub fn manager(&self) -> &FakeManager {
        &self.0.manager
    }

    /// Records the session of a live process, to be killed when the daemon guard drops.
    pub fn record_session(&self, pid: u32) -> u32 {
        let pid = Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
        let session = getsid(Some(pid)).unwrap();
        assert_ne!(
            session,
            getsid(None).unwrap(),
            "refusing to record the test's own session"
        );
        lock(&self.0.sessions).push(session);
        u32::try_from(session.as_raw_nonzero().get()).unwrap()
    }

    /// `program` with this scope's settings, set on the child only.
    pub fn command(&self, program: impl AsRef<Path>) -> Command {
        self.0.command(program.as_ref())
    }

    pub fn daemon_command(&self) -> Command {
        self.command(env!("CARGO_BIN_EXE_airspaced"))
    }
}

impl Inner {
    fn command(&self, program: &Path) -> Command {
        let root = &self.root;
        let mut path = root.join("bin").into_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let mut command = Command::new(program);
        command
            .current_dir(root.join("repo"))
            .env("AIRSPACE_CONFIG", root.join("machine.toml"))
            .env("AIRSPACE_STATE_DIR", &self.state)
            .env("AIRSPACE_SOCKET", &self.socket)
            .env("HOME", root.join("home"))
            .env("TMPDIR", root.join("tmp"))
            .env("PATH", path)
            .env("NO_COLOR", "1")
            .stdin(Stdio::null());
        for inherited in [
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "AIRSPACE_JOB_ID",
            "AIRSPACE_NO_ROUTE",
            "NOTIFY_SOCKET",
            "LISTEN_FDS",
            "LISTEN_PID",
            "LISTEN_FDNAMES",
        ] {
            command.env_remove(inherited);
        }
        command
    }
}

/// The real daemon, started the way systemd would start it: with the notify socket and whatever
/// the manager has stored.
pub struct TestDaemon {
    scope: Arc<Inner>,
    child: Option<Child>,
}

impl TestDaemon {
    pub fn start(scope: &Scope) -> Self {
        let mut daemon = Self {
            scope: Arc::clone(&scope.0),
            child: None,
        };
        daemon.launch();
        daemon
    }

    pub fn pid(&self) -> u32 {
        self.child.as_ref().expect("the daemon is stopped").id()
    }

    /// SIGKILL, so the daemon gets no chance to tidy up.
    pub fn kill(&mut self) {
        let mut child = self.child.take().expect("the daemon is stopped");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    pub fn terminate(&mut self) {
        let mut child = self.child.take().expect("the daemon is stopped");
        let pid = Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
        kill_process(pid, Signal::TERM).unwrap();
        wait_bounded(&mut child);
    }

    /// Starts the daemon on the same folder, stopping it with SIGTERM first if it still runs.
    pub fn restart(&mut self) {
        if self.child.is_some() {
            self.terminate();
        }
        self.launch();
    }

    pub fn aspc(&self, args: &[&str]) -> Command {
        let aspc = Path::new(env!("CARGO_BIN_EXE_airspaced")).with_file_name("aspc");
        assert!(
            aspc.is_file(),
            "missing {}; run `cargo build -p aspc` first",
            aspc.display()
        );
        let mut command = self.scope.command(&aspc);
        command.args(args);
        command
    }

    pub fn state(&self) -> &Path {
        &self.scope.state
    }

    pub fn socket(&self) -> &Path {
        &self.scope.socket
    }

    fn launch(&mut self) {
        let log_path = self.scope.root.join("daemon.log");
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .unwrap();
        // LISTEN_PID has to be the daemon's own pid, which only the process itself knows before
        // exec.
        let mut command = self.scope.command(Path::new("/bin/sh"));
        command
            .arg("-c")
            .arg(r#"if [ -n "$LISTEN_FDS" ]; then export LISTEN_PID=$$; fi; exec "$0""#)
            .arg(env!("CARGO_BIN_EXE_airspaced"))
            .stdout(Stdio::null())
            .stderr(log);
        self.scope.manager.hand_over(&mut command);
        let mut child = command.spawn().unwrap();
        let started = Instant::now();
        while !answers_hello(&self.scope.socket, child.id()) {
            if child.try_wait().unwrap().is_some() || started.elapsed() > HANG {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "daemon did not come up: {}",
                    fs::read_to_string(&log_path).unwrap_or_default()
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
        self.child = Some(child);
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let sessions = lock(&self.scope.sessions).clone();
        if sessions.is_empty() {
            return;
        }
        for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
                .and_then(Pid::from_raw)
            else {
                continue;
            };
            if session_of(&entry.path()).is_some_and(|session| sessions.contains(&session)) {
                let _ = kill_process(pid, Signal::KILL);
            }
        }
    }
}

/// Read from `stat` because `getsid` returns 0 for kernel threads, which `rustix` panics on.
fn session_of(process: &Path) -> Option<Pid> {
    let stat = fs::read_to_string(process.join("stat")).ok()?;
    let (_, fields) = stat.rsplit_once(") ")?;
    Pid::from_raw(fields.split(' ').nth(3)?.parse().ok()?)
}

pub fn wait_bounded(child: &mut Child) -> std::process::ExitStatus {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if started.elapsed() > HANG {
            let _ = child.kill();
            let _ = child.wait();
            panic!("process {} did not exit", child.id());
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn answers_hello(socket: &Path, pid: u32) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };
    stream.set_read_timeout(Some(HANG)).unwrap();
    let hello =
        "{\"type\":\"hello\",\"proto\":1,\"client\":\"aspc\",\"client_version\":\"0.1.0\"}\n";
    let mut line = String::new();
    if stream.write_all(hello.as_bytes()).is_err()
        || BufReader::new(stream).read_line(&mut line).is_err()
    {
        return false;
    }
    serde_json::from_str::<serde_json::Value>(&line)
        .is_ok_and(|reply| reply["type"] == "hello" && reply["pid"] == pid)
}

/// The part of systemd's service manager that holds a service's descriptors across restarts.
pub struct FakeManager {
    shared: Arc<Shared>,
    socket: PathBuf,
    worker: Option<JoinHandle<()>>,
}

struct Shared {
    receiver: UnixDatagram,
    store: Mutex<Store>,
    stopping: AtomicBool,
}

struct Store {
    entries: Vec<(String, File)>,
    refuse: bool,
    table: PathBuf,
}

impl FakeManager {
    fn start(root: &Path) -> Self {
        let socket = root.join("notify.sock");
        let table = root.join("fdstore.table");
        fs::write(&table, "").unwrap();
        let stub = root.join("bin/systemd-analyze");
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$#\" -ne 3 ] || [ \"$1\" != --user ] || [ \"$2\" != fdstore ]; then\n\
             \x20   echo \"stub systemd-analyze: unexpected arguments: $*\" >&2\n\
             \x20   exit 1\n\
             fi\n\
             if [ -s '{table}' ]; then exec cat '{table}'; fi\n\
             echo \"No file descriptors in fdstore of '$3'.\" >&2\n",
            table = table.display()
        );
        fs::write(&stub, script).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o700)).unwrap();
        let shared = Arc::new(Shared {
            receiver: UnixDatagram::bind(&socket).unwrap(),
            store: Mutex::new(Store {
                entries: Vec::new(),
                refuse: false,
                table,
            }),
            stopping: AtomicBool::new(false),
        });
        let worker = thread::spawn({
            let shared = Arc::clone(&shared);
            move || {
                while !shared.stopping.load(Ordering::SeqCst) {
                    let mut ready = [PollFd::new(&shared.receiver, PollFlags::IN)];
                    match poll(&mut ready, None) {
                        Ok(_) | Err(rustix::io::Errno::INTR) => drop(shared.drain()),
                        Err(error) => panic!("polling the notify socket: {error}"),
                    }
                }
            }
        });
        Self {
            shared,
            socket,
            worker: Some(worker),
        }
    }

    /// Name and inode of every stored descriptor, oldest first.
    pub fn stored(&self) -> Vec<(String, u64)> {
        self.shared
            .drain()
            .entries
            .iter()
            .map(|(name, file)| (name.clone(), file.metadata().unwrap().ino()))
            .collect()
    }

    pub fn drop_entry(&self, name: &str) {
        let mut store = self.shared.drain();
        store.entries.retain(|(stored, _)| stored != name);
        store.publish();
    }

    /// While set, newly sent descriptors are closed instead of stored, as by a full store.
    pub fn refuse_new(&self, refuse: bool) {
        self.shared.drain().refuse = refuse;
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Gives `command` the notify socket and the stored descriptors as 3 and up.
    #[allow(unsafe_code)]
    fn hand_over(&self, command: &mut Command) {
        command.env("NOTIFY_SOCKET", &self.socket);
        let store = self.shared.drain();
        if store.entries.is_empty() {
            return;
        }
        let names: Vec<&str> = store
            .entries
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        command
            .env("LISTEN_FDS", names.len().to_string())
            .env("LISTEN_FDNAMES", names.join(":"));
        // Duplicated above the target numbers, so placing one cannot overwrite another.
        let above = FIRST_LISTEN_FD + i32::try_from(names.len()).unwrap();
        let sources: Vec<OwnedFd> = store
            .entries
            .iter()
            .map(|(_, file)| rustix::io::fcntl_dupfd_cloexec(file, above).unwrap())
            .collect();
        // SAFETY: the closure runs between fork and exec and only calls dup2 on descriptors made
        // before the fork. Each target is wrapped only to name its number and is never closed.
        unsafe {
            command.pre_exec(move || {
                for (number, source) in (FIRST_LISTEN_FD..).zip(&sources) {
                    let mut target = ManuallyDrop::new(OwnedFd::from_raw_fd(number));
                    rustix::io::dup2(source, &mut target)?;
                }
                Ok(())
            });
        }
    }
}

impl Drop for FakeManager {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        let woken = UnixDatagram::unbound().and_then(|waker| waker.send_to(b"", &self.socket));
        if let (Ok(_), Some(worker)) = (woken, self.worker.take()) {
            let _ = worker.join();
        }
    }
}

impl Shared {
    /// Applies every message already queued, so a caller sees all that was sent before it asked.
    fn drain(&self) -> MutexGuard<'_, Store> {
        let mut store = lock(&self.store);
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
        let mut bytes = [0; 4096];
        loop {
            let mut control = RecvAncillaryBuffer::new(&mut space);
            let received = match recvmsg(
                &self.receiver,
                &mut [IoSliceMut::new(&mut bytes)],
                &mut control,
                RecvFlags::CMSG_CLOEXEC | RecvFlags::DONTWAIT,
            ) {
                Ok(received) => received,
                Err(rustix::io::Errno::AGAIN) => return store,
                Err(rustix::io::Errno::INTR) => continue,
                Err(error) => panic!("reading the notify socket: {error}"),
            };
            let mut fds = Vec::new();
            for message in control.drain() {
                if let RecvAncillaryMessage::ScmRights(rights) = message {
                    fds.extend(rights);
                }
            }
            store.apply(&String::from_utf8_lossy(&bytes[..received.bytes]), fds);
        }
    }
}

impl Store {
    /// Descriptors not kept are closed on return, which is all that `BARRIER=1` asks for.
    fn apply(&mut self, message: &str, fds: Vec<OwnedFd>) {
        let has = |line: &str| message.lines().any(|found| found == line);
        let name = message
            .lines()
            .find_map(|line| line.strip_prefix("FDNAME="));
        if has("FDSTOREREMOVE=1") {
            if let Some(name) = name {
                self.entries.retain(|(stored, _)| stored != name);
            }
        } else if has("FDSTORE=1") && !self.refuse {
            let name = name.unwrap_or("stored");
            self.entries
                .extend(fds.into_iter().map(|fd| (name.to_owned(), File::from(fd))));
        }
        self.publish();
    }

    fn publish(&self) {
        let rows: Vec<[String; 7]> = self
            .entries
            .iter()
            .map(|(name, file)| row(name, file))
            .collect();
        let text = if rows.is_empty() {
            String::new()
        } else {
            fdstore_table(&rows)
        };
        let next = self.table.with_extension("next");
        fs::write(&next, text).unwrap();
        fs::rename(next, &self.table).unwrap();
    }
}

fn row(name: &str, file: &File) -> [String; 7] {
    let meta = file.metadata().unwrap();
    let kind = meta.file_type();
    let kind = if kind.is_file() {
        "reg"
    } else if kind.is_dir() {
        "dir"
    } else if kind.is_socket() {
        "sock"
    } else if kind.is_fifo() {
        "fifo"
    } else {
        "chr"
    };
    let number = file.as_raw_fd();
    let path = fs::read_link(format!("/proc/self/fd/{number}")).unwrap();
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{number}")).unwrap();
    let flags = info
        .lines()
        .find_map(|line| line.strip_prefix("flags:"))
        .and_then(|octal| u32::from_str_radix(octal.trim(), 8).ok())
        .unwrap();
    let access = ["ro", "wo", "rw", "rw"][(flags & 3) as usize];
    [
        name.to_owned(),
        kind.to_owned(),
        device(meta.dev()),
        meta.ino().to_string(),
        if meta.rdev() == 0 {
            "-".to_owned()
        } else {
            device(meta.rdev())
        },
        path.display().to_string(),
        access.to_owned(),
    ]
}

fn device(number: u64) -> String {
    let major = ((number >> 8) & 0xfff) | ((number >> 32) & !0xfff);
    let minor = (number & 0xff) | ((number >> 12) & !0xff);
    format!("{major}:{minor}")
}

/// The table `systemd-analyze fdstore` prints: padded columns one space apart, the inode column
/// right-aligned and the last column unpadded.
pub fn fdstore_table(rows: &[[String; 7]]) -> String {
    let header = [
        "FDNAME", "TYPE", "DEVNO", "INODE", "RDEVNO", "PATH", "FLAGS",
    ]
    .map(str::to_owned);
    let lines: Vec<&[String; 7]> = std::iter::once(&header).chain(rows).collect();
    let widths: [usize; 7] =
        std::array::from_fn(|at| lines.iter().map(|line| line[at].len()).max().unwrap_or(0));
    let mut table = String::new();
    for line in lines {
        for (at, (cell, width)) in line.iter().zip(widths).enumerate() {
            match at {
                3 => write!(table, "{cell:>width$} ").unwrap(),
                6 => writeln!(table, "{cell}").unwrap(),
                _ => write!(table, "{cell:<width$} ").unwrap(),
            }
        }
    }
    table
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `None` for a `.tmp` file that the running daemon renamed away after it was listed.
#[allow(dead_code)]
pub fn read_listed(path: &std::path::Path) -> Option<Vec<u8>> {
    match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && path.extension().is_some_and(|extension| extension == "tmp") =>
        {
            None
        }
        Err(error) => panic!("read {}: {error}", path.display()),
    }
}
