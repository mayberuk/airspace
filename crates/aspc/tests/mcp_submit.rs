//! The submitting MCP tools against a real `airspaced`, and against a scripted daemon where the
//! moment of its answer matters.
#![cfg(target_os = "linux")]

use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process, kill_process_group};
use serde_json::{Value, json};
use tempfile::TempDir;

const BOUND: Duration = Duration::from_secs(60);
const READ_ONLY: &str = "this server only reads; start it with --allow-submit to let it run jobs";
const NOT_A_HANDLE: &str = "only a handle that run or gate returned can be cancelled";
/// Records each start, then waits for `go`. It also ends when its folder goes away, so that a
/// failed test leaves nothing behind.
const HELD: &str = "echo started >> starts; \
    while [ ! -e go ] && [ -d \"$PWD\" ]; do sleep 0.02; done; echo done; exit 7";

struct Fixture {
    dir: TempDir,
    daemon: Option<Child>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.kill_daemon();
        // A client looks for its lost daemon for 30 minutes.
        for pid in with_argument(&self.path("").display().to_string()) {
            let _ = kill_process(pid, Signal::KILL);
        }
        if !thread::panicking() {
            assert!(!self.path("stub-calls").exists(), "a stub was called");
        }
    }
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for name in [
            "bin",
            "home",
            "state",
            "lib",
            "prefix",
            "units",
            "runtime",
            "config",
            "work",
            "work-other",
        ] {
            fs::create_dir(root.join(name)).unwrap();
        }
        // By default one run may take every thread a small host offers, so a second held job
        // would never start beside it. A run still needs one measured idle CPU.
        fs::write(
            root.join("config/machine.toml"),
            "[cpu]\nheadroom_threads = 0\nstart_charge = '0s'\n\
             [profiles.desk]\nmax_threads = 1024\n\
             [memory]\nmode = 'shadow'\n[disk]\nfull = '100%'\nblocked = 100000\n\
             [enforcement]\nmode = 'advisory'\nconflicts = []\n[dashboard]\nenabled = false\n",
        )
        .unwrap();
        for tool in ["sh", "sleep", "cat", "true"] {
            let real = ["/usr/bin", "/bin"].map(|dir| Path::new(dir).join(tool));
            let real = real.iter().find(|path| path.exists()).unwrap();
            symlink(real, root.join("bin").join(tool)).unwrap();
        }
        for tool in [
            "systemctl",
            "loginctl",
            "claude",
            "codex",
            "cursor-agent",
            "gh",
        ] {
            script(
                &root.join("bin").join(tool),
                &format!(
                    "echo {tool} >> '{}'; exit 1",
                    root.join("stub-calls").display()
                ),
            );
        }
        Self { dir, daemon: None }
    }

    /// With a real daemon that is ready.
    fn real() -> Self {
        let mut fixture = Self::new();
        fixture.start_daemon();
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join(name)
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .args(args)
            .current_dir(self.path("work"))
            .stdin(Stdio::null());
        for (name, path) in [
            ("HOME", "home"),
            ("AIRSPACE_STATE_DIR", "state"),
            ("AIRSPACE_SOCKET", "sock"),
            ("AIRSPACE_CONFIG", "config/machine.toml"),
            ("AIRSPACE_LIB_DIR", "lib"),
            ("PREFIX", "prefix"),
            ("SYSTEMD_USER_DIR", "units"),
            ("XDG_RUNTIME_DIR", "runtime"),
            ("TMPDIR", "runtime"),
            ("XDG_CONFIG_HOME", "config"),
            ("PATH", "bin"),
        ] {
            command.env(name, self.path(path));
        }
        command
    }

    fn start_daemon(&mut self) {
        let binary = Path::new(env!("CARGO_BIN_EXE_aspc")).with_file_name("airspaced");
        assert!(
            binary.is_file(),
            "missing {}; run cargo build -p airspaced",
            binary.display()
        );
        let log = fs::File::create(self.path("daemon.log")).unwrap();
        let mut daemon = self.command(binary, &[]).stderr(log).spawn().unwrap();
        wait_for("the daemon", || {
            let said = fs::read_to_string(self.path("daemon.log")).unwrap();
            assert!(daemon.try_wait().unwrap().is_none(), "{said}");
            UnixStream::connect(self.path("sock")).is_ok()
        });
        self.daemon = Some(daemon);
    }

    fn kill_daemon(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
    }

    fn aspc(&self, args: &[&str]) {
        let output = self
            .command(env!("CARGO_BIN_EXE_aspc"), args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    }

    fn hold(&self) {
        self.aspc(&["hold", "starts", "--for", "10m"]);
    }

    fn release(&self) {
        self.aspc(&["release", "starts"]);
    }

    fn mcp(&self, args: &[&str]) -> Command {
        self.command(env!("CARGO_BIN_EXE_aspc"), &[&["mcp"], args].concat())
    }

    /// A server that may submit, whose root is the folder it starts in.
    fn server(&self) -> Server {
        Server::start(&mut self.mcp(&["--allow-submit"]))
    }

    fn starts(&self) -> String {
        fs::read_to_string(self.path("work/starts")).unwrap_or_default()
    }

    /// The ledger's records of one type, in order.
    fn recorded(&self, kind: &str) -> Vec<Value> {
        fs::read_to_string(self.path("state/ledger.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["rec"].take())
            .filter(|record| record["type"] == kind)
            .collect()
    }
}

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < BOUND, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn arguments(pid: Pid) -> Vec<String> {
    let bytes = fs::read(format!("/proc/{}/cmdline", pid.as_raw_nonzero())).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    text.split_terminator('\0').map(str::to_owned).collect()
}

/// Every process with an argument that holds `text`.
fn with_argument(text: &str) -> Vec<Pid> {
    processes()
        .filter(|pid| arguments(*pid).iter().any(|word| word.contains(text)))
        .collect()
}

fn processes() -> impl Iterator<Item = Pid> {
    fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| Pid::from_raw(entry.ok()?.file_name().to_str()?.parse().ok()?))
}

/// The processes whose parent is `pid`, dead ones that nobody waited for included.
fn children(pid: u32) -> Vec<Pid> {
    processes()
        .filter(|child| {
            let stat = fs::read_to_string(format!("/proc/{}/stat", child.as_raw_nonzero()));
            stat.is_ok_and(|stat| {
                let (_, fields) = stat.rsplit_once(") ").unwrap();
                fields.split(' ').nth(1) == Some(pid.to_string().as_str())
            })
        })
        .collect()
}

struct Server {
    child: Child,
    input: Option<ChildStdin>,
    lines: Receiver<String>,
    said: Vec<String>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn start(command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if sender.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            input,
            lines,
            said: Vec::new(),
        }
    }

    fn send(&mut self, id: u32, method: &str, mut params: Value) {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion":"2026-07-28",
            "io.modelcontextprotocol/clientCapabilities":{},
        });
        self.write(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
    }

    fn write(&mut self, message: &Value) {
        writeln!(self.input.as_mut().unwrap(), "{message}").unwrap();
    }

    fn response(&mut self) -> Value {
        let line = self.lines.recv_timeout(BOUND).expect("an MCP response");
        self.said.push(line);
        serde_json::from_str(self.said.last().unwrap()).unwrap()
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.send(1, method, params);
        self.response()
    }

    fn call(&mut self, name: &str, arguments: &Value) -> Value {
        self.ask("tools/call", json!({"name":name,"arguments":arguments}))
    }

    /// The object that a successful call answers with.
    fn answer(&mut self, name: &str, arguments: &Value) -> Value {
        let mut response = self.call(name, arguments);
        let result = &mut response["result"];
        assert_eq!(result["isError"], false, "{name} {arguments}: {result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(text).unwrap(),
            result["structuredContent"]
        );
        result["structuredContent"].take()
    }

    /// The sentence that a failed call answers with.
    fn failure(&mut self, name: &str, arguments: &Value) -> String {
        let response = self.call(name, arguments);
        let result = &response["result"];
        assert_eq!(result["isError"], true, "{name} {arguments}: {response}");
        assert!(result.get("structuredContent").is_none());
        result["content"][0]["text"].as_str().unwrap().to_owned()
    }

    /// The message of a call that is refused as a bad request.
    fn refusal(&mut self, name: &str, arguments: &Value) -> String {
        let response = self.call(name, arguments);
        assert_eq!(
            response["error"]["code"], -32602,
            "{name} {arguments}: {response}"
        );
        assert!(response.get("result").is_none());
        response["error"]["message"].as_str().unwrap().to_owned()
    }

    /// Submits, and returns the handle and the request id.
    fn submit(&mut self, name: &str, arguments: &Value) -> (String, String) {
        let started = Instant::now();
        let answer = self.answer(name, arguments);
        assert!(started.elapsed() < Duration::from_secs(10), "{answer}");
        let handle = answer["handle"].as_str().unwrap().to_owned();
        let id = answer["id"].as_str().unwrap().to_owned();
        let state = answer["state"].as_str().unwrap();
        assert!(["queued", "running", "ready", "finished"].contains(&state));
        assert_eq!(answer, json!({"handle":handle,"id":id,"state":state}));
        assert_handle(&handle);
        (handle, id)
    }

    fn held(&mut self) -> (String, String) {
        self.submit("run", &json!({"argv":["sh","-c",HELD]}))
    }

    /// The state, outcome and exit code of a request, once it has finished.
    fn end(&mut self, handle: &str) -> (Value, Value) {
        let mut result = self.answer("result", &json!({"id":handle,"wait_seconds":50}));
        assert_eq!(result["state"], "finished", "{result}");
        (result["outcome"].take(), result["exit_code"].take())
    }

    fn state(&mut self, handle: &str) -> Value {
        self.answer("result", &json!({"id":handle}))["state"].take()
    }

    fn log(&mut self, handle: &str) -> Value {
        self.answer("log", &json!({"id":handle}))["text"].take()
    }

    /// Closes stdin. The server must go at once and nothing may hold its stdout open.
    fn finish(mut self) {
        drop(self.input.take());
        assert_eq!(
            self.lines.recv_timeout(Duration::from_secs(5)),
            Err(RecvTimeoutError::Disconnected)
        );
        assert_eq!(self.child.wait().unwrap().code(), Some(0));
    }

    /// Kills the server together with its whole process group, as a closing agent may.
    fn kill(mut self) {
        kill_process_group(Pid::from_child(&self.child), Signal::KILL).unwrap();
        self.child.wait().unwrap();
    }
}

