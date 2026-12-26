use std::fs;
use std::io::BufReader;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use airspace_proto::{AcceptedState, Message, Request, Response, read_line, write_line};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, Signal, kill_process};

fn launch(dir: &Path, args: &[&str]) -> Child {
    if !dir.join("machine.toml").exists() {
        fs::write(
            dir.join("machine.toml"),
            "[enforcement]\nconflicts = []\n[stop]\ngrace = '100ms'\n",
        )
        .unwrap();
    }
    Command::new(env!("CARGO_BIN_EXE_aspc"))
        .args(args)
        .current_dir(dir)
        .env("AIRSPACE_SOCKET", dir.join("sock"))
        .env("AIRSPACE_STATE_DIR", dir.join("state"))
        .env("AIRSPACE_CONFIG", dir.join("machine.toml"))
        .env_remove("AIRSPACE_JOB_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn accept(listener: &UnixListener) -> (UnixStream, Request) {
    let limit = Timespec {
        tv_sec: 2,
        tv_nsec: 0,
    };
    assert_eq!(
        poll(&mut [PollFd::new(listener, PollFlags::IN)], Some(&limit)).unwrap(),
        1,
        "expected connection"
    );
    let (mut stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    assert!(matches!(
        read_line(&mut reader).unwrap(),
        Some(Message::Request(Request::Hello { .. }))
    ));
    write_line(
        &mut stream,
        &airspace_proto::server_hello(1, env!("CARGO_PKG_VERSION"), 1),
    )
    .unwrap();
    let Some(Message::Request(request)) = read_line(&mut reader).unwrap() else {
        panic!("missing request")
    };
    (stream, request)
}

fn wait(child: &mut Child, signal: Signal) {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert_eq!(status.code(), Some(128 + signal.as_raw()));
            return;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("aspc did not exit");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn interrupt_stream(verb: &str, state: AcceptedState, signal: Signal, before_accept: bool) {
    let dir = tempfile::tempdir().unwrap();
    let socket = UnixListener::bind(dir.path().join("sock")).unwrap();
    let args = if verb == "attach" {
        vec![verb, "r-owner"]
    } else {
        vec![verb, "--", "true"]
    };
    let mut child = launch(dir.path(), &args);
    let (mut stream, request) = accept(&socket);
    assert!(matches!(
        (verb, &request),
        ("run", Request::SubmitRun { .. })
            | ("gate", Request::SubmitGate { .. })
            | ("attach", Request::Attach { .. })
    ));
    let id = if verb == "gate" { "g-owner" } else { "r-owner" };
    let accepted = Message::Response(Response::Accepted {
        run: verb != "gate",
        id: id.into(),
        state,
    });
    if !before_accept {
        write_line(&mut stream, &accepted).unwrap();
        std::thread::sleep(Duration::from_millis(40));
    }
    kill_process(Pid::from_child(&child), signal).unwrap();
    if before_accept {
        std::thread::sleep(Duration::from_millis(40));
        write_line(&mut stream, &accepted).unwrap();
    }
    if verb != "attach" {
        cancellation(&socket, &request, id);
    }
    wait(&mut child, signal);
    socket.set_nonblocking(true).unwrap();
    assert_eq!(
        socket.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn both_signals_cancel_queued_and_running_submissions() {
    for signal in [Signal::INT, Signal::TERM] {
        for verb in ["run", "gate"] {
            for state in [AcceptedState::Queued, AcceptedState::Running] {
                interrupt_stream(verb, state, signal, false);
            }
        }
    }
}

#[test]
fn interruption_before_acceptance_uses_the_submission_token() {
    for verb in ["run", "gate"] {
        interrupt_stream(verb, AcceptedState::Queued, Signal::TERM, true);
    }
}

#[test]
fn interruption_only_detaches_an_observer() {
    for signal in [Signal::INT, Signal::TERM] {
        interrupt_stream("attach", AcceptedState::Running, signal, false);
    }
}

fn interrupt_local(args: &[&str], decl: &str, signal: Signal) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    fs::write(path.join("airspace.toml"), decl).unwrap();
    fs::write(
        path.join("work"),
        "trap '' TERM INT; echo $$ > started; exec sleep 4",
    )
    .unwrap();
    let mut child = launch(path, args);
    let deadline = Instant::now() + Duration::from_secs(5);
    let pid = loop {
        if let Some(pid) = fs::read_to_string(path.join("started"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
        {
            break pid;
        }
        assert!(child.try_wait().unwrap().is_none() && Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    };
    kill_process(Pid::from_child(&child), signal).unwrap();
    wait(&mut child, signal);
    if let Ok(status) = fs::read_to_string(format!("/proc/{pid}/stat")) {
        assert!(status.contains(") Z "), "{status}");
    }
    if args[0] == "gate" {
        let ledger = fs::read_to_string(path.join("state/ledger.jsonl")).unwrap();
        assert!(ledger.contains("\"outcome\":\"cancelled\""));
        assert!(!path.join("unwanted").exists());
    }
}

#[test]
fn a_direct_child_gets_the_stop_grace_to_clean_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    fs::write(
        path.join("work"),
        "trap 'sleep 1; : > cleaned; exit 0' TERM; : > started; sleep 30 & wait",
    )
    .unwrap();
    fs::write(
        path.join("machine.toml"),
        "[enforcement]\nconflicts = []\n[stop]\ngrace = '5s'\n",
    )
    .unwrap();
    let mut child = launch(path, &["run", "--", "sh", "work"]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.join("started").exists() {
        assert!(child.try_wait().unwrap().is_none() && Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
    wait(&mut child, Signal::TERM);
    assert!(path.join("cleaned").exists());
}

#[test]
fn direct_children_stop_with_and_without_a_report() {
    interrupt_local(&["run", "--", "sh", "work"], "", Signal::INT);
    interrupt_local(
        &["run", "--report", "report", "--", "sh", "work"],
        "",
        Signal::TERM,
    );
}

#[test]
fn interrupted_gate_stops_the_shard() {
    interrupt_local(
        &["gate"],
        "version = 1\n[steps.unit]\nrun = 'exec sh work'\n[gates]\ndefault = ['unit']\n",
        Signal::INT,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn local_gate_returns_recorded_success_after_sigterm() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let mut child = launch(
        path,
        &[
            "gate",
            "--json",
            "--",
            "sh",
            "-c",
            "touch started; while [ ! -e release ]; do sleep 0.01; done",
        ],
    );
    let pid = Pid::from_child(&child);
    wait_for_file(&mut child, &path.join("started"));
    kill_process(pid, Signal::STOP).unwrap();
    let stopped_by = Instant::now() + Duration::from_secs(4);
    while !fs::read_to_string(format!("/proc/{}/stat", child.id()))
        .unwrap()
        .contains(") T ")
    {
        assert!(Instant::now() < stopped_by);
        std::thread::sleep(Duration::from_millis(5));
    }
    fs::write(path.join("release"), "").unwrap();
    let run = fs::read_dir(path.join("state/runs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        if let Some(exit) = fs::read_dir(&run).unwrap().find_map(|entry| {
            let file = entry.unwrap().path();
            file.extension()
                .is_some_and(|extension| extension == "exit")
                .then_some(file)
        }) {
            let exit: serde_json::Value = serde_json::from_slice(&fs::read(exit).unwrap()).unwrap();
            assert_eq!(exit["exit_code"], 0);
            break;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("shim did not record an exit");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    kill_process(pid, Signal::TERM).unwrap();
    kill_process(pid, Signal::CONT).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let result: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(result["outcome"], "passed");
    assert!(!run.join("cancel.json").exists());
}

#[test]
fn interrupted_gate_stops_setup_before_the_shard() {
    interrupt_local(
        &["gate"],
        "version = 1\n[resources.db]\nsetup = 'sh work; true'\n[steps.unit]\nuses = ['db']\nrun = 'touch unwanted'\n[gates]\ndefault = ['unit']\n",
        Signal::TERM,
    );
}

#[test]
fn a_held_local_gate_records_cancellation_before_exit() {
    for signal in [Signal::INT, Signal::TERM] {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let (mut ledger, _) = airspace_store::Ledger::open(&state).unwrap();
        ledger
            .append(airspace_store::LedgerRecord::HoldSet {
                ts: jiff::Timestamp::now(),
                purpose: String::new(),
                threads: 0,
                until: None,
            })
            .unwrap();
        drop(ledger);
        let mut child = launch(dir.path(), &["gate", "--", "true"]);
        let deadline = Instant::now() + Duration::from_secs(5);
        let records = || fs::read_to_string(state.join("ledger.jsonl")).unwrap();
        while !records().contains("job_queued") {
            assert!(child.try_wait().unwrap().is_none() && Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        kill_process(Pid::from_child(&child), signal).unwrap();
        wait(&mut child, signal);
        let history = records();
        assert!(!history.contains("job_started"));
        assert!(
            history.contains("request_finished") && history.contains("\"outcome\":\"cancelled\"")
        );
    }
}

#[test]
fn setup_that_traps_term_cannot_leave_a_child_running() {
    interrupt_local(
        &["gate"],
        "version = 1\n[resources.db]\nsetup = \"trap 'exit 0' TERM; sh work & wait\"\n[steps.unit]\nuses = ['db']\nrun = 'touch unwanted'\n[gates]\ndefault = ['unit']\n",
        Signal::TERM,
    );
}

fn wait_for_file(child: &mut Child, path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while !path.exists() {
        assert!(child.try_wait().unwrap().is_none() && Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn terminal_interrupt(handler: &str) {
    use std::io::Write as _;
    use std::os::fd::FromRawFd as _;
    use std::os::unix::process::CommandExt as _;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    fs::write(path.join("machine.toml"), "[stop]\ngrace = '200ms'\n").unwrap();
    fs::write(path.join("work"), format!("trap '{handler}' INT; read -r line; test \"$line\" = input || exit 1; : > ready; sleep 3 & wait; exit 0")).unwrap();
    let (mut master, mut slave) = (-1, -1);
    // openpty returns two independently owned descriptors on success.
    let (mut master, slave) = unsafe {
        assert_eq!(
            libc::openpty(
                &raw mut master,
                &raw mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null()
            ),
            0
        );
        (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave))
    };
    let mut command = Command::new(env!("CARGO_BIN_EXE_aspc"));
    command
        .args(["run", "--report", "result", "--", "sh", "work"])
        .current_dir(path)
        .env("AIRSPACE_SOCKET", path.join("sock"))
        .env("AIRSPACE_STATE_DIR", path.join("state"))
        .env("AIRSPACE_CONFIG", path.join("machine.toml"))
        .env_remove("AIRSPACE_JOB_ID")
        .stdin(slave);
    // Only the new session can acquire this PTY as its controlling terminal.
    unsafe {
        command.pre_exec(|| {
            rustix::process::setsid()?;
            if libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    master.write_all(b"input\n").unwrap();
    wait_for_file(&mut child, &path.join("ready"));
    let start = Instant::now();
    master.write_all(b"\x03").unwrap();
    wait(&mut child, Signal::INT);
    assert!(start.elapsed() < Duration::from_secs(2));
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(path.join("result")).unwrap()).unwrap();
    assert_eq!(report["outcome"], "cancelled");
    assert_eq!(report["exit_code"], 130);
}

#[test]
fn ctrl_c_cancels_a_direct_command_that_traps_int() {
    terminal_interrupt("exit 0");
}

#[test]
fn ctrl_c_cancels_a_direct_command_that_ignores_int() {
    terminal_interrupt("");
}

#[test]
fn direct_grace_outlives_the_group_leader() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    fs::write(path.join("machine.toml"), "[stop]\ngrace = '2s'\n").unwrap();
    fs::write(
        path.join("work"),
        "trap 'exit 0' TERM; sh descendant & wait",
    )
    .unwrap();
    fs::write(
        path.join("descendant"),
        "trap 'sleep 0.3; : > cleaned; exit 0' TERM; : > ready; sleep 3 & wait",
    )
    .unwrap();
    let mut child = launch(path, &["run", "--", "sh", "work"]);
    wait_for_file(&mut child, &path.join("ready"));
    kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
    wait(&mut child, Signal::TERM);
    assert!(path.join("cleaned").exists());
}

#[test]
fn signal_during_hello_never_submits_or_falls_back() {
    for verb in ["run", "gate"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let socket = UnixListener::bind(path.join("sock")).unwrap();
        let mut child = launch(path, &[verb, "--", "touch", "unwanted"]);
        let (stream, _) = socket.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(800)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        assert!(matches!(
            read_line(&mut reader),
            Ok(Some(Message::Request(Request::Hello { .. })))
        ));
        kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
        assert!(matches!(read_line(&mut reader), Ok(None)));
        wait(&mut child, Signal::TERM);
        assert!(!path.join("unwanted").exists() && !path.join("state").exists());
        let output = child.wait_with_output().unwrap();
        assert!(String::from_utf8_lossy(&output.stderr).contains("ERROR_CODE=not_submitted"));
    }
}

fn cancellation(listener: &UnixListener, submitted: &Request, id: &str) {
    let (mut stream, request) = accept(listener);
    assert_eq!(
        request,
        Request::CancelSubmission {
            submission_token: submitted.submission_token().unwrap().to_owned(),
            fingerprint: submitted.submission_fingerprint().unwrap(),
        }
    );
    let response = if id.starts_with("g-") {
        Response::GateFinished {
            id: id.into(),
            result: serde_json::from_value(serde_json::json!({
                "type":"gate_result", "id":id, "repo":"/repo", "gate":"default", "proto":1,
                "outcome":"cancelled","exit_code":130,"submitted_at":"2026-01-01T00:00:00Z","finished_at":"2026-01-01T00:00:01Z",
                "wall_ms":1000,"waited_ms":0,"steps":[],"lint":[],"serial_proposals":[],"serial_written":false,"resource_interruptions":[]
            })).unwrap(),
        }
    } else {
        Response::RunFinished {
            id: id.into(),
            reason: None,
            outcome: airspace_proto::Outcome::Cancelled,
            exit_code: 130,
            waited_ms: 0,
            wall_ms: 1,
            peak_bytes: 0,
        }
    };
    write_line(&mut stream, &Message::Response(response)).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn a_signal_while_following_cancels_once_and_prints_the_whole_log() {
    use std::io::{BufRead as _, IoSlice, Read as _, Write as _};
    use std::mem::MaybeUninit;
    use std::os::fd::AsFd as _;

    use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    // Several pipes' worth, so most of it can only be printed after the signal.
    let printed = (0..20_000)
        .map(|line| format!("line {line}\n"))
        .collect::<Vec<_>>()
        .concat();
    fs::write(path.join("log"), &printed).unwrap();
    let mut record = [0; 16];
    record[..4].copy_from_slice(&1_u32.to_le_bytes());
    record[8..].copy_from_slice(&(printed.len() as u64).to_le_bytes());
    fs::write(path.join("index"), record).unwrap();
    let log = fs::File::open(path.join("log")).unwrap();
    let index = fs::File::open(path.join("index")).unwrap();

    let socket = UnixListener::bind(path.join("sock")).unwrap();
    let mut child = launch(path, &["run", "--", "true"]);
    let (mut stream, _) = socket.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let mut hello = serde_json::to_value(airspace_proto::server_hello(
        1,
        env!("CARGO_PKG_VERSION"),
        1,
    ))
    .unwrap();
    hello["server"] = serde_json::json!({"options": ["follow"]});
    writeln!(stream, "{hello}").unwrap();
    line.clear();
    reader.read_line(&mut line).unwrap();
    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(request["options"]["follow"], true);
    let submitted: Request = serde_json::from_value(request["request"].clone()).unwrap();
    writeln!(
        stream,
        r#"{{"type":"accepted","id":"r-owner","state":"running","run":true}}"#
    )
    .unwrap();
    let output = b"{\"type\":\"output\",\"id\":\"r-owner\",\"job\":\"j-1\",\"input\":false}\n";
    let fds = [log.as_fd(), index.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    assert!(control.push(SendAncillaryMessage::ScmRights(&fds)));
    rustix::net::sendmsg(
        &stream,
        &[IoSlice::new(output)],
        &mut control,
        SendFlags::empty(),
    )
    .unwrap();

    let mut stdout = child.stdout.take().unwrap();
    let mut first = [0; 1];
    stdout.read_exact(&mut first).unwrap();
    kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
    cancellation(&socket, &submitted, "r-owner");
    let mut rest = Vec::new();
    stdout.read_to_end(&mut rest).unwrap();
    wait(&mut child, Signal::TERM);
    assert_eq!([first.to_vec(), rest].concat(), printed.as_bytes());
    socket.set_nonblocking(true).unwrap();
    assert_eq!(
        socket.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn lost_acceptance_still_cancels_the_submission_token() {
    for (verb, id) in [("run", "r-owner"), ("gate", "g-owner")] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let socket = UnixListener::bind(path.join("sock")).unwrap();
        let mut child = launch(path, &[verb, "--", "true"]);
        let (stream, request) = accept(&socket);
        kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
        std::thread::sleep(Duration::from_millis(40));
        drop(stream);
        cancellation(&socket, &request, id);
        wait(&mut child, Signal::TERM);
    }
}

fn interrupted_restart(recover: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let grace = if recover { "2s" } else { "400ms" };
    fs::write(
        path.join("machine.toml"),
        format!("[queue]\nclient_grace = '{grace}'\n"),
    )
    .unwrap();
    let socket = UnixListener::bind(path.join("sock")).unwrap();
    fs::write(path.join("report"), "{}").unwrap();
    let mut child = launch(path, &["run", "--report", "report", "--", "true"]);
    let (mut stream, request) = accept(&socket);
    write_line(
        &mut stream,
        &Message::Response(Response::Accepted {
            run: true,
            id: "r-adopted".into(),
            state: AcceptedState::Running,
        }),
    )
    .unwrap();
    drop(socket);
    fs::remove_file(path.join("sock")).unwrap();
    drop(stream);
    std::thread::sleep(Duration::from_millis(80));
    kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
    if recover {
        std::thread::sleep(Duration::from_millis(480));
        let socket = UnixListener::bind(path.join("sock")).unwrap();
        cancellation(&socket, &request, "r-adopted");
        wait(&mut child, Signal::TERM);
        let output = child.wait_with_output().unwrap();
        assert!(String::from_utf8_lossy(&output.stderr).contains("ERROR_CODE=cancelled"));
        let report: serde_json::Value =
            serde_json::from_slice(&fs::read(path.join("report")).unwrap()).unwrap();
        assert_eq!(report["outcome"], "cancelled");
        assert_eq!(report["exit_code"], 130);
    } else {
        let output = child.wait_with_output().unwrap();
        let report: serde_json::Value =
            serde_json::from_slice(&fs::read(path.join("report")).unwrap()).unwrap();
        assert_eq!(
            report,
            serde_json::json!({
                "type":"outcome_unknown","proto":1,"exit_code":72,"submission_token":request.submission_token().unwrap()
            })
        );
        assert_eq!(output.stdout, b"");
        let text = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(72), "{text}");
        assert!(text.contains("ERROR_CODE=outcome_unknown"));
        assert!(text.contains(&format!(
            "SUBMISSION_TOKEN={}",
            request.submission_token().unwrap()
        )));
    }
}

#[test]
fn cancel_reconnects_during_restart() {
    interrupted_restart(true);
}

#[test]
fn undelivered_cancel_returns_unknown_with_the_token() {
    interrupted_restart(false);
}

fn assert_cancelled_report(dir: &Path, child: Child) {
    let output = child.wait_with_output().unwrap();
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("report")).unwrap()).unwrap();
    let last: serde_json::Value = serde_json::from_str(
        std::str::from_utf8(&output.stdout)
            .unwrap()
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(last, report);
    assert_eq!(report["type"], "gate_result");
    assert_eq!(report["outcome"], "cancelled");
    assert!(report["id"].is_string());
}

#[test]
fn local_gate_interruption_replaces_report_and_finishes_json() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    fs::write(path.join("report"), "{}").unwrap();
    let mut child = launch(
        path,
        &[
            "gate",
            "--json",
            "--report",
            "report",
            "--",
            "sh",
            "-c",
            "touch ready; exec sleep 4",
        ],
    );
    wait_for_file(&mut child, &path.join("ready"));
    kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
    wait(&mut child, Signal::TERM);
    assert_cancelled_report(path, child);
}

#[test]
fn daemon_gate_interruption_replaces_report_and_finishes_json() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    fs::write(path.join("report"), "{}").unwrap();
    let socket = UnixListener::bind(path.join("sock")).unwrap();
    let mut child = launch(
        path,
        &["gate", "--json", "--report", "report", "--", "true"],
    );
    let (mut stream, request) = accept(&socket);
    write_line(
        &mut stream,
        &Message::Response(Response::Accepted {
            run: false,
            id: "g-running".into(),
            state: AcceptedState::Running,
        }),
    )
    .unwrap();
    kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
    cancellation(&socket, &request, "g-running");
    wait(&mut child, Signal::TERM);
    assert_cancelled_report(path, child);
}

#[test]
fn confirmed_gate_cancel_reports_even_if_the_event_stream_closes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    fs::write(path.join("report"), "{}").unwrap();
    let socket = UnixListener::bind(path.join("sock")).unwrap();
    let mut child = launch(
        path,
        &["gate", "--json", "--report", "report", "--", "true"],
    );
    let (mut stream, request) = accept(&socket);
    write_line(
        &mut stream,
        &Message::Response(Response::Accepted {
            run: false,
            id: "g-running".into(),
            state: AcceptedState::Running,
        }),
    )
    .unwrap();
    kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
    drop(stream);
    cancellation(&socket, &request, "g-running");
    wait(&mut child, Signal::TERM);
    assert_cancelled_report(path, child);
}

#[test]
fn quiet_accepted_job_can_be_cancelled_with_zero_retry_grace() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    fs::write(path.join("machine.toml"), "[queue]\nclient_grace = '0s'\n").unwrap();
    let socket = UnixListener::bind(path.join("sock")).unwrap();
    let mut child = launch(path, &["run", "--", "true"]);
    let (mut stream, request) = accept(&socket);
    write_line(
        &mut stream,
        &Message::Response(Response::Accepted {
            run: true,
            id: "r-quiet".into(),
            state: AcceptedState::Running,
        }),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    assert!(child.try_wait().unwrap().is_none());
    kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
    cancellation(&socket, &request, "r-quiet");
    wait(&mut child, Signal::TERM);
}

#[test]
fn slow_gate_acceptance_waits_for_the_result() {
    let dir = tempfile::tempdir().unwrap();
    let socket = UnixListener::bind(dir.path().join("sock")).unwrap();
    let child = launch(dir.path(), &["gate", "--json", "--", "true"]);
    let (mut stream, request) = accept(&socket);
    assert!(matches!(request, Request::SubmitGate { .. }));
    std::thread::sleep(Duration::from_millis(1250));
    let _ = write_line(
        &mut stream,
        &Message::Response(Response::Accepted {
            run: false,
            id: "g-slow".into(),
            state: AcceptedState::Queued,
        }),
    );
    let result = serde_json::json!({
        "type":"gate_result", "id":"g-slow", "repo":dir.path(), "gate":"default", "proto":1,
        "outcome":"passed","exit_code":0,"submitted_at":"2026-01-01T00:00:00Z","finished_at":"2026-01-01T00:00:02Z",
        "wall_ms":2000,"waited_ms":0,"steps":[],"lint":[],"serial_proposals":[],"serial_written":false,"resource_interruptions":[]
    });
    let _ = write_line(
        &mut stream,
        &Message::Response(Response::GateFinished {
            id: "g-slow".into(),
            result: serde_json::from_value(result).unwrap(),
        }),
    );
    drop(stream);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()["id"],
        "g-slow"
    );
}

#[test]
fn slow_cancel_waits_for_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let socket = UnixListener::bind(dir.path().join("sock")).unwrap();
    let child = launch(dir.path(), &["cancel", "r-slow"]);
    let (mut stream, request) = accept(&socket);
    assert_eq!(
        request,
        Request::Cancel {
            id: "r-slow".into()
        }
    );
    std::thread::sleep(Duration::from_millis(1250));
    let _ = write_line(
        &mut stream,
        &Message::Response(Response::Applied {
            op: "cancel".into(),
            detail: "cancelled".into(),
        }),
    );
    drop(stream);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

#[test]
fn interrupted_rejection_never_cancels_a_reused_id() {
    let dir = tempfile::tempdir().unwrap();
    let socket = UnixListener::bind(dir.path().join("sock")).unwrap();
    let mut child = launch(dir.path(), &["run", "--id", "r-reused", "--", "false"]);
    let (mut stream, request) = accept(&socket);
    let submitted = serde_json::to_value(request).unwrap();
    kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
    let (mut control, cancel) = accept(&socket);
    let _ = write_line(
        &mut stream,
        &Message::Response(Response::Error {
            code: "bad_request".into(),
            message: "request id already used".into(),
        }),
    );
    write_line(
        &mut control,
        &Message::Response(Response::Error {
            code: "unknown_id".into(),
            message: "no such submission".into(),
        }),
    )
    .unwrap();
    drop(control);
    drop(stream);
    let cancellation = serde_json::to_value(cancel).unwrap();
    assert_eq!(cancellation["type"], "cancel_submission");
    assert!(submitted["submission_token"].is_string());
    assert_eq!(
        cancellation["submission_token"],
        submitted["submission_token"]
    );
    assert!(cancellation.get("id").is_none());
    wait(&mut child, Signal::TERM);
    let output = child.wait_with_output().unwrap();
    assert!(String::from_utf8_lossy(&output.stderr).contains("ERROR_CODE=not_submitted"));
}

#[test]
fn slow_hello_never_falls_back() {
    for args in [
        vec!["run", "--", "touch", "unmanaged"],
        vec!["status"],
        vec!["gate", "--", "true"],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let socket = UnixListener::bind(dir.path().join("sock")).unwrap();
        let child = launch(dir.path(), &args);
        let (stream, _) = socket.accept().unwrap();
        let mut reader = BufReader::new(stream);
        assert!(matches!(
            read_line(&mut reader),
            Ok(Some(Message::Request(Request::Hello { .. })))
        ));
        std::thread::sleep(Duration::from_millis(1350));
        drop(reader);
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(69), "{output:?}");
        assert_eq!(output.stdout, b"");
        assert!(!dir.path().join("unmanaged").exists() && !dir.path().join("state").exists());
    }
}

#[test]
fn daemon_without_submission_tokens_requires_upgrade() {
    use std::io::Write as _;
    let dir = tempfile::tempdir().unwrap();
    let socket = UnixListener::bind(dir.path().join("sock")).unwrap();
    let child = launch(dir.path(), &["gate", "--", "true"]);
    let (stream, _) = socket.accept().unwrap();
    let mut reader = BufReader::new(stream);
    assert!(matches!(
        read_line(&mut reader),
        Ok(Some(Message::Request(Request::Hello { .. })))
    ));
    writeln!(
        reader.get_mut(),
        "{}",
        serde_json::json!({"type":"hello","proto":1,"min_proto":1,"server_version":"0.1.0","pid":1})
    )
    .unwrap();
    let submitted = read_line(&mut reader).unwrap().is_some();
    if submitted {
        write_line(
            reader.get_mut(),
            &Message::Response(Response::Error {
                code: "bad_request".into(),
                message: "data did not match any variant of untagged enum Wire".into(),
            }),
        )
        .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(78), "{output:?}");
    assert!(!submitted);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("upgrade airspace") && stderr.contains("ERROR_CODE=version_skew"));
}

#[test]
fn lost_acceptance_reattaches_by_token_without_resubmitting() {
    let dir = tempfile::tempdir().unwrap();
    let socket = UnixListener::bind(dir.path().join("sock")).unwrap();
    let child = launch(
        dir.path(),
        &[
            "run", "--id", "r-reused", "--report", "report", "--", "true",
        ],
    );
    let (stream, request) = accept(&socket);
    drop(stream);
    let (mut retry, attach) = accept(&socket);
    assert_eq!(
        attach,
        Request::AttachSubmission {
            fingerprint: request.submission_fingerprint(),
            submission_token: request.submission_token().unwrap().to_owned()
        }
    );
    write_line(
        &mut retry,
        &Message::Response(Response::Accepted {
            run: true,
            id: "r-reused".into(),
            state: AcceptedState::Finished,
        }),
    )
    .unwrap();
    write_line(
        &mut retry,
        &Message::Response(Response::RunFinished {
            id: "r-reused".into(),
            reason: None,
            outcome: airspace_proto::Outcome::Passed,
            exit_code: 0,
            wall_ms: 1,
            waited_ms: 0,
            peak_bytes: 0,
        }),
    )
    .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.path().join("report")).unwrap()).unwrap();
    assert_eq!(report["outcome"], "passed");
}

#[test]
fn unresolved_gate_acceptance_never_claims_the_gate_did_not_start() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    fs::write(path.join("machine.toml"), "[queue]\nclient_grace = '0s'\n").unwrap();
    let socket = UnixListener::bind(path.join("sock")).unwrap();
    let child = launch(
        path,
        &[
            "gate",
            "--submission-token",
            "stable",
            "--json",
            "--report",
            "result",
            "--",
            "true",
        ],
    );
    let (stream, request) = accept(&socket);
    assert_eq!(request.submission_token(), Some("stable"));
    drop(stream);
    let (mut stream, attach) = accept(&socket);
    assert_eq!(
        attach,
        Request::AttachSubmission {
            fingerprint: request.submission_fingerprint(),
            submission_token: "stable".into()
        }
    );
    write_line(
        &mut stream,
        &Message::Response(Response::Error {
            code: "unknown_id".into(),
            message: "unknown submission".into(),
        }),
    )
    .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(72));
    assert_eq!(output.stdout, b"");
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(text.contains("SUBMISSION_TOKEN=stable\n"));
    assert!(text.ends_with("ERROR_CODE=outcome_unknown\n"));
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(path.join("result")).unwrap()).unwrap();
    assert_eq!(
        report,
        serde_json::json!({"type":"outcome_unknown","proto":1,"submission_token":"stable","exit_code":72})
    );
    assert!(!path.join("state").exists());
}

#[test]
fn recovery_preserves_definitive_gate_errors() {
    for (code, exit, reaccepted) in [("lint_unknown", 70, false), ("decl_invalid", 65, true)] {
        let dir = tempfile::tempdir().unwrap();
        let socket = UnixListener::bind(dir.path().join("sock")).unwrap();
        let child = launch(
            dir.path(),
            &["gate", "--submission-token", "stable", "--", "true"],
        );
        let (mut stream, request) = accept(&socket);
        let accepted = Message::Response(Response::Accepted {
            run: false,
            id: "g-stable".into(),
            state: AcceptedState::Queued,
        });
        write_line(&mut stream, &accepted).unwrap();
        drop(stream);
        let (mut retry, attach) = accept(&socket);
        assert_eq!(
            attach,
            Request::AttachSubmission {
                fingerprint: request.submission_fingerprint(),
                submission_token: "stable".into(),
            }
        );
        if reaccepted {
            write_line(&mut retry, &accepted).unwrap();
        }
        write_line(
            &mut retry,
            &Message::Response(Response::Error {
                code: code.into(),
                message: "gate rejected".into(),
            }),
        )
        .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(exit), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.ends_with(&format!("ERROR_CODE={code}\n")));
        assert!(!stderr.contains("SUBMISSION_TOKEN="));
    }
}

#[test]
fn a_token_conflict_is_definite_during_recovery_and_interruption() {
    for interrupted in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let socket = UnixListener::bind(dir.path().join("sock")).unwrap();
        let child = launch(
            dir.path(),
            &["run", "--submission-token", "reused", "--", "false"],
        );
        let (stream, request) = accept(&socket);
        if interrupted {
            kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
        } else {
            drop(stream);
        }
        let (mut control, retry) = accept(&socket);
        let expected = request.submission_fingerprint().unwrap();
        match retry {
            Request::CancelSubmission { fingerprint, .. } if interrupted => {
                assert_eq!(fingerprint, expected);
            }
            Request::AttachSubmission { fingerprint, .. } if !interrupted => {
                assert_eq!(fingerprint, Some(expected));
            }
            _ => panic!("unexpected recovery request"),
        }
        write_line(
            &mut control,
            &Message::Response(Response::Error {
                code: "submission_conflict".into(),
                message: "token already used".into(),
            }),
        )
        .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(64));
        assert_eq!(output.stdout, b"");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.ends_with("ERROR_CODE=submission_conflict\n"));
        assert!(!stderr.contains("SUBMISSION_TOKEN="));
    }
}

fn accepted_run() -> Message {
    Message::Response(Response::Accepted {
        id: "r-recovery".into(),
        run: true,
        state: AcceptedState::Running,
    })
}

#[test]
fn cancel_reads_a_buffered_completion_after_acceptance_with_zero_grace() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    fs::write(path.join("machine.toml"), "[queue]\nclient_grace = '0s'\n").unwrap();
    let socket = UnixListener::bind(path.join("sock")).unwrap();
    let child = launch(path, &["run", "--report", "report", "--", "true"]);
    let (mut original, _) = accept(&socket);
    kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
    let (mut control, cancel) = accept(&socket);
    assert!(matches!(cancel, Request::CancelSubmission { .. }));
    write_line(&mut original, &accepted_run()).unwrap();
    write_line(
        &mut original,
        &Message::Response(Response::RunFinished {
            id: "r-recovery".into(),
            reason: None,
            outcome: airspace_proto::Outcome::Passed,
            exit_code: 0,
            waited_ms: 0,
            wall_ms: 1,
            peak_bytes: 0,
        }),
    )
    .unwrap();
    write_line(
        &mut control,
        &Message::Response(Response::Error {
            code: "unknown_id".into(),
            message: "result expired".into(),
        }),
    )
    .unwrap();

    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(path.join("report")).unwrap()).unwrap();
    assert_eq!(report["outcome"], "passed");
}

