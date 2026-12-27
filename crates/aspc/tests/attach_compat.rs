//! `attach` against daemons of each age: what descriptors it sends and what it does when refused.
#![cfg(target_os = "linux")]

use std::io::{IoSliceMut, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags};
use serde_json::{Value, json};

struct Peer {
    stream: UnixStream,
}

impl Peer {
    /// One line from `aspc` and the descriptors that came with it.
    fn line(&mut self) -> (Value, Vec<OwnedFd>) {
        let mut bytes = Vec::new();
        let mut fds = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(3))];
            let mut control = RecvAncillaryBuffer::new(&mut space);
            let received = rustix::net::recvmsg(
                &self.stream,
                &mut [IoSliceMut::new(&mut byte)],
                &mut control,
                RecvFlags::empty(),
            )
            .unwrap();
            for message in control.drain() {
                if let RecvAncillaryMessage::ScmRights(rights) = message {
                    fds.extend(rights);
                }
            }
            assert_eq!(received.bytes, 1, "aspc closed mid-line");
            if byte[0] == b'\n' {
                return (serde_json::from_slice(&bytes).unwrap(), fds);
            }
            bytes.push(byte[0]);
        }
    }

    fn send(&mut self, value: &Value) {
        let mut line = serde_json::to_vec(value).unwrap();
        line.push(b'\n');
        self.stream.write_all(&line).unwrap();
    }

    /// Asserts the next request and how many descriptors it carried.
    fn expect(&mut self, request: &Value, descriptors: usize) {
        let (received, fds) = self.line();
        assert_eq!(&received, request);
        assert_eq!(fds.len(), descriptors, "{received}");
    }
}

#[derive(Clone, Copy)]
enum Age {
    /// Refuses an attach to a gate that carries descriptors, and cannot be followed.
    BeforeCustomIds,
    BeforeFollow,
    Current,
}

fn accept(listener: &UnixListener, age: Age) -> Peer {
    let limit = Timespec {
        tv_sec: 5,
        tv_nsec: 0,
    };
    assert_eq!(
        poll(&mut [PollFd::new(listener, PollFlags::IN)], Some(&limit)).unwrap(),
        1,
        "aspc did not connect"
    );
    let (stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut peer = Peer { stream };
    assert_eq!(peer.line().0["type"], "hello");
    let mut hello = json!({"type": "hello", "proto": 1, "min_proto": 1,
        "submission_tokens": true, "submission_fingerprints": true,
        "server_version": env!("CARGO_PKG_VERSION"), "pid": 1});
    if matches!(age, Age::Current) {
        hello["server"] = json!({"options": ["follow", "rejoin_ms"]});
    }
    peer.send(&hello);
    peer
}

/// Runs `aspc ARGS` against `daemon`, which must use up every connection `aspc` opens.
fn scripted(args: &[&str], daemon: impl FnOnce(&UnixListener) + Send) -> Output {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("machine.toml"),
        "[enforcement]\nconflicts = []\n",
    )
    .unwrap();
    let listener = UnixListener::bind(dir.path().join("sock")).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_aspc"));
    command
        .args(args)
        .current_dir(dir.path())
        .env("AIRSPACE_SOCKET", dir.path().join("sock"))
        .env("AIRSPACE_STATE_DIR", dir.path().join("state"))
        .env("AIRSPACE_CONFIG", dir.path().join("machine.toml"))
        .env("NO_COLOR", "1")
        .env_remove("AIRSPACE_JOB_ID")
        .stdin(Stdio::null());
    std::thread::scope(|scope| {
        let listener = &listener;
        let daemon = scope.spawn(move || daemon(listener));
        let output = command.output().unwrap();
        daemon.join().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().map(|_| ()).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "aspc opened a connection the script did not expect"
        );
        output
    })
}

/// After a gate's result, an attach asks on its own connection which proposals are pending.
fn answer_detail(listener: &UnixListener, age: Age, id: &str) {
    let mut peer = accept(listener, age);
    peer.expect(&json!({"type": "gate_detail", "id": id}), 0);
    peer.send(&refusal("unknown_id", "scripted"));
}

fn attach(id: &str) -> Value {
    json!({"type": "attach", "id": id})
}

fn refusal(code: &str, message: &str) -> Value {
    json!({"type": "error", "code": code, "message": message})
}

