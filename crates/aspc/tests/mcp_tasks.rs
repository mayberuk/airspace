//! Jobs answered as MCP tasks, against a real `airspaced`, and against a scripted daemon where its
//! exact answer matters.
#![cfg(target_os = "linux")]

use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::symlink;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use tempfile::TempDir;

const BOUND: Duration = Duration::from_secs(60);
const EXTENSION: &str = "io.modelcontextprotocol/tasks";
const HANDLE: &str = "mcp-00000000-0000-4000-8000-000000000001";
const DAY_MS: u64 = 86_400_000;
/// Records its start, then waits for `go`, or for its folder to go away with a failed test.
const HELD: &str = "echo started >> starts; \
    while [ ! -e go ] && [ -d \"$PWD\" ]; do sleep 0.02; done; exit 7";

struct Fixture {
    dir: TempDir,
    daemon: Option<Child>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.kill_daemon();
        // Submitting clients outlive their server and their daemon.
        for pid in with_argument(&self.path("").display().to_string()) {
            let _ = kill_process(pid, Signal::KILL);
        }
    }
}

impl Fixture {
    fn new() -> Self {
        Self::with_queue("")
    }

    /// `queue` holds the lines of the machine file's `[queue]` table.
    fn with_queue(queue: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for name in [
            "bin", "home", "state", "lib", "prefix", "units", "runtime", "config", "work",
        ] {
            fs::create_dir(root.join(name)).unwrap();
        }
        fs::write(
            root.join("config/machine.toml"),
            format!(
                "[cpu]\nheadroom_threads = 0\nstart_charge = '0s'\n\
                 [profiles.desk]\nmax_threads = 1024\n\
                 [memory]\nmode = 'shadow'\n[disk]\nfull = '100%'\nblocked = 100000\n\
                 [enforcement]\nmode = 'advisory'\nconflicts = []\n\
                 [dashboard]\nenabled = false\n[queue]\n{queue}\n"
            ),
        )
        .unwrap();
        for tool in ["sh", "sleep", "true", "false"] {
            let real = ["/usr/bin", "/bin"].map(|dir| Path::new(dir).join(tool));
            let real = real.iter().find(|path| path.exists()).unwrap();
            symlink(real, root.join("bin").join(tool)).unwrap();
        }
        Self { dir, daemon: None }
    }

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

    fn server(&self) -> Server {
        self.server_with(&["--allow-submit"])
    }

    fn server_with(&self, args: &[&str]) -> Server {
        Server::start(&mut self.command(env!("CARGO_BIN_EXE_aspc"), &[&["mcp"], args].concat()))
    }

    fn wait_for_start(&self) {
        wait_for("the start", || {
            fs::read_to_string(self.path("work/starts")).is_ok_and(|text| text == "started\n")
        });
    }

