use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use airspace_engine::CallerInfo;
use airspace_proto::{
    GateFinishedSummary, LedgerRecordRef, MAX_LINE_BYTES, Message, Outcome, Request, RequestFrame,
    Response, ServerFacts, Severity, TruncatedGateResult, read_frame, server_hello_with,
    write_line,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::net::sockopt::socket_peercred;

use crate::dispatch::{Caller, Dispatched, EngineHandle, error_message};
use crate::fds::{recv_with_fds, send_descriptors};

// Bounds how long a silent peer can hold a connection thread before its request arrives.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const HANGUP_CHECK: Duration = Duration::from_millis(50);
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
// A client sends an option only when `hello` lists it, so a name belongs here once the daemon
// acts on that option.
pub(crate) const SUPPORTED_OPTIONS: &[&str] = &[
    "caller_env",
    "reason",
    "follow",
    "rejoin_ms",
    "parent_job",
    "limits",
];

struct Conn {
    stream: UnixStream,
    pending: Vec<u8>,
    fds: Option<[OwnedFd; 3]>,
}

pub(crate) fn serve(
    stream: UnixStream,
    handle: &EngineHandle,
    peer_uid: u32,
    ledger: &Path,
    facts: &ServerFacts,
) {
    let mut conn = Conn {
        stream,
        pending: Vec::new(),
        fds: None,
    };
    let cred = socket_peercred(&conn.stream).ok();
    let Some(cred) = cred.filter(|cred| cred.uid.as_raw() == peer_uid) else {
        let _ = conn.send(&error_message(
            "forbidden",
            "peer uid differs from the daemon's",
        ));
        return;
    };
    if conn.stream.set_read_timeout(Some(REQUEST_TIMEOUT)).is_err() {
        return;
    }
    let Some(hello) = conn.read_or_refuse() else {
        return;
    };
    let Message::Request(Request::Hello { proto, .. }) = hello.message else {
        let _ = conn.send(&error_message("bad_request", "expected hello"));
        return;
    };
    if hello.options.limits.is_some() {
        let _ = conn.send(&error_message(
            "bad_request",
            "limits are not supported here",
        ));
        return;
    }
    let reply = server_hello_with(proto, SERVER_VERSION, std::process::id(), facts.clone());
    let skew = matches!(reply, Message::Response(Response::Error { .. }));
    if conn.send(&reply).is_err() || skew {
        return;
    }
    let Some(RequestFrame {
        message: request,
        options,
    }) = conn.read_or_refuse()
    else {
        return;
    };
    let submission =
        matches!(&request, Message::Request(request) if request.submission_token().is_some());
    let info = CallerInfo {
        uid: Some(cred.uid.as_raw()),
        pid: u32::try_from(cred.pid.as_raw_nonzero().get()).ok(),
        client: Some("aspc".into()),
        reason: options.reason.clone(),
    };
    let fds = conn.fds.take();
    let dispatched = match handle.dispatch_with(Caller::Local, info, request, options, fds) {
        Ok(dispatched) => dispatched,
        Err(error) => {
            let _ = conn.send(&error_message(
                if submission {
                    "outcome_unknown"
                } else {
                    "internal"
                },
                error.to_string(),
            ));
            return;
        }
    };
    let finished = conn.stream_events(&dispatched, ledger);
    if let Some(attachment) = dispatched.attachment {
        if finished {
            handle.done(attachment);
        } else {
            handle.detach(attachment);
        }
    }
}

impl Conn {
    fn read_or_refuse(&mut self) -> Option<RequestFrame> {
        match self.read_message() {
            Ok(frame) => {
                let frame = frame?;
                let mut unsupported = frame.options.set_names();
                unsupported.retain(|name| !SUPPORTED_OPTIONS.contains(&name.as_str()));
                if unsupported.is_empty() {
                    return Some(frame);
                }
                let _ = self.send(&error_message(
                    "bad_request",
                    format!(
                        "the daemon does not support the option {}",
                        unsupported.join(", ")
                    ),
                ));
                None
            }
            Err(error) if error.kind() == ErrorKind::InvalidData => {
                let _ = self.send(&error_message("bad_request", error.to_string()));
                None
            }
            Err(_) => None,
        }
    }

    fn read_message(&mut self) -> io::Result<Option<RequestFrame>> {
        loop {
            if let Some(end) = self.pending.iter().position(|&byte| byte == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=end).collect();
                return read_frame(&mut line.as_slice());
            }
            if self.pending.len() >= MAX_LINE_BYTES {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "message exceeds the 1 MiB line limit",
                ));
            }
            let mut chunk = [0; 16 * 1024];
            let (read, fds) = recv_with_fds(self.stream.as_fd(), &mut chunk)?;
            if let Some(fds) = fds {
                if self.fds.is_some() {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "a connection carries one set of descriptors",
                    ));
                }
                self.fds = Some(fds);
            }
            if read == 0 {
                return if self.pending.is_empty() {
                    Ok(None)
                } else {
                    Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "unterminated message",
                    ))
                };
            }
            self.pending.extend_from_slice(&chunk[..read]);
        }
    }

    // True when the stream ended with its terminal or single reply, false when the client left.
    fn stream_events(&mut self, dispatched: &Dispatched, ledger: &Path) -> bool {
        loop {
            match dispatched.events.recv_timeout(HANGUP_CHECK) {
                Ok(message) => {
                    let terminal =
                        matches!(&message, Message::Response(reply) if reply.ends_follow());
                    let mut line = Vec::new();
                    if write_line(&mut line, &message).is_err() {
                        let detail = if matches!(&message, Message::Response(Response::Status(_))) {
                            "daemon reply exceeds the 1 MiB frame limit; read it in parts with \
                             `aspc status --json --section running|queued|gates|serial`"
                        } else {
                            "daemon reply exceeds the 1 MiB frame limit"
                        };
                        let Some(summary) = summarize(message, ledger) else {
                            let _ = self.send(&error_message("result_truncated", detail));
                            return false;
                        };
                        if self.send(&summary).is_err() {
                            return false;
                        }
                    } else if self.send_event(&message, &line, dispatched).is_err() {
                        return false;
                    }
                    if terminal {
                        return true;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if self.hung_up() {
                        return false;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return true,
            }
        }
    }

    // Only a full close counts: a client that shut down its writing half still reads events.
    fn hung_up(&self) -> bool {
        let mut fds = [PollFd::new(&self.stream, PollFlags::empty())];
        let now = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        poll(&mut fds, Some(&now)).is_ok()
            && fds[0].revents().intersects(PollFlags::HUP | PollFlags::ERR)
    }

    fn send_event(
        &self,
        message: &Message,
        line: &[u8],
        dispatched: &Dispatched,
    ) -> io::Result<()> {
        if !matches!(message, Message::Response(Response::Output { .. })) {
            return send_descriptors(&self.stream, line, &[]);
        }
        let files = dispatched.files.as_ref();
        let files = files.and_then(|files| files.try_recv().ok());
        let files = files.ok_or_else(|| io::Error::other("an output event without its files"))?;
        let fds = [Some(&files.log), Some(&files.index), files.input.as_ref()];
        let fds: Vec<_> = fds.into_iter().flatten().map(AsFd::as_fd).collect();
        send_descriptors(&self.stream, line, &fds)
    }

    fn send(&self, message: &Message) -> io::Result<()> {
        let mut line = Vec::new();
        write_line(&mut line, message)?;
        send_descriptors(&self.stream, &line, &[])
    }
}

fn summarize(message: Message, ledger: &Path) -> Option<Message> {
    let Message::Response(response) = message else {
        return None;
    };
    let response = match response {
        Response::GateFinished { id, mut result } => {
            let step_failed = result
                .steps
                .iter()
                .any(|step| matches!(step.outcome, Outcome::Failed | Outcome::Skipped));
            let lint_error = if step_failed {
                None
            } else {
                result
                    .lint
                    .iter_mut()
                    .find(|finding| finding.severity == Severity::Error)
                    .map(|finding| {
                        shorten(&mut finding.path);
                        shorten(&mut finding.rule);
                        shorten(&mut finding.message);
                        finding.clone()
                    })
            };
            result.steps.clear();
            result.serial_proposals.clear();
            result.resource_interruptions.clear();
            result.lint = lint_error.into_iter().collect();
            shorten(&mut result.repo);
            shorten(&mut result.gate);
            Response::GateFinishedSummary(GateFinishedSummary {
                result: TruncatedGateResult {
                    summary: result,
                    ledger_record: LedgerRecordRef {
                        path: ledger.display().to_string(),
                        id: id.clone(),
                    },
                },
                id,
            })
        }
        mut response @ Response::RunFinished { .. } => {
            let Response::RunFinished { id, reason, .. } = &mut response else {
                unreachable!()
            };
            *reason = Some(format!(
                "result details omitted; request_finished {id} in {}",
                ledger.display()
            ));
            response
        }
        Response::Error { code, mut message } => {
            shorten(&mut message);
            Response::Error { code, message }
        }
        mut response @ Response::Shard { .. } => {
            let Response::Shard {
                step,
                units,
                log,
                reason,
                ..
            } = &mut response
            else {
                unreachable!()
            };
            shorten(step);
            units.clear();
            shorten(log);
            *reason = Some("event details omitted due to the 1 MiB frame limit".into());
            response
        }
        _ => return None,
    };
    Some(Message::Response(response))
}

fn shorten(text: &mut String) {
    if let Some((end, _)) = text.char_indices().nth(1024) {
        text.truncate(end);
        text.push('…');
    }
}
