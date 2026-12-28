mod protocol;
mod read;
mod submit;
mod tasks;
mod tools;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde_json::Value;

use crate::cli::McpArgs;
use crate::local::{Paths, host_facts, load_config};
use crate::{Ctx, Done, Failure};

// Budgets in characters of the text sent, which an agent keeps in its context. Without them one
// `status` reply measured 105,833 characters.
/// The tool definitions and the instructions together.
#[expect(
    dead_code,
    reason = "tests/mcp.rs holds this budget and cannot import from a binary"
)]
pub const DEFINITIONS_BUDGET: usize = 4_000;
pub const REPLY_BUDGET: usize = 2_000;
pub const LOG_BUDGET: usize = 4_000;

pub struct Tool {
    pub name: &'static str,
    pub definition: fn() -> Value,
    pub call: fn(&Call) -> Result<Value, ToolFailure>,
    /// Offered only with `--allow-submit`.
    pub submits: bool,
    /// Answers with the handle of a job, which a client can also take as a task.
    pub starts_job: bool,
}

pub struct Call {
    pub arguments: Value,
    pub session: Arc<Session>,
    pub cancelled: Arc<AtomicBool>,
}

pub struct Session {
    /// Absolute, because a submitting child runs in the job's folder.
    pub socket: PathBuf,
    paths: Paths,
    allow_submit: bool,
    /// Canonical.
    root: PathBuf,
}

impl Session {
    /// How long airspace keeps the result of a request after its end. The daemon does not send it.
    fn result_retention(&self) -> Duration {
        host_facts()
            .and_then(|facts| load_config(&self.paths, &facts))
            .map_or(Duration::from_secs(24 * 60 * 60), |config| {
                config.queue.result_retention
            })
    }
}

#[derive(Debug)]
pub enum ToolFailure {
    /// The tool could not do it. The sentence says what to do next.
    Failed(String),
    /// The daemon does not know the handle, and the client that submits with it still runs.
    Pending(String),
    /// No request has this id, or its result has expired.
    Unknown(String),
    /// The arguments fit the schema and still make no request.
    BadRequest(String),
}

pub fn serve(ctx: &Ctx, args: &McpArgs) -> Done {
    if ctx.json {
        return Err(Failure::usage("aspc mcp does not take --json"));
    }
    let named = args.root.as_deref().unwrap_or(Path::new("."));
    let root = folder(&ctx.cwd.join(named))
        .ok_or_else(|| Failure::usage(format!("--root {} is not a folder", named.display())))?;
    if args.allow_submit && root.parent().is_none() {
        return Err(Failure::usage(
            "--root / would let it run anywhere; name a folder",
        ));
    }
    protocol::serve(Arc::new(Session {
        socket: ctx.cwd.join(&ctx.socket),
        paths: Paths {
            state_dir: ctx.paths.state_dir.clone(),
            config: ctx.paths.config.clone(),
        },
        allow_submit: args.allow_submit,
        root,
    }))
}

