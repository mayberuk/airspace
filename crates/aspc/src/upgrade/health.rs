//! What a daemon says about itself, and whether it is the version it should be.

use std::io::{self, BufReader};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use airspace_proto::{
    EnforcementState, GateDetail, JobKind, MAX_STATUS_PAGE, Message, Outcome, PROTOCOL, QueueEntry,
    Request, Response, RunningEntry, ServerFacts, StatusDoc, StatusSection, read_line, write_line,
};
use rustix::net::sockopt::{Timeout, set_socket_timeout};
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with};
use serde::de::DeserializeOwned;

use super::World;
use super::journal::{Before, Job};
use crate::layout::{Version, sha256_of};

/// Bounds a daemon that hangs. The client's own connection is not used here, because it gives up
/// on a pending signal, and a switch that has begun must go on after one.
const ANSWER_LIMIT: Duration = Duration::from_secs(5);

pub struct Hello {
    pub pid: u32,
    pub server: ServerFacts,
}

/// Greets the daemon and sends it one request, if there is one. An `error` reply is an `Err`.
fn talk(socket: &Path, request: Option<&Request>) -> Result<(Hello, Option<Response>), String> {
    let wrong = |error: io::Error| format!("airspaced does not answer: {error}");
    let open = || -> io::Result<UnixStream> {
        let flags = SocketFlags::CLOEXEC;
        let stream = socket_with(AddressFamily::UNIX, SocketType::STREAM, flags, None)?;
        for direction in [Timeout::Send, Timeout::Recv] {
            set_socket_timeout(&stream, direction, Some(ANSWER_LIMIT))?;
        }
        connect(&stream, &SocketAddrUnix::new(socket)?)?;
        Ok(UnixStream::from(stream))
    };
    let mut stream = open().map_err(wrong)?;
    let mut replies = BufReader::new(stream.try_clone().map_err(wrong)?);
    let mut exchange =
        |request: &Request| match write_line(&mut stream, &Message::Request(request.clone()))
            .and_then(|()| read_line(&mut replies))
            .map_err(wrong)?
        {
            Some(Message::Response(Response::Error { code, message })) => {
                Err(format!("airspaced answered {code}: {message}"))
            }
            Some(Message::Response(reply)) => Ok(reply),
            _ => Err("airspaced closed the connection".to_owned()),
        };
    let greeting = Request::Hello {
        proto: PROTOCOL,
        client: "aspc".into(),
        client_version: env!("CARGO_PKG_VERSION").into(),
    };
    let Response::Hello { pid, server, .. } = exchange(&greeting)? else {
        return Err("airspaced did not answer hello".into());
    };
    let reply = request.map(exchange).transpose()?;
    Ok((Hello { pid, server }, reply))
}

pub fn hello(socket: &Path) -> Result<Hello, String> {
    talk(socket, None).map(|(hello, _)| hello)
}

pub fn ask(socket: &Path, request: &Request) -> Result<Response, String> {
    let (_, reply) = talk(socket, Some(request))?;
    reply.ok_or_else(|| "airspaced did not reply".into())
}

fn unexpected() -> String {
    "airspaced sent another kind of reply".into()
}

/// The whole status. A list too long for one reply is read page by page.
pub fn status(socket: &Path) -> Result<StatusDoc, String> {
    let (_, reply) = if hello(socket)?.server.status_pages {
        let first = Request::StatusPage {
            section: None,
            after: None,
            limit: MAX_STATUS_PAGE,
        };
        talk(socket, Some(&first))?
    } else {
        talk(socket, Some(&Request::Status {}))?
    };
    let Some(Response::Status(mut doc)) = reply else {
        return Err(unexpected());
    };
    let short = |rows: usize, total: u32| u32::try_from(rows).is_ok_and(|rows| rows < total);
    if let Some(totals) = doc.facts.totals {
        if short(doc.running.len(), totals.running) {
            doc.running = rows::<RunningEntry>(socket, StatusSection::Running)?;
        }
        if short(doc.queued.len(), totals.queued) {
            doc.queued = rows::<QueueEntry>(socket, StatusSection::Queued)?;
        }
    }
    Ok(*doc)
}

