use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

mod support;

use airspace_host::fake::{FakeRelease, FakeSpawner};
use airspace_host::{
    Capture, Channel, ExitRecord, HeldRequest, HeldShim, HostError, HostProbe as _, JobStdio,
    LinuxHost, LogFollower, ProtectedFile, ShimProgram, Signal, Slot, SpawnRequest, Spawned,
    Spawner, connect_input,
};
use airspace_model::CpuList;
use rustix::process::Pid;
use rustix::time::{ClockId, clock_gettime};
use serde_json::json;

const SHIM_MARKER: &str = "__shim";

/// The test binary doubles as the shim, as in `spawn_real.rs`.
#[test]
fn shim_entry() {
    let args: Vec<OsString> = std::env::args_os().collect();
    if let Some(at) = args.iter().position(|arg| arg == SHIM_MARKER) {
        std::process::exit(airspace_host::shim_main(args[at + 1..].iter().cloned()));
    }
}

fn shim_program() -> ShimProgram {
    ShimProgram {
        program: std::env::current_exe().unwrap(),
        args: [
            "shim_entry",
            "--exact",
            "--quiet",
            "--nocapture",
            "--test-threads=1",
            "--",
            SHIM_MARKER,
        ]
        .map(OsString::from)
        .to_vec(),
    }
}