fn assert_handle(handle: &str) {
    let uuid = handle.strip_prefix("mcp-").expect("an mcp- handle");
    let lengths: Vec<_> = uuid.split('-').map(str::len).collect();
    assert_eq!(lengths, [8, 4, 4, 4, 12], "{handle}");
    assert!(
        uuid.bytes()
            .all(|byte| byte == b'-' || byte.is_ascii_hexdigit())
    );
}

fn passed() -> (Value, Value) {
    (json!("passed"), json!(0))
}

fn failed(code: i32) -> (Value, Value) {
    (json!("failed"), json!(code))
}

#[test]
fn without_the_flag_no_submitting_tool_is_listed_or_answers() {
    let fixture = Fixture::new();
    for args in [&[][..], &["--root", "."], &["--root", "/"]] {
        let mut server = Server::start(&mut fixture.mcp(args));
        let listed = server.ask("tools/list", json!({}));
        let names: Vec<_> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            ["status", "queue", "why", "result", "log"],
            "{args:?}"
        );
        for (tool, arguments) in [
            ("run", json!({"argv":["true"]})),
            ("run", json!({})),
            ("gate", json!({})),
            ("cancel", json!({"handle":"mcp-x"})),
        ] {
            assert_eq!(
                server.refusal(tool, &arguments),
                READ_ONLY,
                "{tool} {args:?}"
            );
        }
        assert_eq!(server.refusal("submit", &json!({})), "Invalid params");
        server.finish();
    }
}

#[test]
fn with_the_flag_the_submitting_tools_follow_the_reading_ones_and_say_what_they_do() {
    let fixture = Fixture::new();
    let mut server = fixture.server();
    let listed = server.ask("tools/list", json!({}));
    let tools = listed["result"]["tools"].as_array().unwrap();
    let names: Vec<_> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "status", "queue", "why", "result", "log", "run", "gate", "cancel"
        ]
    );
    for tool in &tools[..5] {
        assert_eq!(
            tool["annotations"],
            json!({"readOnlyHint":true,"openWorldHint":false})
        );
    }
    let text = json!({"type":"string"});
    let cpus = json!({"type":"number","exclusiveMinimum":0});
    let open = json!({"readOnlyHint":false,"destructiveHint":true,"openWorldHint":true});
    let closed = json!({"readOnlyHint":false,"destructiveHint":true,"openWorldHint":false});
    for (tool, properties, required, annotations) in [
        (
            &tools[5],
            json!({"argv":{"type":"array","items":{"type":"string"},"minItems":1},
                "cwd":text,"threads":text,"label":text,"cpus":cpus,"memory":text}),
            json!(["argv"]),
            &open,
        ),
        (
            &tools[6],
            json!({"repo":text,"name":text,"steps":{"type":"array","items":{"type":"string"}},
                "base":text,"label":text,"cpus":cpus,"memory":text}),
            json!([]),
            &open,
        ),
        (
            &tools[7],
            json!({"handle":text,"reason":text}),
            json!(["handle"]),
            &closed,
        ),
    ] {
        assert_eq!(
            tool["inputSchema"],
            json!({"type":"object","properties":properties,"required":required,
                "additionalProperties":false}),
            "{tool}"
        );
        assert_eq!(&tool["annotations"], annotations, "{tool}");
    }

    let discovered = server.ask("server/discover", json!({}));
    let instructions = discovered["result"]["instructions"].as_str().unwrap();
    for words in [
        "Jobs run as the user, outside the agent's sandbox.",
        "run and gate return at once with a handle; result waits for the end.",
        "Waiting is normal. airspace starts a job when the machine has room, and records why it \
         waits. Do not start the work again and do not cancel it because it is waiting. Ask why \
         with its id, tell the person the reason, and go on with other work.",
    ] {
        assert!(instructions.contains(words), "{instructions}");
    }
    assert!(!instructions.contains("only read"), "{instructions}");
    server.finish();
}

#[test]
fn a_root_that_is_everything_or_no_folder_exits_64_at_start() {
    let fixture = Fixture::new();
    fs::write(fixture.path("work/file"), "").unwrap();
    symlink("/", fixture.path("work/everything")).unwrap();
    let everything = "--root / would let it run anywhere; name a folder";
    let missing = "--root missing is not a folder";
    let file = "--root file is not a folder";
    for (args, message) in [
        (&["--allow-submit", "--root", "/"][..], everything),
        (&["--allow-submit", "--root", "everything"], everything),
        (&["--allow-submit", "--root", "missing"], missing),
        (&["--allow-submit", "--root", "file"], file),
        (&["--root", "missing"], missing),
    ] {
        let output = fixture.mcp(args).output().unwrap();
        assert_eq!(output.status.code(), Some(64), "{args:?}");
        assert_eq!(output.stdout, b"");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            format!("aspc: {message}\nERROR_CODE=usage\n"),
            "{args:?}"
        );
    }
    let output = fixture
        .mcp(&["--allow-submit"])
        .current_dir("/")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(64), "started in /");
}