#[test]
fn cancel_waits_for_a_completion_still_in_flight() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    fs::write(path.join("machine.toml"), "[queue]\nclient_grace = '0s'\n").unwrap();
    let socket = UnixListener::bind(path.join("sock")).unwrap();
    let child = launch(path, &["run", "--report", "report", "--", "true"]);
    let (mut original, _) = accept(&socket);
    write_line(&mut original, &accepted_run()).unwrap();
    kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
    let (mut control, cancel) = accept(&socket);
    assert!(matches!(cancel, Request::CancelSubmission { .. }));
    write_line(
        &mut control,
        &Message::Response(Response::Error {
            code: "unknown_id".into(),
            message: "result expired".into(),
        }),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(20));
    write_line(
        &mut original,
        &Message::Response(Response::RunFinished {
            id: "r-recovery".into(),
            reason: None,
            outcome: airspace_proto::Outcome::Passed,
            exit_code: 0,
            waited_ms: 0,
            wall_ms: 1,
            peak_bytes: 0,
        }),
    )
    .unwrap();

    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

#[test]
fn cancel_error_after_acceptance_returns_unknown_and_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let socket = UnixListener::bind(path.join("sock")).unwrap();
    let child = launch(path, &["run", "--report", "report", "--", "true"]);
    let (mut original, request) = accept(&socket);
    write_line(&mut original, &accepted_run()).unwrap();
    kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
    let (mut control, cancel) = accept(&socket);
    assert!(matches!(cancel, Request::CancelSubmission { .. }));
    write_line(
        &mut control,
        &Message::Response(Response::Error {
            code: "internal".into(),
            message: "could not write cancel.json".into(),
        }),
    )
    .unwrap();

    let output = child.wait_with_output().unwrap();
    let token = request.submission_token().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(72), "{stderr}");
    assert!(stderr.contains(&format!("SUBMISSION_TOKEN={token}")));
    assert!(stderr.contains("ERROR_CODE=outcome_unknown"));
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(path.join("report")).unwrap()).unwrap();
    assert_eq!(report["submission_token"], token);
    assert_eq!(report["type"], "outcome_unknown");
}

