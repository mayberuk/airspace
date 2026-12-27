use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::IoSliceMut;
use std::mem::MaybeUninit;
use std::net::TcpListener;
use std::os::fd::{AsFd as _, IntoRawFd as _, OwnedFd};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

mod support;

use airspace_host::{
    Capture, ExitRecord, FdStore, HeldRequest, HostError, HostProbe, JobStdio, LinuxHost,
    PortProbe, ShimProgram, Signal, SpawnRequest, Spawned, Spawner, StoreFdError, Systemctl,
    UnitManager as _, raise_file_limit,
};
use airspace_model::CpuList;
use jiff::Timestamp;
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
use rustix::process::{Resource, getrlimit};

const SHIM_MARKER: &str = "__shim";

/// The test binary doubles as the shim: run with only this test selected, it hands the
/// arguments after the marker to `shim_main` and exits with its status. libtest's own banner
/// lands in the job's stdout, so log assertions look for lines rather than whole files.
#[test]
fn shim_entry() {
    let args: Vec<OsString> = std::env::args_os().collect();
    if let Some(at) = args.iter().position(|arg| arg == SHIM_MARKER) {
        std::process::exit(airspace_host::shim_main(args[at + 1..].iter().cloned()));
    }
}

fn host() -> LinuxHost {
    let shim = ShimProgram {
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
    };
    LinuxHost::with_roots("/proc", "/sys", shim)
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

    fn exit_file(&self) -> PathBuf {
        self.dir.path().join("exit.json")
    }

    fn log(&self) -> PathBuf {
        self.dir.path().join("job.log")
    }

    fn request(&self, command: &str) -> SpawnRequest {
        SpawnRequest {
            command: command.into(),
            cwd: self.dir.path().to_path_buf(),
            env: BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]),
            stdio: JobStdio::Log(self.log()),
            exit_file: self.exit_file(),
            affinity: None,
            cgroup_procs: None,
            shim_procs: None,
        }
    }

    fn log_lines(&self) -> Vec<String> {
        fs::read_to_string(self.log())
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

fn wait_exit(host: &LinuxHost, exit_file: &Path) -> ExitRecord {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(record) = host.read_exit(exit_file).unwrap() {
            return record;
        }
        assert!(
            Instant::now() < deadline,
            "no exit record at {}",
            exit_file.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn run(command: &str) -> (Job, ExitRecord) {
    let host = host();
    let job = Job::new();
    host.spawn(job.request(command)).unwrap();
    let record = wait_exit(&host, &job.exit_file());
    (job, record)
}

fn proc_stat_field(pid: u32, field: usize) -> u64 {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let after = &text[text.rfind(')').unwrap() + 2..];
    after.split(' ').nth(field - 3).unwrap().parse().unwrap()
}

fn wait_for_job_process(host: &LinuxHost, sid: u32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while host.session_usage(sid).unwrap().processes < 2 {
        assert!(Instant::now() < deadline, "the command never started");
        thread::sleep(Duration::from_millis(10));
    }
}

fn limit_of_the_store_tool(dir: &Path) -> String {
    let (_folder, socket) = support::socket_path(&dir.join("notify.sock"));
    let receiver = UnixDatagram::bind(&socket).unwrap();
    // With no room for them the kernel closes the passed descriptors, which passes the barrier.
    thread::spawn(move || while receiver.recv(&mut [0; 512]).is_ok() {});
    let tool = dir.join("systemd-analyze");
    let seen = dir.join("analyze.limit");
    let script = format!("#!/bin/sh\nulimit -Sn >'{}'\n", seen.display());
    fs::write(&tool, script).unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
    let store = FdStore::from_env(|name| match name {
        "NOTIFY_SOCKET" => Some(socket.clone().into()),
        "FDSTORE" => Some("8".into()),
        "PATH" => Some(dir.into()),
        _ => None,
    })
    .unwrap();
    let file = fs::File::open(&tool).unwrap();
    let stored = store.store("x", file.as_fd(), 1);
    assert!(matches!(stored, Err(StoreFdError::Refused)), "{stored:?}");
    fs::read_to_string(seen).unwrap().trim().to_owned()
}

#[test]
fn a_command_keeps_the_open_file_limit_the_daemon_was_started_with() {
    const NAME: &str = "a_command_keeps_the_open_file_limit_the_daemon_was_started_with";
    const CHILD: &str = "AIRSPACE_FILE_LIMIT_CHILD";
    // The limit belongs to the whole process, so it is changed in one of its own.
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", r#"ulimit -Sn 512 && exec "$@""#, "sh"])
            .arg(std::env::current_exe().unwrap())
            .args([NAME, "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && text.contains("child ran"),
            "{text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let limit = || getrlimit(Resource::Nofile);
    let hard = limit().maximum.unwrap();
    assert!(
        hard > 4096,
        "a hard limit of {hard} leaves nothing to raise"
    );

    let old = raise_file_limit(1024).unwrap();
    assert_eq!((old.soft, old.hard), (512, hard));
    assert_eq!(limit().current, Some(1024));
    let old = raise_file_limit(4096).unwrap();
    assert_eq!((old.soft, old.hard), (1024, hard));
    assert_eq!(limit().current, Some(4096));
    raise_file_limit(600).unwrap();
    assert_eq!(limit().current, Some(4096), "the limit was lowered");

    let host = host();
    let script = "echo soft=$(ulimit -Sn) hard=$(ulimit -Hn)";
    let expected = format!("soft=512 hard={hard}");
    let spawned = Job::new();
    host.spawn(spawned.request(script)).unwrap();
    wait_exit(&host, &spawned.exit_file());
    assert!(
        spawned.log_lines().contains(&expected),
        "spawn: {:?}",
        spawned.log_lines()
    );

    let held = Job::new();
    let shim = host
        .hold(HeldRequest {
            spawn: held.request(script),
            capture: None,
            extra: Vec::new(),
        })
        .unwrap();
    shim.release(None).unwrap();
    wait_exit(&host, &held.exit_file());
    assert!(
        held.log_lines().contains(&expected),
        "hold: {:?}",
        held.log_lines()
    );

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("systemctl");
    fs::write(&script, "ulimit -Sn >\"$0.limit\"\n").unwrap();
    let manager = Systemctl::with_program("/bin/sh", vec![script.into()], Duration::from_secs(10));
    manager.start("x.service").unwrap();
    let seen = fs::read_to_string(dir.path().join("systemctl.limit")).unwrap();
    assert_eq!(seen.trim(), "512", "systemctl");
    assert_eq!(
        limit_of_the_store_tool(dir.path()),
        "512",
        "systemd-analyze"
    );

    let old = raise_file_limit(u64::MAX).unwrap();
    assert_eq!((old.soft, old.hard), (4096, hard));
    assert_eq!(limit().current, Some(hard), "past the hard limit");
    println!("child ran");
}

#[test]
fn exit_3_is_recorded_as_exit_code_3() {
    let before = Timestamp::now();
    let (_job, record) = run("exit 3");
    assert_eq!(record.exit_code, Some(3));
    assert_eq!(record.signal, None);
    assert!(record.ended_at >= before && record.ended_at <= Timestamp::now());
}

#[test]
fn true_false_and_the_largest_status_are_recorded_exactly() {
    assert_eq!(run("true").1.exit_code, Some(0));
    assert_eq!(run("false").1.exit_code, Some(1));
    assert_eq!(run("exit 255").1.exit_code, Some(255));
}

#[test]
fn a_command_that_is_not_found_is_recorded_as_127() {
    let (_job, record) = run("airspace-no-such-command-x9");
    assert_eq!(record.exit_code, Some(127));
    assert_eq!(record.signal, None);
}

#[test]
fn the_exit_record_replaces_the_file_by_rename_and_leaves_no_temporary() {
    let host = host();
    let job = Job::new();
    fs::write(job.exit_file(), "stale").unwrap();
    let observer = job.dir.path().join("observer");
    fs::hard_link(job.exit_file(), &observer).unwrap();
    host.spawn(job.request("exit 3")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let record = loop {
        if let Ok(record) = host.read_exit(&job.exit_file()) {
            break record.unwrap();
        }
        assert!(Instant::now() < deadline, "exit file never became a record");
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(record.exit_code, Some(3));
    assert_eq!(fs::read_to_string(&observer).unwrap(), "stale");
    let mut names: Vec<String> = fs::read_dir(job.dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["exit.json", "job.log", "observer"]);
    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(job.exit_file()).unwrap()).unwrap();
    assert_eq!(raw["exit_code"], 3);
    assert!(raw["signal"].is_null());
}

#[test]
fn killing_the_session_records_the_signal_and_no_exit_code() {
    let host = host();
    let job = Job::new();
    let Spawned { pid, .. } = host.spawn(job.request("sleep 30")).unwrap();
    thread::sleep(Duration::from_millis(100));
    wait_for_job_process(&host, pid);
    assert_eq!(host.signal_session(pid, Signal::TERM).unwrap(), 1);
    let record = wait_exit(&host, &job.exit_file());
    assert_eq!(record.signal, Some(15));
    assert_eq!(record.exit_code, None);
    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(job.exit_file()).unwrap()).unwrap();
    assert!(raw["exit_code"].is_null());
    assert_eq!(raw["signal"], 15);
}

#[test]
fn a_command_killed_by_sigkill_records_signal_9() {
    let (_job, record) = run("kill -KILL $$");
    assert_eq!(record.signal, Some(9));
    assert_eq!(record.exit_code, None);
}

#[test]
fn a_running_command_reports_a_resident_peak() {
    let (_job, record) = run("sleep 0.6");
    assert!(record.max_rss_kib > 0);
}

#[test]
fn the_start_token_matches_proc_and_the_shim_leads_its_session() {
    let host = host();
    let job = Job::new();
    let spawned = host.spawn(job.request("sleep 30")).unwrap();
    let pid = spawned.pid;
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    assert_eq!(spawned.start_token.boot_id, boot_id.trim());
    assert_eq!(spawned.start_token.starttime, proc_stat_field(pid, 22));
    assert_eq!(
        host.start_token(pid).unwrap(),
        Some(spawned.start_token.clone())
    );
    assert_eq!(proc_stat_field(pid, 6), u64::from(pid));
    wait_for_job_process(&host, pid);
    host.signal_session(pid, Signal::KILL).unwrap();
    wait_exit(&host, &job.exit_file());
}

#[test]
fn the_environment_is_exactly_the_one_given_and_cwd_is_applied() {
    let job = Job::new();
    let host = host();
    let mut request = job.request(r#"echo "foo=$FOO home=${HOME-unset}"; pwd"#);
    request.env.insert("FOO".into(), "bar baz".into());
    host.spawn(request).unwrap();
    wait_exit(&host, &job.exit_file());
    let lines = job.log_lines();
    assert!(
        lines.contains(&"foo=bar baz home=unset".to_owned()),
        "{lines:?}"
    );
    let cwd = fs::canonicalize(job.dir.path()).unwrap();
    assert!(lines.contains(&cwd.display().to_string()), "{lines:?}");
}

#[test]
fn log_stdio_appends_stdout_and_stderr_and_reads_stdin_from_dev_null() {
    let job = Job::new();
    fs::write(job.log(), "earlier\n").unwrap();
    let host = host();
    host.spawn(job.request(r#"echo out; echo err >&2; read line; echo "read=$?""#))
        .unwrap();
    wait_exit(&host, &job.exit_file());
    let lines = job.log_lines();
    assert_eq!(lines.first().map(String::as_str), Some("earlier"));
    for expected in ["out", "err", "read=1"] {
        assert!(
            lines.contains(&expected.to_owned()),
            "{expected}: {lines:?}"
        );
    }
}

#[test]
fn handed_descriptors_carry_the_commands_stdio() {
    let job = Job::new();
    let input = job.dir.path().join("in");
    let output = job.dir.path().join("out");
    let errors = job.dir.path().join("err");
    fs::write(&input, "from caller\n").unwrap();
    let host = host();
    let mut request = job.request("read line; echo \"got $line\"; echo oops >&2");
    request.stdio = JobStdio::Handed {
        stdin: OwnedFd::from(File::open(&input).unwrap()),
        stdout: OwnedFd::from(File::create(&output).unwrap()),
        stderr: OwnedFd::from(File::create(&errors).unwrap()),
    };
    host.spawn(request).unwrap();
    wait_exit(&host, &job.exit_file());
    let out = fs::read_to_string(&output).unwrap();
    assert!(out.lines().any(|line| line == "got from caller"), "{out:?}");
    assert_eq!(fs::read_to_string(&errors).unwrap(), "oops\n");
}

#[test]
fn affinity_limits_the_command_to_the_given_cpus() {
    let allowed = rustix::thread::sched_getaffinity(None).unwrap();
    let cpu = (0..rustix::thread::CpuSet::MAX_CPU)
        .rfind(|&cpu| allowed.is_set(cpu))
        .unwrap();
    let job = Job::new();
    let host = host();
    let mut request = job.request("grep Cpus_allowed_list /proc/self/status");
    request.affinity = Some(CpuList::parse(&cpu.to_string()).unwrap());
    host.spawn(request).unwrap();
    wait_exit(&host, &job.exit_file());
    let expected = format!("Cpus_allowed_list:\t{cpu}");
    assert!(job.log_lines().contains(&expected), "{:?}", job.log_lines());
}

#[test]
fn an_empty_affinity_is_refused_before_anything_starts() {
    let job = Job::new();
    let mut request = job.request("true");
    request.affinity = Some(CpuList::parse("").unwrap());
    assert!(matches!(
        host().spawn(request),
        Err(HostError::InvalidRequest(_))
    ));
    assert!(!job.log().exists());
}

/// Stands in for a group's `cgroup.procs`: the kernel attaches the writer's pid to each message.
struct Group {
    written: UnixDatagram,
    procs: Arc<OwnedFd>,
}

impl Group {
    fn new() -> Self {
        let (written, procs) = UnixDatagram::pair().unwrap();
        written
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        rustix::net::sockopt::set_socket_passcred(&written, true).unwrap();
        Self {
            written,
            procs: Arc::new(procs.into()),
        }
    }

    /// The text of the next write and the pid that made it.
    fn next(&self) -> (String, u32) {
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmCredentials(1))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let mut bytes = [0; 64];
        let received = recvmsg(
            &self.written,
            &mut [IoSliceMut::new(&mut bytes)],
            &mut control,
            RecvFlags::empty(),
        )
        .unwrap();
        let pid = control
            .drain()
            .find_map(|message| match message {
                RecvAncillaryMessage::ScmCredentials(writer) => Some(writer.pid),
                _ => None,
            })
            .unwrap();
        (
            String::from_utf8(bytes[..received.bytes].to_vec()).unwrap(),
            u32::try_from(pid.as_raw_nonzero().get()).unwrap(),
        )
    }

    fn is_unused(&self) -> bool {
        self.written.set_nonblocking(true).unwrap();
        let empty = self.written.recv(&mut [0; 64]);
        empty.is_err_and(|err| err.kind() == std::io::ErrorKind::WouldBlock)
    }
}

/// An open file every write to which fails, as for a group that was removed.
fn broken_group() -> Arc<OwnedFd> {
    Arc::new(
        File::options()
            .write(true)
            .open("/dev/full")
            .unwrap()
            .into(),
    )
}

#[test]
fn cgroup_placement_writes_zero_to_the_procs_file_before_exec() {
    let (host, job) = (host(), Job::new());
    let (shims, leaf) = (Group::new(), Group::new());
    let mut request = job.request("echo shell=$$");
    request.cgroup_procs = Some(Arc::clone(&leaf.procs));
    request.shim_procs = Some(Arc::clone(&shims.procs));
    let shim = host.spawn(request).unwrap().pid;
    assert_eq!(wait_exit(&host, &job.exit_file()).exit_code, Some(0));

    assert_eq!(shims.next(), ("0".to_owned(), shim));
    let (text, command) = leaf.next();
    assert_eq!(text, "0");
    assert_ne!(command, shim);
    let lines = job.log_lines();
    assert!(lines.contains(&format!("shell={command}")), "{lines:?}");
    assert!(shims.is_unused() && leaf.is_unused());
}

#[test]
fn a_held_shim_waits_in_its_group_and_its_command_enters_the_other_on_release() {
    let (host, job) = (host(), Job::new());
    let (shims, leaf) = (Group::new(), Group::new());
    let mut spawn = job.request("echo shell=$$");
    spawn.cgroup_procs = Some(Arc::clone(&leaf.procs));
    spawn.shim_procs = Some(Arc::clone(&shims.procs));
    let held = host
        .hold(HeldRequest {
            spawn,
            capture: None,
            extra: Vec::new(),
        })
        .unwrap();
    let shim = held.spawned.pid;
    assert_eq!(shims.next(), ("0".to_owned(), shim));
    held.release(None).unwrap();
    assert_eq!(wait_exit(&host, &job.exit_file()).exit_code, Some(0));
    let (text, command) = leaf.next();
    assert_eq!(text, "0");
    assert_ne!(command, shim);
    let lines = job.log_lines();
    assert!(lines.contains(&format!("shell={command}")), "{lines:?}");
    assert!(shims.is_unused() && leaf.is_unused());
}

#[test]
fn a_held_command_that_cannot_enter_its_group_says_so_in_its_captured_output() {
    let (host, job) = (host(), Job::new());
    let mut spawn = job.request("touch ran");
    spawn.cgroup_procs = Some(broken_group());
    let index = job.dir.path().join("job.idx");
    let request = HeldRequest {
        spawn,
        capture: Some(Capture {
            log: job.log(),
            index: index.clone(),
            input: job.dir.path().join("input"),
            max_bytes: None,
        }),
        extra: Vec::new(),
    };
    host.hold(request).unwrap().release(None).unwrap();
    let record = wait_exit(&host, &job.exit_file());
    assert_eq!(
        (record.exit_code, record.signal, record.not_launched),
        (None, None, true)
    );
    assert!(!job.dir.path().join("ran").exists());
    let message = "airspace shim: cannot start /bin/sh in the command's group: No space left on \
                   device (os error 28)\n";
    assert_eq!(fs::read_to_string(job.log()).unwrap(), message);
    let mut stderr_to_the_end = vec![2, 0, 0, 0, 0, 0, 0, 0];
    stderr_to_the_end.extend((message.len() as u64).to_le_bytes());
    assert_eq!(fs::read(index).unwrap(), stderr_to_the_end);
}

#[test]
fn neither_the_running_command_nor_its_shim_keeps_a_group_open() {
    let (host, job) = (host(), Job::new());
    let [leaf, shims] = ["leaf.procs", "shims.procs"].map(|name| job.dir.path().join(name));
    let open = |path: &Path| Some(Arc::new(OwnedFd::from(File::create(path).unwrap())));
    let mut request = job.request("ls -l /proc/$$/fd /proc/$PPID/fd; echo listed");
    request.cgroup_procs = open(&leaf);
    request.shim_procs = open(&shims);
    host.spawn(request).unwrap();
    assert_eq!(wait_exit(&host, &job.exit_file()).exit_code, Some(0));
    let lines = job.log_lines();
    assert!(lines.contains(&"listed".to_owned()), "{lines:?}");
    assert!(
        lines.iter().any(|line| line.contains("job.log")),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|line| line.contains(".procs")),
        "{lines:?}"
    );
}

#[test]
fn a_command_that_cannot_enter_its_group_does_not_run_and_is_recorded_as_not_launched() {
    let (host, job) = (host(), Job::new());
    let shims = Group::new();
    let mut request = job.request("echo ran; touch ran");
    request.cgroup_procs = Some(broken_group());
    request.shim_procs = Some(Arc::clone(&shims.procs));
    host.spawn(request).unwrap();
    let record = wait_exit(&host, &job.exit_file());
    assert_eq!(
        (record.exit_code, record.signal, record.not_launched),
        (None, None, true)
    );
    assert!(!job.dir.path().join("ran").exists());
    let lines = job.log_lines();
    assert!(!lines.contains(&"ran".to_owned()), "{lines:?}");
    assert!(
        lines.contains(
            &"airspace shim: cannot start /bin/sh in the command's group: No space left on device \
              (os error 28)"
                .to_owned()
        ),
        "{lines:?}"
    );
}

#[test]
fn a_shim_that_cannot_enter_its_group_fails_the_spawn() {
    let job = Job::new();
    let leaf = Group::new();
    let mut request = job.request("touch ran");
    request.cgroup_procs = Some(Arc::clone(&leaf.procs));
    request.shim_procs = Some(broken_group());
    let error = host().spawn(request).unwrap_err();
    assert!(error.is_group_refusal(), "{error:?}");
    assert!(leaf.is_unused());
    assert!(!job.dir.path().join("ran").exists());
    assert!(!job.exit_file().exists());
}

#[test]
fn a_job_that_can_never_start_is_not_taken_for_a_refusal_by_its_group() {
    let job = Job::new();
    let (shims, leaf) = (Group::new(), Group::new());
    let mut request = job.request("touch ran");
    request.cwd = job.dir.path().join("missing");
    request.cgroup_procs = Some(Arc::clone(&leaf.procs));
    request.shim_procs = Some(Arc::clone(&shims.procs));
    let error = host().spawn(request).unwrap_err();
    assert!(matches!(error, HostError::Io { .. }), "{error:?}");
    assert!(!error.is_group_refusal());

    // The kernel takes at most 128 KiB in one argument, so the shell cannot be started.
    let procs = leaf.procs.try_clone().unwrap().into_raw_fd();
    let status = airspace_host::shim_main([
        OsString::from(format!("--group-fd={procs}")),
        job.exit_file().into(),
        "x".repeat(200 << 10).into(),
    ]);
    assert_eq!(status, 125);
    let record = host().read_exit(&job.exit_file()).unwrap().unwrap();
    assert_eq!(
        (record.exit_code, record.signal, record.not_launched),
        (Some(125), None, false)
    );
}

#[test]
fn an_exit_record_names_only_a_missing_launch_and_lost_output() {
    let old = r#"{"exit_code":0,"signal":null,"ended_at":"2026-01-02T03:04:05Z","max_rss_kib":7}"#;
    let mut record: ExitRecord = serde_json::from_str(old).unwrap();
    assert!(!record.not_launched && !record.output_lost);
    assert_eq!(serde_json::to_string(&record).unwrap(), old);
    record.not_launched = true;
    let written = serde_json::to_value(&record).unwrap();
    assert_eq!(written["not_launched"], true);
    assert!(written.get("output_lost").is_none());
    record.output_lost = true;
    let written = serde_json::to_value(&record).unwrap();
    assert_eq!(written["output_lost"], true);
}

#[test]
fn without_a_group_for_the_command_the_shim_stays_out_of_the_shims_group() {
    let (host, job) = (host(), Job::new());
    let shims = Group::new();
    let mut request = job.request("true");
    request.shim_procs = Some(Arc::clone(&shims.procs));
    host.spawn(request).unwrap();
    assert_eq!(wait_exit(&host, &job.exit_file()).exit_code, Some(0));
    assert!(shims.is_unused());
}

#[test]
fn a_shim_handed_an_unusable_descriptor_number_never_runs_the_command() {
    let job = Job::new();
    let ran = job.dir.path().join("ran");
    let command = format!("touch {}", ran.display());
    let shim = |group: &str| {
        airspace_host::shim_main([
            OsString::from(group),
            job.exit_file().into(),
            command.clone().into(),
        ])
    };
    let held_takes_no_arguments =
        airspace_host::shim_main(["--held".into(), job.exit_file().into_os_string()]);
    assert_eq!(held_takes_no_arguments, 64);
    for not_a_number in [
        "--group-fd=",
        "--group-fd=x",
        "--group-fd=1",
        "--group-fd=-3",
    ] {
        assert_eq!(shim(not_a_number), 64, "{not_a_number}");
        assert!(!job.exit_file().exists());
    }
    // Above any descriptor this process can have open.
    assert_eq!(shim("--group-fd=2000000000"), 125);
    let record = host().read_exit(&job.exit_file()).unwrap().unwrap();
    assert_eq!(
        (record.exit_code, record.signal, record.not_launched),
        (None, None, true)
    );
    assert!(!ran.exists());
}

#[test]
fn signalling_a_session_with_no_job_group_signals_nothing() {
    let host = host();
    let job = Job::new();
    let Spawned { pid, .. } = host.spawn(job.request("true")).unwrap();
    wait_exit(&host, &job.exit_file());
    assert_eq!(host.signal_session(pid, Signal::TERM).unwrap(), 0);
}

#[test]
fn a_port_with_a_listener_is_not_free() {
    let listener = TcpListener::bind("0.0.0.0:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    assert!(!host().is_free(port));
    assert!(!host().is_free(0));
}