#[test]
fn bad_arguments_are_refused_before_anything_is_submitted() {
    let fixture = Fixture::new();
    let listener = UnixListener::bind(fixture.path("sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut server = fixture.server();
    let dash = "a gate name cannot begin with -";
    let nul = "a string cannot hold a NUL character";
    let program = "argv must begin with the program to run";
    for (tool, arguments, message) in [
        ("run", json!({}), "Invalid params"),
        ("run", json!({"argv":[]}), "Invalid params"),
        ("run", json!({"argv":"true"}), "Invalid params"),
        ("run", json!({"argv":["true",1]}), "Invalid params"),
        (
            "run",
            json!({"argv":["true"],"env":{"A":"b"}}),
            "Invalid params",
        ),
        ("run", json!({"argv":[""]}), program),
        ("run", json!({"argv":["", "true"]}), program),
        ("run", json!({"argv":["true","a\0b"]}), nul),
        ("run", json!({"argv":["true"],"cwd":"\0"}), nul),
        ("run", json!({"argv":["true"],"threads":"1\0"}), nul),
        ("run", json!({"argv":["true"],"mem":"1\0"}), nul),
        ("run", json!({"argv":["true"],"label":"\0"}), nul),
        ("gate", json!({"steps":"unit"}), "Invalid params"),
        ("gate", json!({"steps":["unit","\0"]}), nul),
        ("gate", json!({"repo":"\0"}), nul),
        ("gate", json!({"base":"\0"}), nul),
        ("gate", json!({"label":"\0"}), nul),
        ("gate", json!({"name":"a\0"}), nul),
        ("gate", json!({"name":"--env=A=b"}), dash),
        ("gate", json!({"name":"-"}), dash),
        ("cancel", json!({}), "Invalid params"),
        ("cancel", json!({"handle":"r-1"}), NOT_A_HANDLE),
        ("cancel", json!({"handle":"g-1"}), NOT_A_HANDLE),
        ("cancel", json!({"handle":""}), NOT_A_HANDLE),
        ("cancel", json!({"handle":"MCP-1"}), NOT_A_HANDLE),
        (
            "cancel",
            json!({"handle":format!("mcp-{}", "x".repeat(1021))}),
            NOT_A_HANDLE,
        ),
        (
            "cancel",
            json!({"handle":"mcp-1","reason":""}),
            "a reason is 1 to 200 characters",
        ),
        (
            "cancel",
            json!({"handle":"mcp-1","reason":"x".repeat(201)}),
            "a reason is 1 to 200 characters",
        ),
        (
            "cancel",
            json!({"handle":"mcp-1","reason":"a\nb"}),
            "a reason cannot hold control characters",
        ),
    ] {
        assert_eq!(
            server.refusal(tool, &arguments),
            message,
            "{tool} {arguments}"
        );
    }
    server.finish();
    assert!(listener.accept().is_err(), "the daemon was asked");
}

#[test]
fn a_folder_outside_the_root_is_refused() {
    let fixture = Fixture::real();
    fs::create_dir(fixture.path("work/inside")).unwrap();
    fs::write(fixture.path("work/file"), "").unwrap();
    symlink("../work-other", fixture.path("work/link")).unwrap();
    symlink("inside", fixture.path("work/near")).unwrap();
    let root = fixture.path("work").display().to_string();
    let sibling = fixture.path("work-other").display().to_string();
    // The socket is named from the server's folder, and the jobs below run in others.
    let mut server = Server::start(&mut fixture.mcp(&["--allow-submit", "--socket", "../sock"]));
    for (tool, field, rest) in [
        ("run", "cwd", json!({"argv":["true"]})),
        ("gate", "repo", json!({})),
    ] {
        for outside in ["/", "..", "inside/../..", "link", "../work-other", &sibling] {
            let mut arguments = rest.clone();
            arguments[field] = json!(outside);
            assert_eq!(
                server.failure(tool, &arguments),
                format!("{outside} is outside {root}, the folder this server may run jobs in")
            );
        }
        for no_folder in ["missing", "file"] {
            let mut arguments = rest.clone();
            arguments[field] = json!(no_folder);
            assert_eq!(
                server.failure(tool, &arguments),
                format!("{no_folder} is not a folder")
            );
        }
    }
    assert_eq!(fixture.recorded("request_submitted"), [] as [Value; 0]);

    let absolute = fixture.path("work/inside").display().to_string();
    for (cwd, folder) in [
        (None, "work"),
        (Some("."), "work"),
        (Some("inside"), "work/inside"),
        (Some("near"), "work/inside"),
        (Some(absolute.as_str()), "work/inside"),
    ] {
        let mut arguments = json!({"argv":["sh","-c","pwd -P"]});
        if let Some(cwd) = cwd {
            arguments["cwd"] = json!(cwd);
        }
        let (handle, _) = server.submit("run", &arguments);
        assert_eq!(server.end(&handle), passed());
        assert_eq!(
            server.log(&handle),
            format!("{}\n", fixture.path(folder).display()),
            "{cwd:?}"
        );
    }
    server.finish();
}

/// A repository in the root with steps that start in it, beside it and outside the root.
fn repo_with_links(fixture: &Fixture) {
    for folder in [
        "work/repo",
        "work/repo/made",
        "work/shared",
        "work-other/below",
    ] {
        fs::create_dir(fixture.path(folder)).unwrap();
    }
    symlink("../../work-other", fixture.path("work/repo/link")).unwrap();
    symlink("../shared", fixture.path("work/repo/near")).unwrap();
    fs::write(
        fixture.path("work/repo/airspace.toml"),
        "version = 1\n[defaults]\nguard = 'off'\n\
         [steps.away]\nrun = 'true'\ndir = 'link'\n\
         [steps.after]\nrun = 'true'\nneeds = ['away']\n\
         [steps.below]\nrun = 'true'\ndir = 'link/below'\n\
         [steps.near]\nrun = 'pwd -P'\ndir = 'near'\n\
         [steps.make]\nrun = '/bin/mkdir -p made'\n\
         [steps.made]\nrun = 'true'\ndir = 'made'\nneeds = ['make']\n\
         [gates]\ndefault = ['near', 'made', 'after', 'below']\nclean = ['near', 'made']\n",
    )
    .unwrap();
}

#[test]
fn a_gate_with_a_step_that_would_start_outside_the_root_is_refused() {
    let fixture = Fixture::new();
    repo_with_links(&fixture);
    let daemon = Scripted::new(&fixture);
    let root = fixture.path("work").display().to_string();
    let mut server = fixture.server();
    for (arguments, step, dir) in [
        (json!({"repo":"repo"}), "away", "link"),
        (
            json!({"repo":"repo","name":"default","steps":["after"]}),
            "away",
            "link",
        ),
        (
            json!({"repo":"repo","steps":["near","below"]}),
            "below",
            "link/below",
        ),
    ] {
        assert_eq!(
            server.failure("gate", &arguments),
            format!(
                "{dir}, the folder of step {step}, is outside {root}, \
                 the folder this server may run jobs in"
            ),
            "{arguments}"
        );
    }
    assert!(daemon.submissions.try_recv().is_err(), "a gate was sent");
    server.finish();
}

#[test]
fn a_gate_with_a_step_whose_folder_does_not_exist_is_refused() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.path("work/repo")).unwrap();
    symlink("../../work-other", fixture.path("work/repo/link")).unwrap();
    symlink("../../work-other/later", fixture.path("work/repo/dangling")).unwrap();
    fs::write(
        fixture.path("work/repo/airspace.toml"),
        "version = 1\n[defaults]\nguard = 'off'\n\
         [steps.dangling]\nrun = 'true'\ndir = 'dangling'\n\
         [steps.below]\nrun = 'true'\ndir = 'link/later'\n\
         [steps.make]\nrun = '/bin/mkdir -p made'\n\
         [steps.made]\nrun = 'true'\ndir = 'made'\nneeds = ['make']\n\
         [gates]\ndefault = ['dangling', 'below', 'made']\n",
    )
    .unwrap();
    let daemon = Scripted::new(&fixture);
    let mut server = fixture.server();
    for (step, dir) in [
        ("dangling", "dangling"),
        ("below", "link/later"),
        ("made", "made"),
    ] {
        // Without a refusal the server waits for the scripted daemon to accept the gate.
        assert_eq!(
            server.failure("gate", &json!({"repo":"repo","steps":[step]})),
            format!(
                "{dir}, the folder of step {step}, cannot be resolved before the gate is \
                 submitted: No such file or directory (os error 2)"
            )
        );
    }
    assert!(daemon.submissions.try_recv().is_err(), "a gate was sent");
    server.finish();
}

