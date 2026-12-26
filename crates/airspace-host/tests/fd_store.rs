use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{IoSliceMut, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd as _, OwnedFd};
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

mod support;

use airspace_host::{
    FdStore, ProtectedFile, Slot, StoreFdError, protected_memory, take_listen_fds,
};
use rustix::io::FdFlags;
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};

const CHILD: &str = "AIRSPACE_LISTEN_CHILD";
const SERVICE_DIR: &str = "AIRSPACE_FD_STORE_DIR";
const STOP: &str = "stop the fake manager";

/// One at a time: a tool script cannot be run while another test's fork holds it open for writing.
static ONE_TOOL: Mutex<()> = Mutex::new(());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What arrived on the notify socket: the text and the inode of each descriptor.
type Messages = Arc<Mutex<Vec<(String, Vec<u64>)>>>;

struct Manager {
    dir: tempfile::TempDir,
    socket: PathBuf,
    _folder: fs::File,
    messages: Messages,
    worker: Option<JoinHandle<()>>,
    _one: MutexGuard<'static, ()>,
}

impl Manager {
    fn start() -> Self {
        Self::with_barrier(true)
    }

    /// With `answer` unset the descriptors are kept open, so a barrier never passes.
    fn with_barrier(answer: bool) -> Self {
        let one = lock(&ONE_TOOL);
        let dir = tempfile::tempdir().unwrap();
        let (folder, socket) = support::socket_path(&dir.path().join("notify.sock"));
        let receiver = UnixDatagram::bind(&socket).unwrap();
        let messages = Messages::default();
        let worker = thread::spawn({
            let messages = Arc::clone(&messages);
            move || {
                let mut held = Vec::new();
                loop {
                    let (text, fds) = receive(&receiver);
                    if text == STOP {
                        return;
                    }
                    let inodes = fds
                        .iter()
                        .map(|fd| rustix::fs::fstat(fd).unwrap().st_ino)
                        .collect();
                    lock(&messages).push((text, inodes));
                    if !answer {
                        held.extend(fds);
                    }
                }
            }
        });
        let manager = Self {
            dir,
            socket,
            _folder: folder,
            messages,
            worker: Some(worker),
            _one: one,
        };
        manager.tool("if [ -f \"$dir/table\" ]; then cat \"$dir/table\"; fi");
        manager
    }

