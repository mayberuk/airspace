use std::fs::{self, File};
use std::io::{BufReader, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use airspace_proto::{Message, read_line, write_line};
use jiff::{SignedDuration, Timestamp};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags, open};
use rustix::ioctl::{Getter, Setter, ioctl, opcode};
use rustix::termios::{LocalModes, Termios, Winsize, tcgetattr, tcsetwinsize};
use serde_json::{Value, json};

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_for(Path::new(env!("CARGO_BIN_EXE_aspc")), args)
    }

    fn command_for(&self, bin: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(bin);
        command
            .args(args)
            .current_dir(self.0.path())
            .env("AIRSPACE_CONFIG", self.path("machine.toml"))
            .env("AIRSPACE_STATE_DIR", self.path("state"))
            .env("AIRSPACE_SOCKET", self.path("aspc.sock"))
            .env("NO_COLOR", "1");
        command
    }

    fn output(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn listen(&self) -> UnixListener {
        UnixListener::bind(self.path("aspc.sock")).unwrap()
    }
}

struct Peer {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Peer {
    fn accept(listener: &UnixListener) -> Self {
        let timeout = Timespec {
            tv_sec: 2,
            tv_nsec: 0,
        };
        assert_eq!(
            poll(&mut [PollFd::new(listener, PollFlags::IN)], Some(&timeout)).unwrap(),
            1,
            "aspc did not connect to the status socket"
        );
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut peer = Self {
            reader: BufReader::new(stream.try_clone().unwrap()),
            stream,
        };
        peer.expect(&json!({"type":"hello","proto":1,"client":"aspc","client_version":env!("CARGO_PKG_VERSION")}));
        peer
    }

    fn expect(&mut self, expected: &Value) {
        let message = read_line(&mut self.reader).unwrap().unwrap();
        assert_eq!(&serde_json::to_value(message).unwrap(), expected);
    }

    fn send(&mut self, reply: Value) {
        let message: Message = serde_json::from_value(reply).unwrap();
        write_line(&mut self.stream, &message).unwrap();
    }

    fn hello(&mut self, server: Option<Value>) {
        let mut hello = json!({"type":"hello","proto":1,"min_proto":1,"submission_tokens":true,
            "submission_fingerprints":true,"server_version":env!("CARGO_PKG_VERSION"),"pid":1});
        if let Some(server) = server {
            hello["server"] = server;
        }
        self.send(hello);
    }