/// What a gate of one step in `dir` is refused with, before the daemon is sent anything.
fn step_folder_refusal(fixture: &Fixture, dir: &str) -> String {
    fs::write(
        fixture.path("work/repo/airspace.toml"),
        format!(
            "version = 1\n[steps.unit]\nrun = 'true'\ndir = '{dir}'\n\
             [gates]\ndefault = ['unit']\n"
        ),
    )
    .unwrap();
    let daemon = Scripted::new(fixture);
    let mut server = fixture.server();
    let said = server.failure("gate", &json!({"repo":"repo"}));
    assert!(daemon.submissions.try_recv().is_err(), "a gate was sent");
    server.finish();
    said
}

#[test]
fn a_gate_with_a_step_folder_that_is_a_link_loop_says_so() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.path("work/repo")).unwrap();
    symlink("loop", fixture.path("work/repo/loop")).unwrap();
    assert_eq!(
        step_folder_refusal(&fixture, "loop"),
        "loop, the folder of step unit, cannot be resolved before the gate is submitted: \
         Too many levels of symbolic links (os error 40)"
    );
}

#[test]
fn a_gate_with_a_step_folder_that_may_not_be_entered_says_so() {
    // Root may enter any folder.
    if rustix::process::getuid().is_root() {
        return;
    }
    let fixture = Fixture::new();
    let locked = fixture.path("work/repo/locked");
    fs::create_dir_all(locked.join("inner")).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let said = step_folder_refusal(&fixture, "locked/inner");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        said,
        "locked/inner, the folder of step unit, cannot be resolved before the gate is submitted: \
         Permission denied (os error 13)"
    );
}

#[test]
fn a_gate_runs_when_only_steps_it_leaves_out_would_start_outside_the_root() {
    let fixture = Fixture::real();
    repo_with_links(&fixture);
    let shared = fixture.path("work/shared").display().to_string();
    let mut server = fixture.server();
    for arguments in [
        json!({"repo":"repo","steps":["near"]}),
        json!({"repo":"repo","name":"clean"}),
    ] {
        let (handle, _) = server.submit("gate", &arguments);
        assert_eq!(server.end(&handle), passed(), "{arguments}");
        let log = server.answer("log", &json!({"id":handle,"step":"near"}));
        assert_eq!(log["text"], format!("{shared}\n"));
    }
    server.finish();
}

#[test]
fn a_named_root_may_differ_from_the_folder_the_server_starts_in() {
    let fixture = Fixture::real();
    let mut server =
        Server::start(&mut fixture.mcp(&["--allow-submit", "--root", "../work-other"]));
    let root = fixture.path("work-other").display().to_string();
    let (handle, _) = server.submit("run", &json!({"argv":["sh","-c","pwd -P"]}));
    assert_eq!(server.end(&handle), passed());
    assert_eq!(server.log(&handle), format!("{root}\n"));
    assert_eq!(
        server.failure("run", &json!({"argv":["true"],"cwd":"../work"})),
        format!("../work is outside {root}, the folder this server may run jobs in")
    );
    server.finish();
}

#[test]
fn a_server_inside_a_job_refuses_to_submit() {
    let fixture = Fixture::real();
    let mut server = Server::start(
        fixture
            .mcp(&["--allow-submit"])
            .env("AIRSPACE_JOB_ID", "j-secret"),
    );
    for (tool, arguments) in [("run", json!({"argv":["true"]})), ("gate", json!({}))] {
        assert_eq!(
            server.failure(tool, &arguments),
            "this server runs inside an airspace job, so it cannot submit another"
        );
    }
    assert_eq!(fixture.recorded("request_submitted"), [] as [Value; 0]);
    server.finish();
}

#[test]
fn run_returns_while_the_job_waits_and_result_and_log_follow_it() {
    let fixture = Fixture::real();
    fixture.hold();
    let mut server = fixture.server();
    let started = Instant::now();
    let answer = server.answer("run", &json!({"argv":["sh","-c",HELD]}));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(answer["state"], "queued", "{answer}");
    let handle = answer["handle"].as_str().unwrap();
    assert_eq!(
        server.answer("result", &json!({"id":handle})),
        json!({"id":answer["id"],"state":"queued"})
    );
    assert_eq!(fixture.starts(), "");
    fixture.release();
    fs::write(fixture.path("work/go"), "").unwrap();
    assert_eq!(server.end(handle), failed(7));
    assert_eq!(server.log(handle), "done\n");
    assert_eq!(fixture.starts(), "started\n");
    server.finish();
}

#[test]
fn a_run_that_ends_at_once_still_gives_its_handle_and_result() {
    let fixture = Fixture::real();
    let mut server = fixture.server();
    for code in [0, 3] {
        let script = format!("echo short; exit {code}");
        let (handle, id) = server.submit("run", &json!({"argv":["sh","-c",script]}));
        assert!(id.starts_with("r-"), "{id}");
        let expected = if code == 0 { passed() } else { failed(code) };
        assert_eq!(server.end(&handle), expected);
        assert_eq!(server.log(&handle), "short\n");
    }
    server.finish();
}

#[test]
fn a_refused_submission_gives_airspaces_own_words() {
    let fixture = Fixture::real();
    fs::write(
        fixture.path("work/airspace.toml"),
        "version = 1\n[steps.unit]\nrun = 'true'\n[gates]\ndefault = ['unit']\n",
    )
    .unwrap();
    let mut server = fixture.server();
    let refused = server.failure("run", &json!({"argv":["true"],"threads":"99999"}));
    let most = refused
        .strip_prefix("99999 threads can never be free here: this machine gives a job at most ")
        .and_then(|rest| rest.strip_suffix(" (ERROR_CODE=usage)"))
        .unwrap_or_else(|| panic!("{refused}"));
    assert!(most.parse::<u32>().is_ok(), "{refused}");

    let refused = server.failure("run", &json!({"argv":["true"],"mem":"-lots"}));
    assert!(refused.starts_with("--mem -lots: "), "{refused}");
    assert!(refused.ends_with(" (ERROR_CODE=usage)"), "{refused}");

    let refused = server.failure("gate", &json!({"name":"nightly"}));
    assert!(refused.contains("nightly"), "{refused}");
    assert!(refused.contains(" (ERROR_CODE="), "{refused}");
    assert_eq!(fixture.recorded("request_submitted"), [] as [Value; 0]);
    server.finish();
}

#[test]
fn without_a_daemon_a_submission_says_how_to_start_it_and_runs_nothing() {
    let fixture = Fixture::new();
    let mut server = fixture.server();
    assert_eq!(
        server.failure("run", &json!({"argv":["sh","-c",HELD]})),
        "airspace is not running; start it with: airspaced"
    );
    assert_eq!(fixture.starts(), "");
    server.finish();
}

#[test]
fn a_gate_is_submitted_and_its_steps_can_be_read_by_the_handle() {
    let fixture = Fixture::real();
    fs::create_dir(fixture.path("work/repo")).unwrap();
    fs::write(
        fixture.path("work/repo/airspace.toml"),
        "version = 1\n[steps.unit]\nrun = 'echo from the gate; exit 4'\n\
         [steps.other]\nrun = 'echo other'\n\
         [gates]\ndefault = ['unit', 'other']\n[defaults]\nguard = 'off'\n",
    )
    .unwrap();
    let mut server = fixture.server();
    let (handle, id) = server.submit("gate", &json!({"repo":"repo","steps":["unit"]}));
    assert!(id.starts_with("g-"), "{id}");
    let result = server.answer("result", &json!({"id":handle,"wait_seconds":50}));
    assert_eq!(
        (&result["outcome"], &result["exit_code"]),
        (&json!("failed"), &json!(1))
    );
    assert_eq!(
        result["failed_shards"],
        json!([{"step":"unit","shard":1,"exit_code":4}])
    );
    let log = server.answer("log", &json!({"id":handle,"step":"unit"}));
    assert_eq!(log["text"], "from the gate\n");
    server.finish();
}