    /// Replaces the stub `systemd-analyze`. Every run records its arguments first.
    fn tool(&self, body: &str) {
        let path = self.dir.path().join("systemd-analyze");
        let script = format!(
            "#!/bin/sh\ndir='{}'\nprintf '%s\\n' \"$@\" >>\"$dir/args\"\n{body}\n",
            self.dir.path().display()
        );
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn table(&self, text: &str) {
        fs::write(self.dir.path().join("table"), text).unwrap();
    }

    fn env(&self, capacity: &str) -> impl Fn(&str) -> Option<OsString> {
        let socket = self.socket.clone().into_os_string();
        let mut path = self.dir.path().as_os_str().to_owned();
        path.push(":/usr/bin:/bin");
        let capacity = OsString::from(capacity);
        move |name| match name {
            "NOTIFY_SOCKET" => Some(socket.clone()),
            "FDSTORE" => Some(capacity.clone()),
            "PATH" => Some(path.clone()),
            _ => None,
        }
    }

    fn store(&self, capacity: u32) -> FdStore {
        FdStore::from_env(self.env(&capacity.to_string())).unwrap()
    }

    fn tool_args(&self) -> Vec<String> {
        fs::read_to_string(self.dir.path().join("args"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Every message sent so far; the stop marker is queued behind them.
    fn received(&mut self) -> Vec<(String, Vec<u64>)> {
        if let Some(worker) = self.worker.take() {
            UnixDatagram::unbound()
                .unwrap()
                .send_to(STOP.as_bytes(), &self.socket)
                .unwrap();
            worker.join().unwrap();
        }
        lock(&self.messages).clone()
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        self.received();
    }
}

fn receive(socket: &UnixDatagram) -> (String, Vec<OwnedFd>) {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let mut bytes = [0; 512];
    let received = recvmsg(
        socket,
        &mut [IoSliceMut::new(&mut bytes)],
        &mut control,
        RecvFlags::CMSG_CLOEXEC,
    )
    .unwrap();
    let mut fds = Vec::new();
    for message in control.drain() {
        if let RecvAncillaryMessage::ScmRights(rights) = message {
            fds.extend(rights);
        }
    }
    let text = String::from_utf8_lossy(&bytes[..received.bytes]).into_owned();
    (text, fds)
}

/// Rows as `systemd-analyze` 262 prints them for secret files, whose path holds a space.
fn table(rows: &[(&str, u64)]) -> String {
    let mut text = String::from("FDNAME TYPE DEVNO     INODE RDEVNO PATH                 FLAGS\n");
    for (name, inode) in rows {
        writeln!(
            text,
            "{name} reg  0:15  {inode} -      /secretmem (deleted) rw"
        )
        .unwrap();
    }
    text
}

fn a_file() -> (File, u64) {
    let file = tempfile::tempfile().unwrap();
    let inode = file.metadata().unwrap().ino();
    (file, inode)
}

fn unit() -> String {
    let cgroup = fs::read_to_string("/proc/self/cgroup").unwrap();
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::"));
    path.unwrap().rsplit('/').next().unwrap().to_owned()
}

#[test]
fn a_listed_file_is_stored_after_the_barrier_and_the_table() {
    let mut manager = Manager::start();
    let (file, inode) = a_file();
    manager.table(&table(&[("other", 1), ("inputs-1", inode)]));
    let store = manager.store(8);
    assert_eq!(store.capacity(), 8);
    store.store("inputs-1", file.as_fd(), inode).unwrap();
    assert_eq!(manager.tool_args(), ["--user", "fdstore", &unit()]);
    assert_eq!(
        manager.received(),
        [
            (
                "FDSTORE=1\nFDPOLL=0\nFDNAME=inputs-1".to_owned(),
                vec![inode]
            ),
            ("BARRIER=1".to_owned(), manager.received()[1].1.clone()),
        ]
    );
    assert_eq!(manager.received()[1].1.len(), 1, "one descriptor to close");
}

#[test]
fn systemd_analyze_is_not_given_the_daemons_notify_socket() {
    if std::env::var_os("AIRSPACE_NOTIFY_CHILD").is_none() {
        let _one = lock(&ONE_TOOL);
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "systemd_analyze_is_not_given_the_daemons_notify_socket",
                "--exact",
            ])
            .env("AIRSPACE_NOTIFY_CHILD", "1")
            .env("NOTIFY_SOCKET", "/nonexistent/notify")
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && printed.contains("1 passed"),
            "{printed}"
        );
        return;
    }
    let manager = Manager::start();
    let (file, inode) = a_file();
    manager.table(&table(&[("inputs-1", inode)]));
    manager.tool("printf %s \"${NOTIFY_SOCKET-unset}\" >\"$dir/seen\"\ncat \"$dir/table\"");
    manager
        .store(8)
        .store("inputs-1", file.as_fd(), inode)
        .unwrap();
    let seen = fs::read_to_string(manager.dir.path().join("seen")).unwrap();
    assert_eq!(seen, "unset");
}

#[test]
fn a_file_missing_from_the_table_is_full_only_at_capacity() {
    let manager = Manager::start();
    let (file, inode) = a_file();
    for (case, capacity, rows, full) in [
        ("at capacity", 2, vec![("a", 1), ("b", 2)], true),
        ("over capacity", 1, vec![("a", 1), ("b", 2)], true),
        ("one short of capacity", 3, vec![("a", 1), ("b", 2)], false),
        ("empty store", 8, vec![], false),
        ("wrong inode", 8, vec![("inputs-1", inode + 1)], false),
        ("another name", 8, vec![("inputs-10", inode)], false),
    ] {
        manager.table(&if rows.is_empty() {
            String::new()
        } else {
            table(&rows)
        });
        let result = manager
            .store(capacity)
            .store("inputs-1", file.as_fd(), inode);
        let right = match result {
            Err(StoreFdError::Full) => full,
            Err(StoreFdError::Refused) => !full,
            _ => false,
        };
        assert!(right, "{case}: {result:?}");
    }
}

#[test]
fn a_table_larger_than_a_pipe_is_read_to_its_end() {
    let manager = Manager::start();
    let (file, inode) = a_file();
    let names: Vec<String> = (0..2047).map(|n| format!("queued-request-{n}")).collect();
    let mut rows: Vec<(&str, u64)> = names.iter().map(|name| (name.as_str(), 5)).collect();
    rows.push(("last", inode));
    let text = table(&rows);
    assert!(text.len() > 64 * 1024);
    manager.table(&text);
    manager
        .store(2048)
        .store("last", file.as_fd(), inode)
        .unwrap();
}

#[test]
fn a_tool_that_cannot_answer_leaves_the_store_unconfirmed() {
    let manager = Manager::start();
    let (file, inode) = a_file();
    manager.table(&table(&[("x", inode)]));
    let store = manager.store(8);
    let unconfirmed = |case: &str, store: &FdStore| {
        let result = store.store("x", file.as_fd(), inode);
        assert!(
            matches!(result, Err(StoreFdError::Unconfirmed(_))),
            "{case}: {result:?}"
        );
    };

    manager.tool("cat \"$dir/table\"; exit 1");
    unconfirmed("a tool that fails", &store);
    manager.tool("echo 'no table here'");
    unconfirmed("an unknown answer", &store);
    for (case, body) in [
        ("a silent slow tool", "exec sleep 20"),
        (
            "a tool that answers and then hangs",
            "cat \"$dir/table\"; exec sleep 20 >&-",
        ),
    ] {
        manager.tool(body);
        let started = Instant::now();
        unconfirmed(case, &store);
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_secs(2) && waited < Duration::from_secs(10),
            "{case}: {waited:?}"
        );
    }

