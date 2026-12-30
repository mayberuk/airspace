use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io;
use std::mem::ManuallyDrop;
use std::net::{Ipv4Addr, TcpListener};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};

#[cfg(target_os = "linux")]
use airspace_model::CpuList;
use rustix::io::FdFlags;
use rustix::net::{AddressFamily, SocketFlags, SocketType};
use rustix::process::{Pid, Resource, Rlimit, getrlimit, setrlimit};
#[cfg(target_os = "linux")]
use rustix::thread::CpuSet;

use crate::LinuxHost;
use crate::held::{
    CONTROL_FD, CappedLog, HELD_ARG, HELD_RUN_ARG, HeldShim, LaunchRecord, borrow_all, encode_argv,
    encode_launch, send_launch, send_release,
};
use crate::shim::group_arg;
use crate::traits::{
    ExitRecord, HeldRequest, HostError, HostProbe, JobStdio, PortProbe, Signal, SpawnRequest,
    Spawned, Spawner,
};

/// The soft limit this process had before [`raise_file_limit`] first changed it.
static STARTING_FILE_LIMIT: OnceLock<u64> = OnceLock::new();

/// The open-file limits of a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileLimit {
    pub soft: u64,
    pub hard: u64,
}

/// Raises this process's soft open-file limit to `at_least`, or to the hard limit if that is
/// lower, and returns the pair it replaced. Every command this crate starts afterwards gets the
/// first soft limit back.
pub fn raise_file_limit(at_least: u64) -> Result<FileLimit, HostError> {
    let current = getrlimit(Resource::Nofile);
    let old = FileLimit {
        soft: current.current.unwrap_or(u64::MAX),
        hard: current.maximum.unwrap_or(u64::MAX),
    };
    // Recorded before the change, so that no launch can see the raised limit without it.
    STARTING_FILE_LIMIT.get_or_init(|| old.soft);
    let raised = Rlimit {
        current: Some(at_least.min(old.hard).max(old.soft)),
        maximum: current.maximum,
    };
    setrlimit(Resource::Nofile, raised)
        .map_err(|err| HostError::io("open-file limit", err.into()))?;
    Ok(old)
}

/// For a program the daemon runs for itself: it gets the starting soft open-file limit and not
/// the daemon's `NOTIFY_SOCKET`.
pub fn prepare_helper(command: &mut Command) {
    command.env_remove("NOTIFY_SOCKET");
    keep_starting_file_limit(command);
}

/// Puts the starting soft limit back in a child before exec, for programs that use `select`.
#[allow(unsafe_code)]
pub(crate) fn keep_starting_file_limit(command: &mut Command) {
    let Some(&soft) = STARTING_FILE_LIMIT.get() else {
        return;
    };
    // SAFETY: the closure runs between fork and exec and makes only raw system calls.
    unsafe {
        command.pre_exec(move || {
            let limit = Rlimit {
                current: Some(soft),
                maximum: getrlimit(Resource::Nofile).maximum,
            };
            Ok(setrlimit(Resource::Nofile, limit)?)
        });
    }
}