/// The canonical path of a folder that exists.
fn folder(path: &Path) -> Option<PathBuf> {
    path.canonicalize().ok().filter(|path| path.is_dir())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixListener;
    use std::process::{Command, Stdio};
    use std::thread;

    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    /// Answers one connection for each reply, in order.
    struct Daemon(TempDir);

    impl Daemon {
        fn new(hello: Value, replies: Vec<Value>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let listener = UnixListener::bind(dir.path().join("sock")).unwrap();
            thread::spawn(move || {
                for reply in replies {
                    let mut reader = BufReader::new(listener.accept().unwrap().0);
                    for answer in [&hello, &reply] {
                        reader.read_line(&mut String::new()).unwrap();
                        // A client that refuses the hello has gone.
                        let _ = writeln!(reader.get_ref(), "{answer}");
                    }
                }
            });
            Self(dir)
        }

        fn call(&self, tool: &str, arguments: Value) -> Result<Value, ToolFailure> {
            let path = self.0.path();
            let tool = tools::TOOLS.iter().find(|one| one.name == tool).unwrap();
            assert!(tools::valid_arguments(tool, &arguments));
            (tool.call)(&Call {
                arguments,
                session: Arc::new(Session {
                    socket: path.join("sock"),
                    paths: Paths {
                        state_dir: path.into(),
                        config: path.join("machine.toml"),
                    },
                    allow_submit: true,
                    root: path.into(),
                }),
                cancelled: Arc::default(),
            })
        }

        fn failure(&self, tool: &str, arguments: Value) -> String {
            match self.call(tool, arguments) {
                Err(
                    ToolFailure::Failed(message)
                    | ToolFailure::Pending(message)
                    | ToolFailure::Unknown(message),
                ) => message,
                other => panic!("{other:?}"),
            }
        }
    }

    fn hello() -> Value {
        json!({"type":"hello","proto":1,"min_proto":1,"submission_tokens":true,
            "submission_fingerprints":true,"pid":1,"server_version":"0.1.0",
            "server":{"status_pages":true,"why_pages":true,"why_tokens":true}})
    }

    #[test]
    fn a_submission_that_its_client_still_sends_is_pending_and_not_unknown() {
        let unknown = json!({"type":"error","code":"unknown_id","message":"unknown request"});
        let finished = json!({"type":"why_page","id":"r-1","state":"finished","waits":[],
            "finish":{"outcome":"passed","cause":"it ended","exit_code":0,"signal":null,
                "log":null,"run_dir":"/run/r-1","started_at":null,"ended_at":null},
            "next":null});
        let mut replies = vec![unknown.clone(); 5];
        replies.extend([finished, unknown]);
        let daemon = Daemon::new(hello(), replies);
        let handle = "mcp-00000000-0000-4000-8000-000000000001";
        // Stands for the client, and ends when its stdin closes.
        let mut client = Command::new("/bin/sh")
            .args(["-c", "read line", "aspc", "--submission-token", handle])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();

        let pending = "this submission is still pending: airspace has not accepted it yet";
        let result = daemon.call("result", json!({"id":handle})).unwrap();
        assert_eq!(
            (&result["handle"], &result["state"]),
            (&json!(handle), &json!("unknown"))
        );
        assert!(result["message"].as_str().unwrap().starts_with(pending));
        for tool in ["why", "log"] {
            let said = daemon.failure(tool, json!({"id":handle}));
            assert!(said.starts_with(pending), "{tool}: {said}");
        }
        assert_eq!(
            daemon.failure("cancel", json!({"handle":handle})),
            format!(
                "{pending}, so it was not cancelled and can still run; \
                 call cancel with this handle again later"
            )
        );
        // The first look finds it pending, and the wait goes on until the daemon has it.
        let result = daemon
            .call("result", json!({"id":handle,"wait_seconds":30}))
            .unwrap();
        assert_eq!(
            (&result["id"], &result["state"]),
            (&json!("r-1"), &json!("finished"))
        );

        drop(client.stdin.take());
        client.wait().unwrap();
        assert_eq!(
            daemon.failure("cancel", json!({"handle":handle})),
            format!("airspace has no request {handle}; results are kept for 24 hours")
        );
    }

    #[test]
    fn cancel_takes_no_handle_that_is_longer_than_an_id_can_be() {
        let unknown = json!({"type":"error","code":"unknown_id","message":"unknown request"});
        let daemon = Daemon::new(hello(), vec![unknown]);
        let longest = format!("mcp-{}", "x".repeat(1020));
        assert!(matches!(
            daemon.call("cancel", json!({"handle":format!("{longest}x")})),
            Err(ToolFailure::BadRequest(message))
                if message == "only a handle that run or gate returned can be cancelled"
        ));
        let said = daemon.failure("cancel", json!({"handle":longest}));
        assert!(said.starts_with("airspace has no request mcp-x"), "{said}");
    }

    #[test]
    fn a_daemon_that_does_not_fit_gives_advice_to_restart_or_upgrade() {
        let page = json!({"type":"why_page","id":"r-1","waits":[],"finish":null,"next":null});
        let mut newer = hello();
        (newer["proto"], newer["min_proto"]) = (json!(2), json!(2));
        let mut tokenless = hello();
        tokenless["submission_tokens"] = json!(false);
        let skew = "The running airspace does not work with this version of aspc. \
                    Restart or upgrade airspace.";
        let misfit =
            "airspace gave an answer that this server does not know. Restart or upgrade airspace.";
        for (hello, expected) in [(newer, skew), (tokenless, skew), (hello(), misfit)] {
            let daemon = Daemon::new(hello, vec![page.clone(); 2]);
            for tool in ["status", "queue"] {
                assert_eq!(daemon.failure(tool, json!({})), expected, "{tool}");
            }
        }
    }
}