fn rows<T: DeserializeOwned>(socket: &Path, section: StatusSection) -> Result<Vec<T>, String> {
    let mut all = Vec::new();
    let mut after = None;
    loop {
        let page = Request::StatusPage {
            section: Some(section),
            after,
            limit: MAX_STATUS_PAGE,
        };
        let Response::StatusPage { rows, next, .. } = ask(socket, &page)? else {
            return Err(unexpected());
        };
        for row in rows {
            all.push(serde_json::from_value(row).map_err(|error| error.to_string())?);
        }
        let Some(next) = next else {
            return Ok(all);
        };
        after = Some(next);
    }
}

pub fn before(doc: &StatusDoc) -> Before {
    Before {
        enforcement: doc.enforcement.state,
        running: doc
            .running
            .iter()
            .map(|row| Job {
                id: row.id.clone(),
                name: row.job.clone(),
                step: row.step.clone().filter(|_| row.kind == JobKind::Shard),
                shard: row.shard,
            })
            .collect(),
        queued: doc.queued.iter().map(|row| row.id.clone()).collect(),
        store: store_fault(doc).is_none(),
    }
}

/// `None` when the store keeps queued work over a restart, or else why it does not.
pub fn store_fault(doc: &StatusDoc) -> Option<String> {
    match &doc.facts.queued_survives_restart {
        Some(store) if store.ok => None,
        Some(store) => Some(
            store
                .reason
                .clone()
                .unwrap_or_else(|| "no reason given".into()),
        ),
        None => Some("the daemon does not say so".into()),
    }
}

/// What a daemon has to show beyond being the right version.
#[derive(Default)]
pub struct Expected<'a> {
    pub before: Option<&'a Before>,
    /// A process that must be gone.
    pub replaced: Option<u32>,
    /// Queued work has to be safe from a restart.
    pub store: bool,
}

/// One look at whether `version` serves this install.
pub fn check(world: &World<'_>, version: &Version, expected: &Expected<'_>) -> Result<(), String> {
    let unit = &world.layout.unit;
    let active = world.service.show(unit, "ActiveState")?;
    if active != "active" {
        return Err(format!("{unit} is {active}"));
    }
    let pid = world
        .service
        .main_pid(unit)?
        .ok_or_else(|| format!("{unit} has no main process"))?;
    if Some(pid) == expected.replaced {
        return Err(format!("{unit} still runs its old process"));
    }
    let hello = hello(world.socket)?;
    if hello.pid != pid {
        return Err(format!(
            "process {} answers at {}, not the main process of {unit}",
            hello.pid,
            world.socket.display()
        ));
    }
    if version.is_legacy() {
        return check_legacy(world, version, pid);
    }
    if hello.server.commit.as_ref() != Some(&version.manifest.commit) {
        return Err(format!(
            "airspaced reports commit {}, not {}",
            hello.server.commit.as_deref().unwrap_or("none"),
            version.manifest.commit
        ));
    }
    let folder = hello.server.state_dir.map(PathBuf::from);
    if !folder.is_some_and(|folder| same_folder(&folder, world.state_dir)) {
        return Err("airspaced uses another state folder".into());
    }
    let doc = status(world.socket)?;
    if expected.store
        && let Some(why) = store_fault(&doc)
    {
        return Err(format!("queued work would not survive a restart: {why}"));
    }
    let Some(before) = expected.before else {
        return Ok(());
    };
    if before.enforcement == EnforcementState::Cgroup
        && doc.enforcement.state == EnforcementState::Advisory
    {
        return Err(format!(
            "limits are no longer enforced: {}",
            doc.enforcement.reason
        ));
    }
    for job in &before.running {
        check_job(world.socket, &doc, job)?;
    }
    for id in &before.queued {
        ask(world.socket, &Request::Why { id: id.clone() })
            .map_err(|error| format!("queued request {id}: {error}"))?;
    }
    Ok(())
}