#[test]
fn repeated_acceptance_followed_by_disconnect_uses_one_recovery_budget() {
    let mut attempts_by_verb = Vec::new();
    for args in [&["run", "--", "true"][..], &["attach", "r-recovery"]] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::write(
            path.join("machine.toml"),
            "[queue]\nclient_grace = '350ms'\n",
        )
        .unwrap();
        let socket = UnixListener::bind(path.join("sock")).unwrap();
        let child = launch(path, args);
        let (mut original, _) = accept(&socket);
        write_line(&mut original, &accepted_run()).unwrap();
        drop(original);
        let started = Instant::now();
        let mut attempts = 0;
        while attempts < 10
            && poll(
                &mut [PollFd::new(&socket, PollFlags::IN)],
                Some(&Timespec {
                    tv_sec: 0,
                    tv_nsec: 500_000_000,
                }),
            )
            .unwrap()
                != 0
        {
            let (mut reconnect, request) = accept(&socket);
            assert!(matches!(
                request,
                Request::Attach { .. } | Request::AttachSubmission { .. }
            ));
            write_line(&mut reconnect, &accepted_run()).unwrap();
            attempts += 1;
        }
        drop(socket);
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(72), "{output:?}");
        attempts_by_verb.push((args[0], attempts, started.elapsed()));
    }
    assert!(
        attempts_by_verb
            .iter()
            .all(|(_, attempts, _)| (1..=4).contains(attempts)),
        "{attempts_by_verb:?}"
    );
}

