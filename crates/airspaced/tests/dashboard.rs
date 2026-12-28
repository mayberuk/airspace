use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ADVISORY: &str = "[enforcement]
mode = 'advisory'
conflicts = []
";
const DASHBOARD_LINE: &str = "airspaced: dashboard http://";

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(dashboard: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let dir = std::env::temp_dir().join(format!(
            "aspd-web-{}-{}-{nanos}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        fs::write(
            dir.join("machine.toml"),
            format!("{ADVISORY}[dashboard]\n{dashboard}"),
        )
        .unwrap();
        Self { dir }
    }

    fn command(&self, bin: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(bin);
        command
            .args(args)
            .current_dir(&self.dir)
            .env("AIRSPACE_CONFIG", self.dir.join("machine.toml"))
            .env("AIRSPACE_STATE_DIR", self.dir.join("state"))
            .env("AIRSPACE_SOCKET", self.dir.join("aspc.sock"))
            .env("NO_COLOR", "1")
            .env_remove("AIRSPACE_JOB_ID")
            .env_remove("AIRSPACE_NO_ROUTE")
            .stdin(Stdio::null());
        command
    }

    fn aspc(&self, args: &[&str]) -> Output {
        let bin = Path::new(env!("CARGO_BIN_EXE_airspaced")).with_file_name("aspc");
        assert!(
            bin.is_file(),
            "missing {}; run `cargo build -p aspc` first",
            bin.display()
        );
        self.command(&bin, args).output().unwrap()
    }

    fn status(&self) -> String {
        let output = self.aspc(&["status", "--json"]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn daemon(&self) -> Daemon {
        let mut child = self
            .command(Path::new(env!("CARGO_BIN_EXE_airspaced")), &[])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let (send, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { return };
                if send.send(line).is_err() {
                    return;
                }
            }
        });
        let mut daemon = Daemon {
            child,
            lines,
            seen: Vec::new(),
        };
        let started = Instant::now();
        while UnixStream::connect(self.dir.join("aspc.sock")).is_err() {
            assert!(
                daemon.child.try_wait().unwrap().is_none()
                    && started.elapsed() < Duration::from_secs(10),
                "daemon did not come up: {:?}",
                daemon.drain()
            );
            thread::sleep(Duration::from_millis(10));
        }
        daemon
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct Daemon {
    child: Child,
    lines: Receiver<String>,
    seen: Vec<String>,
}

impl Daemon {
    fn line(&mut self, prefix: &str) -> String {
        self.line_within(prefix, Duration::from_secs(10))
    }

    fn line_within(&mut self, prefix: &str, wait: Duration) -> String {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(line) = self.seen.iter().find(|line| line.starts_with(prefix)) {
                return line.clone();
            }
            match self
                .lines
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(line) => self.seen.push(line),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                    panic!("no stderr line starting {prefix:?}; saw {:?}", self.seen)
                }
            }
        }
    }

    fn dashboard_addrs(&mut self, count: usize) -> Vec<SocketAddr> {
        self.line(DASHBOARD_LINE);
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.dashboard_lines().len() < count && Instant::now() < deadline {
            if let Ok(line) = self.lines.recv_timeout(Duration::from_millis(50)) {
                self.seen.push(line);
            }
        }
        self.dashboard_lines()
            .iter()
            .map(|line| line.strip_prefix(DASHBOARD_LINE).unwrap().parse().unwrap())
            .collect()
    }

    fn dashboard_lines(&self) -> Vec<&String> {
        self.seen
            .iter()
            .filter(|line| line.starts_with(DASHBOARD_LINE))
            .collect()
    }

    fn drain(&mut self) -> Vec<String> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.seen.extend(self.lines.iter());
        self.seen.clone()
    }

    fn listening_tcp_ports(&self) -> BTreeSet<u16> {
        let inodes: BTreeSet<String> = fs::read_dir(format!("/proc/{}/fd", self.child.id()))
            .unwrap()
            .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
            .filter_map(|target| {
                let target = target.to_str()?;
                Some(
                    target
                        .strip_prefix("socket:[")?
                        .strip_suffix(']')?
                        .to_owned(),
                )
            })
            .collect();
        let mut ports = BTreeSet::new();
        for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
            let Ok(text) = fs::read_to_string(table) else {
                continue;
            };
            for line in text.lines().skip(1) {
                let fields: Vec<&str> = line.split_whitespace().collect();
                let listening = fields[3] == "0A";
                if listening && inodes.contains(fields[9]) {
                    let port = fields[1].rsplit(':').next().unwrap();
                    ports.insert(u16::from_str_radix(port, 16).unwrap());
                }
            }
        }
        ports
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct HttpReply {
    status: u16,
    body: String,
}