    fn go(&self) {
        fs::write(self.path("work/go"), "").unwrap();
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < BOUND, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn with_argument(text: &str) -> Vec<Pid> {
    let processes = fs::read_dir("/proc").unwrap().filter_map(Result::ok);
    processes
        .filter_map(|entry| Pid::from_raw(entry.file_name().to_str()?.parse().ok()?))
        .filter(|pid| {
            let line = fs::read(format!("/proc/{}/cmdline", pid.as_raw_nonzero()));
            String::from_utf8_lossy(&line.unwrap_or_default()).contains(text)
        })
        .collect()
}

struct Server {
    child: Child,
    input: Option<ChildStdin>,
    lines: Receiver<String>,
    /// What the client declares under `clientCapabilities`.
    capabilities: Value,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn declaring() -> Value {
    json!({"extensions":{EXTENSION:{}}})
}

impl Server {
    fn start(command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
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
            capabilities: declaring(),
        }
    }

    fn write(&mut self, message: &Value) -> Value {
        writeln!(self.input.as_mut().unwrap(), "{message}").unwrap();
        let line = self.lines.recv_timeout(BOUND).expect("an MCP response");
        serde_json::from_str(&line).unwrap()
    }

    fn ask(&mut self, method: &str, mut params: Value) -> Value {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion":"2026-07-28",
            "io.modelcontextprotocol/clientCapabilities":self.capabilities,
        });
        self.write(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
    }

    /// The result of a request that succeeds, without the server's name.
    fn result(&mut self, method: &str, params: Value) -> Value {
        let mut response = self.ask(method, params);
        assert!(response["result"].is_object(), "{method}: {response}");
        let mut result = response["result"].take();
        assert_eq!(
            result.as_object_mut().unwrap().remove("_meta"),
            Some(json!({"io.modelcontextprotocol/serverInfo":
                {"name":"airspace","version":env!("CARGO_PKG_VERSION")}}))
        );
        result
    }

    fn tool(&mut self, name: &str, arguments: &Value) -> Value {
        self.result("tools/call", json!({"name":name,"arguments":arguments}))
    }

    fn run(&mut self, argv: &[&str]) -> Value {
        self.tool("run", &json!({"argv":argv}))
    }

    /// Submits a job and gives the id of its task.
    fn task(&mut self, argv: &[&str]) -> String {
        let created = self.run(argv);
        assert_eq!(created["resultType"], "task", "{created}");
        created["taskId"].as_str().unwrap().to_owned()
    }

    fn get(&mut self, task: &str) -> Value {
        let result = self.result("tasks/get", json!({"taskId":task}));
        assert_eq!(result["resultType"], "complete", "{result}");
        assert_eq!(result["taskId"], task);
        result
    }

    /// The task once it has left `working`.
    fn end(&mut self, task: &str) -> Value {
        let mut last = Value::Null;
        wait_for("the task to end", || {
            last = self.get(task);
            last["status"] != "working"
        });
        last
    }

    /// The code and the message of a request that is refused.
    fn error(&mut self, method: &str, params: Value) -> (i64, String) {
        let response = self.ask(method, params);
        assert!(response.get("result").is_none(), "{method}: {response}");
        let error = &response["error"];
        let message = error["message"].as_str().unwrap().to_owned();
        (error["code"].as_i64().unwrap(), message)
    }
}

fn time(field: &Value) -> Timestamp {
    field.as_str().unwrap().parse().unwrap()
}

/// What `result` answers with for the task's handle, as the task holds it.
fn tool_result(server: &mut Server, task: &str) -> Value {
    let mut result = server.tool("result", &json!({"id":task}));
    assert_eq!(result["isError"], false, "{result}");
    result.as_object_mut().unwrap().remove("resultType");
    result
}

#[test]
fn a_run_is_a_task_that_works_while_it_waits_and_completes_with_its_result() {
    let fixture = Fixture::real();
    let mut server = fixture.server();
    for (argv, outcome, code) in [(["true"], "passed", 0), (["false"], "failed", 1)] {
        fixture.aspc(&["hold", "starts", "--for", "10m"]);
        // An id of a request holds whole seconds.
        let before = Timestamp::from_second(Timestamp::now().as_second()).unwrap();
        let created = server.run(&argv);
        let after = Timestamp::now();
        assert_eq!(created["resultType"], "task", "{created}");
        assert_eq!(created["status"], "working");
        assert_eq!(created["pollIntervalMs"], 2_000);
        let task = created["taskId"].as_str().unwrap().to_owned();
        assert!(task.starts_with("mcp-"), "{task}");
        let created_at = time(&created["createdAt"]);
        assert!((before..=after).contains(&created_at), "{created}");
        assert!(time(&created["lastUpdatedAt"]) >= created_at);
        // Kept for a day after its end, and it cannot have ended before now.
        let ttl = created["ttlMs"].as_u64().unwrap();
        assert!((DAY_MS..DAY_MS + 60_000).contains(&ttl), "{created}");
        assert!(created.get("result").is_none() && created.get("error").is_none());

        wait_for("the recorded wait", || {
            let waiting = server.get(&task);
            assert_eq!(waiting["status"], "working", "{waiting}");
            assert_eq!(waiting["createdAt"], created["createdAt"]);
            let message = waiting["statusMessage"].as_str().unwrap();
            message.starts_with("waiting (hold): ") && message.contains("; held by aspc ")
        });

        fixture.aspc(&["release", "starts"]);
        let ended = server.end(&task);
        assert_eq!(ended["status"], "completed", "{ended}");
        assert_eq!(ended["createdAt"], created["createdAt"]);
        let answer = &ended["result"]["structuredContent"];
        assert_eq!(answer["state"], "finished");
        assert_eq!(
            (&answer["outcome"], &answer["exit_code"]),
            (&json!(outcome), &json!(code))
        );
        assert_eq!(ended["lastUpdatedAt"], answer["ended_at"]);
        assert_eq!(ended["result"], tool_result(&mut server, &task));
    }
}

#[test]
fn a_gate_with_a_failed_step_is_a_completed_task_that_names_the_shard() {
    let fixture = Fixture::real();
    fs::write(
        fixture.path("work/airspace.toml"),
        "version = 1\n[steps.unit]\nrun = 'exit 4'\n\
         [gates]\ndefault = ['unit']\n[defaults]\nguard = 'off'\n",
    )
    .unwrap();
    let mut server = fixture.server();
    let created = server.tool("gate", &json!({}));
    assert_eq!(created["resultType"], "task", "{created}");
    let task = created["taskId"].as_str().unwrap().to_owned();
    let ended = server.end(&task);
    assert_eq!(ended["status"], "completed", "{ended}");
    let answer = &ended["result"]["structuredContent"];
    assert_eq!(answer["outcome"], "failed");
    assert_eq!(
        answer["failed_shards"],
        json!([{"step":"unit","shard":1,"exit_code":4}])
    );
    assert_eq!(ended["result"], tool_result(&mut server, &task));
}

#[test]
fn a_task_survives_a_restart_of_the_server_and_of_the_daemon() {
    let mut fixture = Fixture::real();
    let mut first = fixture.server();
    let task = first.task(&["sh", "-c", HELD]);
    fixture.wait_for_start();
    drop(first);

    let mut server = fixture.server();
    let working = server.get(&task);
    assert_eq!(
        (&working["status"], &working["statusMessage"]),
        (&json!("working"), &json!("running"))
    );

    fixture.kill_daemon();
    for (method, params) in [
        ("tasks/get", json!({"taskId":task})),
        ("tasks/cancel", json!({"taskId":task})),
        ("tasks/update", json!({"taskId":task,"inputResponses":{}})),
    ] {
        let (code, message) = server.error(method, params);
        assert_eq!(code, -32603, "{method}");
        // How to start it depends on the unit that ran it.
        assert!(
            message.starts_with("airspace is not running; start it with: "),
            "{message}"
        );
    }
    fixture.start_daemon();
    let again = server.get(&task);
    assert_eq!(again["status"], "working", "{again}");
    assert_eq!(again["createdAt"], working["createdAt"]);

    fixture.go();
    let ended = server.end(&task);
    assert_eq!(ended["status"], "completed", "{ended}");
    assert_eq!(ended["result"]["structuredContent"]["exit_code"], 7);
    let starts = fs::read_to_string(fixture.path("work/starts")).unwrap();
    assert_eq!(starts, "started\n");
}

#[test]
fn cancelling_a_task_stops_its_job_and_no_other() {
    let fixture = Fixture::real();
    let mut server = fixture.server();
    let kept = server.task(&["sh", "-c", HELD]);
    fixture.wait_for_start();
    let marker = fixture.path("work/cancelled-one").display().to_string();
    let task = server.task(&["sh", "-c", HELD, &marker]);
    // The client that submitted it holds the marker too, and has the handle beside it.
    let job = || with_argument(&marker).len();
    wait_for("the second start", || job() >= 2);

    for _ in 0..2 {
        assert_eq!(
            server.result("tasks/cancel", json!({"taskId":task})),
            json!({"resultType":"complete"})
        );
    }
    let ended = server.end(&task);
    assert_eq!(ended["status"], "cancelled", "{ended}");
    let message = ended["statusMessage"].as_str().unwrap();
    assert!(message.starts_with("cancelled by "), "{message}");
    assert!(ended.get("result").is_none() && ended.get("error").is_none());
    wait_for("the job to be gone", || job() == 0);

    assert_eq!(server.get(&kept)["status"], "working");
    fixture.go();
    assert_eq!(server.end(&kept)["status"], "completed");
    assert_eq!(
        server.result("tasks/cancel", json!({"taskId":kept})),
        json!({"resultType":"complete"})
    );
    assert_eq!(server.get(&kept)["status"], "completed");
}

#[test]
fn a_run_that_airspace_cannot_start_is_a_failed_task() {
    let fixture = Fixture::real();
    let mut server = fixture.server();
    let task = server.task(&["no-such-program"]);
    let ended = server.end(&task);
    assert_eq!(ended["status"], "failed", "{ended}");
    assert!(ended.get("result").is_none());
    let error = &ended["error"];
    assert_eq!(error["code"], -32603);
    let message = error["message"].as_str().unwrap();
    assert!(
        message.starts_with("refused before it started: "),
        "{message}"
    );
    assert_eq!(ended["statusMessage"], error["message"]);
    assert_eq!(error["data"]["outcome"], "error");
    assert_eq!(error["data"]["exit_code"], 127);
}

#[test]
fn a_result_past_its_retention_is_an_expired_task() {
    let mut fixture = Fixture::with_queue("result_retention = '1s'");
    fixture.start_daemon();
    let mut server = fixture.server();
    let task = server.task(&["true"]);
    let expired = (
        -32602,
        format!("the result of {task} has expired; results are kept for 1 second"),
    );
    wait_for("the result to expire", || {
        let response = server.ask("tasks/get", json!({"taskId":task}));
        if response["error"].is_null() {
            return false;
        }
        assert_eq!(response["error"]["message"], expired.1);
        true
    });
    for (method, params) in [
        ("tasks/get", json!({"taskId":task})),
        ("tasks/cancel", json!({"taskId":task})),
        ("tasks/update", json!({"taskId":task,"inputResponses":{}})),
    ] {
        assert_eq!(server.error(method, params), expired, "{method}");
    }
}

#[test]
fn an_id_that_names_no_task_is_refused_with_invalid_params() {
    let fixture = Fixture::real();
    fixture.aspc(&["run", "--id", "mcp-chosen", "--", "true"]);
    let cli_id = "mcp-00000000-0000-4000-8000-000000000002";
    fixture.aspc(&["run", "--id", cli_id, "--", "true"]);
    let mut server = fixture.server();
    let real = server.task(&["true"]);
    let ended = server.end(&real);
    let request = ended["result"]["structuredContent"]["id"].as_str().unwrap();
    let long = format!("mcp-{}", "x".repeat(2_000));
    for id in [HANDLE, cli_id, "mcp-chosen", request, "", &long, "mcp-\"\n"] {
        for (method, params) in [
            ("tasks/get", json!({"taskId":id})),
            ("tasks/cancel", json!({"taskId":id})),
            ("tasks/update", json!({"taskId":id,"inputResponses":{}})),
        ] {
            let (code, message) = server.error(method, params);
            assert_eq!(code, -32602, "{method} {id}: {message}");
            assert!(message.chars().count() <= 2_000);
            if id == HANDLE || id == cli_id {
                assert_eq!(
                    message,
                    format!("airspace has no request {id}; results are kept for 24 hours")
                );
            }
        }
    }
    for params in [json!({}), json!({"taskId":7}), json!({"taskId":null})] {
        for method in ["tasks/get", "tasks/cancel", "tasks/update"] {
            let (code, _) = server.error(method, params.clone());
            assert_eq!(code, -32602, "{method} {params}");
        }
    }
}

#[test]
fn an_update_is_acknowledged_and_changes_nothing() {
    let fixture = Fixture::real();
    let mut server = fixture.server();
    let task = server.task(&["sh", "-c", HELD]);
    fixture.wait_for_start();
    for responses in [json!({}), json!({"name":{"action":"accept"}})] {
        assert_eq!(
            server.result(
                "tasks/update",
                json!({"taskId":task,"inputResponses":responses})
            ),
            json!({"resultType":"complete"})
        );
    }
    for params in [
        json!({"taskId":task}),
        json!({"taskId":task,"inputResponses":[]}),
    ] {
        assert_eq!(server.error("tasks/update", params).0, -32602);
    }
    assert_eq!(server.get(&task)["status"], "working");
    fixture.go();
    assert_eq!(server.end(&task)["status"], "completed");
}

#[test]
fn a_client_that_does_not_declare_the_extension_gets_the_handle_and_no_task() {
    let fixture = Fixture::real();
    let mut server = fixture.server();
    let task = server.task(&["true"]);
    for capabilities in [
        json!({}),
        json!({"extensions":{}}),
        json!({"extensions":{EXTENSION:null}}),
        json!({"extensions":{"io.modelcontextprotocol/ui":{}}}),
        json!({EXTENSION:{}}),
    ] {
        server.capabilities = capabilities.clone();
        let result = server.run(&["true"]);
        assert_eq!(result["resultType"], "complete", "{capabilities}: {result}");
        let answer = &result["structuredContent"];
        let (handle, id) = (&answer["handle"], &answer["id"]);
        assert!(handle.as_str().unwrap().starts_with("mcp-"));
        assert_ne!(handle, &task);
        assert_eq!(
            result,
            json!({"resultType":"complete","isError":false,
                "structuredContent":{"handle":handle,"id":id,"state":answer["state"]},
                "content":[{"type":"text","text":answer.to_string()}]})
        );
        for method in ["tasks/get", "tasks/cancel", "tasks/update"] {
            let response = server.ask(method, json!({"taskId":handle,"inputResponses":{}}));
            assert_eq!(
                response["error"],
                json!({"code":-32021,"message":"Missing required client capability",
                    "data":{"requiredCapabilities":{"extensions":{EXTENSION:{}}}}}),
                "{method} {capabilities}"
            );
        }
    }
}

#[test]
fn a_client_on_an_older_specification_gets_the_handle_and_no_task_methods() {
    let fixture = Fixture::real();
    let versions = ["2025-11-25", "2025-06-18", "2025-03-26"];
    for (index, version) in versions.into_iter().enumerate() {
        let mut server = fixture.server();
        let ask = |id: u32, method: &str, params: Value| json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let opened = server.write(&ask(
            1,
            "initialize",
            json!({"protocolVersion":version,"capabilities":declaring()}),
        ));
        assert_eq!(opened["result"]["protocolVersion"], version);
        assert_eq!(opened["result"]["capabilities"], json!({"tools":{}}));
        let ran = server.write(&ask(
            2,
            "tools/call",
            json!({"name":"run","arguments":{"argv":["true"]},
                "_meta":{"io.modelcontextprotocol/clientCapabilities":declaring()}}),
        ));
        let result = &ran["result"];
        let answer = &result["structuredContent"];
        assert!(
            answer["handle"].as_str().unwrap().starts_with("mcp-"),
            "{ran}"
        );
        let submission = fs::read_to_string(fixture.path("state/ledger.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["rec"].take())
            .filter(|record| record["type"] == "request_submitted")
            .nth(index)
            .unwrap();
        assert_eq!(
            result,
            &json!({"isError":false,
                "structuredContent":{"handle":submission["request"]["submission_token"],
                    "id":submission["id"],"state":answer["state"]},
                "content":[{"type":"text","text":answer.to_string()}]})
        );
        for method in ["tasks/get", "tasks/cancel", "tasks/update"] {
            let params = json!({"taskId":answer["handle"],"inputResponses":{}});
            let refused = server.write(&ask(3, method, params));
            assert_eq!(refused["error"]["code"], -32601, "{method}: {refused}");
        }
    }
}

#[test]
fn a_server_that_only_reads_neither_advertises_nor_answers_tasks() {
    let fixture = Fixture::real();
    let task = fixture.server().task(&["true"]);
    let mut server = fixture.server_with(&[]);
    let discovered = server.result("server/discover", json!({}));
    assert_eq!(discovered["capabilities"], json!({"tools":{}}));
    for method in ["tasks/get", "tasks/cancel", "tasks/update"] {
        assert_eq!(
            server.error(method, json!({"taskId":task,"inputResponses":{}})),
            (-32601, "Method not found".into())
        );
    }
}

#[test]
fn how_long_results_are_kept_comes_from_the_machine_file() {
    for (queue, words, kept) in [
        ("result_retention = '1h'", "1 hour", 3_600_000),
        ("result_retention = '90m'", "90 minutes", 5_400_000),
        ("result_retention = '45s'", "45 seconds", 45_000),
        (
            "result_retention = '1500ms'",
            "1500 milliseconds",
            1_500_u64,
        ),
        ("result_retention = 'soon'", "24 hours", DAY_MS),
    ] {
        let fixture = Fixture::with_queue(queue);
        let (id, _) = request_id("r", 0);
        let _daemon = Fake::new(&fixture, move |request| {
            let known = [first_page(HANDLE), all_waits(HANDLE, None)];
            Some(if known.contains(request) {
                page(&id, "running", &json!([]))
            } else {
                unknown_id()
            })
        });
        let mut server = fixture.server();
        let ttl = server.get(HANDLE)["ttlMs"].as_u64().unwrap();
        assert!((kept..kept + 60_000).contains(&ttl), "{queue}: {ttl}");
        for tool in ["result", "why", "log"] {
            let refused = server.tool(tool, &json!({"id":"r-lost"}));
            assert_eq!(
                refused["content"][0]["text"],
                format!("airspace has no request r-lost; results are kept for {words}"),
                "{tool} with {queue}"
            );
        }
    }
}

/// A daemon that answers each request, taken out of its options, as the test says. It leaves a
/// request that gets no answer open.
struct Fake {
    seen: Arc<Mutex<Vec<Value>>>,
}

impl Fake {
    fn new(
        fixture: &Fixture,
        answer: impl Fn(&Value) -> Option<Value> + Send + Sync + 'static,
    ) -> Self {
        let facts = json!({"options":["follow","rejoin_ms","reason"],"status_pages":true,
            "why_pages":true,"why_tokens":true});
        Self::with_facts(fixture, facts, answer)
    }

    fn with_facts(
        fixture: &Fixture,
        facts: Value,
        answer: impl Fn(&Value) -> Option<Value> + Send + Sync + 'static,
    ) -> Self {
        let listener = UnixListener::bind(fixture.path("sock")).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (record, answer) = (Arc::clone(&seen), Arc::new(answer));
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut reader = BufReader::new(stream.unwrap());
                let (record, answer) = (Arc::clone(&record), Arc::clone(&answer));
                let hello = json!({"type":"hello","proto":1,"min_proto":1,
                    "submission_tokens":true,"submission_fingerprints":true,"pid":1,
                    "server_version":env!("CARGO_PKG_VERSION"),"server":facts});
                thread::spawn(move || {
                    // Either side may go at any time.
                    let _ = reader.read_line(&mut String::new());
                    let _ = writeln!(reader.get_ref(), "{hello}");
                    let mut line = String::new();
                    while reader.read_line(&mut line).is_ok_and(|read| read > 0) {
                        let mut request: Value = serde_json::from_str(&line).unwrap();
                        line.clear();
                        if request["type"] == "with_options" {
                            request = request["request"].take();
                        }
                        let reply = answer(&request);
                        record.lock().unwrap().push(request);
                        if let Some(reply) = reply {
                            let _ = writeln!(reader.get_ref(), "{reply}");
                        }
                    }
                });
            }
        });
        Self { seen }
    }

