use std::io;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, getpgrp, kill_process_group, waitid};
use rustix::termios::{tcgetpgrp, tcsetpgrp};

static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn remember(signal: i32) {
    let _ = SIGNAL.compare_exchange(0, signal, Ordering::Relaxed, Ordering::Relaxed);
}

/// `hangup` is for a command that must not end half-way when its terminal closes.
#[allow(unsafe_code)]
pub fn install(hangup: bool) -> io::Result<()> {
    // The handler runs asynchronously and touches only a lock-free atomic. Exec resets it in children.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = remember as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&raw mut action.sa_mask);
        let mut signals = vec![libc::SIGINT, libc::SIGTERM];
        let mut inherited: libc::sigaction = std::mem::zeroed();
        // `nohup` ignores the signal so that the command goes on.
        if hangup
            && libc::sigaction(libc::SIGHUP, std::ptr::null(), &raw mut inherited) == 0
            && inherited.sa_sigaction != libc::SIG_IGN
        {
            signals.push(libc::SIGHUP);
        }
        for signal in signals {
            if libc::sigaction(signal, &raw const action, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

pub fn check() -> Result<(), crate::Failure> {
    if pending().is_some() {
        return Err(crate::Failure::new(
            crate::ExitCode::Cancelled,
            "interrupted",
        ));
    }
    Ok(())
}

pub fn pending() -> Option<Signal> {
    match SIGNAL.load(Ordering::Relaxed) {
        libc::SIGINT => Some(Signal::INT),
        libc::SIGTERM => Some(Signal::TERM),
        libc::SIGHUP => Some(Signal::HUP),
        _ => None,
    }
}

#[allow(unsafe_code)]
pub fn wait_direct(child: &mut Child, grace: Duration) -> io::Result<ExitStatus> {
    let input = io::stdin();
    let caller = getpgrp();
    let group = Pid::from_child(child);
    if tcgetpgrp(&input) != Ok(caller) {
        return wait_group(child, grace, None);
    }
    // Ctrl-C reaches only the foreground group. A pipe reader there observes it even if the command ignores it.
    let observer = Command::new("/proc/self/exe")
        .arg("__tty_observer")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .process_group(group.as_raw_nonzero().get())
        .spawn()
        .inspect_err(|_| {
            let _ = signal_group(group, Signal::KILL);
            let _ = child.wait();
        })?;
    if tcsetpgrp(&input, group).is_err() {
        return wait_group(child, grace, Some(observer));
    }
    // A terminal read before the handoff can leave the new group stopped by SIGTTIN.
    let _ = kill_process_group(group, Signal::CONT);
    let status = wait_group(child, grace, Some(observer));
    // Reclaiming a terminal from the background would stop this single-threaded client.
    unsafe {
        libc::signal(libc::SIGTTOU, libc::SIG_IGN);
    }
    let _ = tcsetpgrp(&input, caller);
    status
}

fn exited(child: &Child) -> bool {
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    matches!(
        waitid(WaitId::Pid(Pid::from_child(child)), options),
        Ok(Some(_))
    )
}

fn wait_group(
    child: &mut Child,
    grace: Duration,
    mut observer: Option<Child>,
) -> io::Result<ExitStatus> {
    while pending().is_none() && !exited(child) && !observer.as_ref().is_some_and(exited) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let terminal_interrupt = if let Some(reader) = &mut observer {
        reader.wait()?.signal() == Some(libc::SIGINT)
    } else {
        false
    };
    if terminal_interrupt {
        remember(libc::SIGINT);
    }
    if let Some(signal) = pending() {
        // Keep the leader unreaped until the final signal so its group id cannot be reused.
        let group = Pid::from_child(child);
        if !terminal_interrupt {
            signal_group(group, signal)?;
        }
        let started = Instant::now();
        let host = airspace_host::LinuxHost::new()?;
        let session = rustix::process::getsid(None)?
            .as_raw_nonzero()
            .get()
            .cast_unsigned();
        while started.elapsed() < grace {
            if exited(child) && matches!(host.group_active(session, child.id()), Ok(false)) {
                return child.wait();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        signal_group(group, Signal::KILL)?;
    }
    child.wait()
}

fn signal_group(group: Pid, signal: Signal) -> io::Result<()> {
    match kill_process_group(group, signal) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}