    fn request(&mut self) {
        self.send(
            json!({"type":"hello","proto":1,"min_proto":1,"submission_tokens":true,"submission_fingerprints":true,
            "server_version":env!("CARGO_PKG_VERSION"),"pid":1}),
        );
        self.expect(&json!({"type":"status"}));
    }
}

fn status() -> Value {
    json!({
        "type":"status","server_version":"0.1.0","proto":1,"mode":"desk",
        "enforcement":{"state":"advisory","reason":""},"memory_model":"shadow","pressure":"open",
        "host":{"name":"box","threads":4,"busy_threads":1.0,"mem_total":8_589_934_592_u64,
            "mem_available":4_294_967_296_u64,"mem_used":4_294_967_296_u64,"psi_mem_some_avg10":0.0,"psi_mem_full_avg10":null},
        "running":[],"queued":[],"conflicts":[],"sampled_at":"2026-01-01T00:00:00Z",
        "free_threads":2,"kept_threads":0,"margin_bytes":0,
        "profile":{"name":"desk","source":"default","until":null},"holds":{"starts":null,"threads":[]},
        "gates":[],"serial":[]
    })
}

#[test]
fn status_and_top_show_the_profile_capacity_and_measured_cpu() {
    for args in [&["status"][..], &["top", "--once"][..]] {
        let output = scripted(args, |mut peer| {
            peer.request();
            let mut doc = status_with_work();
            doc["mode"] = json!("gaming");
            doc["profile"]["name"] = json!("gaming");
            let job = doc["running"][0]["job"].as_str().unwrap();
            doc["facts"] = json!({
                "cpu":{"total":32,"usable":24,"limit":8,"reserved":2,"used":0.4,"used_elsewhere":4,"free_to_start":7},
                "running_cpu":{(job):0.4},
                "memory_rule":"hold"
            });
            peer.send(doc);
        });
        assert_eq!(output.status.code(), Some(0));
        let text = String::from_utf8(output.stdout).unwrap();
        for line in [
            "cpu  32 total · 24 usable · 8 limit (gaming)",
            "2 reserved · 0.4 used · 4 used elsewhere · 7 free to start",
            "0.4 of 1",
            "memory rule hold",
        ] {
            assert!(text.contains(line), "{args:?}: {text}");
        }
    }
}

fn status_with_work() -> Value {
    let mut doc = status();
    doc["running"] = json!([{"id":"g-1","job":"j-1","kind":"shard","repo":"/repo","gate":"unit",
        "step":"test","shard":1,"of":3,"threads":1,"started_at":"2025-12-31T23:59:59Z",
        "mem_current":0,"label":null,"argv":["true"]}]);
    doc["queued"] = json!([
        {"position":1,"id":"g-1","job":"j-2","kind":"shard","repo":"/repo","gate":"unit",
         "step":"test","shard":2,"since":"2025-12-31T23:59:59Z","reason":"cpu","detail":"",
         "need":{"kind":"threads","name":null,"need":3,"free":2,"total":4,"holder":null,"eta_ms":null}},
        {"position":2,"id":"g-1","job":"j-3","kind":"shard","repo":"/repo","gate":"unit",
         "step":"test","shard":3,"since":"2025-12-31T23:59:59Z","reason":"hold","detail":"",
         "need":{"kind":"hold","name":null,"need":null,"free":null,"total":null,"holder":null,"eta_ms":null}}
    ]);

    doc
}

const BOARD: &str = concat!(
    "airspace · box · 4 threads · 8 GiB · desk · advisory\n",
    "cpu  ■···  1/4 busy · 2 idle after 1 headroom\n",
    "mem  ███████████████░░░░░░░░░░░░░░░  4.0G used · 4.0G avail · psi 0.0%\n",
    "\nrunning\nqueued\nserial lane  0 units\n",
);

fn printed(output: &Output, expected: &str) {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
    assert_eq!(output.stderr, b"");
}

fn scripted(args: &[&str], reply: impl FnOnce(Peer) + Send) -> Output {
    let fixture = Fixture::new();
    let listener = fixture.listen();
    std::thread::scope(|scope| {
        scope.spawn(|| reply(Peer::accept(&listener)));
        fixture.output(args)
    })
}

#[test]
fn offline_views_are_plain_text_and_succeed() {
    let fixture = Fixture::new();
    let started = Instant::now();
    printed(&fixture.output(&["status", "--line"]), "airspace off\n");
    assert!(started.elapsed() <= Duration::from_millis(500));
    printed(&fixture.output(&["top", "--once"]), "Offline · 0 s\n");
    printed(&fixture.output(&["top"]), "Offline · 0 s\n");
}

#[test]
fn status_line_uses_the_first_wait_and_every_count_on_one_request() {
    let output = scripted(&["status", "--line"], |mut peer| {
        peer.request();
        let mut doc = status_with_work();
        doc["profile"] = json!({"name":"game","source":"set","until":null});
        doc["holds"]["starts"] = json!({"until":null});
        peer.send(doc);
        assert!(read_line(&mut peer.reader).unwrap().is_none());
    });
    printed(
        &output,
        "2 idle · 1 running · 2 queued (cpu) · game · hold\n",
    );
    printed(
        &scripted(&["status", "--line"], |mut peer| {
            peer.request();
            peer.send(status());
        }),
        "2 idle\n",
    );
}

#[test]
fn status_line_treats_skew_at_hello_or_status_as_success() {
    for during_hello in [true, false] {
        printed(
            &scripted(&["status", "--line"], move |mut peer| {
                if !during_hello {
                    peer.request();
                }
                peer.send(json!({"type":"error","code":"version_skew","message":"incompatible"}));
            }),
            "airspace skew\n",
        );
    }
    printed(
        &scripted(&["status", "--line"], |mut peer| {
            peer.send(
                json!({"type":"hello","proto":3,"min_proto":2,"server_version":"next","pid":1}),
            );
        }),
        "airspace skew\n",
    );
}

#[test]
fn status_line_returns_off_for_wrong_malformed_and_missing_responses() {
    for reply in [
        b"garbage\n".as_slice(),
        b"{\"type\":\"applied\",\"op\":\"x\",\"detail\":\"y\"}\n",
        b"",
    ] {
        printed(
            &scripted(&["status", "--line"], |mut peer| {
                peer.request();
                peer.stream.write_all(reply).unwrap();
            }),
            "airspace off\n",
        );
    }
}

#[test]
fn status_line_bounds_a_silent_hello_and_a_trickling_status() {
    for answer_hello in [false, true] {
        let fixture = Fixture::new();
        let listener = fixture.listen();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut peer = Peer::accept(&listener);
                if answer_hello {
                    peer.request();
                }
                for part in [b"{".as_slice(), b" ", b" ", b" ", b" ", b" ", b" "] {
                    if peer.stream.write_all(part).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            });
            let started = Instant::now();
            printed(&fixture.output(&["status", "--line"]), "airspace off\n");
            assert!(
                started.elapsed() <= Duration::from_millis(500),
                "{:?}",
                started.elapsed()
            );
        });
    }
}

#[test]
fn top_once_and_redirected_top_print_one_empty_contract_frame() {
    for args in [&["top", "--once"][..], &["top"][..]] {
        printed(
            &scripted(args, |mut peer| {
                peer.request();
                peer.send(status());
                assert!(read_line(&mut peer.reader).unwrap().is_none());
            }),
            BOARD,
        );
    }
}

#[test]
fn top_once_includes_the_running_shard_and_both_queued_shards() {
    let output = scripted(&["top", "--once"], |mut peer| {
        peer.request();
        peer.send(status_with_work());
    });
    printed(
        &output,
        concat!(
            "airspace · box · 4 threads · 8 GiB · desk · advisory\n",
            "cpu  ■···  1/4 busy · 2 idle after 1 headroom\n",
            "mem  ███████████████░░░░░░░░░░░░░░░  4.0G used · 4.0G avail · psi 0.0%\n",
            "\nrunning\n",
            "  ▶ g-1     repo        unit   test    shard 1/3  1 thr  0.0G     1s\n",
            "queued\n",
            "  … g-1     repo        unit   test    shard 2/3  wait cpu: needs 3, 2 idle\n",
            "  … g-1     repo        unit   test    shard 3/3  wait hold\n",
            "serial lane  0 units\n",
        ),
    );
}