    let env = manager.env("8");
    let empty = tempfile::tempdir().unwrap();
    let without_tool = FdStore::from_env(|name| {
        if name == "PATH" {
            Some(empty.path().into())
        } else {
            env(name)
        }
    })
    .unwrap();
    unconfirmed("no tool", &without_tool);
}

#[test]
fn a_barrier_that_does_not_close_leaves_the_store_unconfirmed() {
    let manager = Manager::with_barrier(false);
    let (file, inode) = a_file();
    manager.table(&table(&[("x", inode)]));
    let store = manager.store(8);
    let started = Instant::now();
    let result = store.store("x", file.as_fd(), inode);
    let waited = started.elapsed();
    assert!(
        matches!(result, Err(StoreFdError::Unconfirmed(_))),
        "{result:?}"
    );
    assert!(
        waited >= Duration::from_secs(2) && waited < Duration::from_secs(10),
        "{waited:?}"
    );
    assert!(manager.tool_args().is_empty(), "the table was read");
    let removed = store.remove("x");
    assert!(
        matches!(removed, Err(StoreFdError::Unconfirmed(_))),
        "{removed:?}"
    );
}

/// Sends from new sockets until the receiver's queue takes nothing more; one socket alone can run
/// out of send buffer first.
fn fill_queue(socket: &std::path::Path) {
    loop {
        let sender = UnixDatagram::unbound().unwrap();
        sender.set_nonblocking(true).unwrap();
        let mut sent = 0;
        while sender.send_to(b"x", socket).is_ok() {
            sent += 1;
        }
        if sent == 0 {
            return;
        }
    }
}

#[test]
fn a_notify_socket_that_is_not_read_leaves_the_store_unconfirmed() {
    let dir = tempfile::tempdir().unwrap();
    let (_folder, socket) = support::socket_path(&dir.path().join("notify.sock"));
    let receiver = UnixDatagram::bind(&socket).unwrap();
    let store = FdStore::from_env(|name| match name {
        "NOTIFY_SOCKET" => Some(socket.clone().into()),
        "FDSTORE" => Some("8".into()),
        _ => None,
    })
    .unwrap();
    let (file, inode) = a_file();
    let unconfirmed = |case: &str| {
        let started = Instant::now();
        let result = store.store("x", file.as_fd(), inode);
        let waited = started.elapsed();
        assert!(
            matches!(result, Err(StoreFdError::Unconfirmed(_))),
            "{case}: {result:?}"
        );
        assert!(waited < Duration::from_secs(10), "{case}: {waited:?}");
    };

    fill_queue(&socket);
    unconfirmed("no room for the file");
    receiver.recv(&mut [0; 8]).unwrap();
    unconfirmed("room for the file but not for the barrier");
}