fn host() -> LinuxHost {
    LinuxHost::with_roots("/proc", "/sys", shim_program())
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn boot_ms() -> u64 {
    let now = clock_gettime(ClockId::Boottime);
    u64::try_from(now.tv_sec * 1000 + now.tv_nsec / 1_000_000).unwrap()
}

struct Job {
    dir: tempfile::TempDir,
}

impl Job {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn exit_file(&self) -> PathBuf {
        self.path("exit.json")
    }

    fn input(&self) -> PathBuf {
        self.path("input")
    }

    fn capture(&self) -> Capture {
        Capture {
            log: self.path("job.log"),
            index: self.path("job.idx"),
            input: self.input(),
            max_bytes: None,
        }
    }

    fn plain(&self, command: &str) -> HeldRequest {
        HeldRequest {
            spawn: SpawnRequest {
                command: command.into(),
                cwd: self.dir.path().to_path_buf(),
                env: BTreeMap::from([
                    ("PATH".into(), "/usr/bin:/bin".into()),
                    (
                        "AIRSPACE_STATE_DIR".into(),
                        self.path("state").display().to_string(),
                    ),
                    (
                        "AIRSPACE_SOCKET".into(),
                        self.path("airspace.sock").display().to_string(),
                    ),
                    (
                        "AIRSPACE_CONFIG".into(),
                        self.path("machine.toml").display().to_string(),
                    ),
                ]),
                stdio: JobStdio::Log(self.path("plain.log")),
                exit_file: self.exit_file(),
                affinity: None,
                cgroup_procs: None,
                shim_procs: None,
            },
            capture: None,
            extra: Vec::new(),
        }
    }

    fn captured(&self, command: &str) -> HeldRequest {
        HeldRequest {
            capture: Some(self.capture()),
            ..self.plain(command)
        }
    }

    #[allow(clippy::unused_self)]
    fn start(&self, host: &LinuxHost, request: HeldRequest) -> u32 {
        let held = host.hold(request).unwrap();
        let pid = held.spawned.pid;
        held.release(None).unwrap();
        pid
    }

    fn wait(&self, host: &LinuxHost) -> ExitRecord {
        let mut record = None;
        wait_until("the exit record", || {
            record = host.read_exit(&self.exit_file()).unwrap();
            record.is_some()
        });
        record.unwrap()
    }

    fn run(&self, command: &str) -> ExitRecord {
        let host = host();
        self.start(&host, self.captured(command));
        self.wait(&host)
    }

    fn log(&self) -> Vec<u8> {
        fs::read(self.path("job.log")).unwrap_or_default()
    }

    /// The parts of the output as the index file gives them, decoded here from its format.
    fn parts(&self) -> Vec<(u32, Vec<u8>)> {
        let log = self.log();
        let index = fs::read(self.path("job.idx")).unwrap();
        assert_eq!(index.len() % 16, 0);
        let mut start = 0;
        index
            .chunks(16)
            .map(|record| {
                assert_eq!(record[4..8], [0; 4]);
                let end = u64::from_le_bytes(record[8..].try_into().unwrap());
                let end = usize::try_from(end).unwrap();
                let part = log[start..end].to_vec();
                start = end;
                (u32::from_le_bytes(record[..4].try_into().unwrap()), part)
            })
            .collect()
    }

    fn channel(&self, number: u32) -> String {
        let bytes = self
            .parts()
            .into_iter()
            .filter(|(channel, _)| *channel == number)
            .flat_map(|(_, part)| part)
            .collect();
        String::from_utf8(bytes).unwrap()
    }

    fn connect(&self) -> UnixStream {
        let mut connection = None;
        wait_until("the input socket", || {
            connection = connect_input(&self.input()).ok();
            connection.is_some()
        });
        connection.unwrap().into()
    }

    fn follow(&self) -> LogFollower {
        let Capture { log, index, .. } = self.capture();
        LogFollower::new(
            File::open(log).unwrap().into(),
            File::open(index).unwrap().into(),
        )
    }
}

fn frame(bytes: &[u8]) -> Vec<u8> {
    let length = u32::try_from(bytes.len()).unwrap();
    [&length.to_le_bytes()[..], bytes].concat()
}

const END_OF_INPUT: [u8; 4] = [0; 4];

#[test]
fn a_held_run_executes_a_script_without_a_shebang() {
    for grouped in [false, true] {
        let (host, job) = (host(), Job::new());
        let script = job.path("script");
        fs::write(&script, "printf '%s' \"$1\"; exit 23\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let mut request = job.captured("exec ./script 'two words'");
        if grouped {
            let procs: OwnedFd = File::create(job.path("cgroup.procs")).unwrap().into();
            request.spawn.cgroup_procs = Some(procs.into());
        }
        host.hold_run(request, &["./script".into(), "two words".into()])
            .unwrap()
            .release(None)
            .unwrap();
        let record = job.wait(&host);
        assert_eq!(record.exit_code, Some(23), "grouped={grouped}: {record:?}");
        assert_eq!(record.launch_error, None);
        assert_eq!(job.channel(1), "two words");
        if grouped {
            assert_eq!(fs::read(job.path("cgroup.procs")).unwrap(), b"0");
        }
    }
}

#[test]
fn a_term_matched_by_job_argv_leaves_the_shim_to_record_the_signal() {
    let (host, job) = (host(), Job::new());
    let marker = "airspace-held-run-term-test";
    let command = "echo $$ > command.pid; sleep 10; exit 0";
    let argv = ["/bin/sh", "-c", command, marker].map(str::to_owned);
    let held = host
        .hold_run(
            job.captured(&format!("exec /bin/sh -c '{command}' {marker}")),
            &argv,
        )
        .unwrap();
    let shim = held.spawned.pid;
    held.release(None).unwrap();

    let mut child = None;
    wait_until("the command PID", || {
        child = fs::read_to_string(job.path("command.pid"))
            .ok()
            .and_then(|pid| pid.strip_suffix('\n')?.parse::<u32>().ok());
        child.is_some()
    });
    let child = child.unwrap();
    let signal_match = |pid| {
        let cmdline = fs::read(format!("/proc/{pid}/cmdline")).unwrap();
        let matched = cmdline
            .split(|byte| *byte == 0)
            .any(|arg| arg == marker.as_bytes());
        if matched {
            let pid = Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
            rustix::process::kill_process(pid, Signal::TERM).unwrap();
        }
        matched
    };
    let shim_matched = signal_match(shim);
    assert!(signal_match(child));
    wait_until("the shim to exit", || {
        host.read_exit(&job.exit_file()).unwrap();
        host.start_token(shim).unwrap().is_none()
    });
    let status = host
        .read_exit(&job.exit_file())
        .unwrap()
        .and_then(|record| {
            record
                .exit_code
                .or(record.signal.map(|signal| 128 + signal))
        });
    assert_eq!((shim_matched, status), (false, Some(143)));
}

#[test]
fn a_held_run_keeps_launch_errors_distinct_from_exit_codes_with_stderr_closed() {
    for (argv, code, launch_failed) in [
        (&["./loop"][..], 125, true),
        (&["./blocked"][..], 126, true),
        (&["./missing"][..], 127, true),
        (&["/bin/sh", "-c", "exec 2>&-; exit 125"][..], 125, false),
    ] {
        let (host, job) = (host(), Job::new());
        std::os::unix::fs::symlink("loop", job.path("loop")).unwrap();
        fs::write(job.path("blocked"), "exit 0\n").unwrap();
        let argv: Vec<_> = argv.iter().map(|arg| (*arg).to_owned()).collect();
        let mut request = job.plain("");
        let (reader, stderr) = rustix::pipe::pipe().unwrap();
        drop(reader);
        request.spawn.stdio = JobStdio::Handed {
            stdin: File::open("/dev/null").unwrap().into(),
            stdout: File::create(job.path("out")).unwrap().into(),
            stderr,
        };
        host.hold_run(request, &argv)
            .unwrap()
            .release(None)
            .unwrap();
        let record = job.wait(&host);
        assert_eq!(record.exit_code, Some(code), "{argv:?}: {record:?}");
        assert_eq!(record.launch_error.is_some(), launch_failed, "{record:?}");
    }
}

#[test]
fn a_shim_released_in_time_runs_the_command_once_and_records_its_exit_code() {
    // Several reads' worth of launch record, each value under the kernel's 128 KiB per string.
    #[allow(clippy::format_collect)]
    let large = ["a", "b", "c"].map(|tag| {
        let value: String = (0..12_500).map(|n| format!("{tag}{n:07}")).collect();
        (format!("LARGE_{tag}"), value)
    });
    for deadline in [None, Some(boot_ms() + 600_000)] {
        let (host, job) = (host(), Job::new());
        let mut request = job
            .captured(r#"echo x >> ran; pwd; printf %s "$LARGE_a" "$LARGE_b" "$LARGE_c"; exit 3"#);
        request.spawn.env.extend(large.clone());
        let held = host.hold(request).unwrap();
        wait_until("the shim holds", || job.input().exists());
        assert!(!job.path("ran").exists());
        assert_eq!(
            host.start_token(held.spawned.pid).unwrap(),
            Some(held.spawned.start_token.clone())
        );
        held.release(deadline).unwrap();
        let record = job.wait(&host);
        assert_eq!(
            (
                record.exit_code,
                record.signal,
                record.not_launched,
                record.output_lost
            ),
            (Some(3), None, false, false)
        );
        assert_eq!(fs::read_to_string(job.path("ran")).unwrap(), "x\n");
        let cwd = fs::canonicalize(job.dir.path()).unwrap();
        let values: String = large.iter().map(|(_, value)| value.as_str()).collect();
        let (said, expected) = (job.channel(1), format!("{}\n{values}", cwd.display()));
        assert!(
            said == expected,
            "{} bytes came out, not the {} expected",
            said.len(),
            expected.len()
        );
        assert!(!job.input().exists(), "the input socket outlived the job");
    }
}

fn assert_never_ran(job: &Job, host: &LinuxHost, case: &str) {
    let record = job.wait(host);
    assert_eq!(
        (record.exit_code, record.signal, record.not_launched),
        (None, None, true),
        "{case}"
    );
    assert!(!job.path("ran").exists(), "{case}");
    assert!(!job.input().exists(), "{case}");
}

#[test]
fn a_held_shim_whose_controller_goes_away_never_runs_the_command() {
    let (host, job) = (host(), Job::new());
    let held = host.hold(job.captured("touch ran")).unwrap();
    drop(held);
    assert_never_ran(&job, &host, "dropped");
}

#[test]
fn a_release_after_its_deadline_never_runs_the_command() {
    for deadline in [0, boot_ms() - 1] {
        let (host, job) = (host(), Job::new());
        let held = host.hold(job.captured("touch ran")).unwrap();
        held.release(Some(deadline)).unwrap();
        assert_never_ran(&job, &host, &deadline.to_string());
    }
}

/// Starts a shim with a control socket of the test's own, to pin what crosses it.
fn raw_shim() -> (std::process::Child, UnixStream) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let shim = shim_program();
    let child = Command::new("/bin/sh")
        .args(["-c", r#"exec "$0" "$@" 3<&0 0</dev/null"#])
        .arg(shim.program)
        .args(shim.args)
        .arg("--held")
        .env_clear()
        .stdin(OwnedFd::from(theirs))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    (child, ours)
}

fn launch_record(job: &Job, command: &str) -> serde_json::Value {
    json!({
        "command": command,
        "cwd": job.dir.path(),
        "env": {"PATH": "/usr/bin:/bin"},
        "exit_file": job.exit_file(),
        "group": false,
        "affinity": null,
        "capture": null,
    })
}

#[test]
fn only_a_whole_and_valid_release_frame_runs_the_command() {
    let whole = frame(br#"{"release":{"not_after_boot_ms":null}}"#);
    let refused = [
        ("nothing at all", Vec::new()),
        ("half a length", whole[..2].to_vec()),
        ("all but the last byte", whole[..whole.len() - 1].to_vec()),
        ("no JSON", frame(b"release")),
        ("an empty frame", frame(b"")),
        ("an empty object", frame(b"{}")),
        ("no deadline field", frame(br#"{"release":{}}"#)),
        (
            "an unknown field",
            frame(br#"{"release":{"not_after_boot_ms":null,"not_before":1}}"#),
        ),
        (
            "a negative deadline",
            frame(br#"{"release":{"not_after_boot_ms":-1}}"#),
        ),
    ];
    for (case, bytes) in refused {
        let job = Job::new();
        let (mut shim, mut control) = raw_shim();
        let launch = launch_record(&job, "touch ran").to_string();
        control.write_all(&frame(launch.as_bytes())).unwrap();
        control.write_all(&bytes).unwrap();
        drop(control);
        assert_eq!(shim.wait().unwrap().code(), Some(0), "{case}");
        assert_never_ran(&job, &host(), case);
    }

    let job = Job::new();
    let (mut shim, mut control) = raw_shim();
    fs::write(job.path("wait"), "").unwrap();
    let command = "touch ran; while [ -e wait ]; do sleep 0.01; done; exit 3";
    let launch = launch_record(&job, command).to_string();
    control.write_all(&frame(launch.as_bytes())).unwrap();
    control.write_all(&whole).unwrap();
    control
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    assert_eq!(control.read(&mut [0; 1]).unwrap(), 0);
    wait_until("the command runs", || job.path("ran").exists());
    assert!(!job.exit_file().exists());
    fs::remove_file(job.path("wait")).unwrap();
    assert_eq!(shim.wait().unwrap().code(), Some(3));
}

#[test]
fn a_launch_record_that_cannot_be_used_runs_nothing() {
    let release = frame(br#"{"release":{"not_after_boot_ms":null}}"#);
    let job = Job::new();
    let mut without_its_group = launch_record(&job, "touch ran");
    without_its_group["group"] = json!(true);
    let (mut shim, mut control) = raw_shim();
    let launch = frame(without_its_group.to_string().as_bytes());
    control
        .write_all(&[launch, release.clone()].concat())
        .unwrap();
    assert_eq!(shim.wait().unwrap().code(), Some(0));
    assert_never_ran(&job, &host(), "a group that was not sent");

    let job = Job::new();
    let (mut shim, mut control) = raw_shim();
    let launch = launch_record(&job, "touch ran").to_string();
    control.write_all(&frame(&launch.as_bytes()[1..])).unwrap();
    assert_eq!(shim.wait().unwrap().code(), Some(70));
    assert!(!job.path("ran").exists() && !job.exit_file().exists());
}

#[test]
fn the_environment_reaches_the_command_and_never_shows_on_the_shim() {
    const SECRET: &str = "airspace-secret-4d1f";
    let (host, job) = (host(), Job::new());
    let mut request = job.captured(r#"printf '%s %s' "$TOKEN" "${HOME-unset}"; read line"#);
    request.spawn.env.insert("TOKEN".into(), SECRET.into());
    let held = host.hold(request).unwrap();
    let pid = held.spawned.pid;
    let check = |when: &str| {
        let environ = fs::read(format!("/proc/{pid}/environ")).unwrap();
        assert!(environ.is_empty(), "{when}");
        let arguments = fs::read(format!("/proc/{pid}/cmdline")).unwrap();
        let arguments = String::from_utf8(arguments).unwrap();
        assert!(arguments.ends_with("\0__shim\0--held\0"), "{arguments:?}");
        assert!(!arguments.contains(SECRET), "{when}");
    };
    wait_until("the shim holds", || job.input().exists());
    check("held");
    held.release(None).unwrap();
    let expected = format!("{SECRET} unset");
    wait_until("the command runs", || job.log() == expected.as_bytes());
    check("running");
    job.connect().write_all(&END_OF_INPUT).unwrap();
    job.wait(&host);
    assert_eq!(job.channel(1), expected);
}

#[test]
fn both_outputs_are_stored_once_and_in_order_within_each_channel() {
    let job = Job::new();
    let record =
        job.run("i=0; while [ $i -lt 300 ]; do echo out$i; echo err$i >&2; i=$((i+1)); done");
    assert_eq!((record.exit_code, record.output_lost), (Some(0), false));
    #[allow(clippy::format_collect)]
    let lines = |name: &str| -> String { (0..300).map(|line| format!("{name}{line}\n")).collect() };
    assert_eq!(job.channel(1), lines("out"));
    assert_eq!(job.channel(2), lines("err"));
    let indexed: usize = job.parts().iter().map(|(_, part)| part.len()).sum();
    assert_eq!(indexed, job.log().len());

    let (mut first, mut second) = (job.follow(), job.follow());
    let mut buf = Vec::new();
    let mut read = [String::new(), String::new()];
    while let Some(channel) = first.next_chunk(&mut buf).unwrap() {
        let mut same = Vec::new();
        assert_eq!(second.next_chunk(&mut same).unwrap(), Some(channel));
        assert_eq!(same, buf);
        read[usize::from(channel == Channel::Stderr)].push_str(std::str::from_utf8(&buf).unwrap());
    }
    assert_eq!(read, [lines("out"), lines("err")]);
    assert_eq!(second.next_chunk(&mut buf).unwrap(), None);

    for file in ["job.log", "job.idx"] {
        let mode = fs::metadata(job.path(file)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{file}");
    }
}

#[test]
fn a_mebibyte_of_output_needs_no_reader() {
    let job = Job::new();
    let record = job.run("head -c 1048576 /dev/zero | tr '\\0' a");
    assert_eq!((record.exit_code, record.output_lost), (Some(0), false));
    let parts = job.parts();
    assert!(
        parts
            .iter()
            .all(|(channel, part)| { *channel == 1 && (1..=65_536).contains(&part.len()) })
    );
    assert_eq!(
        parts.iter().map(|(_, part)| part.len()).sum::<usize>(),
        1 << 20
    );
    assert!(job.log().iter().all(|byte| *byte == b'a'));
}

#[test]
fn a_second_launch_into_the_same_log_continues_it() {
    let job = Job::new();
    job.run("printf one");
    fs::remove_file(job.exit_file()).unwrap();
    job.run("printf two >&2");
    assert_eq!(job.parts(), [(1, b"one".to_vec()), (2, b"two".to_vec())]);
}

#[test]
fn a_log_that_cannot_be_written_loses_the_output_and_not_the_job() {
    let full = || PathBuf::from("/dev/full");
    #[allow(clippy::type_complexity)]
    let cases: [(&str, fn(&mut Capture, PathBuf)); 3] = [
        ("log", |capture, full| capture.log = full),
        ("index", |capture, full| capture.index = full),
        ("folder", |capture, _| {
            capture.log = capture.log.with_file_name("missing").join("job.log");
        }),
    ];
    for (case, spoil) in cases {
        let (host, job) = (host(), Job::new());
        // More than a pipe holds, so the command ends only if its output is still read.
        let mut request = job.captured("head -c 300000 /dev/zero; echo x > ran; exit 4");
        spoil(request.capture.as_mut().unwrap(), full());
        job.start(&host, request);
        let record = job.wait(&host);
        assert_eq!(
            (record.exit_code, record.output_lost, record.not_launched),
            (Some(4), true, false),
            "{case}"
        );
        assert!(job.path("ran").exists(), "{case}");
        let index = fs::metadata(job.path("job.idx")).map_or(0, |index| index.len());
        assert_eq!(index, 0, "{case}");
    }
}

#[test]
fn a_command_past_its_log_cap_runs_to_its_own_end() {
    let (host, job) = (host(), Job::new());
    let mut request =
        job.captured("timeout 10s head -c 300000 /dev/zero && echo x > ran && exit 4; exit 91");
    request.capture.as_mut().unwrap().max_bytes = Some(10);
    job.start(&host, request);
    let record = job.wait(&host);
    assert_eq!(
        (record.exit_code, record.output_lost, record.not_launched),
        (Some(4), true, false)
    );
    assert!(job.path("ran").exists());
    let notice = "\nairspace: log cut at 10; the job keeps running and later output is dropped\n";
    assert_eq!(job.log(), [&[0; 10][..], notice.as_bytes()].concat());
}

#[test]
fn a_held_merged_log_is_capped_and_keeps_draining_both_outputs() {
    let (host, job) = (host(), Job::new());
    let log = job.path("plain.log");
    let mut request = job.plain(
        "printf 'out:' && printf 'err:' >&2 && \
         timeout 10s head -c 300000 /dev/zero >&2 && exit 3; exit 91",
    );
    request.spawn.stdio = JobStdio::CappedLog {
        path: log.clone(),
        max_bytes: 10,
    };
    job.start(&host, request);
    let record = job.wait(&host);
    assert_eq!(
        (record.exit_code, record.output_lost, record.not_launched),
        (Some(3), true, false)
    );
    let notice = b"\nairspace: log cut at 10; the job keeps running and later output is dropped\n";
    assert_eq!(
        fs::read(log).unwrap(),
        [&b"out:err:\0\0"[..], notice].concat()
    );
    assert!(!job.input().exists());
    assert!(!job.path("job.idx").exists());
}

#[test]
fn a_capture_without_a_cap_is_written_as_the_previous_version_wrote_it() {
    let job = Job::new();
    let mut capture = job.capture();
    let previous = format!(
        r#"{{"log":{},"index":{},"input":{}}}"#,
        json!(capture.log),
        json!(capture.index),
        json!(capture.input)
    );
    assert_eq!(serde_json::to_string(&capture).unwrap(), previous);
    assert_eq!(serde_json::from_str::<Capture>(&previous).unwrap(), capture);
    capture.max_bytes = Some(4096);
    assert_eq!(serde_json::to_value(&capture).unwrap()["max_bytes"], 4096);
}

#[test]
fn a_background_child_that_holds_the_pipe_does_not_hold_up_the_exit() {
    let job = Job::new();
    fs::write(job.path("stay"), "").unwrap();
    let record = job.run("(while [ -e stay ]; do sleep 0.05; done) & echo last; exit 6");
    assert_eq!(record.exit_code, Some(6));
    assert_eq!(job.channel(1), "last\n");
    fs::remove_file(job.path("stay")).unwrap();

    let job = Job::new();
    let record = job.run("yes & echo last >&2; exit 7");
    assert_eq!(record.exit_code, Some(7));
    assert_eq!(job.channel(2), "last\n");
}

#[test]
fn input_stays_open_between_owners_and_a_second_connection_waits() {
    let (host, job) = (host(), Job::new());
    job.start(&host, job.captured("cat; exit 5"));
    let mut first = job.connect();
    let mut second = job.connect();
    second.write_all(&frame(b"three\n")).unwrap();
    second.write_all(&END_OF_INPUT).unwrap();

    let (head, tail) = (&frame(b"one\n")[..2], &frame(b"one\n")[2..]);
    first.write_all(head).unwrap();
    first.write_all(tail).unwrap();
    first.write_all(&frame(b"two\n")).unwrap();
    wait_until("the first owner's input", || job.log() == b"one\ntwo\n");
    drop(first);

    assert_eq!(job.wait(&host).exit_code, Some(5));
    assert_eq!(job.channel(1), "one\ntwo\nthree\n");
}

#[test]
fn an_owner_that_leaves_inside_a_frame_does_not_spoil_the_next_ones_frames() {
    let (host, job) = (host(), Job::new());
    job.start(&host, job.captured("cat"));
    let mut first = job.connect();
    first.write_all(&frame(b"0123456789")[..8]).unwrap();
    wait_until("half a frame", || job.log() == b"0123");
    drop(first);
    let mut second = job.connect();
    second.write_all(&frame(b"rest")).unwrap();
    second.write_all(&END_OF_INPUT).unwrap();
    job.wait(&host);
    assert_eq!(job.channel(1), "0123rest");
}

#[test]
fn a_command_that_does_not_read_its_input_still_gets_its_output_out() {
    const SIZE: usize = 1 << 20;
    let (host, job) = (host(), Job::new());
    fs::write(job.path("wait"), "").unwrap();
    job.start(
        &host,
        job.captured("while [ -e wait ]; do sleep 0.01; done; head -c 200000 /dev/zero; wc -c >&2"),
    );
    let mut owner = job.connect();
    let input = [frame(&vec![b'i'; SIZE]), END_OF_INPUT.to_vec()].concat();
    owner.set_nonblocking(true).unwrap();
    let mut sent = 0;
    let mut refusals = 0;
    while refusals < 10 {
        match owner.write(&input[sent..]) {
            Ok(count) => (sent, refusals) = (sent + count, 0),
            Err(err) => {
                assert_eq!(err.kind(), ErrorKind::WouldBlock);
                refusals += 1;
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
    assert!(sent < SIZE);
    fs::remove_file(job.path("wait")).unwrap();
    owner.set_nonblocking(false).unwrap();
    owner.write_all(&input[sent..]).unwrap();
    assert_eq!(job.wait(&host).exit_code, Some(0));
    assert_eq!(job.channel(1).len(), 200_000);
    assert_eq!(job.channel(2).trim(), SIZE.to_string());
}

#[test]
fn input_for_a_command_that_closed_it_is_dropped() {
    let (host, job) = (host(), Job::new());
    fs::write(job.path("wait"), "").unwrap();
    job.start(
        &host,
        job.captured("exec 0<&-; echo closed; while [ -e wait ]; do sleep 0.01; done; exit 8"),
    );
    wait_until("the command closes its input", || job.log() == b"closed\n");
    let mut owner = job.connect();
    owner
        .set_write_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    owner.write_all(&frame(&vec![b'i'; 1 << 20])).unwrap();
    fs::remove_file(job.path("wait")).unwrap();
    assert_eq!(job.wait(&host).exit_code, Some(8));
}

#[test]
fn an_input_path_longer_than_a_socket_address_works() {
    let (host, job) = (host(), Job::new());
    let folder = job.path(&"d".repeat(120));
    fs::create_dir(&folder).unwrap();
    let mut request = job.captured("cat");
    let input = folder.join("input");
    assert!(input.as_os_str().len() > 107);
    request.capture.as_mut().unwrap().input = input.clone();
    let held = host.hold(request).unwrap();
    wait_until("the input socket", || input.exists());
    held.release(None).unwrap();
    let mut owner = UnixStream::from(connect_input(&input).unwrap());
    owner.write_all(&frame(b"far")).unwrap();
    owner.write_all(&END_OF_INPUT).unwrap();
    assert_eq!(job.wait(&host).exit_code, Some(0));
    assert_eq!(job.channel(1), "far");
    assert!(matches!(connect_input(&input), Err(HostError::Io { .. })));
}

#[test]
fn a_socket_left_by_an_earlier_shim_is_replaced_and_any_other_file_is_kept() {
    let (host, job) = (host(), Job::new());
    let (_folder, input) = support::socket_path(&job.input());
    drop(UnixListener::bind(input).unwrap());
    let left = fs::metadata(job.input()).unwrap();
    assert!(left.file_type().is_socket());
    job.start(&host, job.captured("cat"));
    job.connect().write_all(&END_OF_INPUT).unwrap();
    assert_eq!(job.wait(&host).exit_code, Some(0));

    let job = Job::new();
    fs::write(job.input(), "mine").unwrap();
    let record = job.run("touch ran");
    assert_eq!((record.exit_code, record.not_launched), (Some(125), false));
    assert!(!job.path("ran").exists());
    assert_eq!(fs::read_to_string(job.input()).unwrap(), "mine");
    let said = job.channel(2);
    assert!(
        said.starts_with("airspace shim: cannot connect the command's input and output: "),
        "{said:?}"
    );
}

#[test]
fn a_folder_that_is_missing_is_recorded_as_a_command_that_cannot_start() {
    let (host, job) = (host(), Job::new());
    let mut request = job.captured("true");
    request.spawn.cwd = job.path("missing");
    job.start(&host, request);
    let record = job.wait(&host);
    assert_eq!((record.exit_code, record.not_launched), (Some(125), false));
    assert_eq!(
        job.channel(2),
        format!(
            "airspace shim: cannot enter {}: No such file or directory (os error 2)\n",
            job.path("missing").display()
        )
    );
}

#[test]
fn without_a_capture_the_command_writes_straight_to_the_log_and_reads_nothing() {
    let (host, job) = (host(), Job::new());
    let allowed = rustix::thread::sched_getaffinity(None).unwrap();
    let cpu = (0..rustix::thread::CpuSet::MAX_CPU)
        .rfind(|&cpu| allowed.is_set(cpu))
        .unwrap();
    let mut request = job.plain(
        "echo out; echo err >&2; read line; echo read=$?; grep Cpus_allowed_list /proc/self/status",
    );
    request.spawn.affinity = Some(CpuList::parse(&cpu.to_string()).unwrap());
    job.start(&host, request);
    assert_eq!(job.wait(&host).exit_code, Some(0));
    let log = fs::read_to_string(job.path("plain.log")).unwrap();
    let cpus = format!("Cpus_allowed_list:\t{cpu}");
    for expected in ["out", "err", "read=1", &cpus] {
        assert!(
            log.lines().any(|line| line == expected),
            "{expected}: {log:?}"
        );
    }
    assert!(!job.path("job.log").exists());
}

#[test]
fn the_shim_keeps_extra_descriptors_and_the_command_does_not_get_them() {
    let (host, job) = (host(), Job::new());
    let mut request =
        job.captured("ls -l /proc/$PPID/fd 2>/dev/null; echo command >&2; ls -l /proc/$$/fd >&2");
    request.extra = ["extra.one", "extra.two"]
        .map(|name| File::create(job.path(name)).unwrap().into())
        .into();
    job.start(&host, request);
    assert_eq!(job.wait(&host).exit_code, Some(0));
    let (shim, command) = (job.channel(1), job.channel(2));
    assert!(
        shim.contains("extra.one") && shim.contains("extra.two"),
        "{shim}"
    );
    assert!(command.starts_with("command\n"), "{command}");
    assert!(command.contains("0 -> pipe:"), "{command}");
    assert!(!command.contains("extra."), "{command}");
}

/// Runs `command` with its stdout going to slot 1 of a file that has two.
fn run_into_slot(command: &str) -> (Job, ExitRecord, ProtectedFile) {
    let (host, job) = (host(), Job::new());
    let file = ProtectedFile::create(b"payload", 2).unwrap();
    file.write_slot(0, b"another instance").unwrap();
    let mut request = job.plain(command);
    request.keep_stdout(&file, 1).unwrap();
    job.start(&host, request);
    let record = job.wait(&host);
    assert!(
        matches!(file.read_slot(0).unwrap(), Slot::Complete(kept) if *kept == *b"another instance")
    );
    assert_eq!(*file.payload().unwrap(), *b"payload");
    (job, record, file)
}

fn stored(file: &ProtectedFile) -> Option<Vec<u8>> {
    match file.read_slot(1).unwrap() {
        Slot::Complete(bytes) => Some(bytes.to_vec()),
        Slot::Empty => None,
        Slot::Incomplete => panic!("a slot was left half written"),
    }
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).unwrap();
    entries.map(|entry| entry.unwrap().path()).collect()
}

#[test]
fn a_held_command_can_print_into_a_slot_and_nowhere_else() {
    let (job, record, file) =
        run_into_slot("printf 'DB_URL=private-value\\n'; echo a-note >&2; ls -l /proc/$$/fd >&2");
    assert_eq!((record.exit_code, record.output_lost), (Some(0), false));
    assert_eq!(stored(&file).unwrap(), b"DB_URL=private-value\n");
    let log = fs::read_to_string(job.path("plain.log")).unwrap();
    assert!(log.contains("a-note\n") && log.contains(" -> "), "{log}");
    assert!(!log.contains("secretmem"), "{log}");
    for path in files_under(job.dir.path()) {
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("private-value"), "{}", path.display());
    }
}

#[test]
fn a_slot_takes_64_kib_and_one_byte_more_fails_the_command() {
    let (_, record, file) = run_into_slot("head -c 65536 /dev/zero");
    assert_eq!((record.exit_code, record.output_lost), (Some(0), false));
    assert_eq!(stored(&file).unwrap(), vec![0; 65536]);

    for command in ["head -c 65537 /dev/zero", "head -c 65537 /dev/zero; exit 5"] {
        let (_, record, file) = run_into_slot(command);
        assert_eq!(
            (record.exit_code, record.signal, record.output_lost),
            (Some(70), None, true),
            "{command}"
        );
        assert_eq!(stored(&file), None, "{command}");
    }
}

#[test]
fn a_command_that_failed_leaves_its_slot_empty() {
    for (command, exit_code, signal) in [
        ("echo A=1; exit 6", Some(6), None),
        ("echo A=1; kill -KILL $$", None, Some(9)),
    ] {
        let (_, record, file) = run_into_slot(command);
        assert_eq!((record.exit_code, record.signal), (exit_code, signal));
        assert!(!record.output_lost && !record.not_launched);
        assert_eq!(stored(&file), None, "{command}");
    }
}

#[test]
fn a_command_whose_slot_cannot_be_written_has_failed() {
    let (host, job) = (host(), Job::new());
    let file = ProtectedFile::create(b"", 1).unwrap();
    let mut request = job.plain("echo A=1; touch ran");
    request.keep_stdout(&file, 1).unwrap();
    job.start(&host, request);
    let record = job.wait(&host);
    assert_eq!((record.exit_code, record.output_lost), (Some(70), true));
    assert!(job.path("ran").exists());
    assert!(matches!(file.read_slot(0).unwrap(), Slot::Empty));
}

#[test]
fn a_child_left_in_the_background_does_not_hold_up_a_slot() {
    let (_, record, file) = run_into_slot("echo A=1; sleep 5 & exit 0");
    assert_eq!(record.exit_code, Some(0));
    assert_eq!(stored(&file).unwrap(), b"A=1\n");
}

#[test]
fn stdout_goes_to_a_log_or_to_a_slot_and_not_to_both() {
    let job = Job::new();
    let file = ProtectedFile::create(b"", 1).unwrap();
    let error = job.captured("true").keep_stdout(&file, 0).unwrap_err();
    assert!(matches!(error, HostError::InvalidRequest(_)), "{error}");
}

#[test]
fn a_fake_held_command_fills_its_slot_only_when_it_ends_well() {
    for (length, code, expected) in [
        (3, 0, (Some(0), false, true)),
        (3, 6, (Some(6), false, false)),
        (65536, 0, (Some(0), false, true)),
        (65537, 0, (Some(70), true, false)),
    ] {
        let (fake, job) = (FakeSpawner::new(), Job::new());
        let file = ProtectedFile::create(b"", 2).unwrap();
        let mut request = job.plain("setup");
        request.keep_stdout(&file, 1).unwrap();
        let held = fake.hold(request).unwrap();
        let pid = held.spawned.pid;
        held.release(None).unwrap();
        assert!(fake.print_to_slot(pid, &"x".repeat(length)));
        assert!(!fake.print_to_slot(pid + 1, "x"));
        let record = ExitRecord {
            exit_code: Some(code),
            signal: None,
            ended_at: "2026-12-11T00:00:00Z".parse().unwrap(),
            max_rss_kib: 1,
            launch_error: None,
            not_launched: false,
            output_lost: false,
        };
        assert!(fake.finish(pid, record));
        let record = fake.read_exit(&job.exit_file()).unwrap().unwrap();
        let kept = stored(&file);
        assert_eq!(
            (record.exit_code, record.output_lost, kept.is_some()),
            expected
        );
        assert!(kept.is_none_or(|kept| kept == vec![b'x'; length]));
    }
}

#[test]
fn a_request_that_cannot_be_held_is_refused_and_starts_nothing() {
    let null = || -> OwnedFd { File::open("/dev/null").unwrap().into() };
    #[allow(clippy::type_complexity)]
    let cases: [(&str, fn(&mut HeldRequest, &dyn Fn() -> OwnedFd)); 3] = [
        ("empty affinity", |request, _| {
            request.spawn.affinity = Some(CpuList::parse("").unwrap());
        }),
        ("descriptors beside a capture", |request, null| {
            request.spawn.stdio = JobStdio::Handed {
                stdin: null(),
                stdout: null(),
                stderr: null(),
            };
        }),
        ("too many descriptors", |request, null| {
            request.extra = (0..254).map(|_| null()).collect();
        }),
    ];
    for (case, spoil) in cases {
        let job = Job::new();
        let mut request = job.captured("touch ran");
        spoil(&mut request, &null);
        let result = host().hold(request);
        assert!(
            matches!(result, Err(HostError::InvalidRequest(_))),
            "{case}: {result:?}"
        );
        assert_eq!(fs::read_dir(job.dir.path()).unwrap().count(), 0, "{case}");
    }
}

#[test]
fn a_release_that_cannot_be_sent_may_have_launched() {
    let (host, job) = (host(), Job::new());
    let held = host.hold(job.captured("touch ran")).unwrap();
    let pid = held.spawned.pid;
    let raw = Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
    rustix::process::kill_process(raw, Signal::KILL).unwrap();
    wait_until("the shim ends", || {
        host.read_exit(&job.exit_file()).unwrap();
        host.start_token(pid).unwrap().is_none()
    });
    let error = held.release(None).unwrap_err();
    assert!(matches!(error, HostError::MayHaveLaunched { .. }));
    assert!(error.to_string().contains("may have launched"), "{error}");
    assert!(!job.path("ran").exists());
}

struct OnlySpawns;

impl Spawner for OnlySpawns {
    fn spawn(&self, _: SpawnRequest) -> Result<Spawned, HostError> {
        unreachable!("hold must not fall back to spawn")
    }

    fn signal_session(&self, _: u32, _: Signal) -> Result<usize, HostError> {
        unreachable!()
    }

    fn read_exit(&self, _: &Path) -> Result<Option<ExitRecord>, HostError> {
        unreachable!()
    }
}

#[test]
fn a_spawner_without_held_launches_says_so() {
    let result = OnlySpawns.hold(Job::new().plain("true"));
    assert!(matches!(result, Err(HostError::InvalidRequest(_))));
}

fn fake_hold(fake: &FakeSpawner, job: &Job) -> HeldShim {
    fake.hold(job.captured("true")).unwrap()
}

#[test]
fn a_fake_held_job_runs_only_once_released() {
    let (fake, job) = (FakeSpawner::new(), Job::new());
    let done = ExitRecord {
        exit_code: Some(0),
        signal: None,
        ended_at: "2026-01-02T03:04:05Z".parse().unwrap(),
        max_rss_kib: 1,
        launch_error: None,
        not_launched: false,
        output_lost: false,
    };
    let held = fake_hold(&fake, &job);
    let pid = held.spawned.pid;
    assert_eq!((fake.held(), fake.running()), (vec![pid], vec![]));
    assert!(!fake.finish(pid, done.clone()));
    held.release(Some(77)).unwrap();
    assert_eq!((fake.held(), fake.running()), (vec![], vec![pid]));
    assert_eq!(fake.releases(), [(pid, Some(77))]);
    assert!(fake.push_output(pid, Channel::Stdout, b"out"));
    assert!(fake.push_output(pid, Channel::Stderr, b"err"));
    assert!(!fake.push_output(pid + 1, Channel::Stdout, b"nobody"));
    assert_eq!(job.parts(), [(1, b"out".to_vec()), (2, b"err".to_vec())]);
    assert!(fake.finish(pid, done.clone()));
    assert_eq!(fake.read_exit(&job.exit_file()).unwrap(), Some(done));
}

#[test]
fn the_fake_can_drop_a_release_or_lose_it_on_the_way() {
    let never_ran = |fake: &FakeSpawner, job: &Job| {
        let record = fake.read_exit(&job.exit_file()).unwrap().unwrap();
        assert!(record.not_launched && record.exit_code.is_none());
        assert_eq!((fake.held(), fake.running()), (vec![], vec![]));
        assert_eq!(fake.releases(), []);
    };

    let (fake, job) = (FakeSpawner::new(), Job::new());
    drop(fake_hold(&fake, &job));
    never_ran(&fake, &job);

    let (fake, job) = (FakeSpawner::new(), Job::new());
    fake.set_next_release(FakeRelease::Never);
    fake_hold(&fake, &job).release(None).unwrap();
    never_ran(&fake, &job);

    let (fake, job) = (FakeSpawner::new(), Job::new());
    fake.set_next_release(FakeRelease::Lost);
    let held = fake_hold(&fake, &job);
    let pid = held.spawned.pid;
    let error = held.release(None).unwrap_err();
    assert!(matches!(error, HostError::MayHaveLaunched { .. }));
    assert_eq!(fake.running(), [pid]);
    assert_eq!(fake.read_exit(&job.exit_file()).unwrap(), None);
    fake_hold(&fake, &job).release(None).unwrap();
}