#[test]
fn each_disconnect_after_progress_gets_a_fresh_reattach_budget() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    fs::write(
        path.join("machine.toml"),
        "[queue]\nclient_grace = '300ms'\n",
    )
    .unwrap();
    let socket = UnixListener::bind(path.join("sock")).unwrap();
    let child = launch(path, &["run", "--report", "report", "--", "true"]);
    let started = Message::Response(Response::Started {
        id: "r-recovery".into(),
        job: "job".into(),
        pid: 1,
    });
    let (mut original, _) = accept(&socket);
    write_line(&mut original, &accepted_run()).unwrap();
    write_line(&mut original, &started).unwrap();
    drop(original);

    let (mut first, request) = accept(&socket);
    assert!(matches!(request, Request::AttachSubmission { .. }));
    write_line(&mut first, &accepted_run()).unwrap();
    write_line(&mut first, &started).unwrap();
    std::thread::sleep(Duration::from_millis(700));
    drop(first);

    let (mut second, request) = accept(&socket);
    assert!(matches!(request, Request::AttachSubmission { .. }));
    write_line(&mut second, &accepted_run()).unwrap();
    write_line(
        &mut second,
        &Message::Response(Response::RunFinished {
            id: "r-recovery".into(),
            reason: None,
            outcome: airspace_proto::Outcome::Passed,
            exit_code: 0,
            waited_ms: 0,
            wall_ms: 1,
            peak_bytes: 0,
        }),
    )
    .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_different_daemon_uid_is_refused_before_hello() {
    use std::os::unix::fs::PermissionsExt as _;

    let namespace = [
        "--map-auto",
        "--map-root-user",
        "--setuid",
        "1",
        "--setgid",
        "1",
    ];
    if !Command::new("unshare")
        .args(namespace)
        .arg("true")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        return;
    }
    // The namespaced uid must traverse every parent, and an airspace job's TMPDIR is 0700.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let path = dir.path();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    let socket = UnixListener::bind(path.join("sock")).unwrap();
    fs::set_permissions(path.join("sock"), fs::Permissions::from_mode(0o777)).unwrap();
    fs::write(path.join("machine.toml"), "").unwrap();
    fs::copy(env!("CARGO_BIN_EXE_aspc"), path.join("aspc")).unwrap();
    let mut child = Command::new("unshare")
        .args(namespace)
        .arg(path.join("aspc"))
        .args(["run", "--", "true"])
        .current_dir(path)
        .env("AIRSPACE_SOCKET", path.join("sock"))
        .env("AIRSPACE_STATE_DIR", path.join("state"))
        .env("AIRSPACE_CONFIG", path.join("machine.toml"))
        .env_remove("AIRSPACE_JOB_ID")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    if poll(
        &mut [PollFd::new(&socket, PollFlags::IN)],
        Some(&Timespec {
            tv_sec: 2,
            tv_nsec: 0,
        }),
    )
    .unwrap()
        == 0
    {
        let _ = child.kill();
        let output = child.wait_with_output().unwrap();
        panic!("namespaced client did not connect: {output:?}");
    }
    let (stream, _) = socket.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let first = read_line(&mut BufReader::new(stream)).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(first.is_none(), "different-UID peer received {first:?}");
    assert_eq!(output.status.code(), Some(69), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("daemon UID") && stderr.contains("differs"),
        "{stderr}"
    );
}