fn http(addr: SocketAddr, head: &str, body: &str) -> HttpReply {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    write!(
        stream,
        "{head}\r\nHost: {addr}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut wire = String::new();
    stream.read_to_string(&mut wire).unwrap();
    let (head, body) = wire.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    HttpReply {
        status,
        body: body.to_owned(),
    }
}

fn hold_starts(addr: SocketAddr, token: Option<&str>) -> HttpReply {
    let authorization = token
        .map(|token| format!("\r\nAuthorization: Bearer {token}"))
        .unwrap_or_default();
    http(
        addr,
        &format!("POST /api/hold_starts HTTP/1.1\r\nContent-Type: application/json{authorization}"),
        "{}",
    )
}

fn host_name() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .unwrap()
        .trim()
        .to_owned()
}

#[test]
fn the_daemon_serves_the_dashboard_and_applies_a_tokened_write() {
    let fixture = Fixture::new("listen = '127.0.0.1:0'\nlan = '127.0.0.1:0'\n");
    let mut daemon = fixture.daemon();
    let addrs = daemon.dashboard_addrs(2);
    assert_eq!(addrs.len(), 2, "{:?}", daemon.seen);
    assert!(addrs.iter().all(|addr| addr.ip().is_loopback()));
    assert_ne!(addrs[0].port(), addrs[1].port());
    assert_eq!(
        daemon.listening_tcp_ports(),
        addrs.iter().map(SocketAddr::port).collect()
    );

    let refused = hold_starts(addrs[0], None);
    assert_eq!(refused.status, 401, "{}", refused.body);
    assert!(fixture.status().contains(r#""holds":{"starts":null"#));

    let output = fixture.aspc(&["dashboard", "token"]);
    assert_eq!(output.status.code(), Some(0));
    let token = String::from_utf8(output.stdout).unwrap().trim().to_owned();
    assert_eq!(token.len(), 64);

    for addr in &addrs {
        let page = http(*addr, "GET / HTTP/1.1", "");
        assert_eq!(page.status, 401, "{addr}");
        let page = http(
            *addr,
            &format!("GET / HTTP/1.1\r\nAuthorization: Bearer {token}"),
            "",
        );
        assert_eq!(page.status, 200, "{addr}");
        assert!(page.body.contains(&host_name()), "{addr}");
    }

    let held = hold_starts(addrs[0], Some(&token));
    assert_eq!(held.status, 200, "{}", held.body);
    assert!(held.body.contains(r#""op":"hold_starts""#), "{}", held.body);
    assert!(!held.body.contains(&token));
    let status = fixture.status();
    assert!(
        status.contains(r#""holds":{"starts":{"until":null}"#),
        "{status}"
    );
    assert!(
        daemon.drain().iter().all(|line| !line.contains(&token)),
        "the token reached stderr"
    );
}

#[test]
fn hosts_from_machine_toml_reach_the_dashboard() {
    let fixture = Fixture::new("listen = '127.0.0.1:0'\nhosts = ['dash.example']\n");
    let mut daemon = fixture.daemon();
    let addr = daemon.dashboard_addrs(1)[0];
    for (host, status) in [("dash.example", "401"), ("other.example", "421")] {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        write!(stream, "GET / HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        assert_eq!(line.split(' ').nth(1), Some(status), "{host}");
    }
}

fn assert_refused_at_start(dashboard: &str, entry: &str) {
    let fixture = Fixture::new(dashboard);
    let mut child = fixture
        .command(Path::new(env!("CARGO_BIN_EXE_airspaced")), &[])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(65), "{stderr}");
    let refusal = format!("dashboard.hosts: \"{entry}\" must be a host name or host:port");
    assert!(stderr.contains(&refusal), "{stderr}");
    assert!(!fixture.dir.join("aspc.sock").exists(), "{stderr}");
}

#[test]
fn a_hosts_entry_with_a_scheme_stops_the_daemon_from_starting() {
    assert_refused_at_start(
        "listen = '127.0.0.1:0'\nhosts = ['https://dash.example']\n",
        "https://dash.example",
    );
}

#[test]
fn any_hosts_entry_that_is_not_a_host_stops_the_daemon_from_starting() {
    for entry in ["dash.example/path", "*.example", "dash.example "] {
        assert_refused_at_start(
            &format!("listen = '127.0.0.1:0'\nhosts = ['{entry}']\n"),
            entry,
        );
    }
    assert_refused_at_start("enabled = false\nhosts = ['*']\n", "*");
}

#[test]
fn a_disabled_dashboard_binds_no_tcp_listener_and_prints_no_dashboard_line() {
    let fixture = Fixture::new("enabled = false\nlisten = '127.0.0.1:0'\n");
    let mut daemon = fixture.daemon();
    fixture.status();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(daemon.listening_tcp_ports(), BTreeSet::new());
    let lines = daemon.drain();
    assert!(
        lines.iter().all(|line| !line.contains("dashboard")),
        "{lines:?}"
    );
}

#[test]
fn a_busy_dashboard_address_prints_the_off_line_and_the_socket_keeps_answering() {
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = busy.local_addr().unwrap();
    let fixture = Fixture::new(&format!("listen = '{addr}'\n"));
    let mut daemon = fixture.daemon();
    let off = daemon.line("airspaced: dashboard off");
    let reason = off
        .strip_prefix(&format!("airspaced: dashboard off — {addr}: "))
        .unwrap_or_else(|| panic!("{off}"));
    assert!(!reason.is_empty(), "{off}");

    assert!(fixture.status().contains(r#""type":"status""#));
    assert!(daemon.child.try_wait().unwrap().is_none());
    assert_eq!(daemon.listening_tcp_ports(), BTreeSet::new());
    assert!(daemon.dashboard_lines().is_empty(), "{:?}", daemon.seen);
    drop(busy);
}

#[test]
fn a_missing_lan_address_is_reported_and_the_local_one_keeps_serving() {
    let fixture = Fixture::new("listen = '127.0.0.1:0'\nlan = '192.0.2.1:7433'\n");
    let mut daemon = fixture.daemon();
    let off = daemon.line("airspaced: dashboard LAN off");
    let cause = off
        .split_once("bind dashboard on 192.0.2.1:7433: ")
        .unwrap_or_else(|| panic!("{off}"))
        .1;
    assert!(!cause.is_empty(), "{off}");
    let addrs = daemon.dashboard_addrs(1);
    assert_eq!(addrs.len(), 1, "{:?}", daemon.seen);
    assert_eq!(http(addrs[0], "GET / HTTP/1.1", "").status, 401);
    assert_eq!(
        daemon.listening_tcp_ports(),
        BTreeSet::from([addrs[0].port()])
    );

    let pid = rustix::process::Pid::from_child(&daemon.child);
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while daemon.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the daemon did not exit");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_lan_address_freed_after_the_start_is_served_within_thirty_seconds() {
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    let lan = busy.local_addr().unwrap();
    let fixture = Fixture::new(&format!("listen = '127.0.0.1:0'\nlan = '{lan}'\n"));
    let mut daemon = fixture.daemon();
    daemon.line("airspaced: dashboard LAN off");
    let local = daemon.dashboard_addrs(1)[0];
    assert_ne!(local, lan);

    drop(busy);
    // The daemon's interval, and room for a slow machine.
    daemon.line_within(&format!("{DASHBOARD_LINE}{lan}"), Duration::from_secs(35));
    assert_eq!(http(lan, "GET / HTTP/1.1", "").status, 401);
}