#[test]
fn only_short_lowercase_names_are_sent() {
    let mut manager = Manager::start();
    let (file, inode) = a_file();
    let store = manager.store(8);
    for name in [
        "",
        "abcdefghijklmnopqrstuvwxyz-",
        "Upper",
        "under_score",
        "two\nlines",
        "a:b",
        "a b",
    ] {
        for result in [store.store(name, file.as_fd(), inode), store.remove(name)] {
            assert!(
                matches!(result, Err(StoreFdError::BadName)),
                "{name:?}: {result:?}"
            );
        }
    }
    assert_eq!(manager.received(), []);
    drop(manager);

    let manager = Manager::start();
    for name in ["a", "abcdefghijklmnopqrstuvwxy9", "0-9"] {
        manager.table(&table(&[(name, inode)]));
        manager.store(8).store(name, file.as_fd(), inode).unwrap();
    }
}

#[test]
fn removal_and_readiness_send_their_messages() {
    let mut manager = Manager::start();
    let store = manager.store(8);
    store.remove("inputs-1").unwrap();
    store.notify_ready().unwrap();
    let messages = manager.received();
    let texts: Vec<&str> = messages.iter().map(|(text, _)| text.as_str()).collect();
    assert_eq!(
        texts,
        ["FDSTOREREMOVE=1\nFDNAME=inputs-1", "BARRIER=1", "READY=1"]
    );
    assert!(messages[0].1.is_empty() && messages[2].1.is_empty());
}

#[test]
fn a_store_exists_only_with_a_socket_and_room() {
    let env = |socket: Option<&str>, capacity: Option<&str>| {
        let socket = socket.map(OsString::from);
        let capacity = capacity.map(OsString::from);
        FdStore::from_env(move |name| match name {
            "NOTIFY_SOCKET" => socket.clone(),
            "FDSTORE" => capacity.clone(),
            _ => None,
        })
        .map(|store| store.capacity())
    };
    assert_eq!(env(Some("/run/notify"), Some("2048")), Some(2048));
    for (socket, capacity) in [
        (None, Some("4")),
        (Some(""), Some("4")),
        (Some("relative/notify"), Some("4")),
        (Some("/run/notify"), None),
        (Some("/run/notify"), Some("0")),
        (Some("/run/notify"), Some("-1")),
        (Some("/run/notify"), Some("many")),
    ] {
        assert_eq!(env(socket, capacity), None, "{socket:?} {capacity:?}");
    }
}

#[test]
fn an_abstract_socket_is_reached_and_a_missing_one_is_an_error() {
    let name = format!("airspace-fd-store-test-{}", std::process::id());
    let receiver =
        UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(&name).unwrap()).unwrap();
    let store = |socket: String| {
        FdStore::from_env(move |key| match key {
            "NOTIFY_SOCKET" => Some(socket.clone().into()),
            "FDSTORE" => Some("1".into()),
            _ => None,
        })
        .unwrap()
    };
    store(format!("@{name}")).notify_ready().unwrap();
    assert_eq!(receive(&receiver).0, "READY=1");

    let result = store("/nonexistent/notify".into()).notify_ready();
    assert!(matches!(result, Err(StoreFdError::Send(_))), "{result:?}");
}

/// Descriptors 3 and 4 of this process are two files the parent opened.
fn listen_child(case: &str) {
    let pid = std::process::id();
    let inodes: Vec<u64> = [3, 4]
        .map(|fd| fs::metadata(format!("/proc/self/fd/{fd}")).unwrap().ino())
        .to_vec();
    let (listen_pid, count, names) = match case {
        "match" => (pid, "2", "first:second"),
        "foreign" => (pid + 1, "2", "first:second"),
        "too few names" => (pid, "2", "first"),
        "too many names" => (pid, "1", "first:second"),
        "more than are open" => (pid, "4000000000", "first:second"),
        other => panic!("unknown case {other}"),
    };
    let taken = take_listen_fds(pid, |name| {
        Some(match name {
            "LISTEN_PID" => listen_pid.to_string().into(),
            "LISTEN_FDS" => count.into(),
            "LISTEN_FDNAMES" => names.into(),
            _ => return None,
        })
    });
    let found: Vec<(String, u64)> = taken
        .iter()
        .map(|(name, fd)| (name.clone(), rustix::fs::fstat(fd).unwrap().st_ino))
        .collect();
    let expected = if case == "match" {
        vec![
            ("first".to_owned(), inodes[0]),
            ("second".to_owned(), inodes[1]),
        ]
    } else {
        vec![]
    };
    assert_eq!(found, expected, "{case}");
    for (_, fd) in &taken {
        assert!(
            rustix::io::fcntl_getfd(fd)
                .unwrap()
                .contains(FdFlags::CLOEXEC)
        );
    }
    println!("child ran");
}