impl Spawner for LinuxHost {
    fn spawn(&self, request: SpawnRequest) -> Result<Spawned, HostError> {
        self.reap();
        let SpawnRequest {
            command,
            cwd,
            env,
            stdio,
            exit_file,
            affinity,
            cgroup_procs,
            shim_procs,
        } = request;
        #[cfg(target_os = "linux")]
        let cpu_set = affinity.as_ref().map(cpu_set_for).transpose()?;
        #[cfg(not(target_os = "linux"))]
        let _ = affinity;
        let (stdin, stdout, stderr) = job_stdio(stdio)?;

        let mut command_line = Command::new(&self.shim.program);
        command_line.args(&self.shim.args);
        if let Some(procs) = &cgroup_procs {
            command_line.arg(group_arg(procs.as_raw_fd()));
        }
        command_line
            .arg(&exit_file)
            .arg(&command)
            .current_dir(&cwd)
            .env_clear()
            .envs(&env)
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr);
        place_in_session(
            &mut command_line,
            #[cfg(target_os = "linux")]
            cpu_set,
            shim_procs.filter(|_| cgroup_procs.is_some()),
            cgroup_procs,
            None,
        );
        self.start_shim(command_line)
    }

    fn hold(&self, request: HeldRequest) -> Result<HeldShim, HostError> {
        self.hold_inner(request, None)
    }

    fn hold_run(&self, request: HeldRequest, argv: &[String]) -> Result<HeldShim, HostError> {
        self.hold_inner(request, Some(argv))
    }

    fn signal_session(&self, sid: u32, signal: Signal) -> Result<usize, HostError> {
        if sid == 0 {
            return Err(HostError::InvalidRequest("session id 0".into()));
        }
        let groups: BTreeSet<u32> = self
            .procfs
            .session_members(sid)?
            .into_iter()
            .map(|(_, stat)| stat.pgrp)
            .filter(|&pgrp| pgrp != sid && pgrp != 0)
            .collect();
        let mut signalled = 0;
        for pgrp in groups {
            let Some(pid) = i32::try_from(pgrp).ok().and_then(Pid::from_raw) else {
                continue;
            };
            match rustix::process::kill_process_group(pid, signal) {
                Ok(()) => signalled += 1,
                Err(rustix::io::Errno::SRCH) => {}
                Err(err) => {
                    return Err(HostError::InvalidRequest(format!(
                        "signal process group {pgrp}: {err}"
                    )));
                }
            }
        }
        Ok(signalled)
    }

    fn read_exit(&self, exit_file: &Path) -> Result<Option<ExitRecord>, HostError> {
        self.reap();
        match fs::read(exit_file) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|err| HostError::parse(exit_file, err.to_string())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(HostError::io(exit_file, err)),
        }
    }

    fn end_signal(&self, pid: u32) -> Option<OwnedFd> {
        crate::capture::end_of(pid)
    }
}

impl LinuxHost {
    fn hold_inner(
        &self,
        request: HeldRequest,
        argv: Option<&[String]>,
    ) -> Result<HeldShim, HostError> {
        self.reap();
        let HeldRequest {
            spawn,
            capture,
            extra,
        } = request;
        let SpawnRequest {
            command,
            cwd,
            env,
            stdio,
            exit_file,
            affinity,
            cgroup_procs,
            shim_procs,
        } = spawn;
        #[cfg(target_os = "linux")]
        affinity.as_ref().map(cpu_set_for).transpose()?;
        let capped_log = match &stdio {
            JobStdio::CappedLog { path, max_bytes } => Some(CappedLog {
                path: path.clone(),
                max_bytes: *max_bytes,
            }),
            _ => None,
        };
        if capture.is_some() && !matches!(stdio, JobStdio::Log(_)) {
            return Err(HostError::InvalidRequest(
                "capturing output requires ordinary log stdio".into(),
            ));
        }
        let record = LaunchRecord {
            command,
            cwd,
            env,
            exit_file,
            group: cgroup_procs.is_some(),
            affinity,
            capture,
            capped_log,
        };
        let descriptors = borrow_all(cgroup_procs.as_deref(), &extra);
        let launch = encode_launch(&record, descriptors.len())?;
        let argv = argv.map(encode_argv).transpose()?;
        let (stdin, stdout, stderr) = if record.capture.is_some() || record.capped_log.is_some() {
            (Stdio::null(), Stdio::null(), Stdio::null())
        } else {
            job_stdio(stdio)?
        };
        let (control, theirs) =
            control_sockets().map_err(|err| HostError::io("control socket", err))?;

        let mut command_line = Command::new(&self.shim.program);
        command_line
            .args(&self.shim.args)
            .arg(if argv.is_some() {
                HELD_RUN_ARG
            } else {
                HELD_ARG
            })
            .env_clear()
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr);
        place_in_session(
            &mut command_line,
            #[cfg(target_os = "linux")]
            None,
            shim_procs.filter(|_| record.group),
            None,
            Some(theirs),
        );
        let spawned = self.start_shim(command_line)?;
        send_launch(&control, &launch, &descriptors, argv.as_deref())
            .map_err(|err| HostError::io("control socket", err))?;
        let pid = spawned.pid;
        Ok(HeldShim::new(spawned, move |not_after_boot_ms| {
            send_release(&control, not_after_boot_ms)
                .map_err(|source| HostError::MayHaveLaunched { pid, source })
        }))
    }

    /// Takes the command so that its descriptors are closed here as soon as the shim has them.
    fn start_shim(&self, mut command_line: Command) -> Result<Spawned, HostError> {
        let child = command_line
            .spawn()
            .map_err(|err| HostError::io(&self.shim.program, err))?;
        let pid = child.id();
        self.children
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(child);
        let start_token = self.start_token(pid)?.ok_or_else(|| {
            HostError::InvalidRequest(format!("shim {pid} vanished before it could be identified"))
        })?;
        Ok(Spawned { pid, start_token })
    }
}

