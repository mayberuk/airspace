mod sim_support;

use std::ffi::{c_char, c_int, c_void};
use std::fs::{self, File};
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::{Duration, Instant};

use airspace_engine::{Engine, Stdio};
use airspace_host::fake::{FAKE_FIRST_PID, FakeSpawner};
use airspace_host::{
    Channel, ExitRecord, HeldRequest, HeldShim, HostError, LinuxHost, ShimProgram, Signal,
    SpawnRequest, Spawned, Spawner,
};
use airspace_model::RequestId;
use airspace_proto::{Message, Outcome, Request, Response};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::{FdFlags, fcntl_setfd};
use rustix::pipe::pipe;
use serde_json::{Value, json};
use sim_support::Sim;

const TIMEOUT: Duration = Duration::from_secs(2);
const PID: u32 = FAKE_FIRST_PID;

/// Reports each look at an exit record.
struct Polled {
    spawner: Arc<FakeSpawner>,
    polled: Sender<()>,
}

impl Spawner for Polled {
    fn spawn(&self, request: SpawnRequest) -> Result<Spawned, HostError> {
        panic!("a run is held first, not spawned: {request:?}")
    }

    fn hold(&self, request: HeldRequest) -> Result<HeldShim, HostError> {
        self.spawner.hold(request)
    }

    fn signal_session(&self, sid: u32, signal: Signal) -> Result<usize, HostError> {
        self.spawner.signal_session(sid, signal)
    }

    fn read_exit(&self, path: &Path) -> Result<Option<ExitRecord>, HostError> {
        let _ = self.polled.send(());
        self.spawner.read_exit(path)
    }

    fn end_signal(&self, pid: u32) -> Option<OwnedFd> {
        self.spawner.end_signal(pid)
    }
}

fn launch(sim: &Sim, engine: &mut Engine, client: Stdio) -> RequestId {
    let request = sim.run(1, 1, false, true);
    let id = engine.submit_run(request, client).unwrap();
    sim.tick(engine, 1);
    assert_eq!(sim.spawner.running(), [PID]);
    id
}

fn write(sim: &Sim, channel: Channel, bytes: &[u8]) {
    assert!(sim.spawner.push_output(PID, channel, bytes));
}

