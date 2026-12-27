use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use airspace_model::CpuList;
use rustix::fs::Access;
use rustix::io::Errno;
use rustix::net::sockopt::{Timeout, set_socket_timeout};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use rustix::time::{ClockId, clock_gettime};
use serde::{Deserialize, Deserializer, Serialize};

use crate::capture::{ExportSlot, Exports, Relay, Sink};
use crate::output_log::CHUNK;
use crate::protected::ProtectedFile;
use crate::shim::{self, EXIT_INTERNAL, inherited};
use crate::spawn::cpu_set_for;
use crate::traits::{Capture, HeldRequest, HostError, JobStdio, Spawned};

pub(crate) const HELD_ARG: &str = "--held";
pub(crate) const HELD_RUN_ARG: &str = "--held-run";
pub(crate) const CONTROL_FD: RawFd = 3;
/// The kernel's limit for one message.
const MAX_DESCRIPTORS: usize = 253;
/// Bounds how long a shim that is stopped can hold up its caller.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// A shim that waits to be released. Dropping it launches nothing: the shim then records that the
/// command was not launched.
pub struct HeldShim {
    pub spawned: Spawned,
    release: Box<dyn FnOnce(Option<u64>) -> Result<(), HostError> + Send>,
}

impl HeldShim {
    /// For a [`Spawner`](crate::Spawner) of its own kind. A shim dropped without `release` must not
    /// run its command.
    pub fn new(
        spawned: Spawned,
        release: impl FnOnce(Option<u64>) -> Result<(), HostError> + Send + 'static,
    ) -> Self {
        Self {
            spawned,
            release: Box::new(release),
        }
    }

    /// Lets the shim run its command, unless it reads this later than `not_after_boot_ms`
    /// milliseconds on `CLOCK_BOOTTIME`. The only error is [`HostError::MayHaveLaunched`].
    pub fn release(self, not_after_boot_ms: Option<u64>) -> Result<(), HostError> {
        (self.release)(not_after_boot_ms)
    }
}

impl fmt::Debug for HeldShim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeldShim")
            .field("spawned", &self.spawned)
            .finish_non_exhaustive()
    }
}

impl HeldRequest {
    /// Makes the shim keep the command's stdout in `slot` of `file`, and nowhere else. The slot is
    /// complete before the exit record of a success is written. More than 64 KiB, or a slot that
    /// cannot be written, makes the record a failure that says `output_lost`.
    pub fn keep_stdout(&mut self, file: &ProtectedFile, slot: u32) -> Result<(), HostError> {
        if self.capture.is_some() || matches!(self.spawn.stdio, JobStdio::CappedLog { .. }) {
            return Err(HostError::InvalidRequest(
                "a launch cannot keep its stdout in both a log and a slot".into(),
            ));
        }
        let described = ExportSlot::describe(file, slot)
            .map_err(|err| HostError::io("the slot for a command's stdout", err))?;
        // First, because that is where the shim looks for them.
        self.extra.splice(0..0, described);
        Ok(())
    }
}

/// What a held shim runs. It has no `Debug`, because the environment holds secrets.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LaunchRecord {
    pub(crate) command: String,
    pub(crate) cwd: PathBuf,
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) exit_file: PathBuf,
    /// Whether the first descriptor is the `cgroup.procs` of the command's group.
    pub(crate) group: bool,
    pub(crate) affinity: Option<CpuList>,
    pub(crate) capture: Option<Capture>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) capped_log: Option<CappedLog>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CappedLog {
    pub(crate) path: PathBuf,
    pub(crate) max_bytes: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseFrame {
    release: Release,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    #[serde(deserialize_with = "stated")]
    not_after_boot_ms: Option<u64>,
}

/// Without this a frame that leaves the deadline out would mean one without a deadline.
fn stated<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    Option::deserialize(deserializer)
}

pub(crate) fn encode_launch(
    record: &LaunchRecord,
    descriptors: usize,
) -> Result<Vec<u8>, HostError> {
    if descriptors > MAX_DESCRIPTORS {
        return Err(HostError::InvalidRequest(format!(
            "{descriptors} descriptors for one launch; at most {MAX_DESCRIPTORS} can be sent"
        )));
    }
    encode(record)
        .map_err(|err| HostError::InvalidRequest(format!("cannot describe the launch: {err}")))
}