#[test]
fn killing_the_server_keeps_a_running_and_a_queued_job_for_the_next_one() {
    let fixture = Fixture::real();
    let mut first = fixture.server();
    let (running, running_id) = first.held();
    wait_for("the first start", || fixture.starts() == "started\n");
    fixture.hold();
    let (queued, queued_id) = first.submit(
        "run",
        &json!({"argv":["sh","-c","echo second >> starts; echo later"]}),
    );
    assert_ne!(running, queued);
    first.kill();
    for handle in [&running, &queued] {
        assert_eq!(with_argument(handle).len(), 1, "the client of {handle}");
    }

    let mut second = fixture.server();
    assert_eq!(
        second.answer("result", &json!({"id":running})),
        json!({"id":running_id,"state":"running"})
    );
    assert_eq!(
        second.answer("result", &json!({"id":queued})),
        json!({"id":queued_id,"state":"queued"})
    );
    fixture.release();
    fs::write(fixture.path("work/go"), "").unwrap();
    assert_eq!(second.end(&running), failed(7));
    assert_eq!(second.log(&running), "done\n");
    assert_eq!(second.end(&queued), passed());
    assert_eq!(second.log(&queued), "later\n");
    assert_eq!(fixture.starts(), "started\nsecond\n");
    second.finish();
}

#[test]
fn closing_stdin_leaves_a_running_and_a_queued_job_to_end_normally() {
    let fixture = Fixture::real();
    let mut first = fixture.server();
    let (running, _) = first.held();
    wait_for("the first start", || fixture.starts() == "started\n");
    fixture.hold();
    let (queued, _) = first.submit("run", &json!({"argv":["sh","-c","echo second >> starts"]}));
    first.finish();

    let mut second = fixture.server();
    assert_eq!(second.state(&running), "running");
    assert_eq!(second.state(&queued), "queued");
    fixture.release();
    fs::write(fixture.path("work/go"), "").unwrap();
    assert_eq!(second.end(&running), failed(7));
    assert_eq!(second.end(&queued), passed());
    assert_eq!(fixture.starts(), "started\nsecond\n");
    second.finish();
}

#[test]
fn a_daemon_restart_between_submission_and_result_loses_nothing() {
    let mut fixture = Fixture::real();
    let mut server = fixture.server();
    let (handle, id) = server.held();
    wait_for("the start", || fixture.starts() == "started\n");
    fixture.kill_daemon();
    let absent = server.failure("result", &json!({"id":handle}));
    assert!(absent.starts_with("airspace is not running; "), "{absent}");
    fixture.start_daemon();
    assert_eq!(
        server.answer("result", &json!({"id":handle})),
        json!({"id":id,"state":"running"})
    );
    fs::write(fixture.path("work/go"), "").unwrap();
    assert_eq!(server.end(&handle), failed(7));
    assert_eq!(server.log(&handle), "done\n");
    assert_eq!(fixture.starts(), "started\n");
    server.finish();
}

#[test]
fn cancel_stops_only_the_request_that_its_handle_names() {
    let fixture = Fixture::real();
    let mut server = fixture.server();
    let (kept, _) = server.held();
    let (running, running_id) = server.held();
    wait_for("both starts", || fixture.starts() == "started\nstarted\n");
    fixture.hold();
    let (queued, queued_id) = server.submit("run", &json!({"argv":["true"]}));

    for (handle, id, reason) in [
        (&running, &running_id, Some("no longer needed")),
        (&queued, &queued_id, None),
    ] {
        let mut arguments = json!({"handle":handle});
        if let Some(reason) = reason {
            arguments["reason"] = json!(reason);
        }
        let answer = server.answer("cancel", &arguments);
        assert_eq!(answer["id"], **id);
        assert_eq!(answer["state"], "finished", "{answer}");
        assert_eq!(answer["outcome"], "cancelled", "{answer}");
        assert_eq!(server.answer("result", &json!({"id":handle})), answer);
        assert_eq!(
            server.answer("cancel", &arguments),
            answer,
            "a second cancel"
        );
    }
    let cancels: Vec<_> = fixture
        .recorded("control")
        .into_iter()
        .filter(|record| record["op"] == "cancel")
        .map(|record| (record["target"].clone(), record["reason"].clone()))
        .collect();
    assert_eq!(
        cancels,
        [
            (json!(running_id), json!("no longer needed")),
            (json!(queued_id), json!("cancelled by an agent")),
        ]
    );

    assert_eq!(server.state(&kept), "running");
    fs::write(fixture.path("work/go"), "").unwrap();
    assert_eq!(server.end(&kept), failed(7));
    let ended = server.answer("result", &json!({"id":kept}));
    assert_eq!(server.answer("cancel", &json!({"handle":kept})), ended);
    server.finish();
}

#[test]
fn cancel_does_not_reach_a_request_that_only_has_the_handle_as_its_id() {
    let fixture = Fixture::real();
    fixture.hold();
    let mut own = fixture
        .command(
            env!("CARGO_BIN_EXE_aspc"),
            &["run", "--id", "mcp-own", "--", "true"],
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut server = fixture.server();
    wait_for("the queued run", || {
        server.answer("queue", &json!({}))["rows"] != json!([])
    });
    let longest = format!("mcp-{}", "x".repeat(1020));
    for handle in ["mcp-own", "mcp-never", &longest] {
        assert_eq!(
            server.failure("cancel", &json!({"handle":handle})),
            format!("airspace has no request {handle}; results are kept for 24 hours")
        );
    }
    assert_eq!(server.state("mcp-own"), "queued");
    fixture.release();
    assert!(own.wait().unwrap().success());
    server.finish();
}

#[test]
fn argv_reaches_the_program_unchanged_and_no_shell_reads_it() {
    let fixture = Fixture::real();
    let program = fixture.path("work/record it");
    script(&program, "printf '%s\\0' \"$@\" > received");
    let words = [
        "two words",
        "it's \"quoted\"",
        "$(echo x > pwned)",
        "`echo x > pwned`",
        "; echo x > pwned",
        "$HOME",
        "*",
        "a\\b\nc",
        "",
        "é",
        "-x",
        "--label=mine",
        "--",
        "--json",
    ];
    let mut argv = vec![program.to_str().unwrap()];
    argv.extend(words);
    let mut server = fixture.server();
    let (handle, _) = server.submit("run", &json!({"argv":argv}));
    assert_eq!(server.end(&handle), passed());
    let received = fs::read_to_string(fixture.path("work/received")).unwrap();
    let received: Vec<_> = received.split_terminator('\0').collect();
    assert_eq!(received, words);
    assert!(!fixture.path("work/pwned").exists());

    let (handle, _) = server.submit("run", &json!({"argv":["echo x > pwned"]}));
    let (outcome, _) = server.end(&handle);
    assert_ne!(outcome, "passed");
    assert!(!fixture.path("work/pwned").exists());
    server.finish();
}

#[test]
fn the_job_gets_the_servers_environment_and_no_message_shows_a_value() {
    const VALUE: &str = "canary-3f9a";
    let fixture = Fixture::real();
    let mut server = Server::start(
        fixture
            .mcp(&["--allow-submit"])
            .env("DEPLOY_TOKEN", VALUE)
            .env("CARGO_HOME", format!("/{VALUE}")),
    );
    let script = "printf %s \"$DEPLOY_TOKEN $CARGO_HOME\" > seen";
    let (handle, _) = server.submit("run", &json!({"argv":["sh","-c",script]}));
    assert_eq!(server.end(&handle), passed());
    assert_eq!(
        fs::read_to_string(fixture.path("work/seen")).unwrap(),
        format!("{VALUE} /{VALUE}")
    );
    for tool in ["status", "queue"] {
        server.answer(tool, &json!({}));
    }
    for tool in ["why", "log", "result"] {
        server.answer(tool, &json!({"id":handle}));
    }
    server.answer("cancel", &json!({"handle":handle}));
    server.failure("run", &json!({"argv":["true"],"threads":"99999"}));
    server.failure("run", &json!({"argv":["true"],"cwd":".."}));
    server.failure("gate", &json!({"name":"none"}));
    for line in &server.said {
        assert!(!line.contains(VALUE), "{line}");
    }
    server.finish();
}

#[test]
fn a_noisy_job_leaves_neither_a_stuck_nor_a_dead_client_behind() {
    let fixture = Fixture::real();
    // More than a pipe and the kept tail hold together.
    let block = "x".repeat(64 << 10);
    fs::write(fixture.path("work/block"), block).unwrap();
    let mut server = fixture.server();
    let script = "for i in 1 2 3 4 5 6 7 8; do cat block >&2; done";
    let (handle, _) = server.submit("run", &json!({"argv":["sh","-c",script]}));
    assert_eq!(server.end(&handle), passed());
    let pid = server.child.id();
    wait_for("the client to be gone", || children(pid).is_empty());
    server.finish();
}

/// A daemon that hands every request to the test and answers attaches by token with the replies
/// in `attach`, repeating the last.
struct Scripted {
    submissions: Receiver<(Value, BufReader<UnixStream>)>,
    attach: Arc<Mutex<Vec<Value>>>,
    attached: Arc<Mutex<Vec<Value>>>,
}

fn line(reader: &mut BufReader<UnixStream>) -> Option<Value> {
    let mut line = String::new();
    let read = reader.read_line(&mut line).unwrap_or(0);
    (read > 0).then(|| serde_json::from_str(&line).unwrap())
}

fn say(stream: &BufReader<UnixStream>, value: &Value) {
    // The client may have gone.
    let _ = writeln!(stream.get_ref(), "{value}");
}

fn unknown_id() -> Value {
    json!({"type":"error","code":"unknown_id","message":"unknown request"})
}

impl Scripted {
    fn new(fixture: &Fixture) -> Self {
        Self::of_version(fixture, env!("CARGO_PKG_VERSION"))
    }

    fn of_version(fixture: &Fixture, version: &'static str) -> Self {
        let listener = UnixListener::bind(fixture.path("sock")).unwrap();
        let (sender, submissions) = mpsc::channel();
        let attach = Arc::new(Mutex::new(vec![unknown_id()]));
        let attached = Arc::new(Mutex::new(Vec::new()));
        let (reply, seen) = (Arc::clone(&attach), Arc::clone(&attached));
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut reader = BufReader::new(stream.unwrap());
                let (sender, reply, seen) = (sender.clone(), Arc::clone(&reply), Arc::clone(&seen));
                let version = version.to_owned();
                thread::spawn(move || {
                    if line(&mut reader).is_none() {
                        return;
                    }
                    say(
                        &reader,
                        &json!({"type":"hello","proto":1,"min_proto":1,"submission_tokens":true,
                            "submission_fingerprints":true,"pid":1,
                            "server_version":version,
                            "server":{"options":["follow","rejoin_ms","limits"],"status_pages":true,
                                "why_pages":true,"why_tokens":true}}),
                    );
                    let Some(request) = line(&mut reader) else {
                        return;
                    };
                    if request["type"] == "attach_submission" {
                        seen.lock().unwrap().push(request);
                        let mut replies = reply.lock().unwrap();
                        let reply = if replies.len() > 1 {
                            replies.remove(0)
                        } else {
                            replies[0].clone()
                        };
                        say(&reader, &reply);
                    } else if request["request"]["type"] != "attach_submission" {
                        let _ = sender.send((request, reader));
                    }
                });
            }
        });
        Self {
            submissions,
            attach,
            attached,
        }
    }

    fn submission(&self) -> (Value, BufReader<UnixStream>) {
        self.submissions.recv_timeout(BOUND).unwrap()
    }
}

