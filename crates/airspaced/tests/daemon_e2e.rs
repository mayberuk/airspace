//! The real `airspaced` and `aspc` binaries against each other, one daemon per test in its own
//! temporary directory.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead as _, BufReader, ErrorKind, Read as _, Write as _};
use std::ops::Index;
use std::os::fd::AsFd as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
conflicts = [{ name = 'fake-scheduler', socket = 'CONFLICT_SOCKET' }]
[profiles.gaming]
max_threads = 8
";

const REPO: &str = "version = 1
[resources.lock]
capacity = 1
[steps.other]
run = 'true'
uses = ['lock']
[steps.hold]
run = 'sleep 2'
uses = ['lock']
[steps.fail]
run = 'echo seed=$AIRSPACE_SEED; echo units={units}; exit 3'
units = ['t/*.sh']
shards = 2
[steps.slow]
run = 'echo before; sleep 1; echo after >&2; exit 3'
[gates]
otherg = ['other']
holdg = ['hold']
failg = ['fail']
slowg = ['slow']
";

const STATUS_KEYS: [&str; 20] = [
    "conflicts",
    "enforcement",
    "facts",
    "free_threads",
    "gates",
    "holds",
    "host",
    "kept_threads",
    "margin_bytes",
    "memory_model",
    "mode",
    "pressure",
    "profile",
    "proto",
    "queued",
    "running",
    "sampled_at",
    "serial",
    "server_version",
    "type",
];

const HOST_KEYS: [&str; 8] = [
    "busy_threads",
    "mem_available",
    "mem_total",
    "mem_used",
    "name",
    "psi_mem_full_avg10",
    "psi_mem_some_avg10",
    "threads",
];

const RUNNING_KEYS: [&str; 13] = [
    "argv",
    "gate",
    "id",
    "job",
    "kind",
    "label",
    "mem_current",
    "of",
    "repo",
    "shard",
    "started_at",
    "step",
    "threads",
];

const QUEUED_KEYS: [&str; 13] = [
    "detail", "gate", "id", "job", "kind", "need", "position", "reason", "repo", "shard", "since",
    "step", "threads",
];

const NEED_KEYS: [&str; 7] = ["eta_ms", "free", "holder", "kind", "name", "need", "total"];

#[derive(Debug)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(BTreeMap<String, Json>),
}

static NULL: Json = Json::Null;

impl Index<&str> for Json {
    type Output = Json;

    fn index(&self, key: &str) -> &Json {
        match self {
            Json::Obj(map) => map.get(key).unwrap_or(&NULL),
            _ => &NULL,
        }
    }
}

impl Index<usize> for Json {
    type Output = Json;

    fn index(&self, at: usize) -> &Json {
        match self {
            Json::Arr(items) => items.get(at).unwrap_or(&NULL),
            _ => &NULL,
        }
    }
}

impl Json {
    fn text(&self) -> &str {
        match self {
            Json::Str(text) => text,
            other => panic!("expected a string, found {other:?}"),
        }
    }

    fn text_or_empty(&self) -> &str {
        match self {
            Json::Str(text) => text,
            _ => "",
        }
    }

    fn uint(&self) -> Option<u64> {
        match self {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Json::Num(number) if *number >= 0.0 && number.fract() == 0.0 => Some(*number as u64),
            _ => None,
        }
    }

    fn items(&self) -> &[Json] {
        match self {
            Json::Arr(items) => items,
            other => panic!("expected an array, found {other:?}"),
        }
    }

    fn keys(&self) -> Vec<&str> {
        match self {
            Json::Obj(map) => map.keys().map(String::as_str).collect(),
            other => panic!("expected an object, found {other:?}"),
        }
    }

    fn texts(&self) -> Vec<&str> {
        self.items().iter().map(Json::text).collect()
    }

    fn is_null(&self) -> bool {
        matches!(self, Json::Null)
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn skip_space(&mut self) {
        while self.peek().is_some_and(|byte| byte.is_ascii_whitespace()) {
            self.at += 1;
        }
    }

    fn expect(&mut self, byte: u8) {
        self.skip_space();
        assert_eq!(
            self.peek(),
            Some(byte),
            "json: expected {:?} at byte {}",
            char::from(byte),
            self.at
        );
        self.at += 1;
    }

    fn value(&mut self) -> Json {
        self.skip_space();
        match self.peek().expect("json: unexpected end") {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => Json::Str(self.string()),
            b't' => self.word("true", Json::Bool(true)),
            b'f' => self.word("false", Json::Bool(false)),
            b'n' => self.word("null", Json::Null),
            _ => self.number(),
        }
    }

    fn word(&mut self, word: &str, value: Json) -> Json {
        assert!(
            self.bytes[self.at..].starts_with(word.as_bytes()),
            "json: expected {word} at byte {}",
            self.at
        );
        self.at += word.len();
        value
    }

    fn number(&mut self) -> Json {
        let start = self.at;
        while self
            .peek()
            .is_some_and(|byte| byte.is_ascii_digit() || b"+-.eE".contains(&byte))
        {
            self.at += 1;
        }
        let text = std::str::from_utf8(&self.bytes[start..self.at]).unwrap();
        Json::Num(
            text.parse()
                .unwrap_or_else(|_| panic!("json: bad number {text:?}")),
        )
    }

    fn hex4(&mut self) -> u32 {
        let digits = std::str::from_utf8(&self.bytes[self.at..self.at + 4]).unwrap();
        self.at += 4;
        u32::from_str_radix(digits, 16).unwrap()
    }

    fn string(&mut self) -> String {
        self.expect(b'"');
        let mut out = Vec::new();
        loop {
            let byte = self.peek().expect("json: unterminated string");
            self.at += 1;
            match byte {
                b'"' => return String::from_utf8(out).unwrap(),
                b'\\' => {
                    let escape = self.peek().expect("json: unterminated escape");
                    self.at += 1;
                    let plain = match escape {
                        b'n' => b'\n',
                        b't' => b'\t',
                        b'r' => b'\r',
                        b'b' => 8,
                        b'f' => 12,
                        b'u' => {
                            let mut code = self.hex4();
                            if (0xD800..0xDC00).contains(&code)
                                && self.bytes[self.at..].starts_with(b"\\u")
                            {
                                self.at += 2;
                                code = 0x10000 + ((code - 0xD800) << 10) + (self.hex4() - 0xDC00);
                            }
                            let ch = char::from_u32(code).unwrap_or('\u{fffd}');
                            out.extend_from_slice(ch.to_string().as_bytes());
                            continue;
                        }
                        other => other,
                    };
                    out.push(plain);
                }
                other => out.push(other),
            }
        }
    }

    fn array(&mut self) -> Json {
        self.expect(b'[');
        let mut items = Vec::new();
        self.skip_space();
        if self.peek() == Some(b']') {
            self.at += 1;
            return Json::Arr(items);
        }
        loop {
            items.push(self.value());
            self.skip_space();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b']') => {
                    self.at += 1;
                    return Json::Arr(items);
                }
                other => panic!("json: bad array separator {other:?} at byte {}", self.at),
            }
        }
    }

    fn object(&mut self) -> Json {
        self.expect(b'{');
        let mut map = BTreeMap::new();
        self.skip_space();
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Json::Obj(map);
        }
        loop {
            self.skip_space();
            let key = self.string();
            self.expect(b':');
            map.insert(key, self.value());
            self.skip_space();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b'}') => {
                    self.at += 1;
                    return Json::Obj(map);
                }
                other => panic!("json: bad object separator {other:?} at byte {}", self.at),
            }
        }
    }
}