pub(crate) fn encode_argv(argv: &[String]) -> Result<Vec<u8>, HostError> {
    let run = argv
        .split_first()
        .ok_or_else(|| HostError::InvalidRequest("the run has no program".into()))?;
    encode(&run).map_err(|err| {
        HostError::InvalidRequest(format!("cannot describe the run's arguments: {err}"))
    })
}

pub(crate) fn send_launch(
    control: &OwnedFd,
    frame: &[u8],
    descriptors: &[BorrowedFd<'_>],
    argv: Option<&[u8]>,
) -> io::Result<()> {
    set_socket_timeout(control, Timeout::Send, Some(SEND_TIMEOUT))?;
    send(control, frame, descriptors)?;
    // A separate frame keeps the launch record readable by older daemons.
    if let Some(argv) = argv {
        send(control, argv, &[])?;
    }
    Ok(())
}

pub(crate) fn send_release(control: &OwnedFd, not_after_boot_ms: Option<u64>) -> io::Result<()> {
    let frame = encode(&ReleaseFrame {
        release: Release { not_after_boot_ms },
    })?;
    send(control, &frame, &[])
}

fn encode(message: &impl Serialize) -> io::Result<Vec<u8>> {
    let json = serde_json::to_vec(message)?;
    let length = u32::try_from(json.len()).map_err(|_| io::ErrorKind::FileTooLarge)?;
    Ok([&length.to_le_bytes()[..], &json].concat())
}

fn send(socket: &OwnedFd, mut bytes: &[u8], mut fds: &[BorrowedFd<'_>]) -> io::Result<()> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_DESCRIPTORS))];
    while !bytes.is_empty() {
        let mut control = SendAncillaryBuffer::new(&mut space);
        if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let data = [IoSlice::new(bytes)];
        match sendmsg(socket, &data, &mut control, SendFlags::NOSIGNAL) {
            Ok(sent) => {
                bytes = &bytes[sent..];
                fds = &[];
            }
            Err(Errno::INTR) => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

/// Reads one frame and no byte after it. The body grows as it arrives, so a wrong length costs no
/// memory.
fn receive(socket: &OwnedFd) -> io::Result<(Vec<u8>, Vec<OwnedFd>)> {
    let mut fds = Vec::new();
    let mut length = Vec::new();
    receive_exactly(socket, size_of::<u32>(), &mut length, &mut fds)?;
    let length = <[u8; 4]>::try_from(length.as_slice()).map_err(|_| io::ErrorKind::InvalidData)?;
    let length =
        usize::try_from(u32::from_le_bytes(length)).map_err(|_| io::ErrorKind::InvalidData)?;
    let mut body = Vec::new();
    receive_exactly(socket, length, &mut body, &mut fds)?;
    Ok((body, fds))
}

fn receive_exactly(
    socket: &OwnedFd,
    count: usize,
    bytes: &mut Vec<u8>,
    fds: &mut Vec<OwnedFd>,
) -> io::Result<()> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_DESCRIPTORS))];
    while bytes.len() < count {
        let start = bytes.len();
        bytes.resize(count.min(start + CHUNK), 0);
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let received = rustix::io::retry_on_intr(|| {
            recvmsg(
                socket,
                &mut [IoSliceMut::new(&mut bytes[start..])],
                &mut control,
                RecvFlags::CMSG_CLOEXEC,
            )
        })?;
        bytes.truncate(start + received.bytes);
        for message in control.drain() {
            if let RecvAncillaryMessage::ScmRights(rights) = message {
                fds.extend(rights);
            }
        }
        if received.flags.contains(ReturnFlags::CTRUNC) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if received.bytes == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok(())
}

pub(crate) fn held_main(direct: bool) -> i32 {
    let received = inherited(CONTROL_FD).and_then(|control| {
        let (json, descriptors) = receive(&control)?;
        // The parser's own message could quote a value of the environment.
        let record = serde_json::from_slice::<LaunchRecord>(&json)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "malformed launch record"))?;
        let run = direct.then(|| receive_argv(&control)).transpose()?;
        Ok((control, record, descriptors, run))
    });
    let (control, record, descriptors, run) = match received {
        Ok(received) => received,
        Err(err) => {
            eprintln!("airspace shim: cannot read what to launch: {err}");
            return EXIT_INTERNAL;
        }
    };
    let mut descriptors = descriptors.into_iter();
    let group = record.group.then(|| descriptors.next());
    let extra: Vec<OwnedFd> = descriptors.collect();
    let sink = match (&record.capture, &record.capped_log) {
        (Some(capture), _) => Some(Sink::Log(Relay::open(capture).into())),
        (None, Some(log)) => Some(Sink::Log(
            Relay::open_merged(&log.path, log.max_bytes).into(),
        )),
        (None, None) => ExportSlot::find(&extra).map(|slot| Sink::Slot(Exports::open(slot))),
    };
    let released = !matches!(group, Some(None)) && wait_for_release(control);
    if !released {
        drop(sink);
        return shim::unreleased(&record.exit_file);
    }
    launch(record, group.flatten(), sink, run)
}