fn accepted(id: &str, state: &str) -> Value {
    json!({"type":"accepted","id":id,"state":state,"run":id.starts_with("r-")})
}

fn run_finished() -> Value {
    json!({"type":"run_finished","id":"r-1","outcome":"passed","exit_code":0,
        "waited_ms":0,"wall_ms":0,"peak_bytes":0})
}

#[allow(clippy::too_many_lines)]
#[test]
fn run_and_gate_submit_exactly_what_was_asked_for() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.path("work/repo")).unwrap();
    fs::write(
        fixture.path("work/repo/airspace.toml"),
        "version = 1\n[steps.unit]\nrun = 'true'\n[gates]\nfull = ['unit']\n\
         [defaults]\nguard = 'report'\n",
    )
    .unwrap();
    let daemon = Scripted::new(&fixture);
    let mut server = fixture.server();
    let folder = fixture.path("work/repo").display().to_string();

    for (tool, id, arguments, options, expected) in [
        (
            "run",
            "r-1",
            json!({"argv":["true","-v"],"cwd":"repo","threads":"2..3","mem":"1GiB","label":"-odd"}),
            json!({"follow":true,"rejoin_ms":1_800_000,"limits":{"memory":1_073_741_824.0}}),
            json!({"type":"submit_run","argv":["true","-v"],"cwd":folder,
                "threads":{"min":2,"max":3},"mem_bytes":null,"label":"-odd",
                "fail_fast":false,"preemptible":true,"id":null}),
        ),
        (
            "run",
            "r-2",
            json!({"argv":["true"],"cwd":"repo","threads":"2","cpus":2.5,"memory":"1GiB"}),
            json!({"follow":true,"rejoin_ms":1_800_000,"limits":{"cpu":2.5,"memory":1_073_741_824.0}}),
            json!({"type":"submit_run","argv":["true"],"cwd":folder,
                "threads":{"min":2,"max":2},"mem_bytes":null,"label":null,
                "fail_fast":false,"preemptible":true,"id":null}),
        ),
        (
            "gate",
            "g-1",
            json!({"repo":"repo","name":"full","steps":["unit","-odd"],"base":"-main","label":"-l",
                "cpus":8,"memory":"4GiB"}),
            json!({"rejoin_ms":1_800_000,"limits":{"cpu":8.0,"memory":4_294_967_296.0}}),
            json!({"type":"submit_gate","repo":folder,"gate":"full","steps":["unit","-odd"],
                "base":"-main","env":{},"fallback_argv":null,"fail_fast":false,
                "deadline_ms":null,"guard":"report","label":"-l","client":"mcp"}),
        ),
    ] {
        *daemon.attach.lock().unwrap() = vec![unknown_id()];
        daemon.attached.lock().unwrap().clear();
        server.send(1, "tools/call", json!({"name":tool,"arguments":arguments}));
        let (mut sent, client) = daemon.submission();
        let handle = sent["request"]["submission_token"].take();
        let handle = handle.as_str().unwrap();
        assert_handle(handle);
        assert_eq!(sent["options"], options, "{tool}");
        let mut request = sent["request"].take();
        let fields = request.as_object_mut().unwrap();
        fields.remove("submission_token");
        if tool == "run" {
            // The server's whole environment goes with a run.
            let env = fields.remove("env").unwrap();
            assert_eq!(env["HOME"], *fixture.path("home").to_str().unwrap());
        }
        assert_eq!(request, expected);

        let clients = with_argument(handle);
        assert_eq!(clients.len(), 1);
        let words = arguments_after_program(clients[0]);
        assert_eq!(words[..2], ["--no-local", "--socket"]);
        if tool == "gate" {
            assert!(
                words
                    .windows(2)
                    .any(|pair| pair == ["--print-logs", "none"]),
                "{words:?}"
            );
        }
        let proc = PathBuf::from(format!("/proc/{}", clients[0].as_raw_nonzero()));
        for stream in ["fd/0", "fd/1"] {
            assert_eq!(
                fs::read_link(proc.join(stream)).unwrap(),
                Path::new("/dev/null")
            );
        }
        assert_eq!(fs::read_link(proc.join("cwd")).unwrap(), Path::new(&folder));

        let state = if id == "r-2" { "running" } else { "queued" };
        *daemon.attach.lock().unwrap() = vec![accepted(id, state)];
        let expected = json!({"handle":handle,"id":id,"state":state});
        if id == "r-1" {
            let (request, stream) = daemon.submission();
            assert_eq!(request, json!({"type":"why_page","id":handle,"limit":1}));
            say(
                &stream,
                &json!({"type":"why_page","id":id,"state":"queued","next":null,
                "finish":null,"waits":[]}),
            );
        }
        let response = server.response();
        assert_eq!(
            response["result"]["structuredContent"], expected,
            "{response}"
        );
        for attach in &*daemon.attached.lock().unwrap() {
            assert_eq!(
                attach,
                &json!({"type":"attach_submission","submission_token":handle})
            );
        }
        drop(client);
    }
    server.finish();
}