fn old_refusal() -> Value {
    refusal("bad_request", "gate attach takes no stdio")
}

fn accepted(id: &str, run: bool) -> Value {
    json!({"type": "accepted", "id": id, "state": "running", "run": run})
}

fn gate_finished(id: &str, outcome: &str, exit_code: i32) -> Value {
    json!({"type": "gate_finished", "id": id, "result":
        {"type": "gate_result", "proto": 1, "id": id, "repo": "/placeholder", "gate": "default",
        "outcome": outcome, "exit_code": exit_code, "submitted_at": "2026-12-11T10:00:00Z",
        "finished_at": "2026-12-11T10:00:05Z", "wall_ms": 5000, "waited_ms": 0,
        "steps": [], "serial_proposals": [], "serial_written": false, "lint": [],
        "resource_interruptions": []}})
}

fn run_finished(id: &str, exit_code: i32) -> Value {
    json!({"type": "run_finished", "id": id, "outcome": "failed", "exit_code": exit_code,
        "waited_ms": 0, "wall_ms": 0, "peak_bytes": 0})
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn an_old_daemon_that_refuses_descriptors_for_a_gate_is_asked_again_without_them() {
    // A gate, a prove and a repro id.
    for (id, outcome, exit) in [
        ("g-1", "failed", 1),
        ("p-1", "passed", 0),
        ("x-1", "failed", 1),
    ] {
        let output = scripted(&["attach", id], |listener| {
            let mut first = accept(listener, Age::BeforeCustomIds);
            first.expect(&attach(id), 3);
            first.send(&old_refusal());
            let mut second = accept(listener, Age::BeforeCustomIds);
            second.expect(&attach(id), 0);
            second.send(&accepted(id, false));
            second.send(&gate_finished(id, outcome, exit));
            answer_detail(listener, Age::BeforeCustomIds, id);
        });
        assert_eq!(
            output.status.code(),
            Some(exit),
            "{id}: {}",
            stderr(&output)
        );
        assert!(
            !stderr(&output).contains("takes no stdio") && !stderr(&output).contains("lost"),
            "{id}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn a_current_daemon_gets_one_attach_that_follows_and_carries_no_descriptors() {
    let output = scripted(&["attach", "g-1"], |listener| {
        let mut peer = accept(listener, Age::Current);
        peer.expect(
            &json!({"type": "with_options", "options": {"follow": true}, "request": attach("g-1")}),
            0,
        );
        peer.send(&accepted("g-1", false));
        peer.send(&gate_finished("g-1", "passed", 0));
        answer_detail(listener, Age::Current, "g-1");
    });
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

#[test]
fn a_run_with_a_custom_id_keeps_its_descriptors_on_a_daemon_that_cannot_be_followed() {
    let output = scripted(&["attach", "nightly"], |listener| {
        let mut peer = accept(listener, Age::BeforeFollow);
        peer.expect(&attach("nightly"), 3);
        peer.send(&accepted("nightly", true));
        peer.send(&run_finished("nightly", 7));
    });
    assert_eq!(output.status.code(), Some(7), "{}", stderr(&output));
}

#[test]
fn any_other_answer_is_reported_and_not_tried_again() {
    for (reply, exit, code) in [
        // The text with another code.
        (
            refusal("unknown_id", "gate attach takes no stdio"),
            64,
            "unknown_id",
        ),
        // The code with another text.
        (refusal("bad_request", "gate attach takes no"), 64, "usage"),
    ] {
        let output = scripted(&["attach", "g-1"], |listener| {
            let mut peer = accept(listener, Age::BeforeCustomIds);
            peer.expect(&attach("g-1"), 3);
            peer.send(&reply);
        });
        assert_eq!(output.status.code(), Some(exit), "{}", stderr(&output));
        assert!(
            stderr(&output).ends_with(&format!(
                "ERROR_CODE={code}\naspc: g-1 exited {exit} ({code})\n"
            )),
            "{}",
            stderr(&output)
        );
    }
}

#[test]
fn the_refusal_after_acceptance_is_reported_and_not_tried_again() {
    let output = scripted(&["attach", "g-1"], |listener| {
        let mut peer = accept(listener, Age::BeforeCustomIds);
        peer.expect(&attach("g-1"), 3);
        peer.send(&accepted("g-1", false));
        peer.send(&old_refusal());
    });
    assert_eq!(output.status.code(), Some(64), "{}", stderr(&output));
}

#[test]
fn a_second_refusal_is_reported_and_ends_the_attach() {
    let output = scripted(&["attach", "g-1"], |listener| {
        for descriptors in [3, 0] {
            let mut peer = accept(listener, Age::BeforeCustomIds);
            peer.expect(&attach("g-1"), descriptors);
            peer.send(&old_refusal());
        }
    });
    assert_eq!(output.status.code(), Some(64), "{}", stderr(&output));
    assert!(
        stderr(&output).ends_with(
            "gate attach takes no stdio\nERROR_CODE=usage\naspc: g-1 exited 64 (usage)\n"
        )
    );
}

#[test]
fn a_daemon_gone_between_the_two_tries_leaves_the_outcome_unknown() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("machine.toml"),
        "[enforcement]\nconflicts = []\n",
    )
    .unwrap();
    let socket = dir.path().join("sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_aspc"))
        .args(["attach", "g-1"])
        .current_dir(dir.path())
        .env("AIRSPACE_SOCKET", &socket)
        .env("AIRSPACE_STATE_DIR", dir.path().join("state"))
        .env("AIRSPACE_CONFIG", dir.path().join("machine.toml"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut peer = accept(&listener, Age::BeforeCustomIds);
    peer.expect(&attach("g-1"), 3);
    drop(listener);
    peer.send(&old_refusal());
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(72), "{}", stderr(&output));
    assert!(
        stderr(&output)
            .ends_with("ERROR_CODE=outcome_unknown\naspc: g-1 exited 72 (outcome_unknown)\n")
    );
}

#[test]
fn an_automatic_rejoin_that_meets_the_refusal_attaches_again_without_descriptors() {
    let output = scripted(&["attach", "nightly"], |listener| {
        let mut first = accept(listener, Age::BeforeFollow);
        first.expect(&attach("nightly"), 3);
        first.send(&accepted("nightly", true));
        drop(first);
        // Rolled back to an older daemon.
        let mut second = accept(listener, Age::BeforeCustomIds);
        second.expect(&attach("nightly"), 3);
        second.send(&old_refusal());
        let mut third = accept(listener, Age::BeforeCustomIds);
        third.expect(&attach("nightly"), 0);
        third.send(&accepted("nightly", false));
        third.send(&gate_finished("nightly", "passed", 0));
        answer_detail(listener, Age::BeforeCustomIds, "nightly");
    });
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(!stderr(&output).contains("takes no stdio"));
}

#[test]
fn a_gate_being_followed_is_rejoined_on_a_daemon_that_cannot_follow() {
    let output = scripted(&["attach", "g-1"], |listener| {
        let mut first = accept(listener, Age::Current);
        first.expect(
            &json!({"type": "with_options", "options": {"follow": true}, "request": attach("g-1")}),
            0,
        );
        first.send(&accepted("g-1", false));
        drop(first);
        let mut second = accept(listener, Age::BeforeCustomIds);
        second.expect(&attach("g-1"), 0);
        second.send(&accepted("g-1", false));
        second.send(&gate_finished("g-1", "passed", 0));
        answer_detail(listener, Age::BeforeCustomIds, "g-1");
    });
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

#[test]
fn a_daemon_that_does_not_list_the_rejoin_time_is_not_sent_it() {
    let output = scripted(&["run", "--rejoin-for", "1m", "--", "true"], |listener| {
        let mut peer = accept(listener, Age::BeforeFollow);
        let (request, fds) = peer.line();
        assert_eq!(request["type"], "submit_run", "{request}");
        assert_eq!(fds.len(), 3);
        peer.send(&run_finished("r-1", 7));
    });
    assert_eq!(output.status.code(), Some(7), "{}", stderr(&output));
    // A request without descriptors is where an unlisted option would be refused.
    let args = ["repro", "g-1", "--shard", "1", "--rejoin-for", "1m"];
    let output = scripted(&args, |listener| {
        let mut peer = accept(listener, Age::BeforeFollow);
        let (request, fds) = peer.line();
        assert_eq!(request["type"], "submit_repro", "{request}");
        assert!(fds.is_empty());
        peer.send(&accepted("x-1", false));
        peer.send(&gate_finished("x-1", "passed", 0));
    });
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}
