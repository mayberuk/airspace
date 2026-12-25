use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use airspace_decl::set_machine_key;
use airspace_engine::{CallerInfo, CallerKind};
use airspace_model::{parse_duration, parse_until};
use airspace_proto::{ExitCode, Message, Request, RequestOptions, Response, check_reason};
use airspace_store::{read_or_mint_token, token_path};
use jiff::ZonedDateTime;
use rustix::fs::{FlockOperation, flock};

use crate::cli::{HoldCommand, ReleaseCommand};
use crate::client::{self, Conn, Connect};
use crate::local::Backend;
use crate::{Ctx, Done, Failure, local};

/// Refuses a reason the daemon would not take, before anything is sent.
pub fn check(reason: Option<&str>) -> Result<(), Failure> {
    reason.map_or(Ok(()), |reason| {
        check_reason(reason).map_err(|error| Failure::usage(format!("--reason: {error}")))
    })
}

/// Sends a control with its reason, which a daemon that cannot record it is not given.
pub fn send_control(
    conn: &mut Conn,
    request: Request,
    reason: Option<String>,
) -> Result<Response, Failure> {
    if reason.is_some() && !conn.supports("reason") {
        eprintln!("aspc: this daemon cannot record a reason; it was not sent");
        return client::round_trip(conn, request);
    }
    if reason.is_none() {
        return client::round_trip(conn, request);
    }
    let options = RequestOptions {
        reason,
        ..RequestOptions::default()
    };
    conn.send_request(&request, &options)
        .map_err(|error| client::lost(&error))?;
    match conn.recv() {
        Ok(Some(Message::Response(response))) => Ok(response),
        Ok(_) => Err(Failure::new(
            ExitCode::OutcomeUnknown,
            "daemon closed the connection without a reply",
        )),
        Err(error) => Err(client::lost(&error)),
    }
}

/// [`Ctx::request`] for a control that carries `--reason`.
pub fn request_control(
    ctx: &Ctx,
    request: Request,
    reason: Option<String>,
) -> Result<Response, Failure> {
    match local::backend(ctx)? {
        Backend::Daemon(mut conn) => client::check(send_control(&mut conn, request, reason)?),
        Backend::Local(mut engine) => {
            let info = CallerInfo {
                uid: fs::metadata("/proc/self").ok().map(|own| own.uid()),
                pid: Some(std::process::id()),
                client: Some("aspc".into()),
                reason,
            };
            let reply = engine
                .control_as(Message::Request(request), CallerKind::Local, info)
                .map_err(|error| local::engine_failure(&error))?;
            let Message::Response(response) = reply else {
                return Err(Failure::new(
                    ExitCode::Internal,
                    "engine answered with a request",
                ));
            };
            let response = client::check(response)?;
            eprintln!(
                "aspc: no daemon; applied in-process to {}",
                ctx.paths.state_dir.display()
            );
            Ok(response)
        }
    }
}

pub fn hold(ctx: &Ctx, command: HoldCommand) -> Done {
    let (request, reason) = match command {
        HoldCommand::Starts {
            for_,
            until,
            reason,
        } => {
            let (for_ms, until) = hold_end(for_.as_deref(), until.as_deref())?;
            (Request::HoldStarts { for_ms, until }, reason)
        }
        HoldCommand::Threads {
            threads,
            purpose,
            for_,
            until,
            reason,
        } => {
            check_purpose(&purpose)?;
            let (for_ms, until) = hold_end(for_.as_deref(), until.as_deref())?;
            let request = Request::HoldThreads {
                purpose,
                threads,
                for_ms,
                until,
            };
            (request, reason)
        }
    };
    live_write(ctx, "hold", request, reason)
}

fn hold_end(
    for_: Option<&str>,
    until: Option<&str>,
) -> Result<(Option<u64>, Option<String>), Failure> {
    let for_ms = for_
        .map(|text| {
            let duration = parse_duration(text)
                .map_err(|error| Failure::usage(format!("--for {text}: {error}")))?;
            u64::try_from(duration.as_millis())
                .map_err(|_| Failure::usage(format!("--for {text}: duration is out of range")))
        })
        .transpose()?;
    let until = until
        .map(|text| {
            parse_until(text, ZonedDateTime::now())
                .map(|end| end.timestamp().to_string())
                .map_err(|error| Failure::usage(format!("--until {text}: {error}")))
        })
        .transpose()?;
    Ok((for_ms, until))
}

pub fn release(ctx: &Ctx, command: ReleaseCommand) -> Done {
    let (request, reason) = match command {
        ReleaseCommand::Starts { reason } => (Request::ReleaseStarts {}, reason),
        ReleaseCommand::Threads { purpose, reason } => {
            check_purpose(&purpose)?;
            (Request::ReleaseThreads { purpose }, reason)
        }
    };
    live_write(ctx, "release", request, reason)
}