#[test]
fn gate_submits_both_resource_limits_to_the_daemon() {
    let fixture = Fixture::new();
    fs::write(
        fixture.path("work/airspace.toml"),
        "version = 1\n[steps.unit]\nrun = 'true'\n[gates]\nfull = ['unit']\n",
    )
    .unwrap();
    let daemon = Scripted::new(&fixture);
    let mut server = fixture.server();
    server.send(
        1,
        "tools/call",
        json!({"name":"gate","arguments":{"name":"full","cpus":8,"memory":"4GiB"}}),
    );

    let (sent, _client) = daemon
        .submissions
        .recv_timeout(Duration::from_secs(10))
        .unwrap_or_else(|error| {
            panic!(
                "gate did not reach the daemon ({error}): {}",
                server.response()
            )
        });
    assert_eq!(sent["request"]["type"], "submit_gate");
    assert_eq!(
        sent["options"]["limits"],
        json!({"cpu":8.0,"memory":4_294_967_296.0})
    );

    *daemon.attach.lock().unwrap() = vec![accepted("g-1", "queued")];
    let response = server.response();
    assert_eq!(
        response["result"]["structuredContent"]["id"], "g-1",
        "{response}"
    );
    server.finish();
}

#[test]
fn a_queued_run_reports_the_daemons_profile_reason() {
    let fixture = Fixture::new();
    let daemon = Scripted::new(&fixture);
    let mut server = fixture.server();
    server.send(
        1,
        "tools/call",
        json!({"name":"run","arguments":{"argv":["true"],"threads":"2"}}),
    );
    let (sent, client) = daemon.submission();
    let handle = &sent["request"]["submission_token"];
    assert_handle(handle.as_str().unwrap());
    assert_eq!(sent["request"]["type"], "submit_run");
    assert_eq!(sent["request"]["threads"], json!({"min":2,"max":2}));
    *daemon.attach.lock().unwrap() = vec![accepted("r-1", "queued")];

    let (request, stream) = daemon.submission();
    assert_eq!(request, json!({"type":"why_page","id":handle,"limit":1}));
    let detail = "needs 2 CPUs; the gaming profile allows 1.5";
    say(
        &stream,
        &json!({"type":"why_page","id":"r-1","state":"queued","next":null,
        "finish":null,"waits":[{"ts":"2000-01-01T00:00:00Z","event":"wait","id":"r-1",
            "job":"j-1","kind":"run","reason":"profile","detail":detail,"position":1,
            "queue_depth":1,"busy_threads":0.0,"threads":2,"mem_available":10,"mode":"gaming"}]}),
    );
    let response = server.response();
    assert_eq!(
        response["result"]["structuredContent"],
        json!({"handle":handle,"id":"r-1","state":"queued","reason":detail}),
        "{response}"
    );
    say(&client, &run_finished());
    server.finish();
}

#[test]
fn submission_limits_refuse_conflicting_names_and_wrong_input_types() {
    let fixture = Fixture::new();
    let mut server = fixture.server();
    assert_eq!(
        server.refusal(
            "run",
            &json!({"argv":["true"],"mem":"1GiB","memory":"1GiB"})
        ),
        "mem and memory cannot be used together"
    );
    for (tool, arguments) in [
        ("run", json!({"argv":["true"],"cpus":"2"})),
        ("run", json!({"argv":["true"],"memory":4096})),
        ("gate", json!({"cpus":0})),
        ("gate", json!({"cpus":-0.5})),
        ("gate", json!({"mem":"1GiB"})),
    ] {
        assert_eq!(server.refusal(tool, &arguments), "Invalid params");
    }
    for (tool, arguments, message) in [
        (
            "gate",
            json!({"memory":"0GiB"}),
            "memory must be a positive size",
        ),
        (
            "run",
            json!({"argv":["true"],"memory":"oops"}),
            "memory: expected a byte count or a size with K, M, G, T, KiB, MiB, GiB or TiB",
        ),
    ] {
        assert_eq!(server.refusal(tool, &arguments), message);
    }
    server.finish();
}

#[test]
fn a_client_that_declares_tasks_gets_one_once_the_daemon_has_accepted_the_job() {
    let fixture = Fixture::new();
    let daemon = Scripted::new(&fixture);
    let mut server = fixture.server();
    server.write(
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"run","arguments":{"argv":["true"]},"_meta":{
            "io.modelcontextprotocol/protocolVersion":"2026-07-28",
            "io.modelcontextprotocol/clientCapabilities":
                {"extensions":{"io.modelcontextprotocol/tasks":{}}}}}}),
    );
    let (sent, client) = daemon.submission();
    let handle = &sent["request"]["submission_token"];
    wait_for("two attaches", || daemon.attached.lock().unwrap().len() > 1);
    assert!(server.lines.try_recv().is_err(), "answered too early");

    *daemon.attach.lock().unwrap() = vec![accepted("r-1", "queued")];
    let page = json!({"type":"why_page","id":"r-1","state":"queued","waits":[],"finish":null,
        "next":null});
    for limit in [1, 200] {
        let (request, stream) = daemon.submission();
        assert_eq!(
            request,
            json!({"type":"why_page","id":handle,"limit":limit})
        );
        say(&stream, &page);
    }
    let result = server.response()["result"].take();
    assert_eq!(
        (&result["resultType"], &result["taskId"], &result["status"]),
        (&json!("task"), handle, &json!("working"))
    );
    say(&client, &accepted("r-1", "running"));
    say(&client, &run_finished());
    server.finish();
}

fn arguments_after_program(pid: Pid) -> Vec<String> {
    arguments(pid).split_off(1)
}

#[test]
fn a_job_whose_client_is_gone_before_the_first_attach_is_still_found() {
    let fixture = Fixture::new();
    let daemon = Scripted::new(&fixture);
    let mut server = fixture.server();
    // Holds back the answer to the first attach until the client has gone.
    let mut attach = daemon.attach.lock().unwrap();
    server.send(
        1,
        "tools/call",
        json!({"name":"run","arguments":{"argv":["true"]}}),
    );
    let (sent, client) = daemon.submission();
    say(&client, &accepted("r-1", "running"));
    say(&client, &run_finished());
    let handle = sent["request"]["submission_token"].as_str().unwrap();
    wait_for("the client to end", || with_argument(handle).is_empty());
    *attach = vec![unknown_id(), accepted("r-1", "finished")];
    drop(attach);
    let response = server.response();
    assert_eq!(
        response["result"]["structuredContent"],
        json!({"handle":sent["request"]["submission_token"],"id":"r-1","state":"finished"}),
        "{response}"
    );
    server.finish();
}

#[test]
fn an_acceptance_still_unknown_after_ten_seconds_gives_the_handle_and_a_warning() {
    let fixture = Fixture::new();
    let daemon = Scripted::new(&fixture);
    let mut server = fixture.server();
    let started = Instant::now();
    server.send(
        1,
        "tools/call",
        json!({"name":"run","arguments":{"argv":["true"]}}),
    );
    let (sent, _client) = daemon.submission();
    let response = server.response();
    let elapsed = started.elapsed();
    assert!(
        (Duration::from_secs(10)..Duration::from_secs(12)).contains(&elapsed),
        "{elapsed:?}"
    );
    let result = &response["result"];
    assert_eq!(result["isError"], false);
    assert_eq!(
        result["structuredContent"],
        json!({"handle":sent["request"]["submission_token"],"state":"unknown",
            "message":"airspace has not confirmed it yet; ask result with this handle and do not submit it again"})
    );
    server.finish();
}

