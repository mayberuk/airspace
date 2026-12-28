use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufReader, Read, Write as _};
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use airspace_decl::{SerialFile, load_repo};
use airspace_gate::{GateOptions, GatePlan, GateSource, Room, ShardKind, UnitTime};
use airspace_model::{CpuList, HostFacts, MachineConfig};
use airspace_proto::{
    DoctorCheck, DoctorDoc, EnforcementState, ExitCode, Finish, JobKind, MAX_STATUS_PAGE, Message,
    PROTOCOL, ProfileSource, QueueEntry, Request, Response, StatusDoc, StatusSection, WaitRecord,
    read_line, write_line,
};
use airspace_sched::{Controls, thread_ceiling};
use airspace_term::board::{
    cpu_capacity, gate_progress_rows, memory_capacity, memory_rule, running_cpu,
};
use airspace_term::{Level, LineInput, Role, paint, render_line};
use rustix::fs::{Mode, OFlags};
use serde::Serialize;

use crate::cli::Section;
use crate::client::{self, CLIENT_VERSION, Connect, DeadlineStream};
use crate::output::print_out;
use crate::{Ctx, Done, Failure, decl_failure, local};

#[allow(clippy::cast_precision_loss)]
fn gib(bytes: u64) -> String {
    format!("{:.1}G", bytes as f64 / f64::from(1u32 << 30))
}

fn unexpected(verb: &str) -> Failure {
    Failure::new(ExitCode::Internal, format!("unexpected reply to {verb}"))
}

// Leave room in the status-bar deadline to render and write the reply.
pub const STATUS_BUDGET: Duration = Duration::from_millis(475);

pub fn required_status(ctx: &Ctx) -> Result<Box<StatusDoc>, Failure> {
    match ctx.request(Request::Status {})? {
        Response::Status(status) => Ok(status),
        _ => Err(unexpected("status")),
    }
}

fn status_segment(paths: &local::Paths, status: &StatusDoc, level: Level) -> String {
    let config = (status.profile.source == ProfileSource::Set)
        .then(|| status_config(paths, status))
        .flatten();
    let default_profile = config.as_ref().map_or(
        match status.profile.source {
            ProfileSource::Default => status.profile.name.as_str(),
            ProfileSource::Set => "desk",
        },
        |config| config.profile.default.as_str(),
    );
    render_line(
        LineInput::Status {
            status,
            default_profile,
        },
        level,
    )
}

pub fn status_line(ctx: &Ctx) -> Done {
    if ctx.no_local {
        let status = required_status(ctx)?;
        print_out(&status_segment(&ctx.paths, &status, ctx.out_level))?;
        return Ok(ExitCode::Success);
    }
    let deadline = Instant::now() + STATUS_BUDGET;
    let socket = ctx.socket.clone();
    let paths = local::Paths {
        state_dir: ctx.paths.state_dir.clone(),
        config: ctx.paths.config.clone(),
    };
    let level = ctx.out_level;
    let (send, receive) = mpsc::sync_channel(1);
    let _ = std::thread::Builder::new().spawn(move || {
        let line = match read_status(&socket, deadline) {
            Ok(status) => status_segment(&paths, &status, level),
            Err(StatusError::Off) => return,
            Err(StatusError::Skew) => render_line(LineInput::Skew, level),
        };
        let _ = send.send(line);
    });
    let line = match receive.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(line) => line,
        Err(_) => render_line(LineInput::Off, level),
    };
    let _ = writeln!(io::stdout().lock(), "{line}");
    Ok(ExitCode::Success)
}