fn receive_argv(control: &OwnedFd) -> io::Result<(String, Vec<String>)> {
    let (json, _) = receive(control)?;
    serde_json::from_slice(&json)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "malformed run arguments"))
}

/// Takes the control socket, so that it is closed before the command starts.
fn wait_for_release(control: OwnedFd) -> bool {
    let received = receive(&control);
    drop(control);
    let Ok((json, _)) = received else {
        return false;
    };
    let Ok(ReleaseFrame { release }) = serde_json::from_slice(&json) else {
        return false;
    };
    release
        .not_after_boot_ms
        .is_none_or(|deadline| boot_ms() <= deadline)
}

fn boot_ms() -> u64 {
    let now = clock_gettime(ClockId::Boottime);
    let seconds = u64::try_from(now.tv_sec).unwrap_or(0);
    let nanos = u64::try_from(now.tv_nsec).unwrap_or(0);
    seconds * 1000 + nanos / 1_000_000
}

fn launch(
    record: LaunchRecord,
    group: Option<OwnedFd>,
    sink: Option<Sink>,
    run: Option<(String, Vec<String>)>,
) -> i32 {
    let LaunchRecord {
        command,
        cwd,
        env,
        mut exit_file,
        affinity,
        ..
    } = record;
    if let Err(err) = affinity.as_ref().map_or(Ok(()), pin) {
        return shim::not_started(
            &exit_file,
            sink,
            "cannot use the job's CPUs",
            &err,
            run.is_some(),
        );
    }
    let cwd_check = if run.is_some() {
        if !exit_file.is_absolute() {
            match std::path::absolute(&exit_file) {
                Ok(path) => exit_file = path,
                Err(err) => {
                    return shim::not_started(
                        &exit_file,
                        sink,
                        "cannot locate the exit record",
                        &err,
                        true,
                    );
                }
            }
        }
        std::env::set_current_dir(&cwd)
    } else {
        rustix::fs::access(&cwd, Access::EXEC_OK).map_err(io::Error::from)
    };
    if let Err(err) = cwd_check {
        let what = format!("cannot enter {}", cwd.display());
        return shim::not_started(&exit_file, sink, &what, &err, run.is_some());
    }
    let (mut child, program) = if let Some((program, args)) = run {
        let mut child = Command::new(&program);
        child.args(args);
        (child, Some(program))
    } else {
        let mut shell = Command::new("/bin/sh");
        shell.arg("-c").arg(command).current_dir(cwd);
        (shell, None)
    };
    child.env_clear().envs(env);
    shim::run(child, group, &exit_file, sink, program.as_deref())
}

fn pin(cpus: &CpuList) -> io::Result<()> {
    let set = cpu_set_for(cpus).map_err(io::Error::other)?;
    Ok(rustix::thread::sched_setaffinity(None, &set)?)
}

pub(crate) fn borrow_all<'a>(
    group: Option<&'a OwnedFd>,
    extra: &'a [OwnedFd],
) -> Vec<BorrowedFd<'a>> {
    group
        .into_iter()
        .chain(extra)
        .map(|fd| fd.as_fd())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{LaunchRecord, encode_launch};

    #[test]
    fn a_launch_without_a_log_cap_keeps_its_wire_format() {
        let previous = concat!(
            r#"{"command":"true","cwd":"/work","env":{},"exit_file":"/exit","#,
            r#""group":false,"affinity":null,"capture":null}"#,
        );
        let record: LaunchRecord = serde_json::from_str(previous).unwrap();
        let launch = encode_launch(&record, 0).unwrap();
        let previous_length = u32::try_from(previous.len()).unwrap();
        assert_eq!(&launch[..4], &previous_length.to_le_bytes());
        assert_eq!(&launch[4..], previous.as_bytes());
    }
}