/// The caller's end and the shim's. The shim's takes the number it will have there when that is
/// free, because the standard library could otherwise use it to report a failed start, and moving
/// the socket onto it would lose that report.
fn control_sockets() -> io::Result<(OwnedFd, OwnedFd)> {
    let (ours, theirs) = rustix::net::socketpair(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )?;
    let theirs = rustix::io::fcntl_dupfd_cloexec(&theirs, CONTROL_FD)?;
    Ok((ours, theirs))
}

impl PortProbe for LinuxHost {
    fn is_free(&self, port: u16) -> bool {
        port != 0 && TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).is_ok()
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn cpu_set_for(list: &CpuList) -> Result<CpuSet, HostError> {
    let mut set = CpuSet::new();
    let mut any = false;
    for cpu in list.iter() {
        let index = usize::try_from(cpu).unwrap_or(usize::MAX);
        if index >= CpuSet::MAX_CPU {
            return Err(HostError::InvalidRequest(format!(
                "CPU {cpu} is beyond the affinity mask"
            )));
        }
        set.set(index);
        any = true;
    }
    if any {
        Ok(set)
    } else {
        Err(HostError::InvalidRequest("empty CPU affinity".into()))
    }
}

fn job_stdio(stdio: JobStdio) -> Result<(Stdio, Stdio, Stdio), HostError> {
    match stdio {
        JobStdio::Log(path) => {
            let log = OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .open(&path)
                .map_err(|err| HostError::io(&path, err))?;
            let second = log.try_clone().map_err(|err| HostError::io(&path, err))?;
            Ok((Stdio::null(), Stdio::from(log), Stdio::from(second)))
        }
        JobStdio::CappedLog { .. } => Err(HostError::InvalidRequest(
            "a capped log requires a held launch".into(),
        )),
        JobStdio::Handed {
            stdin,
            stdout,
            stderr,
        } => Ok((stdin.into(), stdout.into(), stderr.into())),
    }
}

#[allow(unsafe_code)]
fn place_in_session(
    command: &mut Command,
    #[cfg(target_os = "linux")] cpu_set: Option<CpuSet>,
    shim_procs: Option<Arc<OwnedFd>>,
    command_procs: Option<Arc<OwnedFd>>,
    control: Option<OwnedFd>,
) {
    // SAFETY: the closure runs in the forked child before exec, where only async-signal-safe
    // work is allowed: it makes raw system calls on values built before the fork and never
    // allocates (errno converts to io::Error without allocation). The number for the control
    // socket is only wrapped to name it, and never closed through that.
    unsafe {
        command.pre_exec(move || {
            if let Some(fd) = &shim_procs {
                rustix::io::write(fd, b"0")?;
            }
            // Only this child may pass the descriptor on, so the parent's copy keeps close-on-exec.
            if let Some(fd) = &command_procs {
                rustix::io::fcntl_setfd(fd, FdFlags::empty())?;
            }
            rustix::process::setsid()?;
            #[cfg(target_os = "linux")]
            if let Some(set) = &cpu_set {
                rustix::thread::sched_setaffinity(None, set)?;
            }
            // Last, because the number can belong to a descriptor used above.
            if let Some(fd) = &control {
                let mut target = ManuallyDrop::new(OwnedFd::from_raw_fd(CONTROL_FD));
                if fd.as_raw_fd() != CONTROL_FD {
                    rustix::io::dup2(fd, &mut target)?;
                }
                rustix::io::fcntl_setfd(&*target, FdFlags::empty())?;
            }
            Ok(())
        });
    }
    // After the closure above, whose descriptor numbers may be above the starting limit.
    keep_starting_file_limit(command);
}