#[test]
fn passed_descriptors_are_taken_only_by_the_process_they_name() {
    if let Ok(case) = std::env::var(CHILD) {
        listen_child(&case);
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for name in ["a", "b"] {
        fs::write(dir.path().join(name), name).unwrap();
    }
    for case in [
        "match",
        "foreign",
        "too few names",
        "too many names",
        "more than are open",
    ] {
        let output = Command::new("/bin/sh")
            .args(["-c", r#"exec "$@" 3<a 4<b"#, "sh"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "passed_descriptors_are_taken_only_by_the_process_they_name",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .current_dir(dir.path())
            .env(CHILD, case)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && text.contains("child ran"),
            "{case}: {text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// The service that `packaging/tests/fd-store.sh` runs under real systemd; without its folder this
/// is not a test. With the probe variable it only says whether there is secret memory.
#[test]
fn fd_store_service() {
    if std::env::var_os("AIRSPACE_FD_STORE_PROBE").is_some() {
        match protected_memory() {
            Ok(()) => println!("secret memory: ok"),
            Err(err) => println!("secret memory: {err}"),
        }
        return;
    }
    let Some(dir) = std::env::var_os(SERVICE_DIR).map(PathBuf::from) else {
        return;
    };
    let env = |name: &str| std::env::var_os(name);
    let store = FdStore::from_env(env).expect("no file store in this service");
    let mut report = String::new();
    let stored = take_listen_fds(std::process::id(), env);
    if stored.is_empty() {
        first_start(&store, &mut report);
    } else {
        let remove = dir.join("remove").exists();
        for (name, fd) in stored {
            let file = ProtectedFile::from_fd(fd).unwrap();
            let payload = String::from_utf8(file.payload().unwrap().to_vec()).unwrap();
            let slot = match file.read_slot(0).unwrap() {
                Slot::Complete(bytes) => String::from_utf8(bytes.to_vec()).unwrap(),
                other => format!("{other:?}"),
            };
            let inode = file.inode().unwrap();
            writeln!(report, "kept {name} {inode} '{payload}' '{slot}'").unwrap();
            if remove {
                store.remove(&name).unwrap();
            }
        }
    }
    let mut next = File::create(dir.join("report.next")).unwrap();
    next.write_all(report.as_bytes()).unwrap();
    fs::rename(dir.join("report.next"), dir.join("report")).unwrap();
    store.notify_ready().unwrap();
    loop {
        thread::park();
    }
}

/// Fills a store of two, and records what each attempt was answered.
fn first_start(store: &FdStore, report: &mut String) {
    assert_eq!(store.capacity(), 2);
    let file = |payload: &[u8]| {
        let file = ProtectedFile::create(payload, 1).unwrap();
        file.write_slot(0, b"slot bytes").unwrap();
        file
    };
    let first = file(b"airspace round trip");
    let second = file(b"second file");
    let third = file(b"third file");
    for (case, name, file, inode_off) in [
        ("first", "inputs", &first, 0),
        // systemd keeps one copy of a descriptor, so another name for it is never listed.
        ("duplicate", "again", &first, 0),
        ("wrong-inode", "inputs", &first, 1),
        ("second", "second", &second, 0),
        ("third", "third", &third, 0),
    ] {
        let inode = file.inode().unwrap();
        let result = store.store(name, file.as_fd(), inode + inode_off);
        writeln!(report, "stored {case} {inode} {result:?}").unwrap();
    }
}