    /// The types of the requests so far.
    fn asked(&self) -> Vec<Value> {
        let seen = self.seen.lock().unwrap();
        seen.iter().map(|request| request["type"].clone()).collect()
    }
}

fn unknown_id() -> Value {
    json!({"type":"error","code":"unknown_id","message":"unknown request"})
}

fn first_page(id: &str) -> Value {
    json!({"type":"why_page","id":id,"limit":1})
}

fn all_waits(id: &str, after: Option<&str>) -> Value {
    let mut request = json!({"type":"why_page","id":id,"limit":200});
    if let Some(after) = after {
        request["after"] = json!(after);
    }
    request
}

fn page(id: &str, state: &str, waits: &Value) -> Value {
    json!({"type":"why_page","id":id,"state":state,"waits":waits,"finish":null,"next":null})
}

/// The id of a request submitted that many seconds ago, and the time that it holds.
fn request_id(kind: &str, age: i64) -> (String, Timestamp) {
    let now = Timestamp::from_second(Timestamp::now().as_second()).unwrap();
    let submitted = now - SignedDuration::from_secs(age);
    let id = format!("{kind}-{}-0001", submitted.strftime("%Y%m%dT%H%M%S"));
    (id, submitted)
}

fn wait_record(event: &str, job: &str, reason: &str, detail: &str, ts: Timestamp) -> Value {
    json!({"ts":ts.to_string(),"event":event,"id":"r-1","job":job,"kind":"run","repo":null,
        "gate":null,"step":null,"shard":null,"reason":reason,"detail":detail,"position":1,
        "queue_depth":1,"busy_threads":2.0,"threads":4,"mem_available":80,"mode":"desk",
        "waited_ms":null})
}