#[test]
fn a_daemon_that_cannot_say_whether_it_has_the_job_leaves_the_clients_word() {
    let internal = json!({"type":"error","code":"internal","message":"the disk is full"});
    let refused = json!({"type":"error","code":"bad_request","message":"no such size"});
    for (replies, known_refused) in [
        (vec![refused], true),
        (vec![accepted("r-1", "running"), run_finished()], false),
    ] {
        let fixture = Fixture::new();
        let daemon = Scripted::new(&fixture);
        *daemon.attach.lock().unwrap() = vec![internal.clone()];
        let mut server = fixture.server();
        server.send(
            1,
            "tools/call",
            json!({"name":"run","arguments":{"argv":["true"]}}),
        );
        let (sent, client) = daemon.submission();
        for reply in &replies {
            say(&client, reply);
        }
        let result = server.response()["result"].take();
        if known_refused {
            assert_eq!(result["isError"], true, "{result}");
            assert_eq!(
                result["content"][0]["text"],
                "no such size (ERROR_CODE=usage)"
            );
        } else {
            assert_eq!(result["isError"], false, "{result}");
            let answer = &result["structuredContent"];
            assert_eq!(answer["state"], "unknown");
            assert_eq!(answer["handle"], sent["request"]["submission_token"]);
        }
        server.finish();
    }
}

#[test]
fn a_cancel_that_comes_too_late_gives_the_result_and_a_refused_one_the_reason() {
    let page = |state: &str, finish: Value| json!({"type":"why_page","id":"r-1","state":state,"waits":[],"finish":finish,"next":null});
    let finish = json!({"outcome":"passed","cause":"it ended","exit_code":0,"signal":null,
        "log":null,"run_dir":"/run/r-1","started_at":null,"ended_at":null});
    for (code, message) in [
        ("too_late", "request already finished (passed)"),
        ("forbidden", "not yours"),
    ] {
        let fixture = Fixture::new();
        let daemon = Scripted::new(&fixture);
        let mut server = fixture.server();
        server.send(
            1,
            "tools/call",
            json!({"name":"cancel","arguments":{"handle":"mcp-1"}}),
        );
        let look = json!({"type":"why_page","id":"mcp-1","limit":1});
        let (request, stream) = daemon.submission();
        assert_eq!(request, look);
        say(&stream, &page("running", Value::Null));
        // This daemon does not list the option that carries a reason.
        let (request, stream) = daemon.submission();
        assert_eq!(request, json!({"type":"cancel","id":"r-1"}));
        say(
            &stream,
            &json!({"type":"error","code":code,"message":message}),
        );
        if code == "too_late" {
            let (request, stream) = daemon.submission();
            assert_eq!(request, look);
            say(&stream, &page("finished", finish.clone()));
        }
        let result = server.response()["result"].take();
        if code == "too_late" {
            assert_eq!(result["isError"], false, "{result}");
            assert_eq!(
                result["structuredContent"],
                json!({"id":"r-1","state":"finished","outcome":"passed","exit_code":0,
                    "reason":"it ended","started_at":null,"ended_at":null})
            );
        } else {
            assert_eq!(result["isError"], true, "{result}");
            assert_eq!(result["content"][0]["text"], message);
        }
        server.finish();
    }
}

fn call_answered(
    server: &mut Server,
    daemon: &Scripted,
    name: &str,
    arguments: &Value,
    reply: &Value,
) -> Value {
    server.send(1, "tools/call", json!({"name":name,"arguments":arguments}));
    let (request, stream) = daemon.submission();
    assert_eq!(request["type"], "why_page", "{name}: {request}");
    say(&stream, reply);
    server.response()["result"].take()
}

fn tool_error(text: &str) -> Value {
    json!({"resultType":"complete","isError":true,"content":[{"type":"text","text":text}],
        "_meta":{"io.modelcontextprotocol/serverInfo":
            {"name":"airspace","version":env!("CARGO_PKG_VERSION")}}})
}

#[test]
fn a_submission_that_is_not_yet_accepted_is_pending_and_not_unknown() {
    const PENDING: &str = "this submission is still pending: airspace has not accepted it yet";
    let again = format!("{PENDING}; ask result with this handle again and do not submit it again");
    let not_cancelled = format!(
        "{PENDING}, so it was not cancelled and can still run; \
         call cancel with this handle again later"
    );
    let fixture = Fixture::new();
    let daemon = Scripted::new(&fixture);
    let mut submitter = fixture.server();
    submitter.send(
        1,
        "tools/call",
        json!({"name":"run","arguments":{"argv":["true"]}}),
    );
    let (sent, client) = daemon.submission();
    let handle = sent["request"]["submission_token"].as_str().unwrap();
    let mut server = fixture.server();

    let by_id = json!({"id":handle});
    let result = call_answered(&mut server, &daemon, "result", &by_id, &unknown_id());
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(
        result["structuredContent"],
        json!({"handle":handle,"state":"unknown","message":again})
    );
    for tool in ["why", "log"] {
        let result = call_answered(&mut server, &daemon, tool, &by_id, &unknown_id());
        assert_eq!(result, tool_error(&again), "{tool}");
    }
    let by_handle = json!({"handle":handle});
    let result = call_answered(&mut server, &daemon, "cancel", &by_handle, &unknown_id());
    assert_eq!(result, tool_error(&not_cancelled));
    let other = json!({"id":"mcp-never"});
    let result = call_answered(&mut server, &daemon, "why", &other, &unknown_id());
    assert_eq!(
        result,
        tool_error("airspace has no request mcp-never; results are kept for 24 hours")
    );

    server.send(
        1,
        "tools/call",
        json!({"name":"result","arguments":{"id":handle,"wait_seconds":30}}),
    );
    let (_, first) = daemon.submission();
    say(&first, &unknown_id());
    let (_, second) = daemon.submission();
    say(
        &second,
        &json!({"type":"why_page","id":"r-1","state":"finished","waits":[],"next":null,
            "finish":{"outcome":"passed","cause":"it ended","exit_code":0,"signal":null,
                "log":null,"run_dir":"/run/r-1","started_at":null,"ended_at":null}}),
    );
    assert_eq!(
        server.response()["result"]["structuredContent"],
        json!({"id":"r-1","state":"finished","outcome":"passed","exit_code":0,
            "reason":"it ended","started_at":null,"ended_at":null})
    );

    say(
        &client,
        &json!({"type":"error","code":"bad_request","message":"no such size"}),
    );
    assert_eq!(submitter.response()["result"]["isError"], true);
    wait_for("the client to end", || with_argument(handle).is_empty());
    let result = call_answered(&mut server, &daemon, "cancel", &by_handle, &unknown_id());
    assert_eq!(
        result,
        tool_error(&format!(
            "airspace has no request {handle}; results are kept for 24 hours"
        ))
    );
    assert!(daemon.submissions.try_recv().is_err(), "a cancel was sent");
    submitter.finish();
    server.finish();
}

#[test]
fn a_refusal_leaves_out_the_clients_version_warning() {
    let fixture = Fixture::new();
    let daemon = Scripted::of_version(&fixture, "9.9.9");
    let mut server = fixture.server();
    server.send(
        1,
        "tools/call",
        json!({"name":"run","arguments":{"argv":["true"]}}),
    );
    let (_, client) = daemon.submission();
    say(
        &client,
        &json!({"type":"error","code":"bad_request","message":"no such size"}),
    );
    assert_eq!(
        server.response()["result"],
        tool_error("no such size (ERROR_CODE=usage)")
    );
    server.finish();
}

#[test]
fn cancelling_the_tool_call_leaves_the_submission_alone() {
    let fixture = Fixture::new();
    let daemon = Scripted::new(&fixture);
    let mut server = fixture.server();
    server.send(
        7,
        "tools/call",
        json!({"name":"run","arguments":{"argv":["true"]}}),
    );
    let (sent, client) = daemon.submission();
    let handle = sent["request"]["submission_token"].as_str().unwrap();
    server.write(
        &json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7}}),
    );
    *daemon.attach.lock().unwrap() = vec![accepted("r-1", "running")];
    // Longer than the server takes between two attaches, so a cancel would have arrived.
    assert_eq!(
        daemon
            .submissions
            .recv_timeout(Duration::from_millis(500))
            .err(),
        Some(RecvTimeoutError::Timeout)
    );
    assert_eq!(server.ask("tools/list", json!({}))["id"], 1, "a late reply");
    assert_eq!(with_argument(handle).len(), 1);
    say(&client, &accepted("r-1", "running"));
    say(&client, &run_finished());
    wait_for("the client to end", || with_argument(handle).is_empty());
    server.finish();
}