pub fn status_config(paths: &local::Paths, status: &StatusDoc) -> Option<MachineConfig> {
    // Views can still render when a replacement config is unreadable or is a pipe.
    let mut file = File::from(
        rustix::fs::open(
            &paths.config,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?,
    );
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    let facts = HostFacts {
        name: status.host.name.clone(),
        threads: status.host.threads,
        mem_total: status.host.mem_total,
        l3_cpu0: CpuList::default(),
    };
    MachineConfig::resolve_with_state_dir(Some(&text), &facts, &paths.state_dir).ok()
}

pub enum StatusError {
    Off,
    Skew,
}

pub fn read_status(path: &Path, deadline: Instant) -> Result<Box<StatusDoc>, StatusError> {
    let stream = DeadlineStream::connect(path, deadline).map_err(|_| StatusError::Off)?;
    let mut socket = BufReader::new(stream);
    let hello = Request::Hello {
        proto: PROTOCOL,
        client: "aspc".into(),
        client_version: CLIENT_VERSION.into(),
    };
    match status_exchange(&mut socket, hello)? {
        Some(Message::Response(Response::Hello {
            proto,
            min_proto,
            submission_tokens,
            submission_fingerprints,
            ..
        })) => {
            if !submission_tokens
                || !submission_fingerprints
                || !(min_proto..=proto).contains(&PROTOCOL)
            {
                return Err(StatusError::Skew);
            }
        }
        other => return Err(status_error(other)),
    }
    match status_exchange(&mut socket, Request::Status {})? {
        Some(Message::Response(Response::Status(status))) => Ok(status),
        other => Err(status_error(other)),
    }
}

fn status_exchange(
    socket: &mut BufReader<DeadlineStream>,
    request: Request,
) -> Result<Option<Message>, StatusError> {
    write_line(socket.get_mut(), &Message::Request(request))
        .and_then(|()| read_line(socket))
        .map_err(|_| StatusError::Off)
}

fn status_error(message: Option<Message>) -> StatusError {
    match message {
        Some(Message::Response(Response::Error { code, .. })) if code == "version_skew" => {
            StatusError::Skew
        }
        _ => StatusError::Off,
    }
}

/// Rows of each list in `status --json`.
const SHORT_ROWS: u32 = 20;

pub fn status(ctx: &Ctx, full: bool, section: Option<Section>) -> Done {
    if section.is_some() || (ctx.json && !full) {
        return status_parts(ctx, section);
    }
    let (response, daemon) = ctx.request_from(Request::Status {})?;
    let Response::Status(doc) = response else {
        return Err(unexpected("status"));
    };
    if ctx.json {
        print_out(&status_json(&doc)?)?;
        return Ok(ExitCode::Success);
    }
    let repo = ctx.repo(None).ok();
    let serial = repo
        .as_deref()
        .filter(|repo| {
            repo.join(airspace_decl::REPO_FILE).exists()
                || repo.join(airspace_decl::SERIAL_FILE).exists()
        })
        .and_then(|repo| {
            SerialFile::load(repo)
                .ok()
                .map(|file| (repo.to_path_buf(), file))
        });
    print_block(&render_status(
        &doc,
        daemon.as_deref(),
        serial.as_ref(),
        ctx.out_level,
    ))?;
    Ok(ExitCode::Success)
}

/// The short document, or one whole list fetched page by page.
fn status_parts(ctx: &Ctx, section: Option<Section>) -> Done {
    let section = section.map(|section| match section {
        Section::Running => StatusSection::Running,
        Section::Queued => StatusSection::Queued,
        Section::Gates => StatusSection::Gates,
        Section::Serial => StatusSection::Serial,
    });
    let page = |after| Request::StatusPage {
        section,
        after,
        limit: if section.is_some() {
            MAX_STATUS_PAGE
        } else {
            SHORT_ROWS
        },
    };
    let mut response = match local::backend(ctx)? {
        local::Backend::Daemon(mut conn) => {
            let request = if conn.server.status_pages {
                page(None)
            } else {
                Request::Status {}
            };
            client::check(client::round_trip(&mut conn, request)?)?
        }
        local::Backend::Local(mut engine) => {
            client::check(local::control(&mut engine, page(None))?)?
        }
    };
    let mut all = Vec::new();
    loop {
        match response {
            Response::Status(doc) => {
                print_out(&status_json(&doc)?)?;
                break;
            }
            Response::StatusPage {
                section: listed,
                rows,
                next,
            } => {
                all.extend(rows);
                let Some(after) = next else {
                    ctx.print_json(&Response::StatusPage {
                        section: listed,
                        rows: all,
                        next: None,
                    })?;
                    break;
                };
                response = ctx.request(page(Some(after)))?;
            }
            _ => return Err(unexpected("status")),
        }
    }
    Ok(ExitCode::Success)
}

/// `text` already ends its last line.
fn print_block(text: &str) -> Result<(), Failure> {
    print_out(text.strip_suffix('\n').unwrap_or(text))
}

pub fn status_json(doc: &StatusDoc) -> Result<String, Failure> {
    serde_json::to_string(&Response::Status(Box::new(doc.clone())))
        .map_err(|error| Failure::new(ExitCode::Internal, error.to_string()))
}

fn location(repo: Option<&String>, gate: Option<&String>, step: Option<&String>) -> String {
    [
        repo.map(|repo| {
            Path::new(repo)
                .file_name()
                .map_or_else(|| repo.clone(), |name| name.to_string_lossy().into_owned())
        }),
        gate.cloned(),
        step.cloned(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ")
}

pub fn render_status(
    doc: &StatusDoc,
    daemon: Option<&str>,
    serial: Option<&(std::path::PathBuf, SerialFile)>,
    level: Level,
) -> String {
    let label = |text: &str| paint(text, Role::Label, level);
    let enforcement = match doc.enforcement.state {
        EnforcementState::Advisory => "advisory",
        EnforcementState::Cgroup => "cgroup",
    };
    let mut text = format!(
        "airspace · {} · {} threads · {} · {}",
        doc.host.name,
        doc.host.threads,
        gib(doc.host.mem_total),
        doc.profile.name
    );
    if let Some(until) = &doc.profile.until {
        let _ = write!(text, " until {until}");
    }
    let _ = write!(text, " · {enforcement}");
    if !doc.enforcement.reason.is_empty() {
        let _ = write!(text, " ({})", doc.enforcement.reason);
    }
    text.push('\n');
    for note in &doc.facts.notes {
        text.push_str(note);
        text.push('\n');
    }
    render_capacity(&mut text, doc, level);
    let held = |purpose: Option<&str>| {
        doc.facts
            .held
            .iter()
            .find(|held| held.purpose.as_deref() == purpose)
            .map_or_else(String::new, |held| format!(" · {}", held.by))
    };
    if let Some(starts) = &doc.holds.starts {
        let until = starts.until.as_deref().unwrap_or("released");
        let _ = writeln!(
            text,
            "{}  starts held until {until}{}",
            paint("hold", Role::Waiting, level),
            held(None)
        );
    }
    for hold in &doc.holds.threads {
        let _ = writeln!(
            text,
            "{}  {} threads for {} until {}{}",
            paint("hold", Role::Waiting, level),
            hold.threads,
            hold.purpose,
            hold.until,
            held(Some(&hold.purpose))
        );
    }
    if doc.facts.cpu.is_some() && doc.running.is_empty() && doc.queued.is_empty() {
        let _ = writeln!(text, "Nothing runs or waits");
    }
    render_running(&mut text, doc, level);
    for row in gate_progress_rows(doc, 80, level) {
        let _ = writeln!(text, "{row}");
    }
    let _ = writeln!(text, "{} {}", label("queued"), doc.queued.len());
    for entry in &doc.queued {
        text.push_str(&queue_line(entry, level));
    }
    for conflict in doc.conflicts.iter().filter(|conflict| conflict.active) {
        let _ = writeln!(text, "{}  {} answers", label("conflict"), conflict.name);
    }
    if let Some((repo, file)) = serial {
        render_serial_lane(&mut text, repo, file, level);
    }
    let _ = match daemon {
        Some(version) => writeln!(
            text,
            "{}  client {CLIENT_VERSION} · daemon {version} · protocol {PROTOCOL}",
            label("versions")
        ),
        None => writeln!(
            text,
            "{}  client {CLIENT_VERSION} · no daemon, in-process engine {} · protocol {PROTOCOL}",
            label("versions"),
            doc.server_version
        ),
    };
    text
}

fn render_capacity(text: &mut String, doc: &StatusDoc, level: Level) {
    if let Some(lines) = cpu_capacity(doc, 80, level) {
        let _ = writeln!(text, "{}", lines.join("\n"));
    } else {
        let _ = writeln!(
            text,
            "{}  {:.1}/{} busy · {} idle · {} kept",
            paint("cpu ", Role::Label, level),
            doc.host.busy_threads,
            doc.host.threads,
            doc.free_threads,
            doc.kept_threads
        );
    }
    if let Some(lines) = memory_capacity(doc, 80, level) {
        let _ = writeln!(text, "{}", lines.join("\n"));
    } else {
        let _ = write!(
            text,
            "{}  {} used · {} available · {} margin · ",
            paint("mem ", Role::Label, level),
            gib(doc.host.mem_used),
            gib(doc.host.mem_available),
            gib(doc.margin_bytes)
        );
    }
    let rule = if doc.facts.memory_rule.is_some() {
        "rule"
    } else {
        "model"
    };
    let _ = writeln!(
        text,
        "memory {rule} {} · pressure {}",
        memory_rule(doc),
        format!("{:?}", doc.pressure).to_lowercase()
    );
}

fn render_running(text: &mut String, doc: &StatusDoc, level: Level) {
    let _ = writeln!(
        text,
        "{} {}",
        paint("running", Role::Label, level),
        doc.running.len()
    );
    for entry in &doc.running {
        let what = match entry.kind {
            JobKind::Run if entry.argv.is_empty() => {
                entry.label.clone().unwrap_or_else(|| entry.job.clone())
            }
            JobKind::Run => entry.argv.join(" "),
            JobKind::Shard => {
                let mut shard = location(
                    entry.repo.as_ref(),
                    entry.gate.as_ref(),
                    entry.step.as_ref(),
                );
                if let (Some(shard_index), Some(of)) = (entry.shard, entry.of) {
                    let _ = write!(shard, " {shard_index}/{of}");
                }
                shard
            }
        };
        let cpu = running_cpu(doc, entry).unwrap_or_else(|| format!("{} threads", entry.threads));
        let _ = writeln!(
            text,
            "  {} {} {what} · {cpu} · {}",
            paint(Role::Running.glyph(), Role::Running, level),
            entry.id,
            gib(entry.mem_current)
        );
    }
}

fn render_serial_lane(text: &mut String, repo: &Path, file: &SerialFile, level: Level) {
    let label = |text: &str| paint(text, Role::Label, level);
    let _ = writeln!(
        text,
        "{} {} · {} entries",
        label("serial lane"),
        repo.display(),
        file.entries().len()
    );
    for entry in file.entries() {
        let _ = writeln!(
            text,
            "  {} {} {}  {}",
            paint("■", Role::Waiting, level),
            entry.step,
            entry.unit,
            label(&format!("since {}", entry.since))
        );
    }
}

fn queue_line(entry: &QueueEntry, level: Level) -> String {
    let mut what = location(
        entry.repo.as_ref(),
        entry.gate.as_ref(),
        entry.step.as_ref(),
    );
    if let Some(shard) = entry.shard {
        let _ = write!(what, " shard {shard}");
    }
    let detail = if entry.detail.is_empty() {
        String::new()
    } else {
        format!(": {}", entry.detail)
    };
    format!(
        "  {} {} {} {what} · since {} · wait {}{detail}\n",
        paint(Role::Waiting.glyph(), Role::Waiting, level),
        entry.position,
        entry.id,
        entry.since,
        paint(&entry.reason, Role::Waiting, level),
    )
}

pub fn queue(ctx: &Ctx) -> Done {
    let response = ctx.request(Request::Queue {})?;
    let Response::Queue { entries } = &response else {
        return Err(unexpected("queue"));
    };
    if ctx.json {
        ctx.print_json(&response)?;
    } else {
        let mut text = format!("{} queued\n", entries.len());
        for entry in entries {
            text.push_str(&queue_line(entry, ctx.out_level));
        }
        print_block(&text)?;
    }
    Ok(ExitCode::Success)
}

pub fn why(ctx: &Ctx, id: &str) -> Done {
    let whole = || Request::Why { id: id.into() };
    let page = |after| Request::WhyPage {
        id: id.into(),
        after,
        limit: MAX_STATUS_PAGE,
    };
    let mut response = match local::backend(ctx)? {
        local::Backend::Daemon(mut conn) => {
            let request = if conn.server.why_pages {
                page(None)
            } else {
                whole()
            };
            client::check(client::round_trip(&mut conn, request)?)?
        }
        local::Backend::Local(mut engine) => client::check(local::control(&mut engine, whole())?)?,
    };
    if let Response::WhyPage {
        id,
        mut waits,
        finish,
        mut next,
        mut waits_cut,
        ..
    } = response
    {
        while let Some(after) = next {
            let Response::WhyPage {
                waits: more,
                next: following,
                waits_cut: cut,
                ..
            } = ctx.request(page(Some(after)))?
            else {
                return Err(unexpected("why"));
            };
            waits.extend(more);
            next = following;
            waits_cut |= cut;
        }
        response = Response::Why {
            id,
            waits,
            finish,
            waits_cut,
        };
    }
    let Response::Why {
        waits,
        finish,
        waits_cut,
        ..
    } = &response
    else {
        return Err(unexpected("why"));
    };
    if ctx.json {
        ctx.print_json(&response)?;
    } else {
        let waits = render_waits(waits, *waits_cut, ctx.out_level);
        print_block(&render_why(&waits, finish.as_deref()))?;
    }
    Ok(ExitCode::Success)
}

/// The cause comes first and the log path last, each where a reader of a long history finds it.
fn render_why(waits: &str, finish: Option<&Finish>) -> String {
    let Some(finish) = finish else {
        return waits.into();
    };
    let gone = if finish.run_dir_gone { " (gone)" } else { "" };
    let mut text = format!("{}\n{}\n", finish.cause, finish_facts(finish));
    let _ = writeln!(text, "run {}{gone}", finish.run_dir);
    for shard in &finish.shards {
        let step = shard.step.as_deref().unwrap_or("-");
        let number = shard.shard.unwrap_or_default();
        let _ = writeln!(text, "shard {step} {number}: {}", shard.cause);
        let _ = writeln!(text, "  {}", finish_facts(shard));
        if let Some(log) = &shard.log {
            let _ = writeln!(text, "  log {log}");
        }
    }
    if finish.more_shards > 0 {
        let _ = writeln!(text, "{} more failed shards", finish.more_shards);
    }
    text.push_str(waits);
    if let Some(log) = &finish.log {
        let _ = writeln!(text, "log {log}");
    }
    text
}

fn finish_facts(finish: &Finish) -> String {
    let outcome = serde_json::to_value(finish.outcome).unwrap_or_default();
    let mut facts = vec![format!("outcome {}", outcome.as_str().unwrap_or_default())];
    facts.extend(finish.exit_code.map(|code| format!("exit {code}")));
    facts.extend(finish.signal.map(|signal| format!("signal {signal}")));
    facts.extend(finish.started_at.as_ref().map(|at| format!("started {at}")));
    facts.extend(finish.ended_at.as_ref().map(|at| format!("ended {at}")));
    facts.join(" · ")
}

fn render_waits(waits: &[WaitRecord], cut: bool, level: Level) -> String {
    let mut text = format!("{} wait records\n", waits.len());
    for wait in waits {
        let event = format!("{:?}", wait.event).to_lowercase();
        let mut line = format!(
            "{} {event} {} {} · position {}/{} · {:.1} busy · {} available",
            wait.ts,
            wait.job,
            paint(&wait.reason, Role::Waiting, level),
            wait.position,
            wait.queue_depth,
            wait.busy_threads,
            gib(wait.mem_available),
        );
        if !wait.detail.is_empty() {
            let _ = write!(line, " · {}", wait.detail);
        }
        if let Some(waited) = wait.waited_ms {
            let _ = write!(line, " · waited {waited}ms");
        }
        text.push_str(&line);
        text.push('\n');
    }
    if cut {
        text.push_str("some older waits were not read in time\n");
    }
    text
}

#[derive(Serialize)]
struct CheckDoc {
    #[serde(rename = "type")]
    kind: &'static str,
    repo: String,
    serial_entries: usize,
    gates: Vec<CheckGate>,
}

#[derive(Serialize)]
struct CheckGate {
    gate: String,
    steps: Vec<CheckStep>,
}

#[derive(Serialize)]
struct CheckStep {
    step: String,
    needs: Vec<String>,
    shards: Vec<CheckShard>,
}

#[derive(Serialize)]
struct CheckShard {
    shard: u32,
    of: u32,
    serial: bool,
    threads: String,
    units: Vec<String>,
}

#[cfg(test)]
#[path = "check_tests.rs"]
mod check_tests;

fn check_durations(repo: &Path, state: &Path) -> impl Fn(&str, &str) -> Option<UnitTime> {
    let estimates = airspace_store::Estimates::load(state).ok();
    let key = airspace_decl::repo_key(repo);
    let path = repo.to_string_lossy().into_owned();
    move |step, unit| {
        let estimates = estimates.as_ref()?;
        let value = estimates
            .stored_unit(&key, step, unit)
            .or_else(|| estimates.stored_unit(&path, step, unit))?;
        Some(UnitTime {
            time: value.time,
            alone: value.alone,
        })
    }
}

pub fn check(ctx: &Ctx, repo: Option<&Path>) -> Done {
    let repo = ctx.repo(repo)?;
    let decl = load_repo(&repo)
        .map_err(|error| decl_failure(&error))?
        .ok_or_else(|| {
            Failure::usage(format!(
                "{} has no {}",
                repo.display(),
                airspace_decl::REPO_FILE
            ))
        })?;
    let serial = SerialFile::load(&repo).map_err(|error| decl_failure(&error))?;
    let facts = local::host_facts()?;
    let config = local::load_config(&ctx.paths, &facts)?;
    let durations = check_durations(&repo, &ctx.paths.state_dir);
    let room = Room {
        host_threads: facts.threads,
        usable_threads: thread_ceiling(
            &Controls::new(&config).profile,
            facts.threads,
            config.cpu.headroom_threads,
        ),
    };

    let source = GateSource {
        repo_root: &repo,
        decl: Some(&decl),
        fallback_argv: None,
        go: &airspace_decl::GoList,
    };
    let mut gates = Vec::new();
    for name in decl.gates.keys() {
        let plan = GatePlan::build(
            &source,
            &serial,
            name,
            &GateOptions::default(),
            &durations,
            &config.gate,
            room,
        )
        .map_err(|error| Failure::new(ExitCode::DeclInvalid, error.to_string()))?;
        gates.push(CheckGate {
            gate: name.clone(),
            steps: plan
                .steps
                .iter()
                .map(|step| CheckStep {
                    step: step.id.clone(),
                    needs: step.needs.clone(),
                    shards: step
                        .shards
                        .iter()
                        .map(|shard| CheckShard {
                            shard: shard.shard,
                            of: shard.of,
                            serial: shard.kind == ShardKind::Serial,
                            threads: if shard.threads.min == shard.threads.max {
                                shard.threads.min.to_string()
                            } else {
                                format!("{}..{}", shard.threads.min, shard.threads.max)
                            },
                            units: shard.units.clone(),
                        })
                        .collect(),
                })
                .collect(),
        });
    }
    let doc = CheckDoc {
        kind: "check",
        repo: repo.to_string_lossy().into_owned(),
        serial_entries: serial.entries().len(),
        gates,
    };
    if ctx.json {
        ctx.print_json(&doc)?;
    } else {
        print_block(&render_check(&doc, ctx.out_level))?;
    }
    Ok(ExitCode::Success)
}

fn render_check(doc: &CheckDoc, level: Level) -> String {
    let mut text = format!(
        "{} {} · {} gates · {} serial entries\n",
        paint(Role::Passed.glyph(), Role::Passed, level),
        doc.repo,
        doc.gates.len(),
        doc.serial_entries
    );
    for gate in &doc.gates {
        let order: Vec<&str> = gate.steps.iter().map(|step| step.step.as_str()).collect();
        let _ = writeln!(text, "gate {}: {}", gate.gate, order.join(" → "));
        for step in &gate.steps {
            let needs = if step.needs.is_empty() {
                String::new()
            } else {
                format!(" · needs {}", step.needs.join(", "))
            };
            let _ = writeln!(
                text,
                "  step {} · {} shards{needs}",
                step.step,
                step.shards.len()
            );
            for shard in &step.shards {
                let serial = if shard.serial { " serial" } else { "" };
                let _ = write!(
                    text,
                    "    {}/{}{serial} · {} threads · {} units",
                    shard.shard,
                    shard.of,
                    shard.threads,
                    shard.units.len()
                );
                if !shard.units.is_empty() {
                    let _ = write!(
                        text,
                        " {}",
                        paint(&shard.units.join(" "), Role::Label, level)
                    );
                }
                text.push('\n');
            }
        }
    }
    text
}

pub fn doctor(ctx: &Ctx) -> Done {
    let check = |name: &str, ok: bool, detail: String| DoctorCheck {
        name: name.into(),
        ok,
        detail,
    };
    let mut checks = Vec::new();
    let (facts, daemon) = match local::backend(ctx) {
        Ok(local::Backend::Daemon(mut conn)) => {
            let reply = client::check(client::round_trip(&mut conn, Request::Doctor {})?)?;
            (Ok(reply), Some(conn.server_version))
        }
        Ok(local::Backend::Local(mut engine)) => {
            (local::control(&mut engine, Request::Doctor {}), None)
        }
        Err(error)
            if matches!(
                error.code,
                ExitCode::DeclInvalid | ExitCode::DaemonOwned | ExitCode::Internal
            ) =>
        {
            (Err(error), None)
        }
        Err(error) => return Err(error),
    };
    checks.push(check(
        "socket",
        daemon.is_some(),
        ctx.socket.display().to_string(),
    ));
    checks.push(check(
        "versions",
        true,
        match &daemon {
            Some(version) => {
                format!("client {CLIENT_VERSION} · daemon {version} · protocol {PROTOCOL}")
            }
            None => format!("client {CLIENT_VERSION} · protocol {PROTOCOL} · no daemon"),
        },
    ));
    match facts {
        Ok(Response::Doctor(doc)) => checks.extend(
            doc.checks
                .into_iter()
                .filter(|item| item.name != "versions"),
        ),
        Ok(_) => return Err(unexpected("doctor")),
        Err(failure) => checks.push(check("state-dir", false, failure.message)),
    }
    checks.push(check("systemd-oomd", true, oomd_state()));
    let (ok, detail) = systemd_state();
    checks.push(check("systemd", ok, detail));
    checks.push(check("lingering", true, linger_state()));
    let state_dir = &ctx.paths.state_dir;
    let left: Vec<String> = local::stored_values(state_dir)
        .into_iter()
        .chain(local::quarantined_logs(state_dir))
        .collect();
    let detail = if left.is_empty() {
        "none".into()
    } else {
        left.join("; ")
    };
    checks.push(check("stored environments", left.is_empty(), detail));
    if let Some(repo) = ctx
        .cwd
        .ancestors()
        .find(|dir| dir.join(airspace_decl::REPO_FILE).is_file())
    {
        let valid = load_repo(repo).and_then(|_| SerialFile::load(repo));
        checks.push(match valid {
            Ok(_) => check("repo-declaration", true, repo.display().to_string()),
            Err(error) => check("repo-declaration", false, error.to_string()),
        });
    }
    let failed = checks.iter().any(|item| !item.ok);
    if ctx.json {
        ctx.print_json(&Response::Doctor(DoctorDoc { checks }))?;
    } else {
        for item in &checks {
            let role = if item.ok { Role::Passed } else { Role::Failed };
            print_out(&check_line(ctx.out_level, role, &item.name, &item.detail))?;
        }
        let lost = checks
            .iter()
            .filter(|item| item.name == "queued_survives_restart")
            .find_map(|item| item.detail.strip_prefix("no: "));
        if let Some(reason) = lost {
            print_out(&format!("queued work will not survive a restart: {reason}"))?;
        }
    }
    Ok(if failed {
        ExitCode::DoctorFailed
    } else {
        ExitCode::Success
    })
}

/// A row of a check list: the role's mark, the check and what was found.
pub fn check_line(level: Level, role: Role, name: &str, detail: &str) -> String {
    format!(
        "{} {name} {}",
        paint(role.glyph(), role, level),
        paint(detail, Role::Label, level)
    )
}

fn oomd_state() -> String {
    Command::new("systemctl")
        .args(["is-active", "systemd-oomd"])
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map_or_else(
            || "state unknown; informational".into(),
            |state| format!("{}; informational", state.trim()),
        )
}

/// What a program from `PATH` printed, if it ran and succeeded.
fn program_output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn systemd_state() -> (bool, String) {
    // The first release with `DelegateSubgroup=`, which the job group's unit needs.
    const OLDEST: u32 = 254;
    let version = program_output("systemctl", &["--user", "--version"]).and_then(|text| {
        let word = text.split_whitespace().nth(1)?;
        word.split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse::<u32>()
            .ok()
    });
    match version {
        Some(version) if version >= OLDEST => (true, format!("version {version}")),
        Some(version) => (
            false,
            format!("version {version}; {OLDEST} or newer is needed to keep jobs over a restart"),
        ),
        None => (
            false,
            format!(
                "not found; airspace needs systemd {OLDEST} or newer to keep jobs over a restart"
            ),
        ),
    }
}

pub fn linger_state() -> String {
    let user = airspace_host::user_id().to_string();
    let linger = program_output("loginctl", &["show-user", &user, "--property=Linger"]);
    match linger.as_deref().map(str::trim) {
        Some("Linger=yes") => "on".into(),
        Some("Linger=no") => "off: the daemon stops when you log out; turn it on with: \
                              loginctl enable-linger"
            .into(),
        _ => "state unknown; informational".into(),
    }
}

#[derive(Serialize)]
struct VersionDoc {
    #[serde(rename = "type")]
    kind: &'static str,
    client_version: &'static str,
    commit: &'static str,
    proto: u32,
    server_version: Option<String>,
    server_commit: Option<String>,
    server_pid: Option<u32>,
    repro_env_guard: Option<bool>,
}

pub fn version(ctx: &Ctx) -> Done {
    let daemon = match client::connect(&ctx.socket)? {
        Connect::Ready(conn) => Some((
            conn.server_version,
            conn.pid,
            conn.repro_env_guard,
            conn.server.commit,
        )),
        Connect::Absent if ctx.no_local => return Err(ctx.local_refused()),
        Connect::Absent => None,
    };
    if ctx.json {
        ctx.print_json(&VersionDoc {
            kind: "version",
            client_version: CLIENT_VERSION,
            commit: airspace_build::COMMIT,
            proto: PROTOCOL,
            server_version: daemon.as_ref().map(|(version, ..)| version.clone()),
            server_commit: daemon.as_ref().and_then(|(.., commit)| commit.clone()),
            server_pid: daemon.as_ref().map(|(_, pid, ..)| *pid),
            repro_env_guard: daemon.as_ref().map(|(_, _, guard, _)| *guard),
        })?;
    } else {
        let mut text = format!(
            "aspc {CLIENT_VERSION} ({}) · protocol {PROTOCOL}\n",
            short_commit(Some(airspace_build::COMMIT))
        );
        match daemon {
            Some((version, pid, repro_env_guard, commit)) => {
                let _ = writeln!(
                    text,
                    "daemon {version} ({}) · pid {pid}",
                    short_commit(commit.as_deref())
                );
                let other_commit = commit.is_some_and(|commit| commit != airspace_build::COMMIT);
                if version != CLIENT_VERSION || other_commit {
                    text.push_str("note: the daemon is a different build from this client\n");
                }
                let guard = if repro_env_guard {
                    "yes"
                } else {
                    "not advertised"
                };
                let _ = writeln!(text, "repro refuses a missing environment: {guard}");
            }
            None => {
                let _ = writeln!(text, "daemon unreachable at {}", ctx.socket.display());
            }
        }
        print_block(&text)?;
    }
    Ok(ExitCode::Success)
}

fn short_commit(commit: Option<&str>) -> String {
    let Some(commit) = commit.filter(|&commit| commit != "unknown") else {
        return "commit unknown".into();
    };
    let (hash, dirty) = match commit.strip_suffix("-dirty") {
        Some(hash) => (hash, "-dirty"),
        None => (commit, ""),
    };
    format!("{}{dirty}", hash.get(..8).unwrap_or(hash))
}

#[cfg(test)]
mod tests {
    use airspace_proto::{
        Enforcement, HoldsStatus, HostStatus, MemoryMode, PressureState, ProfileSource,
        ProfileStatus, RunningEntry, StatusFacts,
    };

    use super::*;

    fn running(id: &str, argv: &[&str]) -> RunningEntry {
        RunningEntry {
            id: id.into(),
            job: format!("j-{id}"),
            kind: JobKind::Run,
            repo: None,
            gate: None,
            step: None,
            shard: None,
            of: None,
            threads: 2,
            started_at: "2026-12-11T10:00:00Z".into(),
            mem_current: 0,
            label: None,
            argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
        }
    }

    fn doc() -> StatusDoc {
        StatusDoc {
            server_version: "0.1.0".into(),
            proto: 1,
            mode: "desk".into(),
            enforcement: Enforcement {
                state: EnforcementState::Advisory,
                reason: "in-process engine".into(),
            },
            memory_model: MemoryMode::Shadow,
            pressure: PressureState::Open,
            host: HostStatus {
                name: "box".into(),
                threads: 8,
                busy_threads: 1.5,
                mem_total: 16 << 30,
                mem_available: 8 << 30,
                mem_used: 8 << 30,
                psi_mem_some_avg10: None,
                psi_mem_full_avg10: None,
            },
            running: vec![running("r-1", &["cargo", "test"]), running("r-2", &[])],
            queued: Vec::new(),
            conflicts: Vec::new(),
            sampled_at: "2026-12-11T10:00:01Z".into(),
            free_threads: 4,
            kept_threads: 0,
            margin_bytes: 2 << 30,
            profile: ProfileStatus {
                name: "desk".into(),
                source: ProfileSource::Default,
                until: None,
            },
            holds: HoldsStatus {
                starts: None,
                threads: Vec::new(),
            },
            gates: Vec::new(),
            serial: Vec::new(),
            facts: StatusFacts::default(),
        }
    }

    #[test]
    fn status_json_keeps_each_running_argv_exactly() {
        let text = status_json(&doc()).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["type"], "status");
        let running = value["running"].as_array().unwrap();
        assert_eq!(running.len(), 2);
        assert_eq!(running[0]["argv"], serde_json::json!(["cargo", "test"]));
        assert_eq!(running[1]["argv"], serde_json::json!([]));
    }

    #[test]
    fn waits_say_so_only_when_some_were_not_read() {
        assert_eq!(render_waits(&[], false, Level::None), "0 wait records\n");
        assert_eq!(
            render_waits(&[], true, Level::None),
            "0 wait records\nsome older waits were not read in time\n"
        );
    }

    #[test]
    fn status_json_is_one_line() {
        let text = status_json(&doc()).unwrap();
        assert!(!text.contains('\n'), "{text}");
    }

    #[test]
    fn human_status_names_profile_counts_and_commands() {
        let text = render_status(&doc(), Some("9.9.9"), None, Level::None)
            .replace(env!("CARGO_PKG_VERSION"), "VERSION");
        insta::assert_snapshot!(text, @r"
        airspace · box · 8 threads · 16.0G · desk · advisory (in-process engine)
        cpu   1.5/8 busy · 4 idle · 0 kept
        mem   8.0G used · 8.0G available · 2.0G margin · memory model shadow · pressure open
        running 2
          ▶ r-1 cargo test · 2 threads · 0.0G
          ▶ r-2 j-r-2 · 2 threads · 0.0G
        queued 0
        versions  client VERSION · daemon 9.9.9 · protocol 1
        ");
    }

    #[test]
    fn status_prints_each_note_under_its_first_line() {
        let mut doc = doc();
        let plain = render_status(&doc, None, None, Level::None);
        let (first, rest) = plain.split_once('\n').unwrap();
        doc.facts.notes = vec!["Starts wait.".into(), "A restart is due.".into()];
        assert_eq!(
            render_status(&doc, None, None, Level::None),
            format!("{first}\nStarts wait.\nA restart is due.\n{rest}")
        );
    }

    #[test]
    fn a_commit_prints_short_and_keeps_its_dirty_mark() {
        for (commit, shown) in [
            (Some("0123456789abcdef"), "01234567"),
            (Some("0123456789abcdef-dirty"), "01234567-dirty"),
            (Some("r7"), "r7"),
            (Some("unknown"), "commit unknown"),
            (None, "commit unknown"),
        ] {
            assert_eq!(short_commit(commit), shown, "{commit:?}");
        }
    }
}