fn finish(outcome: &str, cause: &str, ended: Timestamp) -> Value {
    json!({"outcome":outcome,"cause":cause,"exit_code":70,"signal":null,"log":null,
        "run_dir":"/run/r-1","started_at":null,"ended_at":ended.to_string()})
}

/// `tasks/get` of a request with this first page and these waits.
fn seen_as(first: Value, waits: Vec<(Option<&'static str>, Value)>) -> Value {
    let fixture = Fixture::new();
    let _daemon = Fake::new(&fixture, move |request| {
        if *request == first_page(HANDLE) {
            return Some(first.clone());
        }
        let page = waits
            .iter()
            .find(|(after, _)| *request == all_waits(HANDLE, *after));
        Some(page.map_or_else(
            || json!({"type":"error","code":"internal","message":format!("not expected: {request}")}),
            |(_, page)| page.clone(),
        ))
    });
    fixture.server().get(HANDLE)
}

#[test]
fn the_message_names_the_wait_that_is_still_open() {
    let (run, submitted) = request_id("r", 30);
    let (gate, _) = request_id("g", 30);
    let at = |seconds| submitted + SignedDuration::from_secs(seconds);
    let waits = |id: &str, state: &str, rows: Value| vec![(None, page(id, state, &rows))];

    let cpu = wait_record("wait", "j-1", "threads", "need 4, 2 free", at(1));
    let left = wait_record("leave", "j-1", "threads", "need 4, 2 free", at(2));
    let memory = wait_record("wait", "j-1", "memory", "need 8 GiB,\n 2 GiB free", at(3));
    let admitted = wait_record("admit", "j-1", "memory", "need 8 GiB", at(4));
    let other = wait_record("wait", "j-2", "hold", "hold; held by aspc", at(5));
    for (id, state, rows, message, updated) in [
        (
            &run,
            "queued",
            json!([]),
            "waiting for airspace to start it",
            0,
        ),
        (
            &run,
            "queued",
            json!([cpu]),
            "waiting (threads): need 4, 2 free",
            1,
        ),
        (
            &run,
            "queued",
            json!([cpu, left, memory]),
            "waiting (memory): need 8 GiB, 2 GiB free",
            3,
        ),
        (
            &run,
            "running",
            json!([cpu, left, memory, admitted]),
            "running",
            4,
        ),
        // The job was put back into the queue after its start.
        (
            &run,
            "running",
            json!([cpu]),
            "waiting (threads): need 4, 2 free",
            1,
        ),
        (
            &gate,
            "running",
            json!([memory, admitted, other]),
            "running; a part of it is waiting: hold; held by aspc",
            5,
        ),
        // The newer wait has ended and the older one has not.
        (
            &gate,
            "queued",
            json!([other, memory, admitted]),
            "waiting: hold; held by aspc",
            4,
        ),
    ] {
        let task = seen_as(page(id, state, &json!([])), waits(id, state, rows));
        assert_eq!(task["status"], "working", "{task}");
        assert_eq!(task["statusMessage"], message);
        assert_eq!(task["createdAt"], submitted.to_string());
        assert_eq!(task["lastUpdatedAt"], at(updated).to_string(), "{message}");
    }

    let mut first = page(&run, "queued", &json!([cpu, left]));
    first["next"] = json!("2");
    let task = seen_as(
        page(&run, "queued", &json!([cpu])),
        vec![
            (None, first),
            (Some("2"), page(&run, "queued", &json!([memory]))),
        ],
    );
    assert_eq!(
        task["statusMessage"],
        "waiting (memory): need 8 GiB, 2 GiB free"
    );
}

#[test]
fn task_poll_tracks_a_change_from_cpu_to_memory_on_the_same_connection() {
    let fixture = Fixture::new();
    let (id, submitted) = request_id("r", 30);
    let at = |seconds| submitted + SignedDuration::from_secs(seconds);
    let cpu = wait_record("wait", "j-1", "threads", "need 4, 2 free", at(1));
    let left = wait_record("leave", "j-1", "threads", "need 4, 2 free", at(2));
    let memory = wait_record("wait", "j-1", "memory", "need 8 GiB, 2 GiB free", at(3));
    let waits = Arc::new(Mutex::new(json!([cpu])));
    let later = json!([cpu, left, memory]);
    let current = Arc::clone(&waits);
    let _daemon = Fake::new(&fixture, move |request| {
        Some(if *request == first_page(HANDLE) {
            page(&id, "queued", &json!([cpu]))
        } else if *request == all_waits(HANDLE, None) {
            page(&id, "queued", &current.lock().unwrap())
        } else {
            unknown_id()
        })
    });
    let mut server = fixture.server();
    let first = server.get(HANDLE);
    assert_eq!(first["status"], "working");
    assert_eq!(first["statusMessage"], "waiting (threads): need 4, 2 free");

    *waits.lock().unwrap() = later;
    let second = server.get(HANDLE);
    assert_eq!(second["status"], "working");
    assert_eq!(
        second["statusMessage"],
        "waiting (memory): need 8 GiB, 2 GiB free"
    );
    assert_eq!(second["lastUpdatedAt"], at(3).to_string());
}

#[test]
fn task_poll_keeps_a_recent_result_even_when_submission_predates_retention() {
    let fixture = Fixture::with_queue("result_retention = '1999ms'");
    let (id, submitted) = request_id("r", 120);
    let run = id.clone();
    let _daemon = Fake::new(&fixture, move |request| {
        if *request != first_page(HANDLE) {
            return Some(unknown_id());
        }
        let ended = Timestamp::now() - SignedDuration::from_millis(1_100);
        let mut reply = page(&run, "finished", &json!([]));
        reply["finish"] = finish("failed", "tests failed", ended);
        Some(reply)
    });

    let task = fixture.server().get(HANDLE);
    assert_eq!(task["status"], "completed");
    assert_eq!(task["createdAt"], submitted.to_string());
    let result = &task["result"]["structuredContent"];
    assert_eq!(result["id"], id);
    assert_eq!(result["outcome"], "failed");
    assert_eq!(result["exit_code"], 70);
    let elapsed = time(&result["ended_at"]).duration_since(submitted);
    assert_eq!(task["ttlMs"], json!(elapsed.as_millis() + 1_999));
}

#[test]
fn a_poll_is_asked_for_every_two_seconds_in_the_first_minute_and_every_five_after_it() {
    for (age, interval) in [(0, 2_000), (30, 2_000), (61, 5_000), (90_000, 5_000)] {
        let (id, _) = request_id("r", age);
        let answer = page(&id, "running", &json!([]));
        let task = seen_as(answer.clone(), vec![(None, answer)]);
        assert_eq!(task["pollIntervalMs"], interval, "after {age} s: {task}");
        // A job that is older than the retention has not lost its result yet.
        let kept = u64::try_from(age).unwrap() * 1_000 + DAY_MS;
        let ttl = task["ttlMs"].as_u64().unwrap();
        assert!((kept..kept + 60_000).contains(&ttl), "after {age} s: {ttl}");
    }
}

#[test]
fn each_way_to_end_has_its_status() {
    let (id, submitted) = request_id("r", 100);
    let ended = submitted + SignedDuration::from_secs(40);
    let gate = id.replacen("r-", "g-", 1);
    for (request, outcome, status, code) in [
        (&id, "passed", "completed", 70),
        (&gate, "passed", "completed", 0),
        (&id, "failed", "completed", 70),
        (&id, "deadline", "completed", 70),
        (&id, "preempted", "completed", 70),
        (&id, "resource_interrupted", "completed", 70),
        (&id, "skipped", "completed", 70),
        (&id, "cancelled", "cancelled", 70),
        (&id, "error", "failed", 70),
    ] {
        let mut first = page(request, "finished", &json!([]));
        first["finish"] = finish(outcome, "why it ended", ended);
        first["finish"]["exit_code"] = json!(code);
        let task = seen_as(first, vec![]);
        let mut expected = json!({"resultType":"complete","taskId":HANDLE,"status":status,
            "createdAt":submitted.to_string(),"lastUpdatedAt":ended.to_string(),
            "ttlMs":40_000 + DAY_MS,"pollIntervalMs":5_000});
        let mut answer = json!({"id":request,"state":"finished","outcome":outcome,"exit_code":code,
            "reason":"why it ended","started_at":null,"ended_at":ended.to_string()});
        if request == &gate {
            answer["failed_shards"] = json!([]);
        }
        match status {
            "completed" => {
                expected["result"] = json!({"structuredContent":answer,"isError":false,
                    "content":[{"type":"text","text":answer.to_string()}]});
            }
            "failed" => {
                answer.as_object_mut().unwrap().remove("reason");
                expected["statusMessage"] = json!("why it ended");
                expected["error"] = json!({"code":-32603,"message":"why it ended","data":answer});
            }
            _ => expected["statusMessage"] = json!("why it ended"),
        }
        assert_eq!(task, expected, "{outcome}");
    }

    // The record of how it ended is gone.
    let task = seen_as(page(&id, "finished", &json!([])), vec![]);
    assert_eq!(task["status"], "completed", "{task}");
    assert_eq!(
        task["result"]["structuredContent"],
        json!({"id":id,"state":"finished"})
    );
}

#[test]
fn every_task_reply_fits_the_budget_of_a_reply() {
    let (id, submitted) = request_id("g", 10);
    let long = "\"a\\\n".repeat(3_000);
    let row = wait_record("wait", "j-1", "threads", &long, submitted);
    let working = page(&id, "queued", &json!([row]));
    let task = seen_as(page(&id, "queued", &json!([])), vec![(None, working)]);
    let message = task["statusMessage"].as_str().unwrap();
    assert!(message.starts_with("waiting (threads): \"a\\ \"a\\ "));
    assert!(message.ends_with('…') && !message.contains('\n'));
    assert!(task.to_string().chars().count() <= 2_000, "{task}");

    for outcome in ["failed", "error", "cancelled"] {
        for cause in ["20 of 20 shards failed", long.as_str()] {
            let mut first = page(&id, "finished", &json!([]));
            first["finish"] = finish(outcome, cause, submitted);
            let shard = |n: u32| {
                let mut shard = finish("failed", "it failed", submitted);
                shard["step"] = json!(format!("{}-{n}", "step".repeat(30)));
                shard["shard"] = json!(n);
                shard
            };
            first["finish"]["shards"] = (1..=20).map(shard).collect();
            let task = seen_as(first, vec![]);
            let (sent, failed) = match outcome {
                "failed" => (
                    task["result"]["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                    &task["result"]["structuredContent"],
                ),
                _ => (task.to_string(), &task["error"]["data"]),
            };
            assert!(sent.chars().count() <= 2_000, "{outcome}: {sent}");
            if outcome != "cancelled" {
                let kept = failed["failed_shards"].as_array().unwrap().len() as u64;
                let left_out = failed["more_failed_shards"].as_u64().unwrap();
                assert!(kept > 0 || cause == long, "{task}");
                assert_eq!(kept + left_out, 20);
            }
        }
    }
}

#[test]
fn a_submission_that_airspace_has_not_accepted_is_never_an_unknown_task() {
    let fixture = Fixture::new();
    // The daemon takes the submission and says nothing, as while it drains for an upgrade.
    let daemon = Fake::new(&fixture, |request| {
        (request["type"] != "submit_run").then(unknown_id)
    });
    let mut submitter = fixture.server();
    let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"run","arguments":{"argv":["true"]},"_meta":{
            "io.modelcontextprotocol/protocolVersion":"2026-07-28",
            "io.modelcontextprotocol/clientCapabilities":declaring()}}});
    writeln!(submitter.input.as_mut().unwrap(), "{call}").unwrap();
    let mut handle = None;
    wait_for("the submission", || {
        let seen = daemon.seen.lock().unwrap();
        let sent = seen.iter().find(|request| request["type"] == "submit_run");
        handle = sent.map(|sent| sent["submission_token"].as_str().unwrap().to_owned());
        handle.is_some()
    });
    let handle = handle.unwrap();

    let mut server = fixture.server();
    let task = server.get(&handle);
    assert_eq!(task["status"], "working");
    assert_eq!(task["pollIntervalMs"], 2_000);
    assert_eq!(task["ttlMs"], DAY_MS);
    assert_eq!(
        task["statusMessage"],
        "this submission is still pending: airspace has not accepted it yet; \
         ask result with this handle again and do not submit it again"
    );
    assert_eq!(
        server.error("tasks/cancel", json!({"taskId":handle})),
        (
            -32603,
            "this submission is still pending: airspace has not accepted it yet, so it was not \
             cancelled and can still run; call cancel with this handle again later"
                .into()
        )
    );
    assert!(!daemon.asked().contains(&json!("cancel")));
    assert_eq!(
        server.result("tasks/update", json!({"taskId":handle,"inputResponses":{}})),
        json!({"resultType":"complete"})
    );

    for pid in with_argument(&handle) {
        let _ = kill_process(pid, Signal::KILL);
    }
    wait_for("the client to end", || with_argument(&handle).is_empty());
    assert_eq!(
        server.error("tasks/get", json!({"taskId":handle})).0,
        -32602
    );
    // The first server learned nothing of an acceptance, so its client gets no task.
    let line = submitter.lines.recv_timeout(BOUND).unwrap();
    let answer: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(answer["result"]["resultType"], "complete", "{answer}");
}