/// A captured version sends neither its commit nor its state folder, so its program and its unit
/// show that it is the right one. It opens its socket only once it has read the ledger, and only
/// its engine answers a status request, so an answer also shows that it could open what a newer
/// version wrote.
fn check_legacy(world: &World<'_>, version: &Version, pid: u32) -> Result<(), String> {
    let running = world
        .processes
        .open_exe(pid)
        .map_err(|error| format!("the program of process {pid}: {error}"))
        .and_then(|file| {
            sha256_of(file, Path::new("airspaced")).map_err(|failure| failure.message)
        })?;
    if version.daemon_sum() != Some(running.as_str()) {
        return Err(format!("process {pid} does not run {}", version.name));
    }
    let folder = |text: &str| {
        unit_state_dir(text, &world.layout.home)
            .unwrap_or_else(|| world.layout.default_state.clone())
    };
    let named = folder(&world.layout.active_unit_text());
    let captured = folder(&world.layout.saved_unit_text(version));
    if named != captured {
        return Err(format!(
            "the unit names the state folder {}, not {}",
            named.display(),
            captured.display()
        ));
    }
    status(world.socket).map(drop)
}

/// A job that was running still runs, has ended, or waits to run again.
fn check_job(socket: &Path, doc: &StatusDoc, job: &Job) -> Result<(), String> {
    if doc.running.iter().any(|row| row.job == job.name)
        || doc.queued.iter().any(|row| row.job == job.name)
    {
        return Ok(());
    }
    let lost = |why: &str| format!("job {} of {} {why}", job.name, job.id);
    let id = job.id.clone();
    let Response::Why { finish, .. } = ask(socket, &Request::Why { id: id.clone() })
        .map_err(|error| lost(&format!("is unknown: {error}")))?
    else {
        return Err(unexpected());
    };
    let ended = match (finish, &job.step) {
        (Some(finish), step) => {
            let lost_shard = finish.shards.iter().any(|part| {
                part.step == *step && part.shard == job.shard && part.outcome == Outcome::Error
            });
            finish.outcome != Outcome::Error && !lost_shard
        }
        (None, Some(step)) => {
            let Response::GateDetail(gate) = ask(socket, &Request::GateDetail { id })? else {
                return Err(unexpected());
            };
            shard_ended(&gate, step, job.shard)
        }
        (None, None) => false,
    };
    if ended { Ok(()) } else { Err(lost("was lost")) }
}

fn shard_ended(gate: &GateDetail, step: &str, shard: Option<u32>) -> bool {
    gate.shards
        .iter()
        .any(|row| row.step == step && Some(row.shard) == shard && row.finished_at.is_some())
}

pub fn same_folder(one: &Path, other: &Path) -> bool {
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    real(one) == real(other)
}

/// The state folder that a unit and its drop-ins give the daemon: `--state-dir` of the command,
/// or else `AIRSPACE_STATE_DIR`.
fn unit_state_dir(text: &str, home: &Path) -> Option<PathBuf> {
    let mut variable = None;
    let mut flag = None;
    for line in text.replace("\\\n", " ").lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let words = words(value.trim());
        match key.trim() {
            "Environment" if words.is_empty() => variable = None,
            "Environment" => {
                for word in &words {
                    if let Some(folder) = word.strip_prefix("AIRSPACE_STATE_DIR=") {
                        variable = Some(folder.to_owned()).filter(|folder| !folder.is_empty());
                    }
                }
            }
            "ExecStart" => {
                let after = words.iter().position(|word| word == "--state-dir");
                flag = words
                    .iter()
                    .find_map(|word| word.strip_prefix("--state-dir=").map(str::to_owned))
                    .or_else(|| words.get(after? + 1).cloned());
            }
            _ => {}
        }
    }
    let folder = flag.or(variable)?;
    Some(PathBuf::from(folder.replace("%h", &home.to_string_lossy())))
}

/// Splits a unit file's value the way systemd does: quotes around a word, `\` before a character.
fn words(value: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = None::<String>;
    let mut quote = None;
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => word.get_or_insert_default().extend(chars.next()),
            '"' | '\'' if quote.is_none() => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            _ if quote == Some(c) => quote = None,
            ' ' | '\t' if quote.is_none() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
}