#[test]
fn a_run_with_the_log_cap_off_keeps_the_historical_launch_frame() {
    let sim = Sim::new("[logs]\nmax_bytes = 'off'\n", None);
    let wire = sim.dir.path().join("wire");
    let spawner = Arc::new(LinuxHost::with_roots(
        "/proc",
        "/sys",
        ShimProgram {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                r#"cat <&3 > "$0.tmp" && mv "$0.tmp" "$0""#.into(),
                wire.clone().into_os_string(),
            ],
        },
    ));
    let mut engine = sim.open_with_spawner(spawner.clone()).unwrap();
    let mut request = sim.run(1, 1, false, true);
    let Request::SubmitRun { argv, .. } = &mut request else {
        unreachable!();
    };
    *argv = vec!["true".into()];
    let id = engine.submit_run(request, sim.stdio()).unwrap();
    sim.tick(&mut engine, 1);

    let dir = sim.state.join("runs").join(id.as_str());
    let intent = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.to_str().unwrap().ends_with(".launch.json"))
        .unwrap();
    let job = intent.file_name().unwrap().to_str().unwrap();
    let job = job.strip_suffix(".launch.json").unwrap();
    let intent: Value = serde_json::from_slice(&fs::read(&intent).unwrap()).unwrap();
    let exit = dir.join(intent["exit"].as_str().unwrap());
    let log = dir.join(format!("{job}.log"));
    let previous = format!(
        concat!(
            r#"{{"command":"exec 'true'","cwd":{},"env":{{"AIRSPACE_JOB_ID":{},"AIRSPACE_THREADS":"1"}},"#,
            r#""exit_file":{},"group":false,"affinity":null,"capture":{{"log":{},"index":{},"input":{}}}}}"#,
        ),
        json!(sim.repo),
        json!(job),
        json!(exit),
        json!(log),
        json!(log.with_extension("idx")),
        json!(exit.with_extension("sock")),
    );
    let length = u32::try_from(previous.len()).unwrap();
    let expected = [&length.to_le_bytes()[..], previous.as_bytes()].concat();
    let deadline = Instant::now() + TIMEOUT;
    while !wire.exists() {
        assert!(
            Instant::now() < deadline,
            "the shim did not record the wire"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let bytes = fs::read(wire).unwrap();
    assert_eq!(bytes.get(..expected.len()), Some(expected.as_slice()));
    assert!(spawner.read_exit(&exit).unwrap().is_none());
}

#[test]
fn backpressured_terminal_does_not_hold_up_admission() {
    let sim = Sim::new("", None);
    let (mut terminal, slave) = terminal_pair();
    let mut slave = File::from(slave);
    assert!(fill_output(&mut slave) >= 4096);
    let mut room = [0; 1024];
    terminal.read_exact(&mut room).unwrap();
    assert!(
        ready(&slave, PollFlags::OUT),
        "terminal must report writable"
    );
    set_nonblocking(&slave, false);

    let [input, _, error] = sim.stdio();
    let mut engine = sim.open();
    launch(&sim, &mut engine, [input, slave.into(), error]);
    let (next, _events) = sim.submit_run(&mut engine, 1, 1);
    // Terminal newline expansion makes the write exceed the space left in the output queue.
    write(&sim, Channel::Stdout, &[b'\n'; 4096]);

    let (done, tick) = mpsc::channel();
    let worker = thread::spawn(move || {
        engine.tick().unwrap();
        done.send(engine.status().running).unwrap();
    });
    let running = tick.recv_timeout(TIMEOUT);
    // Closing the master releases a blocked writer so a regression cannot hang the suite.
    drop(terminal);
    worker.join().unwrap();
    let running = running.expect("engine tick blocked on a client's terminal");
    assert!(running.iter().any(|job| job.id == next.as_str()));
}

#[test]
fn run_loop_relays_new_input_and_output_before_the_next_sample() {
    let sim = Sim::new(
        "[memory]\nsample_interval = '10s'\nidle_sample_interval = '10s'\n",
        None,
    );
    let (client_in, input_writer) = pipe().unwrap();
    let (client_out, output_writer) = pipe().unwrap();
    let [_, _, error] = sim.stdio();
    let (notify, polled) = mpsc::channel();
    let spawner = Polled {
        spawner: sim.spawner.clone(),
        polled: notify,
    };
    let mut engine = sim.open_with_spawner(Arc::new(spawner)).unwrap();
    launch(&sim, &mut engine, [client_in, output_writer, error]);
    let socket = sim.spawner.spawns()[0]
        .capture
        .as_ref()
        .unwrap()
        .input
        .clone();
    let (_folder, socket) = sim_support::socket_path(&socket);
    let listener = UnixListener::bind(socket).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    let waker = engine.waker();
    let worker = thread::spawn(move || engine.run_loop(&stopping));

    let first_poll = polled.recv_timeout(TIMEOUT);
    let mut got_input = false;
    let mut got_output = false;
    let mut output = File::from(client_out);
    if first_poll.is_ok() {
        // Both arrive after the loop has already polled the running job.
        File::from(input_writer).write_all(b"i").unwrap();
        write(&sim, Channel::Stdout, b"o");
        got_input = ready(&listener, PollFlags::IN);
        got_output = ready(&output, PollFlags::IN);
    }
    stop.store(true, Ordering::Release);
    waker.wake();
    worker.join().unwrap().unwrap();

    first_poll.expect("engine loop did not poll the running job");
    assert_eq!(
        (got_input, got_output),
        (true, true),
        "stdin and stdout must both move before the next host sample"
    );
    let (mut job_in, _) = listener.accept().unwrap();
    job_in.set_read_timeout(Some(TIMEOUT)).unwrap();
    let mut frame = [0; 5];
    job_in.read_exact(&mut frame).unwrap();
    assert_eq!(&frame, b"\x01\0\0\0i");
    let mut byte = [0];
    output.read_exact(&mut byte).unwrap();
    assert_eq!(&byte, b"o");
}

#[test]
fn run_loop_starts_the_next_job_when_one_ends_not_at_the_next_sample() {
    let sim = Sim::new(
        "[cpu]\nmax_jobs = 1\n[memory]\nsample_interval = '60s'\nidle_sample_interval = '60s'\n",
        None,
    );
    let (notify, polled) = mpsc::channel();
    let spawner = Polled {
        spawner: sim.spawner.clone(),
        polled: notify,
    };
    let mut engine = sim.open_with_spawner(Arc::new(spawner)).unwrap();
    launch(&sim, &mut engine, sim.stdio());
    engine
        .submit_run(sim.run(1, 1, false, true), sim.stdio())
        .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    let waker = engine.waker();
    let worker = thread::spawn(move || engine.run_loop(&stopping));

    // The job ends after the loop's first tick has looked at it.
    let first_poll = polled.recv_timeout(TIMEOUT);
    let running_first = sim.spawner.running();
    sim.finish(PID, 0);
    let deadline = Instant::now() + TIMEOUT;
    while sim.spawner.running().is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    let running_then = sim.spawner.running();
    stop.store(true, Ordering::Release);
    waker.wake();
    worker.join().unwrap().unwrap();

    first_poll.expect("engine loop did not poll the running job");
    assert_eq!(running_first, [PID], "only one job may run at once");
    assert_eq!(running_then, [PID + 1]);
}

#[test]
fn run_finished_preserves_pending_output_and_reattach_replay() {
    let sim = Sim::new("", None);
    let original = sim.dir.path().join("original-stdout");
    let [input, _, error] = sim.stdio();
    let mut engine = sim.open();
    let id = launch(
        &sim,
        &mut engine,
        [input, File::create(&original).unwrap().into(), error],
    );
    let block = [b'h'; 4096];
    let history = block.repeat(8);
    for _ in 0..8 {
        write(&sim, Channel::Stdout, &block);
        sim.tick(&mut engine, 1);
    }
    let history_len = u64::try_from(history.len()).unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while fs::metadata(&original).unwrap().len() < history_len {
        assert!(
            Instant::now() < deadline,
            "history did not reach the first client"
        );
        sim.tick(&mut engine, 1);
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(fs::read(original).unwrap(), history);
    engine.detach(id.clone()).unwrap();

    let replay = sim.dir.path().join("replay");
    let (reader, writer) = pipe().unwrap();
    let mut writer = File::from(writer);
    let filler_len = fill_output(&mut writer);
    set_nonblocking(&writer, false);
    let [input, _, _] = sim.stdio();
    let events = engine
        .attach(
            id,
            Some([input, File::create(&replay).unwrap().into(), writer.into()]),
        )
        .unwrap();

    write(&sim, Channel::Stdout, b"stdout tail");
    write(&sim, Channel::Stderr, b"stderr tail");
    sim.finish(PID, 0);
    sim.tick(&mut engine, 1);

    let mut reader = File::from(reader);
    let mut filler = vec![0; filler_len];
    reader.read_exact(&mut filler).unwrap();
    assert_eq!(filler, vec![b'x'; filler_len]);
    set_nonblocking(&reader, true);
    let deadline = Instant::now() + TIMEOUT;
    let mut stderr = Vec::new();
    let result = loop {
        let result = events.try_iter().find_map(|message| match message {
            Message::Response(Response::RunFinished {
                outcome, exit_code, ..
            }) => Some((outcome, exit_code)),
            _ => None,
        });
        match reader.read_to_end(&mut stderr) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) => panic!("reading client stderr: {error}"),
        }
        if let Some(result) = result {
            break result;
        }
        assert!(
            Instant::now() < deadline,
            "run did not finish after draining"
        );
        sim.tick(&mut engine, 1);
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(result, (Outcome::Passed, 0));
    let mut expected_stdout = history;
    expected_stdout.extend_from_slice(b"stdout tail");
    let stdout = fs::read(replay).unwrap();
    assert_eq!(
        (stdout.len(), stderr.len()),
        (expected_stdout.len(), b"stderr tail".len()),
        "finishing discarded stdout replay or buffered stderr"
    );
    assert_eq!(stdout, expected_stdout);
    assert_eq!(stderr, b"stderr tail");
}

fn set_nonblocking(fd: &impl AsFd, enabled: bool) {
    let mut flags = fcntl_getfl(fd).unwrap();
    flags.set(OFlags::NONBLOCK, enabled);
    fcntl_setfl(fd, flags).unwrap();
}

fn fill_output(writer: &mut File) -> usize {
    set_nonblocking(writer, true);
    let mut written = 0;
    loop {
        match writer.write(&[b'x'; 4096]) {
            Ok(n) => written += n,
            Err(error) if error.kind() == ErrorKind::WouldBlock => return written,
            Err(error) => panic!("filling client output: {error}"),
        }
    }
}

fn ready(fd: &impl AsFd, events: PollFlags) -> bool {
    let mut fds = [PollFd::new(fd, events)];
    let timeout = Timespec {
        tv_sec: TIMEOUT.as_secs().try_into().unwrap(),
        tv_nsec: 0,
    };
    poll(&mut fds, Some(&timeout)).unwrap();
    fds[0].revents().contains(events)
}

fn terminal_pair() -> (File, OwnedFd) {
    #[link(name = "util")]
    unsafe extern "C" {
        fn openpty(
            master: *mut c_int,
            slave: *mut c_int,
            name: *mut c_char,
            termios: *const c_void,
            winsize: *const c_void,
        ) -> c_int;
    }

    let mut master = -1;
    let mut slave = -1;
    // SAFETY: The outputs are writable and a successful call transfers both descriptors.
    let (master, slave) = unsafe {
        assert_eq!(
            openpty(
                &raw mut master,
                &raw mut slave,
                ptr::null_mut(),
                ptr::null(),
                ptr::null()
            ),
            0,
            "opening the test PTY: {}",
            std::io::Error::last_os_error()
        );
        (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
    };
    for fd in [&master, &slave] {
        fcntl_setfd(fd, FdFlags::CLOEXEC).unwrap();
    }
    (File::from(master), slave)
}