#[test]
fn status_line_and_top_once_read_a_real_daemon() {
    let fixture = Fixture::new();
    fs::write(
        fixture.path("machine.toml"),
        concat!(
            "[enforcement]\nmode = 'advisory'\nconflicts = []\n",
            "[profile]\ndefault = 'custom'\n[profiles.custom]\nmax_threads = 0\n",
        ),
    )
    .unwrap();
    let binary = Path::new(env!("CARGO_BIN_EXE_aspc")).with_file_name("airspaced");
    assert!(
        binary.is_file(),
        "missing {}; run cargo build -p airspaced",
        binary.display()
    );
    let logfile = fixture.path("daemon.log");
    let mut daemon = Process(
        fixture
            .command_for(&binary, &[])
            .stderr(File::create(&logfile).unwrap())
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    while UnixStream::connect(fixture.path("aspc.sock")).is_err() {
        assert!(
            daemon.0.try_wait().unwrap().is_none() && started.elapsed() < Duration::from_secs(5),
            "{}",
            fs::read_to_string(&logfile).unwrap()
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let selected = fixture.output(&["profile", "use", "custom"]);
    printed(&selected, "using custom\n");
    printed(&fixture.output(&["status", "--line"]), "0 idle\n");
    let output = fixture.output(&["top", "--once"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stderr, b"");
    let text = String::from_utf8(output.stdout).unwrap();
    let rows = text.lines().collect::<Vec<_>>();
    assert!(!text.contains('\x1b'), "{text}");
    assert_eq!(rows.len(), 11, "{text}");
    assert!(
        rows[0].starts_with("airspace · ") && rows[0].ends_with(" · custom · advisory"),
        "{text}"
    );
    assert!(rows[1].starts_with("cpu  "), "{text}");
    assert!(
        rows[3].starts_with("memory  ") && rows[4].contains(" used · "),
        "{text}"
    );
    assert_eq!(
        &rows[6..],
        [
            "",
            "Nothing runs or waits",
            "running",
            "queued",
            "serial lane  0 units"
        ]
    );
}

struct Top {
    child: Process,
    master: File,
    slave: File,
    original: Termios,
    bytes: Vec<u8>,
}

impl Top {
    fn start(fixture: &Fixture, interval: &str, readable_input: bool) -> Self {
        const NUMBER: rustix::ioctl::Opcode = opcode::read::<u32>(b'T', 0x30);
        const UNLOCK: rustix::ioctl::Opcode = opcode::write::<i32>(b'T', 0x31);
        let open_terminal = |path: &Path, access| {
            File::from(
                open(
                    path,
                    access | OFlags::NOCTTY | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .unwrap(),
            )
        };
        let master = open_terminal(Path::new("/dev/ptmx"), OFlags::RDWR);
        // The PTY ioctls take pointers to the lock value and PTY number, respectively.
        let number = unsafe {
            ioctl(&master, Setter::<UNLOCK, i32>::new(0)).unwrap();
            ioctl(&master, Getter::<NUMBER, u32>::new()).unwrap()
        };
        let path = PathBuf::from(format!("/dev/pts/{number}"));
        let slave = open_terminal(&path, OFlags::RDWR);
        let original = tcgetattr(&slave).unwrap();
        set_width(&slave, 100);
        let access = if readable_input {
            OFlags::RDWR
        } else {
            OFlags::WRONLY
        };
        let stdin = open_terminal(&path, access);
        let child = fixture
            .command(&["top", "--interval", interval])
            .stdin(stdin)
            .stdout(slave.try_clone().unwrap())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self {
            child: Process(child),
            master,
            slave,
            original,
            bytes: Vec::new(),
        }
    }

    fn see(&mut self, marker: &str) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !self
            .bytes
            .windows(marker.len())
            .any(|bytes| bytes == marker.as_bytes())
        {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let ready = poll(
                &mut [PollFd::new(&self.master, PollFlags::IN)],
                Some(&Timespec::try_from(remaining).unwrap()),
            )
            .unwrap();
            assert_ne!(
                ready,
                0,
                "missing {marker:?} in {:?}",
                String::from_utf8_lossy(&self.bytes)
            );
            let mut buffer = [0; 2048];
            let count = self.master.read(&mut buffer).unwrap();
            self.bytes.extend_from_slice(&buffer[..count]);
        }
    }

    fn finish(&mut self, key: u8, expected: i32) {
        assert!(
            !tcgetattr(&self.slave)
                .unwrap()
                .local_modes
                .intersects(LocalModes::ICANON | LocalModes::ISIG | LocalModes::ECHO)
        );
        self.master.write_all(&[key]).unwrap();
        self.see("\x1b[?25h\x1b[?1049l");
        assert_eq!(self.child.0.wait().unwrap().code(), Some(expected));
        assert_eq!(
            format!("{:?}", tcgetattr(&self.slave).unwrap()),
            format!("{:?}", self.original)
        );
    }
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn set_width(terminal: &File, width: u16) {
    tcsetwinsize(
        terminal,
        Winsize {
            ws_row: 50,
            ws_col: width,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .unwrap();
}

#[test]
fn live_top_connects_loses_readings_retries_and_resizes() {
    let fixture = Fixture::new();
    let listener = fixture.listen();
    let mut top = Top::start(&fixture, "150ms", true);
    top.see("\x1b[?1049h\x1b[?25l");
    let mut first = Peer::accept(&listener);
    first.request();
    top.see("airspace · Connecting…");
    first.send(status());
    drop(first);
    top.see("serial lane  0 units");

    let time = Instant::now();
    let mut failed = Peer::accept(&listener);
    failed.request();
    failed.stream.write_all(b"not a status reply\n").unwrap();
    drop(failed);
    top.see("Offline · 0 s · last reading 2026-01-01T00:00:00Z");
    assert!(time.elapsed() < Duration::from_millis(450));

    drop(listener);
    fs::remove_file(fixture.path("aspc.sock")).unwrap();
    top.see("Offline · 1 s · last reading 2026-01-01T00:00:00Z");
    set_width(&top.slave, 20);
    let listener = fixture.listen();
    let mut recovered = Peer::accept(&listener);
    recovered.request();
    recovered.send(status());
    top.see("airspace · box · 4 t\r\n");
    top.finish(b'q', 0);
}

#[test]
fn live_top_restores_terminal_on_ctrl_c() {
    let fixture = Fixture::new();
    let mut top = Top::start(&fixture, "30ms", true);
    top.see("Offline · 0 s");
    top.finish(3, 0);
}

#[test]
fn live_top_restores_terminal_on_input_error() {
    let fixture = Fixture::new();
    let mut top = Top::start(&fixture, "30ms", false);
    top.see("Offline · 0 s");
    top.finish(b'q', 70);
}

#[test]
fn top_and_report_refuse_bad_arguments() {
    let fixture = Fixture::new();
    for args in [
        &["top", "--interval", "0s"][..],
        &["top", "--interval", "bad"],
        &["top", "--interval=-1s"],
        &["top", "--interval"],
        &["report", "--days=-1"],
        &["report", "--days", "4294967296"],
        &["report", "--days", "bad"],
        &["report", "--days"],
    ] {
        let output = fixture.output(args);
        assert_eq!(output.status.code(), Some(64), "{output:?}");
        assert_eq!(output.stdout, b"");
        assert!(String::from_utf8_lossy(&output.stderr).ends_with("ERROR_CODE=usage\n"));
    }
}

fn write_rows(path: &Path, rows: &[Value]) {
    let mut file = File::create(path).unwrap();
    for row in rows {
        writeln!(file, "{row}").unwrap();
    }
}

fn history_fixture(fixture: &Fixture) -> (Timestamp, Timestamp, PathBuf) {
    fs::create_dir(fixture.path("state")).unwrap();
    let now = Timestamp::now();
    let ts = Timestamp::from_second(now.as_second().div_euclid(3600) * 3600 - 7200).unwrap();
    let finish = ts + SignedDuration::from_mins(1);
    let repo = fixture.path("project");
    let old = ts - SignedDuration::from_hours(8 * 24);
    let result = json!({
        "type":"gate_result","proto":1,"id":"g-7","repo":repo,"gate":"default",
        "outcome":"passed","exit_code":0,"submitted_at":ts,"finished_at":finish,
        "wall_ms":2000,"waited_ms":5000,"steps":[{"step":"test","outcome":"passed",
            "needs":[],"wall_ms":2000,"shards":[{"shard":1,"of":1,"serial":false,
                "units":["alpha"],"threads":2,"attempts":1,"outcome":"passed","exit_code":0,
                "duration_ms":1000,"log":"/logs/test","peak_bytes":0,"waits":[]}],"guard":[]}],
        "serial_proposals":[],"serial_written":false,"lint":[],"resource_interruptions":[]
    });
    write_rows(
        &fixture.path("state/ledger.jsonl"),
        &[
            json!({"v":1,"rec":{"type":"hold_set","ts":ts,"purpose":"build","threads":2,"until":finish}}),
            json!({"v":1,"rec":{"type":"request_finished","ts":finish,"result":result}}),
            json!({"v":1,"rec":{"type":"hold_set","ts":old,"purpose":"old","threads":10,"until":old + SignedDuration::from_secs(1)}}),
        ],
    );
    write_rows(
        &fixture.path("state/utilisation.jsonl"),
        &[
            json!({"ts":ts,"threads":4,"busy_avg":2.0,"idle_waiting_ms":1_800_000,"idle_waiting_thread_ms":5_400_000}),
            json!({"ts":old,"threads":4,"busy_avg":4.0}),
        ],
    );
    write_rows(
        &fixture.path("state/waits.jsonl"),
        &[json!({"ts":ts,"event":"admit","reason":"hold","waited_ms":5000})],
    );
    write_rows(
        &fixture.path("state/decisions.jsonl"),
        &[
            json!({"ts":ts,"would":"stop","enforced":false,"job":"j-8"}),
            json!({"ts":ts,"would":"stop","enforced":false,"job":"j-8"}),
            json!({"ts":ts,"would":"pause","enforced":true}),
            json!({"ts":ts,"would":"wait","enforced":true}),
            json!({"ts":ts,"would":"stop","enforced":true,"job":"j-7","repo":repo,"step":"test","bytes":2_147_483_648_u64}),
        ],
    );

    (ts, finish, repo)
}

#[test]
#[allow(clippy::too_many_lines)]
fn report_uses_the_requested_window_and_all_history_sections_without_a_daemon() {
    let fixture = Fixture::new();
    let (ts, finish, repo) = history_fixture(&fixture);
    let day = ts.strftime("%Y-%m-%d").to_string();
    let hour = ts.strftime("%Y-%m-%dT%H:00:00Z").to_string();
    let wants = format!(
        concat!(
            "gates  1 · 2s with airspace · 1s one at a time\n",
            "hourly use (UTC)\n",
            "idle while waiting  0.50 h · 1.50 thread-hours · data for 1 hour of 7 days\n",
            "  {}  0.50 h · 1.50 thread-hours\n",
            "held windows  1\n  build  2 thr  {} → {}\n",
            "waiting per day (UTC)\n  {}  5s · hold 5s\n",
            "slowest units\n  project  test  alpha  1s median · 1 runs\n",
            "memory model\n  enforce · 1 day recorded (7 needed) · 1 paused · 1 waited · 1 stopped\n",
            "  {}  j-7  project  test  2.0G\n",
            "  would have stopped 1 job (shadow)\n",
            "suggested values\n  {}  test · 1 run\n    Needs 9 more runs\n"
        ),
        hour,
        ts,
        finish,
        day,
        ts,
        repo.display()
    );
    let state = format!("state  {}", fixture.path("state").display());
    let listener = fixture.listen();
    for online in [true, false] {
        // A daemon that predates the `server` object leaves the client to its own rule.
        let daemon = online.then(|| answer_hello(&listener, None));
        let output = fixture.output(&["report", "--days", "7"]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(output.stderr, b"");
        let text = String::from_utf8(output.stdout).unwrap();
        let mut lines = text.lines();
        assert_eq!(lines.next(), Some(state.as_str()));
        let without_days = lines.by_ref().take(2).collect::<Vec<_>>().join("\n");
        let (calendar, rest): (Vec<_>, Vec<_>) = lines.partition(|line| {
            line.chars()
                .last()
                .is_some_and(|last| matches!(last, '·' | '▄'))
        });
        let used_hour: usize = ts.strftime("%H").to_string().parse().unwrap();
        let mut cells = ['·'; 24];
        cells[used_hour] = '▄';
        assert!(
            calendar.contains(&format!("  {day}  {}", cells.iter().collect::<String>()).as_str())
        );
        assert_eq!(format!("{without_days}\n{}\n", rest.join("\n")), wants);
        if let Some(daemon) = daemon {
            daemon.join().unwrap();
            fs::remove_file(fixture.path("aspc.sock")).unwrap();
        }
    }
    let output = fixture.output(&["report", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stderr, b"");
    let mut doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    let from: Timestamp = doc
        .as_object_mut()
        .unwrap()
        .remove("from")
        .unwrap()
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let to: Timestamp = doc
        .as_object_mut()
        .unwrap()
        .remove("to")
        .unwrap()
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(to.duration_since(from), SignedDuration::from_hours(7 * 24));
    assert_eq!(
        doc,
        json!({"type":"history","days":7,"gates":{"count":1,"wall_ms":2000,"one_at_a_time_ms":1000},
        "hourly":[{"hour":hour,"threads":4,"busy_avg":2.0,"held_avg":2.0 / 60.0,
            "idle_waiting_ms":1_800_000,"idle_waiting_thread_ms":5_400_000}],
        "held_windows":[{"purpose":"build","threads":2,"from":ts,"to":finish}],
        "waiting_per_day":[{"day":day,"waited_ms":5000,"by_reason":{"hold":5000}}],
        "slowest_units":[{"repo":repo,"step":"test","unit":"alpha","median_ms":1000,"runs":1}],
        "suggested_values":[{"repo":repo,"step":"test","runs":1,"missing":9}],
        "memory":{"mode":"enforce","days_recorded":1,"days_required":7,"paused_starts":1,"waited_starts":1,
            "shadow_paused_starts":0,"shadow_waited_starts":0,"shadow_stops":1,
            "stops":[{"ts":ts,"repo":repo,"step":"test","job":"j-7","bytes":2_147_483_648_u64}]}})
    );
    let output = fixture.output(&["report", "--days", "0", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        doc,
        json!({"type":"history","from":doc["to"],"to":doc["to"],"days":0,
        "gates":{"count":0,"wall_ms":0,"one_at_a_time_ms":0},
        "hourly":[],"held_windows":[],"waiting_per_day":[],"slowest_units":[],
        "memory":{"mode":"shadow","days_recorded":0,"days_required":7,"paused_starts":0,"waited_starts":0,"stops":[],
            "shadow_paused_starts":0,"shadow_waited_starts":0,"shadow_stops":0}})
    );
    let output = fixture.output(&["report", "--days", "0"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("\nidle while waiting  no samples\nheld windows  0\n"),
        "{text}"
    );
}

/// Serves one connection that ends after `hello`.
fn answer_hello(listener: &UnixListener, server: Option<Value>) -> std::thread::JoinHandle<()> {
    let listener = listener.try_clone().unwrap();
    std::thread::spawn(move || Peer::accept(&listener).hello(server))
}

#[test]
fn report_reads_the_folder_the_daemon_names() {
    let fixture = Fixture::new();
    history_fixture(&fixture);
    let theirs = fixture.path("daemon-state");
    fs::rename(fixture.path("state"), &theirs).unwrap();
    let listener = fixture.listen();

    let daemon = answer_hello(&listener, Some(json!({"state_dir": theirs})));
    let output = fixture.output(&["report"]);
    daemon.join().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stderr, b"");
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        text.lines().take(2).collect::<Vec<_>>(),
        [
            format!("state  {}", theirs.display()).as_str(),
            "gates  1 · 2s with airspace · 1s one at a time"
        ]
    );

    let daemon = answer_hello(&listener, Some(json!({"state_dir": theirs})));
    let output = fixture.output(&["report", "--json"]);
    daemon.join().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["gates"]["count"], 1);
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("aspc: reporting on {}\n", theirs.display())
    );
}

#[test]
fn report_refuses_a_daemons_folder_it_cannot_read() {
    let fixture = Fixture::new();
    let listener = fixture.listen();
    fs::write(fixture.path("a-file"), "").unwrap();
    for name in ["missing", "a-file"] {
        let theirs = fixture.path(name);
        let daemon = answer_hello(&listener, Some(json!({"state_dir": theirs})));
        let output = fixture.output(&["report"]);
        daemon.join().unwrap();
        assert_eq!(output.status.code(), Some(70), "{output:?}");
        assert_eq!(output.stdout, b"");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains(&format!("history {}: ", theirs.display())),
            "{stderr}"
        );
        assert!(stderr.ends_with("ERROR_CODE=internal\n"), "{stderr}");
    }
}

#[test]
fn report_uses_its_own_rule_when_the_daemon_speaks_another_protocol() {
    let fixture = Fixture::new();
    let listener = fixture.listen();
    let daemon = std::thread::spawn(move || {
        Peer::accept(&listener)
            .send(json!({"type":"error","code":"version_skew","message":"too new"}));
    });
    let output = fixture.output(&["report"]);
    daemon.join().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        text.lines().next(),
        Some(format!("state  {}", fixture.path("state").display()).as_str())
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("too new"), "{stderr}");
}

#[test]
fn suggested_memory_values_can_be_pasted_into_a_declaration() {
    let fixture = Fixture::new();
    let (_, _, repo) = history_fixture(&fixture);
    let path = fixture.path("state/ledger.jsonl");
    let first = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .nth(1)
        .unwrap()
        .to_owned();
    let old: Value = serde_json::from_str(&first).unwrap();
    let records = (1_u64..=10)
        .map(|index| {
            let mut record = old.clone();
            record["rec"]["result"]["id"] = json!(format!("g-{index}"));
            record["rec"]["result"]["steps"][0]["shards"][0]["peak_bytes"] = json!(index * 1024);
            record
        })
        .collect::<Vec<_>>();
    write_rows(&path, &records);

    let output = fixture.output(&["report", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report = printed_json(&output);
    let lines = &report["suggested_values"][0]["lines"];
    assert_eq!(
        lines,
        &json!(["request.memory = \"10KiB\"", "limit.memory = \"20KiB\""])
    );
    let lines = lines
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    fs::create_dir(&repo).unwrap();
    fs::write(
        repo.join("airspace.toml"),
        format!("version = 1\n[steps.test]\nrun = 'true'\n{lines}\n[gates]\ndefault = ['test']\n"),
    )
    .unwrap();
    let checked = fixture
        .command(&["check"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert_eq!(checked.status.code(), Some(0), "{checked:?}");
}

#[test]
fn report_prefers_the_daemons_memory_rule_and_falls_back_to_its_model() {
    for (rule, shown) in [(Some("hold"), "hold"), (None, "enforce")] {
        let fixture = Fixture::new();
        let listener = fixture.listen();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                Peer::accept(&listener).hello(Some(json!({"status_pages":true})));
                let mut peer = Peer::accept(&listener);
                peer.request();
                let mut doc = status();
                doc["memory_model"] = json!("enforce");
                if let Some(rule) = rule {
                    doc["facts"] = json!({"memory_rule":rule});
                }
                peer.send(doc);
            });
            let output = fixture.output(&["report", "--json"]);
            assert_eq!(output.status.code(), Some(0), "{output:?}");
            assert_eq!(printed_json(&output)["memory_rule"], shown);
        });
    }
}

#[test]
fn report_rejects_an_unreadable_state_directory() {
    let fixture = Fixture::new();
    fs::write(fixture.path("state"), "").unwrap();
    let output = fixture.output(&["report"]);
    assert_eq!(output.status.code(), Some(70), "{output:?}");
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr
            .as_bytes()
            .windows(fixture.path("state").as_os_str().as_bytes().len())
            .any(|path| path == fixture.path("state").as_os_str().as_bytes())
    );
    assert!(stderr.ends_with("ERROR_CODE=internal\n"));
}

#[test]
fn report_json_accepts_the_largest_day_count() {
    let fixture = Fixture::new();
    let output = fixture.output(&["report", "--days", "4294967295", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stderr, b"");
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        doc,
        json!({"type":"history","from":Timestamp::MIN,"to":doc["to"],"days":4_294_967_295_u32,
        "gates":{"count":0,"wall_ms":0,"one_at_a_time_ms":0},
        "hourly":[],"held_windows":[],"waiting_per_day":[],"slowest_units":[],
        "memory":{"mode":"shadow","days_recorded":0,"days_required":7,"paused_starts":0,"waited_starts":0,"stops":[],
            "shadow_paused_starts":0,"shadow_waited_starts":0,"shadow_stops":0}})
    );
}

#[test]
fn no_local_uses_the_normal_daemon_exchange() {
    for (args, request, reply) in [
        (
            vec!["status", "--json", "--no-local"],
            json!({"type":"status"}),
            status(),
        ),
        (
            vec!["--no-local", "queue", "--json"],
            json!({"type":"queue"}),
            json!({"type":"queue","entries":[]}),
        ),
        (
            vec!["why", "r-owner", "--no-local", "--json"],
            json!({"type":"why","id":"r-owner"}),
            json!({"type":"why","id":"r-owner","waits":[]}),
        ),
        (
            vec!["cancel", "r-owner", "--json", "--no-local"],
            json!({"type":"cancel","id":"r-owner"}),
            json!({"type":"applied","op":"cancel","detail":"request cancelled"}),
        ),
    ] {
        let output = scripted(&args, |mut peer| {
            peer.send(json!({"type":"hello","proto":1,"min_proto":1,"submission_tokens":true,"submission_fingerprints":true,"server_version":env!("CARGO_PKG_VERSION"),"pid":1}));
            peer.expect(&request);
            peer.send(reply.clone());
        });
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            reply
        );
    }
}

fn unreachable(output: &Output) {
    assert_eq!(output.status.code(), Some(69), "{output:?}");
    assert_eq!(output.stdout, b"");
    assert!(String::from_utf8_lossy(&output.stderr).contains("ERROR_CODE=daemon_unreachable"));
}

#[test]
fn no_local_bounds_silent_hello() {
    for verb in ["status", "version"] {
        let output = scripted(&[verb, "--json", "--no-local"], |mut peer| {
            peer.stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            assert!(
                matches!(read_line(&mut peer.reader), Ok(None)),
                "unbounded {verb} exchange"
            );
        });
        unreachable(&output);
    }
}

#[test]
fn lost_reply_after_hello_is_unknown() {
    for args in [
        &["status", "--json", "--no-local"][..],
        &["status", "--line", "--no-local"],
        &["top", "--once", "--no-local"],
    ] {
        let output = scripted(args, |mut peer| {
            peer.request();
        });
        assert_eq!(output.status.code(), Some(72), "{args:?}");
        assert_eq!(output.stdout, b"");
        assert!(String::from_utf8_lossy(&output.stderr).contains("ERROR_CODE=outcome_unknown"));
    }
}

#[test]
fn busy_local_engine_rechecks_the_daemon_socket() {
    let fixture = Fixture::new();
    let _lock = airspace_store::lock_state_dir(&fixture.path("state")).unwrap();
    let mut child = Process(
        fixture
            .command(&["status", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut wait = String::new();
    std::io::BufRead::read_line(
        &mut BufReader::new(child.0.stderr.take().unwrap()),
        &mut wait,
    )
    .unwrap();
    assert!(wait.contains("engine_busy"));
    let listener = fixture.listen();
    let mut peer = Peer::accept(&listener);
    peer.request();
    peer.send(status());
    let doc: Value = serde_json::from_reader(child.0.stdout.take().unwrap()).unwrap();
    assert_eq!(doc, status());
    assert!(child.0.wait().unwrap().success());

    let fixture = Fixture::new();
    let state = fixture.path("state");
    let _lock = airspace_store::lock_state_dir(&state).unwrap();
    let mut child = Process(
        fixture
            .command(&["status", "--json"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut errors = BufReader::new(child.0.stderr.take().unwrap());
    let mut wait = String::new();
    std::io::BufRead::read_line(&mut errors, &mut wait).unwrap();
    assert!(wait.contains("engine_busy"));
    fs::write(
        state.join("daemon.json"),
        r#"{"pid":1,"boot_id":"b","starttime":2,"version":"0","unit":null}"#,
    )
    .unwrap();
    let started = Instant::now();
    let exit = loop {
        if let Some(exit) = child.0.try_wait().unwrap() {
            break exit;
        }
        assert!(started.elapsed() < Duration::from_secs(5), "still waiting");
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut refusal = String::new();
    errors.read_to_string(&mut refusal).unwrap();
    assert_eq!(exit.code(), Some(69), "{refusal}");
    assert_eq!(
        refusal,
        format!(
            "aspc: the airspace daemon owns {} and is not answering; start airspaced\nERROR_CODE=daemon_owned\n",
            state.display()
        )
    );
}

fn printed_json(output: &Output) -> Value {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn why_prints_the_cause_first_and_the_log_path_last() {
    let why = json!({"type":"why","id":"g-1","waits":[],"finish":{
        "outcome":"failed","cause":"1 of 3 shards failed","exit_code":1,"signal":null,"log":null,
        "run_dir":"/runs/g-1","run_dir_gone":true,"started_at":null,"ended_at":null,
        "shards":[{"step":"unit","shard":2,"outcome":"failed","cause":"killed by SIGKILL",
            "exit_code":null,"signal":9,"log":"/logs/2","run_dir":"/runs/g-1",
            "started_at":null,"ended_at":null}],"more_shards":4}});
    let run = json!({"type":"why","id":"r-1","waits":[],"finish":{
        "outcome":"failed","cause":"the command exited with code 3","exit_code":3,"signal":null,
        "log":"/runs/r-1/log","run_dir":"/runs/r-1","started_at":null,"ended_at":null}});
    for (id, reply, cause, parts, last) in [
        (
            "g-1",
            why,
            "1 of 3 shards failed",
            &[
                "exit 1",
                "run /runs/g-1 (gone)",
                "shard unit 2: killed by SIGKILL",
                "signal 9",
                "log /logs/2",
                "4 more failed shards",
            ][..],
            None,
        ),
        (
            "r-1",
            run,
            "the command exited with code 3",
            &["exit 3", "run /runs/r-1\n"][..],
            Some("log /runs/r-1/log"),
        ),
    ] {
        let output = scripted(&["why", id], |mut peer| {
            peer.hello(None);
            peer.expect(&json!({"type":"why","id":id}));
            peer.send(reply);
        });
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let shown = String::from_utf8(output.stdout).unwrap();
        assert_eq!(shown.lines().next(), Some(cause), "{shown}");
        for part in parts {
            assert!(shown.contains(part), "{part:?}: {shown}");
        }
        if let Some(last) = last {
            assert_eq!(shown.lines().next_back(), Some(last), "{shown}");
        }
    }
}

#[test]
fn a_daemon_with_status_pages_is_asked_for_the_short_or_the_full_form() {
    let pages = || Some(json!({"status_pages":true}));
    let short = json!({"type":"status_page","limit":20});
    for (args, request) in [
        (&["status", "--json"][..], short),
        (
            &["status", "--json", "--full"][..],
            json!({"type":"status"}),
        ),
        (&["status", "--full"][..], json!({"type":"status"})),
        (&["status", "--line"][..], json!({"type":"status"})),
        (&["top", "--once"][..], json!({"type":"status"})),
        (&["status"][..], json!({"type":"status"})),
    ] {
        let output = scripted(args, |mut peer| {
            peer.hello(pages());
            peer.expect(&request);
            peer.send(status_with_work());
        });
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        if args.contains(&"--json") {
            assert_eq!(printed_json(&output), status_with_work(), "{args:?}");
        }
    }
}

#[test]
fn a_section_is_printed_as_one_document_from_every_page() {
    let fixture = Fixture::new();
    let listener = fixture.listen();
    let rows: Vec<Value> = (1..=3).map(|n| json!({"job":format!("j-{n}")})).collect();
    let output = std::thread::scope(|scope| {
        scope.spawn(|| {
            for (after, page, next) in [
                (None, &rows[..2], Some("j-2")),
                (Some("j-2"), &rows[2..], None),
            ] {
                let mut peer = Peer::accept(&listener);
                peer.hello(Some(json!({"status_pages":true})));
                let mut request = json!({"type":"status_page","section":"queued","limit":200});
                if let Some(after) = after {
                    request["after"] = json!(after);
                }
                peer.expect(&request);
                peer.send(json!({"type":"status_page","section":"queued","rows":page,"next":next}));
            }
        });
        fixture.output(&["status", "--section", "queued"])
    });
    assert_eq!(
        printed_json(&output),
        json!({"type":"status_page","section":"queued","rows":rows,"next":null})
    );
}

#[test]
fn a_daemon_without_status_pages_has_its_full_answer_printed() {
    for args in [
        &["status", "--json"][..],
        &["status", "--section", "gates"][..],
    ] {
        let output = scripted(args, |mut peer| {
            peer.request();
            peer.send(status_with_work());
        });
        assert_eq!(printed_json(&output), status_with_work(), "{args:?}");
    }
}

#[test]
fn the_status_forms_exclude_one_another() {
    let fixture = Fixture::new();
    for args in [
        &["status", "--full", "--line"][..],
        &["status", "--full", "--section", "gates"][..],
        &["status", "--section", "gates", "--line"][..],
        &["status", "--section", "holds"][..],
    ] {
        let output = fixture.output(args);
        assert_eq!(output.status.code(), Some(64), "{args:?}: {output:?}");
        assert_eq!(output.stdout, b"", "{args:?}");
    }
}

#[test]
fn doctor_notes_queued_work_that_will_not_survive_a_restart_without_failing() {
    for (detail, note) in [
        (
            "no: the service has no file descriptor store",
            vec![
                "queued work will not survive a restart: the service has no file descriptor store",
            ],
        ),
        ("yes", vec![]),
    ] {
        let output = scripted(&["doctor"], |mut peer| {
            peer.hello(None);
            peer.expect(&json!({"type":"doctor"}));
            peer.send(json!({"type":"doctor","checks":[
                {"name":"queued_survives_restart","ok":true,"detail":detail}
            ]}));
        });

        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        let notes: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with("queued work"))
            .collect();
        assert_eq!(notes, note, "{text}");
    }
}

#[test]
fn why_joins_the_pages_of_a_daemon_that_has_them_and_prints_what_one_reply_would() {
    let record = |at: u32| {
        json!({"ts":"2026-12-11T10:00:00Z","event":"wait","id":"r-1","job":"j-1","kind":"run",
            "repo":null,"gate":null,"step":null,"shard":null,"reason":"cpu",
            "detail":format!("record {at}"),"position":1,"queue_depth":1,"busy_threads":0.0,
            "threads":8,"mem_available":0,"mode":"default","waited_ms":null})
    };
    let finish = json!({"outcome":"passed","cause":"passed","exit_code":0,"signal":null,
        "log":null,"run_dir":"/runs/r-1","run_dir_gone":false,"started_at":null,"ended_at":null,
        "shards":[],"more_shards":0});
    for args in [&["why", "r-1"][..], &["--json", "why", "r-1"]] {
        let whole = scripted(args, |mut peer| {
            peer.hello(None);
            peer.expect(&json!({"type":"why","id":"r-1"}));
            peer.send(
                json!({"type":"why","id":"r-1","waits":[record(1), record(2)],
                "finish":finish}),
            );
        });
        assert_eq!(whole.status.code(), Some(0), "{whole:?}");

        let fixture = Fixture::new();
        let listener = fixture.listen();
        let paged = std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut peer = Peer::accept(&listener);
                peer.hello(Some(json!({"why_pages":true})));
                peer.expect(&json!({"type":"why_page","id":"r-1","limit":200}));
                peer.send(json!({"type":"why_page","id":"r-1","waits":[record(1)],
                    "finish":finish,"next":"1"}));
                let mut peer = Peer::accept(&listener);
                peer.hello(Some(json!({"why_pages":true})));
                peer.expect(&json!({"type":"why_page","id":"r-1","after":"1","limit":200}));
                peer.send(json!({"type":"why_page","id":"r-1","waits":[record(2)],"next":null}));
            });
            fixture.output(args)
        });
        assert_eq!(paged.status.code(), Some(0), "{paged:?}");
        assert_eq!(
            String::from_utf8_lossy(&paged.stdout),
            String::from_utf8_lossy(&whole.stdout)
        );
        assert!(String::from_utf8_lossy(&paged.stdout).contains("record 2"));
    }
}