#[test]
fn a_job_whose_acceptance_is_not_confirmed_is_answered_with_its_handle() {
    let fixture = Fixture::new();
    let _daemon = Fake::new(&fixture, |_| {
        Some(json!({"type":"error","code":"internal","message":"the disk is full"}))
    });
    let result = fixture.server().run(&["true"]);
    assert_eq!(result["resultType"], "complete", "{result}");
    let answer = &result["structuredContent"];
    assert!(answer["handle"].as_str().unwrap().starts_with("mcp-"));
    assert_eq!(
        answer,
        &json!({"handle":answer["handle"],"state":"unknown",
            "message":"airspace has not confirmed it yet; ask result with this handle and do not submit it again"})
    );
}

#[test]
fn an_accepted_job_that_no_poll_could_find_is_answered_with_its_handle() {
    let fixture = Fixture::new();
    // This daemon finds a request by its id and not by its handle.
    let facts = json!({"options":["follow","rejoin_ms"],"status_pages":true,"why_pages":true});
    let _daemon = Fake::with_facts(&fixture, facts, |request| {
        Some(match request["type"].as_str() {
            Some("submit_run" | "attach_submission") => {
                json!({"type":"accepted","id":"r-1","state":"running","run":true})
            }
            _ => unknown_id(),
        })
    });
    let result = fixture.server().run(&["true"]);
    assert_eq!(result["resultType"], "complete", "{result}");
    let answer = &result["structuredContent"];
    assert_eq!(
        answer,
        &json!({"handle":answer["handle"],"id":"r-1","state":"running"})
    );
}

#[test]
fn a_cancellation_that_airspace_refuses_is_an_error_with_its_reason() {
    let fixture = Fixture::new();
    let (id, _) = request_id("r", 10);
    let daemon = Fake::new(&fixture, move |request| {
        Some(if *request == json!({"type":"cancel","id":id}) {
            json!({"type":"error","code":"forbidden","message":"not yours"})
        } else if *request == first_page(HANDLE) {
            page(&id, "running", &json!([]))
        } else {
            unknown_id()
        })
    });
    let mut server = fixture.server();
    assert_eq!(
        server.error("tasks/cancel", json!({"taskId":HANDLE})),
        (-32603, "not yours".into())
    );
    assert!(daemon.asked().contains(&json!("cancel")));
}