fn json(text: &str) -> Json {
    let mut parser = Parser {
        bytes: text.as_bytes(),
        at: 0,
    };
    let value = parser.value();
    parser.skip_space();
    assert_eq!(parser.at, text.len(), "json: trailing text in {text:?}");
    value
}

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let dir = std::env::temp_dir().join(format!(
            "aspd-{}-{}-{nanos}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(dir.join("repo/t")).unwrap();
        let dir = dir.canonicalize().unwrap();
        let machine = MACHINE.replace(
            "CONFLICT_SOCKET",
            &dir.join("conflict.sock").to_string_lossy(),
        );
        fs::write(dir.join("machine.toml"), machine).unwrap();
        fs::write(dir.join("repo/airspace.toml"), REPO).unwrap();
        fs::write(dir.join("repo/t/a.sh"), "a\n").unwrap();
        fs::write(dir.join("repo/t/b.sh"), "b\n").unwrap();
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn repo(&self) -> PathBuf {
        self.path("repo")
    }

    fn socket(&self) -> PathBuf {
        self.path("aspc.sock")
    }

    fn command(&self, bin: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(bin);
        command
            .args(args)
            .current_dir(self.repo())
            .env("AIRSPACE_CONFIG", self.path("machine.toml"))
            .env("AIRSPACE_STATE_DIR", self.path("state"))
            .env("AIRSPACE_SOCKET", self.socket())
            .env("NO_COLOR", "1")
            .env_remove("AIRSPACE_JOB_ID")
            .env_remove("AIRSPACE_NO_ROUTE")
            .stdin(Stdio::null());
        command
    }

    fn aspc_bin() -> PathBuf {
        let path = Path::new(env!("CARGO_BIN_EXE_airspaced")).with_file_name("aspc");
        assert!(
            path.is_file(),
            "missing {}; run `cargo build -p aspc` first",
            path.display()
        );
        path
    }

    fn aspc(&self, args: &[&str]) -> Output {
        self.command(&Self::aspc_bin(), args).output().unwrap()
    }

    fn spawn_aspc(&self, args: &[&str]) -> Client {
        Client(
            self.command(&Self::aspc_bin(), args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    fn daemon(&self) -> Daemon {
        self.start_daemon(self.command(Path::new(env!("CARGO_BIN_EXE_airspaced")), &[]))
    }

    fn start_daemon(&self, mut command: Command) -> Daemon {
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path("daemon.log"))
            .unwrap();
        let mut daemon = Daemon(command.stdout(Stdio::null()).stderr(log).spawn().unwrap());
        let started = Instant::now();
        while UnixStream::connect(self.socket()).is_err() {
            assert!(
                daemon.0.try_wait().unwrap().is_none()
                    && started.elapsed() < Duration::from_secs(10),
                "daemon did not come up: {}",
                fs::read_to_string(self.path("daemon.log")).unwrap_or_default()
            );
            thread::sleep(Duration::from_millis(10));
        }
        daemon
    }

    fn status(&self) -> Json {
        let output = self.aspc(&["status", "--json"]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        json(&String::from_utf8(output.stdout).unwrap())
    }

    fn wait_status(&self, what: &str, done: impl Fn(&Json) -> bool) -> Json {
        let started = Instant::now();
        loop {
            let status = self.status();
            if done(&status) {
                return status;
            }
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "timed out waiting for {what}; last status keys {:?}, running {:?}, queued {:?}",
                status.keys(),
                status["running"],
                status["queued"]
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn report(&self, name: &str) -> Json {
        json(&fs::read_to_string(self.path(name)).unwrap())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct Daemon(Child);

impl Daemon {
    /// `Child::kill` is SIGKILL, so the daemon gets no chance to tidy up.
    fn kill(mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Client(Child);

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Client {
    fn exit_code(&mut self) -> Option<i32> {
        let started = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status.code();
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "aspc did not exit"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn running_of<'a>(status: &'a Json, gate: &str) -> Option<&'a Json> {
    status["running"]
        .items()
        .iter()
        .find(|entry| entry["gate"].text_or_empty() == gate)
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn error_codes(output: &Output) -> Vec<String> {
    stderr_of(output)
        .lines()
        .filter_map(|line| line.strip_prefix("ERROR_CODE="))
        .map(str::to_owned)
        .collect()
}

fn sorted(keys: &[&str]) -> Vec<String> {
    let mut keys: Vec<String> = keys.iter().map(|key| (*key).to_owned()).collect();
    keys.sort();
    keys
}

fn owned(keys: Vec<&str>) -> Vec<String> {
    keys.into_iter().map(str::to_owned).collect()
}

#[test]
fn status_has_every_documented_key_and_the_advisory_reason() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    let output = fixture.aspc(&["status", "--json", "--full"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let status = json(&String::from_utf8(output.stdout).unwrap());

    assert_eq!(owned(status.keys()), sorted(&STATUS_KEYS));
    assert_eq!(owned(status["host"].keys()), sorted(&HOST_KEYS));
    assert_eq!(status["type"].text(), "status");
    assert_eq!(status["proto"].uint(), Some(1));
    assert_eq!(status["mode"].text(), "desk");
    assert_eq!(status["memory_model"].text(), "shadow");
    assert_eq!(status["pressure"].text(), "open");
    assert_eq!(status["enforcement"].keys(), ["reason", "state"]);
    assert_eq!(status["enforcement"]["state"].text(), "advisory");
    assert!(
        status["enforcement"]["reason"]
            .text()
            .to_lowercase()
            .contains("advisory"),
        "{:?}",
        status["enforcement"]
    );
    assert_eq!(status["conflicts"].items().len(), 1);
    assert_eq!(status["conflicts"][0]["name"].text(), "fake-scheduler");
    assert!(matches!(
        status["conflicts"][0]["active"],
        Json::Bool(false)
    ));
    assert_eq!(status["profile"].keys(), ["name", "source", "until"]);
    assert_eq!(status["profile"]["name"].text(), "desk");
    assert_eq!(status["profile"]["source"].text(), "default");
    assert!(status["profile"]["until"].is_null());
    assert_eq!(status["holds"].keys(), ["starts", "threads"]);
    assert!(status["holds"]["starts"].is_null());
    assert!(status["holds"]["threads"].items().is_empty());
    assert!(status["running"].items().is_empty());
    assert!(status["queued"].items().is_empty());
    assert!(status["gates"].items().is_empty());
    assert!(status["serial"].items().is_empty());
    assert!(status["host"]["threads"].uint().is_some_and(|n| n >= 1));
    assert!(status["host"]["name"].text().len() > 1);
}

#[test]
fn status_lists_a_running_aspc_run_with_the_argv_it_was_submitted_with() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();

    let mut seen = false;
    for _ in 0..5 {
        let mut job = fixture.spawn_aspc(&["run", "--", "sleep", "0.2"]);
        while job.0.try_wait().unwrap().is_none() {
            let status = fixture.status();
            if let Some(entry) = status["running"]
                .items()
                .iter()
                .find(|entry| entry["kind"].text_or_empty() == "run")
            {
                seen = true;
                assert_eq!(owned(entry.keys()), sorted(&RUNNING_KEYS));
                assert_eq!(entry["argv"].texts(), ["sleep", "0.2"]);
                assert!(entry["id"].text().starts_with("r-"), "{entry:?}");
                assert!(entry["threads"].uint().is_some_and(|n| n >= 1));
                break;
            }
        }
        if seen {
            assert_eq!(job.exit_code(), Some(0));
            break;
        }
    }
    assert!(seen, "never saw the sleep 0.2 job in status");
    fixture.wait_status("the finished job to leave status", |status| {
        status["running"].items().is_empty()
    });
}

#[test]
fn run_passes_the_commands_output_through_and_exits_with_its_status() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();

    let output = fixture.aspc(&[
        "run",
        "--",
        "sh",
        "-c",
        "printf out; printf err >&2; exit 7",
    ]);
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(stdout_of(&output), "out");
    assert!(stderr_of(&output).contains("err"), "{output:?}");

    assert_eq!(fixture.aspc(&["run", "--", "true"]).status.code(), Some(0));
    assert_eq!(fixture.aspc(&["run", "--", "false"]).status.code(), Some(1));

    let pwd = fixture.aspc(&["run", "--", "pwd"]);
    assert_eq!(stdout_of(&pwd), format!("{}\n", fixture.repo().display()));
    let env = fixture
        .command(
            &Fixture::aspc_bin(),
            &["run", "--", "sh", "-c", "printf %s \"$E2E_MARK\""],
        )
        .env("E2E_MARK", "from-the-caller")
        .output()
        .unwrap();
    assert_eq!(stdout_of(&env), "from-the-caller");
}

#[test]
fn run_and_attach_distinguish_launch_errors_from_command_statuses() {
    let fixture = Fixture::new();
    let repo = fixture.repo();
    fs::create_dir(repo.join("blocked")).unwrap();
    fs::create_dir(repo.join("bin")).unwrap();
    fs::write(repo.join("blocked/no-execute"), "exit 0\n").unwrap();
    fs::write(repo.join("blocked/run-from-bin"), "exit 0\n").unwrap();
    symlink("launch-loop", repo.join("launch-loop")).unwrap();
    symlink("/bin/sh", repo.join("bin/run-from-bin")).unwrap();
    symlink("/bin/sh", repo.join("run-from-cwd")).unwrap();
    let _daemon = fixture.daemon();

    let caller_path = Some("blocked:bin:");
    for (args, path, code, slug) in [
        (
            &["./launch-loop"][..],
            caller_path,
            125,
            Some("spawn_failed"),
        ),
        (
            &["no-execute"][..],
            caller_path,
            126,
            Some("not_executable"),
        ),
        (&["missing"][..], caller_path, 127, Some("not_found")),
        (&["sh", "-c", "printf ran; exit 125"][..], None, 125, None),
        (
            &["run-from-bin", "-c", "printf ran; exit 126"][..],
            caller_path,
            126,
            None,
        ),
        (
            &["run-from-cwd", "-c", "printf ran; exit 127"][..],
            caller_path,
            127,
            None,
        ),
    ] {
        let outcome = if slug.is_some() { "error" } else { "failed" };
        let id = format!("run-{code}-{outcome}");
        let report = fixture.path("run.json");
        let mut run = vec![
            "run",
            "--no-fallback",
            "--threads",
            "1",
            "--id",
            &id,
            "--report",
            report.to_str().unwrap(),
            "--",
        ];
        run.extend_from_slice(args);
        let mut client = fixture.command(&Fixture::aspc_bin(), &run);
        match path {
            Some(path) => client.env("PATH", path),
            None => client.env_remove("PATH"),
        };
        let output = client.output().unwrap();
        if slug.is_none() {
            assert_eq!(stdout_of(&output), "ran");
        }
        let expected_close = match slug {
            Some(slug) => format!("aspc: {id} exited {code} ({slug})"),
            None => format!("aspc: {id} exited {code}"),
        };
        for output in [output, fixture.aspc(&["attach", &id])] {
            let stderr = stderr_of(&output);
            assert_eq!(output.status.code(), Some(code), "{stderr}");
            assert_eq!(
                error_codes(&output),
                slug.into_iter().collect::<Vec<_>>(),
                "{stderr}"
            );
            assert_eq!(
                stderr.lines().last(),
                Some(expected_close.as_str()),
                "{stderr}"
            );
        }
        let result = fixture.report("run.json");
        assert_eq!(result["outcome"].text(), outcome);
        assert_eq!(result["exit_code"].uint(), Some(code.try_into().unwrap()));
        if slug.is_some() {
            assert!(result["reason"].text().contains(args[0]), "{result:?}");
        } else {
            assert!(result["reason"].is_null(), "{result:?}");
        }
    }
}

#[test]
fn an_executable_with_a_missing_interpreter_is_a_launch_error() {
    let fixture = Fixture::new();
    let path = fixture.repo().join("bad-interpreter");
    fs::write(&path, "#!/no-such-airspace-interpreter\nexit 0\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    let mut command = fixture.command(Path::new(env!("CARGO_BIN_EXE_airspaced")), &[]);
    command
        .current_dir(&fixture.dir)
        .env("AIRSPACE_STATE_DIR", "state");
    let _daemon = fixture.start_daemon(command);
    let report = fixture.path("run.json");
    let run = fixture.aspc(&[
        "run",
        "--id",
        "missing-interpreter",
        "--report",
        report.to_str().unwrap(),
        "--",
        "./bad-interpreter",
    ]);
    let attached = fixture.aspc(&["attach", "missing-interpreter"]);
    for output in [run, attached] {
        let stderr = stderr_of(&output);
        assert_eq!(output.status.code(), Some(127), "{stderr}");
        assert_eq!(error_codes(&output), ["not_found"], "{stderr}");
        assert_eq!(
            stderr.lines().last(),
            Some("aspc: missing-interpreter exited 127 (not_found)"),
            "{stderr}"
        );
    }
    let result = fixture.report("run.json");
    assert_eq!(result["outcome"].text(), "error");
    assert!(
        result["reason"].text().contains("./bad-interpreter"),
        "{result:?}"
    );
    let why = fixture.aspc(&["--json", "why", "missing-interpreter"]);
    assert_eq!(why.status.code(), Some(0), "{}", stderr_of(&why));
    let why = json(&stdout_of(&why));
    assert!(
        why["finish"]["cause"]
            .text()
            .starts_with("refused before it started: cannot start \"./bad-interpreter\""),
        "{why:?}"
    );
}

#[test]
fn gate_on_a_repo_returns_a_gate_result_as_the_last_json_line() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();

    let output = fixture.aspc(&["gate", "otherg", "--json"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = stdout_of(&output);
    let lines: Vec<Json> = stdout.lines().map(json).collect();
    let (result, events) = lines.split_last().expect("no JSON lines on stdout");
    assert!(
        events
            .iter()
            .all(|event| event["type"].text() != "gate_result"),
        "{stdout}"
    );
    assert_eq!(result["type"].text(), "gate_result");
    assert_eq!(result["proto"].uint(), Some(1));
    assert!(result["id"].text().starts_with("g-"));
    assert_eq!(result["repo"].text(), fixture.repo().to_str().unwrap());
    assert_eq!(result["gate"].text(), "otherg");
    assert_eq!(result["outcome"].text(), "passed");
    assert_eq!(result["exit_code"].uint(), Some(0));
    let steps = result["steps"].items();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0]["step"].text(), "other");
    assert_eq!(steps[0]["outcome"].text(), "passed");
    let shards = steps[0]["shards"].items();
    assert_eq!(shards.len(), 1);
    assert_eq!(shards[0]["shard"].uint(), Some(1));
    assert_eq!(shards[0]["of"].uint(), Some(1));
    assert_eq!(shards[0]["outcome"].text(), "passed");
    assert_eq!(shards[0]["exit_code"].uint(), Some(0));
    assert_eq!(shards[0]["attempts"].uint(), Some(1));

    let status = fixture.status();
    assert_eq!(status["serial"].items().len(), 1);
    assert_eq!(
        status["serial"][0]["repo"].text(),
        fixture.repo().to_str().unwrap()
    );
}

#[test]
fn malformed_and_unreadable_legacy_artifacts_do_not_stop_startup() {
    let fixture = Fixture::new();
    let run = fixture.path("state/runs/g-historical");
    fs::create_dir_all(&run).unwrap();
    let manifest = run.join("manifest.json");
    let plan = run.join("plan.json");
    fs::write(&manifest, b"{broken").unwrap();
    symlink("missing", &plan).unwrap();

    let _daemon = fixture.daemon();
    assert_eq!(fixture.status()["type"].text(), "status");
    assert_eq!(fs::read(&manifest).unwrap(), b"{broken");
    assert_eq!(fs::read_link(&plan).unwrap(), Path::new("missing"));
    let log = fs::read_to_string(fixture.path("daemon.log")).unwrap();
    for path in [manifest, plan] {
        assert_eq!(
            log.lines()
                .filter(|line| line.contains("warning") && line.contains(path.to_str().unwrap()))
                .count(),
            1,
            "{log}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn legacy_hook_logs_are_renamed_only_after_the_writer_closes() {
    let fixture = Fixture::new();
    let hooks = fixture.path("state/hooks");
    let nested = hooks.join("nested");
    fs::create_dir_all(&nested).unwrap();
    let open = hooks.join("s-running.log");
    let closed = nested.join("s-closed.log");
    let teardown = hooks.join("s-current.teardown.log");
    fs::write(&closed, b"legacy diagnostics").unwrap();
    fs::write(&teardown, b"current diagnostics").unwrap();
    let inode = fs::metadata(&closed).unwrap().ino();
    let mut writer = fs::File::create(&open).unwrap();
    writer.write_all(b"before startup\n").unwrap();

    let quarantine = fixture.path("state/legacy-quarantine");
    let daemon = fixture.daemon();
    assert!(open.is_file());
    writer.write_all(b"after startup\n").unwrap();
    assert_eq!(fs::read(&open).unwrap(), b"before startup\nafter startup\n");
    assert_eq!(fs::read(&teardown).unwrap(), b"current diagnostics");
    assert!(!closed.exists());
    let batches = || {
        fs::read_dir(&quarantine)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>()
    };
    let first = batches();
    assert_eq!(first.len(), 1);
    assert_eq!(fs::metadata(&first[0]).unwrap().mode() & 0o777, 0o700);
    let moved = first[0].join("hooks/nested/s-closed.log");
    assert_eq!(fs::metadata(&moved).unwrap().ino(), inode);
    assert_eq!(fs::read(moved).unwrap(), b"legacy diagnostics");
    drop(daemon);
    drop(fixture.daemon());
    assert_eq!(batches(), first);
    assert!(open.is_file());

    drop(writer);
    let _daemon = fixture.daemon();
    assert!(!open.exists());
    let batches = batches();
    assert_eq!(batches.len(), 2);
    let latest = batches.iter().find(|path| **path != first[0]).unwrap();
    assert_eq!(
        fs::read(latest.join("hooks/s-running.log")).unwrap(),
        b"before startup\nafter startup\n"
    );
}

#[test]
fn purge_legacy_requires_confirmation_and_a_stopped_daemon() {
    let fixture = Fixture::new();
    let batch = fixture.path("state/legacy-quarantine/old/hooks");
    fs::create_dir_all(&batch).unwrap();
    fs::write(batch.join("s-old.log"), b"private diagnostics").unwrap();
    let current = fixture.path("state/current");
    fs::write(&current, b"keep").unwrap();
    let daemon = fixture.daemon();

    let refused = fixture.aspc(&["state", "purge-legacy"]);
    assert_eq!(refused.status.code(), Some(64), "{refused:?}");
    let owned = fixture.aspc(&["state", "purge-legacy", "--yes"]);
    assert_eq!(owned.status.code(), Some(69), "{owned:?}");
    assert!(stderr_of(&owned).contains("systemctl --user stop airspace.service"));
    assert!(batch.is_dir());
    drop(daemon);
    for _ in 0..2 {
        let purged = fixture.aspc(&["state", "purge-legacy", "--yes"]);
        assert_eq!(purged.status.code(), Some(0), "{purged:?}");
        assert!(!fixture.path("state/legacy-quarantine").exists());
        assert_eq!(fs::read(&current).unwrap(), b"keep");
    }
}

/// Each of the two units clashes once, beside the other, and passes after that. The pipe holds each
/// until the other has started, so they overlap on any machine.
fn clash_once(fixture: &Fixture) {
    fs::write(
        fixture.repo().join("airspace.toml"),
        "version = 1\n[steps.unit]\nrun = 'sh check.sh {units}'\nunits = ['t/*.sh']\nshards = 1\n[gates]\ndefault = ['unit']\n",
    )
    .unwrap();
    fs::write(
        fixture.repo().join("check.sh"),
        "[ \"$#\" -eq 1 ] || exit 1\n[ ! -e \"$1.ran\" ] || exit 0\n: > \"$1.ran\"\n\
         case $1 in *a.sh) : > meet ;; *) : < meet ;; esac\nexit 1\n",
    )
    .unwrap();
    let pipe = Command::new("mkfifo")
        .arg(fixture.repo().join("meet"))
        .status();
    assert!(pipe.unwrap().success());
}

#[test]
fn attach_to_a_guard_report_gate_never_writes_what_was_dismissed() {
    let fixture = Fixture::new();
    clash_once(&fixture);
    let _daemon = fixture.daemon();
    let report = fixture.path("report.json");
    let gate = fixture.aspc(&["gate", "--report", report.to_str().unwrap()]);
    assert_eq!(gate.status.code(), Some(1), "{}", stderr_of(&gate));
    let result = json(&fs::read_to_string(&report).unwrap());
    assert_eq!(result["serial_proposals"].items().len(), 2);
    for unit in ["t/a.sh", "t/b.sh"] {
        let dismissed = fixture.aspc(&["serial", "dismiss", "--step", "unit", "--unit", unit]);
        assert_eq!(
            dismissed.status.code(),
            Some(0),
            "{}",
            stderr_of(&dismissed)
        );
    }

    let attached = fixture.aspc(&["attach", result["id"].text()]);

    assert_eq!(attached.status.code(), Some(1), "{}", stderr_of(&attached));
    assert!(!fixture.repo().join("airspace.serial.toml").exists());
}

#[test]
fn oversized_guard_write_reports_unapplied_proposals_and_keeps_them_recoverable() {
    let fixture = Fixture::new();
    clash_once(&fixture);
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "commit",
            "--allow-empty",
            "-qm",
            "base",
        ],
    ] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(fixture.repo())
                .status()
                .unwrap()
                .success()
        );
    }
    fs::write(
        fixture.repo().join("large_test.go"),
        format!(
            "package large\n{}",
            "var _ = os.Setenv(\"K\", \"V\")\n".repeat(10_000)
        ),
    )
    .unwrap();
    let _daemon = fixture.daemon();
    let output = fixture.aspc(&[
        "gate",
        "--base",
        "HEAD",
        "--guard",
        "write",
        "--print-logs",
        "none",
    ]);
    assert_eq!(output.status.code(), Some(70), "{}", stderr_of(&output));
    assert!(stderr_of(&output).contains("result truncated, proposals not applied"));
    assert_eq!(error_codes(&output), ["result_truncated"]);
    assert!(!fixture.repo().join("airspace.serial.toml").exists());
    let ledger = fs::read_to_string(fixture.path("state/ledger.jsonl")).unwrap();
    let result = ledger
        .lines()
        .map(json)
        .find(|row| row["rec"]["type"].text_or_empty() == "request_finished")
        .unwrap();
    assert_eq!(result["rec"]["result"]["serial_proposals"].items().len(), 2);
    let id = result["rec"]["result"]["id"].text();
    assert!(
        !fixture
            .path(&format!("state/runs/{id}/serial-proposals-handled"))
            .exists()
    );
    let output = fixture.aspc(&["attach", id]);
    assert_eq!(output.status.code(), Some(70), "{}", stderr_of(&output));
    assert_eq!(error_codes(&output), ["result_truncated"]);
}

#[test]
fn fail_fast_exits_75_while_a_capacity_one_resource_is_held_and_attach_returns_the_result() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();

    // Holding every thread stands in for a busy host: the free lock must still be granted, late.
    let threads = fixture.status()["host"]["threads"]
        .uint()
        .unwrap()
        .to_string();
    let held = fixture.aspc(&[
        "hold",
        "threads",
        &threads,
        "--purpose",
        "busy",
        "--for",
        "5m",
    ]);
    assert_eq!(held.status.code(), Some(0), "{held:?}");
    let mut free = Client(
        fixture
            .command(&Fixture::aspc_bin(), &["gate", "otherg"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    fixture.wait_status("the free-lock gate to queue for a thread", |status| {
        status["queued"]
            .items()
            .iter()
            .any(|entry| entry["gate"].text_or_empty() == "otherg")
    });
    let released = fixture.aspc(&["release", "threads", "busy"]);
    assert_eq!(released.status.code(), Some(0), "{released:?}");
    assert_eq!(free.exit_code(), Some(0));
    let mut free_stderr = String::new();
    free.0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut free_stderr)
        .unwrap();
    assert!(!free_stderr.contains("ERROR_CODE="), "{free_stderr}");

    let mut holder = fixture.spawn_aspc(&["gate", "holdg"]);
    let status = fixture.wait_status("the holding shard", |status| {
        running_of(status, "holdg").is_some()
    });
    let holder_id = running_of(&status, "holdg").unwrap()["id"]
        .text()
        .to_owned();

    let output = fixture.aspc(&["gate", "otherg", "--fail-fast"]);
    assert_eq!(output.status.code(), Some(75), "{output:?}");
    assert_eq!(error_codes(&output), ["queued"]);
    let id = stdout_of(&output).trim_end().to_owned();
    assert!(
        id.starts_with("g-") && !id.contains(char::is_whitespace),
        "{id:?}"
    );
    assert_eq!(stdout_of(&output), format!("{id}\n"));

    let status = fixture.status();
    let queued = status["queued"].items();
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert_eq!(owned(queued[0].keys()), sorted(&QUEUED_KEYS));
    assert_eq!(queued[0]["id"].text(), id);
    assert_eq!(queued[0]["reason"].text(), "resource:lock");
    let need = &queued[0]["need"];
    assert_eq!(owned(need.keys()), sorted(&NEED_KEYS));
    assert_eq!(need["kind"].text(), "resource");
    assert_eq!(need["name"].text(), "lock");
    assert_eq!(need["need"].uint(), Some(1));
    assert_eq!(need["free"].uint(), Some(0));
    assert_eq!(need["total"].uint(), Some(1));
    assert_eq!(need["holder"].text(), holder_id);

    let attached = fixture.aspc(&[
        "attach",
        &id,
        "--report",
        fixture.path("late.json").to_str().unwrap(),
    ]);
    assert_eq!(attached.status.code(), Some(0), "{attached:?}");
    let report = fixture.report("late.json");
    assert_eq!(report["type"].text(), "gate_result");
    assert_eq!(report["id"].text(), id);
    assert_eq!(report["gate"].text(), "otherg");
    assert_eq!(report["outcome"].text(), "passed");
    assert_eq!(report["exit_code"].uint(), Some(0));
    assert!(
        report["waited_ms"].uint().is_some_and(|ms| ms >= 500),
        "{report:?}"
    );
    assert_eq!(holder.exit_code(), Some(0));
}

#[test]
fn a_held_fail_fast_run_starts_on_the_stdio_of_the_caller_that_attaches() {
    let fixture = Fixture::new();
    let mut machine = fs::read_to_string(fixture.path("machine.toml")).unwrap();
    // A run that nobody hands stdio to then ends well before the test runner gives up on it.
    machine.push_str("[queue]\nready_hold = '10s'\n");
    fs::write(fixture.path("machine.toml"), machine).unwrap();
    let _daemon = fixture.daemon();
    let typed = fixture.path("typed");
    fs::write(&typed, "hello\n").unwrap();

    let script = "read -r line; printf 'read %s' \"$line\"; printf 'warned\\n' >&2; exit 23";
    for (name, submit, by_token) in [
        ("custom id", &["--id", "nightly"][..], false),
        ("id like a gate's", &["--id", "g-nightly"][..], false),
        ("generated id", &[][..], false),
        ("token", &["--submission-token", "tok-1"][..], true),
    ] {
        let held = fixture.aspc(&["hold", "starts"]);
        assert_eq!(held.status.code(), Some(0), "{name}: {held:?}");
        let run = [&["run", "--fail-fast"], submit, &["--", "sh", "-c", script]].concat();
        let queued = fixture.aspc(&run);
        assert_eq!(queued.status.code(), Some(75), "{name}: {queued:?}");
        assert_eq!(error_codes(&queued), ["queued"], "{name}");
        let printed = stdout_of(&queued);
        let id = printed.trim_end();
        assert_eq!(printed, format!("{id}\n"), "{name}");
        if submit.first() == Some(&"--id") {
            assert_eq!(id, submit[1], "{name}");
        }
        let released = fixture.aspc(&["release", "starts"]);
        assert_eq!(released.status.code(), Some(0), "{name}: {released:?}");

        // With `--json` a gate's events go to stdout, which belongs to the command of a run.
        let attach = if by_token {
            ["--json", "attach", submit[0], submit[1]].to_vec()
        } else {
            ["--json", "attach", id].to_vec()
        };
        let attached = fixture
            .command(&Fixture::aspc_bin(), &attach)
            .stdin(File::open(&typed).unwrap())
            .output()
            .unwrap();
        let stderr = stderr_of(&attached);
        assert_eq!(attached.status.code(), Some(23), "{name}: {stderr}");
        assert_eq!(stdout_of(&attached), "read hello", "{name}: {stderr}");
        assert!(
            stderr.lines().any(|line| line == "warned"),
            "{name}: {stderr}"
        );
        assert_eq!(
            stderr.lines().last(),
            Some(format!("aspc: {id} exited 23").as_str()),
            "{name}"
        );
    }
}

#[test]
fn attaching_to_an_id_or_token_never_submitted_exits_64() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    for args in [
        &["attach", "nightly"][..],
        &["attach", "r-nightly"],
        &["attach", "g-nightly"],
        &["attach", "--submission-token", "tok-1"],
    ] {
        let output = fixture.aspc(args);
        assert_eq!(output.status.code(), Some(64), "{args:?}: {output:?}");
        assert_eq!(error_codes(&output), ["unknown_id"], "{args:?}");
    }
}

#[test]
fn descriptors_sent_with_an_attach_to_a_gate_are_ignored() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    let gate = fixture.aspc(&["gate", "failg", "--guard", "off", "--json"]);
    assert_eq!(gate.status.code(), Some(1), "{gate:?}");
    let id = json(stdout_of(&gate).lines().last().unwrap())["id"]
        .text()
        .to_owned();

    // `aspc` sends descriptors only to a daemon that does not list `follow`, and this one does.
    let mut socket = UnixStream::connect(fixture.socket()).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    socket
        .write_all(
            b"{\"type\":\"hello\",\"proto\":1,\"client\":\"aspc\",\"client_version\":\"0.1.0\"}\n",
        )
        .unwrap();
    let mut replies = BufReader::new(socket.try_clone().unwrap())
        .lines()
        .map(|line| json(&line.unwrap()));
    assert_eq!(replies.next().unwrap()["type"].text(), "hello");
    let null = File::open("/dev/null").unwrap();
    let request = format!("{{\"type\":\"attach\",\"id\":\"{id}\"}}\n");
    let sent = airspace_server::send_with_fds(
        socket.as_fd(),
        request.as_bytes(),
        &[null.as_fd(), null.as_fd(), null.as_fd()],
    )
    .unwrap();
    assert_eq!(sent, request.len());

    let accepted = replies.next().unwrap();
    assert_eq!(accepted["type"].text(), "accepted", "{accepted:?}");
    assert_eq!(accepted["id"].text(), id);
    assert!(accepted["run"].is_null(), "{accepted:?}");
    let finished = replies
        .find(|reply| reply["type"].text() != "shard")
        .unwrap();
    assert_eq!(finished["type"].text(), "gate_finished", "{finished:?}");
    assert_eq!(finished["result"]["outcome"].text(), "failed");
    assert_eq!(finished["result"]["exit_code"].uint(), Some(1));
}

#[test]
fn a_profile_used_through_the_daemon_survives_a_restart() {
    let fixture = Fixture::new();
    let daemon = fixture.daemon();
    assert_eq!(fixture.status()["mode"].text(), "desk");

    let unknown = fixture.aspc(&["profile", "use", "nonesuch"]);
    assert_eq!(unknown.status.code(), Some(64), "{unknown:?}");
    assert_eq!(error_codes(&unknown), ["unknown_profile"]);
    assert_eq!(fixture.status()["mode"].text(), "desk");

    let used = fixture.aspc(&["profile", "use", "gaming", "--for", "1h"]);
    assert_eq!(used.status.code(), Some(0), "{used:?}");
    let before = fixture.status();
    assert_eq!(before["mode"].text(), "gaming");
    assert_eq!(before["profile"]["name"].text(), "gaming");
    assert_eq!(before["profile"]["source"].text(), "set");
    let until = before["profile"]["until"].text().to_owned();

    daemon.kill();
    let _restarted = fixture.daemon();
    let after = fixture.status();
    assert_eq!(after["mode"].text(), "gaming");
    assert_eq!(after["profile"]["name"].text(), "gaming");
    assert_eq!(after["profile"]["source"].text(), "set");
    assert_eq!(after["profile"]["until"].text(), until);
}

#[test]
fn repro_runs_a_failed_shard_alone_with_its_original_seed_and_units() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();

    let original = fixture.aspc(&[
        "gate",
        "failg",
        "--guard",
        "off",
        "--report",
        fixture.path("original.json").to_str().unwrap(),
    ]);
    assert_eq!(original.status.code(), Some(1), "{original:?}");
    let result = fixture.report("original.json");
    assert_eq!(result["outcome"].text(), "failed");
    let shards = result["steps"][0]["shards"].items();
    assert_eq!(shards.len(), 2, "{shards:?}");
    let target = shards
        .iter()
        .find(|shard| shard["shard"].uint() == Some(2))
        .expect("no shard 2");
    assert_eq!(target["exit_code"].uint(), Some(3));
    let unit = target["units"].texts();
    assert_eq!(unit.len(), 1);
    let original_log = fs::read_to_string(target["log"].text()).unwrap();
    let seed = original_log
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("seed="))
        .expect("the step did not print its seed");
    assert!(
        !seed.is_empty() && seed.bytes().all(|b| b.is_ascii_digit()),
        "{seed:?}"
    );
    assert_eq!(
        original_log.lines().nth(1),
        Some(format!("units={}", unit[0]).as_str())
    );

    let id = result["id"].text();
    let repro = fixture.aspc(&[
        "repro",
        id,
        "--shard",
        "2",
        "--report",
        fixture.path("repro.json").to_str().unwrap(),
    ]);
    assert_eq!(repro.status.code(), Some(1), "{repro:?}");
    let again = fixture.report("repro.json");
    assert_eq!(again["type"].text(), "gate_result");
    let steps = again["steps"].items();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0]["step"].text(), "fail");
    let reran = steps[0]["shards"].items();
    assert_eq!(reran.len(), 1, "{reran:?}");
    assert_eq!(reran[0]["shard"].uint(), Some(2));
    assert_eq!(reran[0]["units"].texts(), unit);
    assert_eq!(reran[0]["exit_code"].uint(), Some(3));
    assert_eq!(
        fs::read_to_string(reran[0]["log"].text()).unwrap(),
        original_log
    );
}

#[test]
fn repro_refuses_an_unknown_gate_id() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    let output = fixture.aspc(&["repro", "g-20200101T000000-0001", "--shard", "1"]);
    assert_eq!(output.status.code(), Some(64), "{output:?}");
    assert_eq!(error_codes(&output), ["unknown_id"]);
}

#[test]
fn attach_reports_the_real_exit_status_of_a_shard_that_outlived_a_killed_daemon() {
    let fixture = Fixture::new();
    let daemon = fixture.daemon();
    let mut follower = fixture.spawn_aspc(&["gate", "slowg", "--guard", "off"]);
    let status = fixture.wait_status("the slow shard", |status| {
        running_of(status, "slowg").is_some()
    });
    let id = running_of(&status, "slowg").unwrap()["id"]
        .text()
        .to_owned();

    daemon.kill();
    let _restarted = fixture.daemon();
    let attached = fixture.aspc(&[
        "attach",
        &id,
        "--report",
        fixture.path("adopted.json").to_str().unwrap(),
    ]);
    assert_eq!(attached.status.code(), Some(1), "{attached:?}");
    let result = fixture.report("adopted.json");
    assert_eq!(result["id"].text(), id);
    assert_eq!(result["outcome"].text(), "failed");
    let shard = &result["steps"][0]["shards"][0];
    assert_eq!(shard["outcome"].text(), "failed");
    assert_eq!(shard["exit_code"].uint(), Some(3));
    assert_eq!(shard["attempts"].uint(), Some(1));
    assert_eq!(
        fs::read_to_string(shard["log"].text()).unwrap(),
        "before\nafter\n"
    );
    let _ = follower.exit_code();
}

#[test]
fn a_hello_with_protocol_2_is_refused_and_aspc_exits_78() {
    let fixture = Fixture::new();
    let _daemon = fixture.daemon();
    let timeout = Duration::from_secs(5);
    let hello = |proto: u32| {
        format!(
            "{{\"type\":\"hello\",\"proto\":{proto},\"client\":\"aspc\",\"client_version\":\"0.1.0\"}}\n"
        )
    };

    let mut raw = UnixStream::connect(fixture.socket()).unwrap();
    raw.set_read_timeout(Some(timeout)).unwrap();
    raw.write_all(hello(2).as_bytes()).unwrap();
    let mut reader = BufReader::new(raw);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .expect("reading the daemon's protocol 2 refusal");
    let reply = json(&line);
    assert_eq!(reply["type"].text(), "error");
    assert_eq!(reply["code"].text(), "version_skew");
    assert_ne!(reply["message"].text(), "");
    let mut trailing = [0];
    assert_eq!(
        reader
            .read(&mut trailing)
            .expect("waiting for the daemon to close the refused connection"),
        0,
        "the server kept talking after refusing"
    );

    let proxy_path = fixture.path("proxy.sock");
    let listener = UnixListener::bind(&proxy_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let daemon_socket = fixture.socket();
    let proxy = thread::spawn(move || {
        let started = Instant::now();
        let client = loop {
            match listener.accept() {
                Ok((client, _)) => break client,
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    assert!(
                        started.elapsed() < timeout,
                        "timed out waiting for aspc to connect to the protocol proxy"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("accepting the aspc protocol proxy connection: {err}"),
            }
        };
        client.set_read_timeout(Some(timeout)).unwrap();
        let mut from_client = String::new();
        BufReader::new(client.try_clone().unwrap())
            .read_line(&mut from_client)
            .expect("reading the aspc hello on the protocol proxy");
        let mut upstream = UnixStream::connect(daemon_socket).unwrap();
        upstream.set_read_timeout(Some(timeout)).unwrap();
        upstream
            .write_all(from_client.replace("\"proto\":1", "\"proto\":2").as_bytes())
            .unwrap();
        let mut reply = String::new();
        BufReader::new(upstream)
            .read_line(&mut reply)
            .expect("reading the daemon's refusal on the protocol proxy");
        (&client).write_all(reply.as_bytes()).unwrap();
        from_client
    });
    let output = fixture.aspc(&["status", "--socket", proxy_path.to_str().unwrap()]);
    let sent = proxy.join().unwrap();
    assert!(sent.contains("\"proto\":1"), "{sent}");
    assert_eq!(output.status.code(), Some(78), "{output:?}");
    assert_eq!(stdout_of(&output), "");
    assert_eq!(error_codes(&output), ["version_skew"]);

    assert_eq!(fixture.status()["type"].text(), "status");
}
