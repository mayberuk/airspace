use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("machine.toml"),
            "[enforcement]\nconflicts = []\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("airspace.toml"),
            "version = 1\n[steps.unit]\nrun = \"true\"\n[gates]\ndefault = [\"unit\"]\n",
        )
        .unwrap();
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    /// Runs `aspc` with a stdout whose reader has already gone, so that the first write fails.
    fn closed(&self, args: &[&str]) -> Output {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        Command::new(env!("CARGO_BIN_EXE_aspc"))
            .args(args)
            .current_dir(self.0.path())
            .env("AIRSPACE_CONFIG", self.path("machine.toml"))
            .env("AIRSPACE_STATE_DIR", self.path("state"))
            .env("AIRSPACE_SOCKET", self.path("aspc.sock"))
            .env_remove("AIRSPACE_JOB_ID")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(writer)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
            .wait_with_output()
            .unwrap()
    }

    /// Answers one connection and returns what the client sent after its request.
    fn daemon(&self, request: &'static str, replies: Vec<Value>) -> JoinHandle<String> {
        let listener = UnixListener::bind(self.path("aspc.sock")).unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let hello = json!({"type":"hello","proto":1,"min_proto":1,"submission_tokens":true,
                "submission_fingerprints":true,"server_version":env!("CARGO_PKG_VERSION"),"pid":1});
            writeln!(stream, "{hello}").unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap();
            let sent: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(sent["type"], request);
            for reply in replies {
                writeln!(stream, "{reply}").unwrap();
            }
            std::io::read_to_string(reader).unwrap()
        })
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_printed_document_with_no_reader_exits_cleanly() {
    for args in [
        &["report"][..],
        &["report", "--json"],
        &["status"],
        &["status", "--json"],
        &["queue"],
        &["queue", "--json"],
        &["doctor"],
        &["doctor", "--json"],
        &["check"],
        &["check", "--json"],
        &["version"],
        &["version", "--json"],
    ] {
        let fixture = Fixture::new();
        let output = fixture.closed(args);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(
            !stderr(&output).contains("panic"),
            "{args:?}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn a_daemons_reply_with_no_reader_exits_cleanly() {
    let why = json!({"type":"why","id":"r-1","waits":[]});
    let applied = json!({"type":"applied","op":"cancel","detail":"request cancelled"});
    for (args, request, reply) in [
        (&["why", "r-1"][..], "why", &why),
        (&["why", "r-1", "--json"], "why", &why),
        (&["cancel", "r-1"], "cancel", &applied),
        (&["cancel", "r-1", "--json"], "cancel", &applied),
    ] {
        let fixture = Fixture::new();
        let daemon = fixture.daemon(request, vec![reply.clone()]);
        let output = fixture.closed(args);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(
            !stderr(&output).contains("panic"),
            "{args:?}: {}",
            stderr(&output)
        );
        daemon.join().unwrap();
    }
}

#[test]
fn a_followed_job_with_no_reader_is_not_cancelled_and_keeps_its_exit_code() {
    let ran = |outcome: &str, code: i32| {
        json!({"type":"run_finished","id":"r-1","outcome":outcome,"exit_code":code,
            "waited_ms":0,"wall_ms":1,"peak_bytes":0})
    };
    let gated = |outcome: &str, code: i32| {
        let result = json!({"type":"gate_result","proto":1,"id":"g-1","repo":"/r","gate":"default",
            "outcome":outcome,"exit_code":code,"submitted_at":"2026-12-11T10:00:00Z",
            "finished_at":"2026-12-11T10:00:05Z","wall_ms":5000,"waited_ms":0,"steps":[],
            "serial_proposals":[],"serial_written":false,"lint":[],"resource_interruptions":[]});
        vec![
            json!({"type":"accepted","id":"g-1","state":"queued"}),
            json!({"type":"shard","id":"g-1","step":"unit","shard":1,"of":1,"state":"running",
                "units":[],"log":"/x"}),
            json!({"type":"gate_finished","id":"g-1","result":result}),
        ]
    };
    for (args, request, replies, code) in [
        (
            &["run", "--", "true"][..],
            "submit_run",
            vec![ran("queued", 75)],
            75,
        ),
        (&["--json", "gate"], "submit_gate", gated("failed", 1), 1),
        (&["gate"], "submit_gate", gated("queued", 75), 75),
    ] {
        let fixture = Fixture::new();
        let daemon = fixture.daemon(request, replies);
        let output = fixture.closed(args);
        assert_eq!(
            output.status.code(),
            Some(code),
            "{args:?}: {}",
            stderr(&output)
        );
        assert!(
            !stderr(&output).contains("panic"),
            "{args:?}: {}",
            stderr(&output)
        );
        assert_eq!(daemon.join().unwrap(), "", "{args:?}");
    }
}