fn check_purpose(purpose: &str) -> Result<(), Failure> {
    if purpose.trim().is_empty() {
        return Err(Failure::usage("thread hold requires a purpose"));
    }
    Ok(())
}

pub fn limit(ctx: &Ctx, id: String, threads: &str, reason: Option<String>) -> Done {
    let threads = if threads == "none" {
        None
    } else {
        Some(
            threads
                .parse()
                .map_err(|_| Failure::usage("--threads expects a thread count or none"))?,
        )
    };
    live_write(ctx, "limit", Request::Limit { id, threads }, reason)
}

fn live_write(ctx: &Ctx, verb: &str, request: Request, reason: Option<String>) -> Done {
    check(reason.as_deref())?;
    let Connect::Ready(mut conn) = ctx.connect()? else {
        return Err(ctx.unreachable(&format!("{verb} needs a running daemon")));
    };
    let response = client::check(send_control(&mut conn, request, reason)?)?;
    applied(ctx, &response, "")
}

fn applied(ctx: &Ctx, response: &Response, prefix: &str) -> Done {
    let Response::Applied { detail, .. } = response else {
        return Err(Failure::new(
            ExitCode::Internal,
            "unexpected reply to control write",
        ));
    };
    eprintln!("aspc: {prefix}{detail}");
    if ctx.json {
        ctx.print_json(response)?;
    }
    Ok(ExitCode::Success)
}

pub fn config_set(ctx: &Ctx, key: String, value: String) -> Done {
    if let Connect::Ready(mut conn) = ctx.connect()? {
        let response = client::check(client::round_trip(
            &mut conn,
            Request::ConfigSet { key, value },
        )?)?;
        return applied(ctx, &response, "");
    }

    let path = &ctx.paths.config;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let io_failure = |error| {
        Failure::new(
            ExitCode::Internal,
            format!("{} ({key}): {error}", path.display()),
        )
    };
    let facts = local::host_facts()?;
    let read = || {
        local::read_config_text(path)
            .map_err(|error| Failure::new(error.code, format!("{key}: {}", error.message)))
    };
    if !parent.exists() {
        // Validate before creating the directory for a first write.
        set_machine_key(read()?.as_deref(), &key, &value, &facts)
            .map_err(|error| crate::decl_failure(&error))?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(io_failure)?;
    }
    // The directory keeps its inode when the config is replaced, so concurrent edits share a lock.
    let directory = File::open(parent).map_err(io_failure)?;
    flock(&directory, FlockOperation::LockExclusive).map_err(|error| io_failure(error.into()))?;
    let edited = set_machine_key(read()?.as_deref(), &key, &value, &facts)
        .map_err(|error| crate::decl_failure(&error))?;
    write_config(path, edited.as_bytes())
        .and_then(|()| directory.sync_all())
        .map_err(io_failure)?;
    applied(
        ctx,
        &Response::Applied {
            op: "config_set".into(),
            detail: "machine configuration updated".into(),
        },
        "no daemon; ",
    )
}

fn write_config(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let (mut file, pending) = loop {
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let pending = path.with_file_name(format!(
            ".airspace-config-{}-{next}.tmp",
            std::process::id()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&pending)
        {
            Ok(file) => break (file, pending),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    };
    let result = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&pending, path));
    if result.is_err() {
        let _ = fs::remove_file(&pending);
    }
    result
}

pub fn dashboard_token(ctx: &Ctx, rotate: bool) -> Done {
    let (token, prefix) = match ctx.connect()? {
        Connect::Ready(mut conn) => {
            let response = client::check(client::round_trip(
                &mut conn,
                Request::DashboardToken { rotate },
            )?)?;
            let Response::Token { token } = response else {
                return Err(Failure::new(
                    ExitCode::Internal,
                    "unexpected reply to dashboard token",
                ));
            };
            (token, "")
        }
        Connect::Absent => {
            let config = ctx.config()?;
            let path = token_path(&config.dashboard, &ctx.paths.state_dir);
            let token = read_or_mint_token(&path, rotate).map_err(|error| {
                Failure::new(
                    ExitCode::Internal,
                    format!("dashboard token {}: {error}", path.display()),
                )
            })?;
            (token, "no daemon; ")
        }
    };
    let detail = if rotate {
        "dashboard token rotated"
    } else {
        "dashboard token ready"
    };
    eprintln!("aspc: {prefix}{detail}");
    println!("{token}");
    Ok(ExitCode::Success)
}
