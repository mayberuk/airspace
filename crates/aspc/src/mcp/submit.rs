use std::ffi::OsString;
use std::fmt::Display;
use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use airspace_decl::load_repo;
use airspace_model::parse_size;
use airspace_proto::{AcceptedState, Request, Response, check_reason};
use serde_json::{Value, json};

use super::read::{self, ReadResult};
use super::tools::MAX_ID_LENGTH;
use super::{Call, ToolFailure, folder};

const ACCEPT_LIMIT: Duration = Duration::from_secs(10);
const ATTACH_AGAIN: Duration = Duration::from_millis(50);
/// Some clients end a tool call after 60 seconds.
const CANCEL_LIMIT: Duration = Duration::from_secs(50);
const KEPT_STDERR: usize = 64 << 10;
const HANDLE_PREFIX: &str = "mcp-";
const TOKEN_FLAG: &str = "--submission-token";
const NOT_CANCELLED: &str = "this submission is still pending: airspace has not accepted it yet, \
    so it was not cancelled and can still run; call cancel with this handle again later";

pub fn run(call: &Call) -> ReadResult {
    if call.arguments.get("mem").is_some() && call.arguments.get("memory").is_some() {
        return Err(bad("mem and memory cannot be used together"));
    }
    refuse_nul(&call.arguments)?;
    let argv = strings(call, "argv");
    if argv.first().is_none_or(|program| program.is_empty()) {
        return Err(bad("argv must begin with the program to run"));
    }
    let folder = job_folder(call, "cwd")?;
    let mut flags = limit_flags(&call.arguments)?;
    for name in ["threads", "mem", "label"] {
        flags.extend(flag(name, call.arguments[name].as_str()));
    }
    flags.push("--".into());
    flags.extend(argv.into_iter().map(OsString::from));
    submit(call, "run", folder, flags)
}

pub fn gate(call: &Call) -> ReadResult {
    refuse_nul(&call.arguments)?;
    let name = call.arguments["name"].as_str();
    if name.is_some_and(|name| name.starts_with('-')) {
        return Err(bad("a gate name cannot begin with -"));
    }
    let folder = job_folder(call, "repo")?;
    let steps = strings(call, "steps");
    refuse_steps_outside(&call.session.root, &folder, name, &steps)?;
    let mut flags = limit_flags(&call.arguments)?;
    flags.extend(["--print-logs", "none", "--client", "mcp", "--repo"].map(OsString::from));
    flags.push(folder.clone().into());
    for step in steps {
        flags.extend(flag("step", Some(step)));
    }
    for name in ["base", "label"] {
        flags.extend(flag(name, call.arguments[name].as_str()));
    }
    flags.extend(name.map(OsString::from));
    submit(call, "gate", folder, flags)
}

pub fn cancel(call: &Call) -> ReadResult {
    refuse_nul(&call.arguments)?;
    let handle = call.arguments["handle"].as_str().unwrap_or_default();
    if !handle.starts_with(HANDLE_PREFIX) || handle.chars().count() as u64 > MAX_ID_LENGTH {
        return Err(bad(
            "only a handle that run or gate returned can be cancelled",
        ));
    }
    let reason = call.arguments["reason"]
        .as_str()
        .unwrap_or("cancelled by an agent");
    check_reason(reason).map_err(bad)?;
    let until = Instant::now() + CANCEL_LIMIT;
    let find = || match read::submission(call, handle) {
        Err(ToolFailure::Pending(_)) => Err(ToolFailure::Failed(NOT_CANCELLED.into())),
        found => found,
    };
    let found = find()?;
    if found.has_ended() {
        return found.answer();
    }
    match read::cancel(call, found.id, reason.into(), until)? {
        Some(Response::Error { code, message }) if code != "too_late" => {
            Err(ToolFailure::Failed(message))
        }
        _ => find()?.answer(),
    }
}

fn bad(message: impl Into<String>) -> ToolFailure {
    ToolFailure::BadRequest(message.into())
}

fn refuse_nul(arguments: &Value) -> Result<(), ToolFailure> {
    let holds_nul = |value: &Value| value.as_str().is_some_and(|text| text.contains('\0'));
    let fields = arguments
        .as_object()
        .into_iter()
        .flat_map(|all| all.values());
    for field in fields {
        if holds_nul(field)
            || field
                .as_array()
                .is_some_and(|all| all.iter().any(holds_nul))
        {
            return Err(bad("a string cannot hold a NUL character"));
        }
    }
    Ok(())
}

fn strings<'a>(call: &'a Call, name: &str) -> Vec<&'a str> {
    let items = call.arguments[name].as_array().into_iter().flatten();
    items.filter_map(Value::as_str).collect()
}

/// One word, so that a value that begins with `-` is not read as a flag.
fn flag(name: &str, value: Option<&str>) -> Option<OsString> {
    value.map(|value| format!("--{name}={value}").into())
}

fn limit_flags(arguments: &Value) -> ReadResult<Vec<OsString>> {
    let mut flags = Vec::new();
    if let Some(cpus) = arguments["cpus"].as_number() {
        flags.push(format!("--cpus={cpus}").into());
    }
    if let Some(memory) = arguments["memory"].as_str() {
        let bytes = parse_size(memory).map_err(|error| bad(format!("memory: {error}")))?;
        if bytes == 0 {
            return Err(bad("memory must be a positive size"));
        }
        flags.extend(flag("memory", Some(memory)));
    }
    Ok(flags)
}

fn job_folder(call: &Call, field: &str) -> Result<PathBuf, ToolFailure> {
    let root = &call.session.root;
    let asked = call.arguments[field].as_str().unwrap_or(".");
    let found = folder(&root.join(asked))
        .ok_or_else(|| ToolFailure::Failed(format!("{asked} is not a folder")))?;
    if !found.starts_with(root) {
        return Err(outside(asked, root));
    }
    Ok(found)
}

fn outside(what: &str, root: &Path) -> ToolFailure {
    ToolFailure::Failed(format!(
        "{what} is outside {}, the folder this server may run jobs in",
        root.display()
    ))
}

/// A step's `dir` is relative and holds no `..`, but a link in it can still lead out of the root.
/// A declaration, gate or step that cannot be read is left to airspace, which refuses it in its
/// own words.
fn refuse_steps_outside(
    root: &Path,
    repo: &Path,
    name: Option<&str>,
    only: &[&str],
) -> Result<(), ToolFailure> {
    let Ok(Some(decl)) = load_repo(repo) else {
        return Ok(());
    };
    let Ok(name) = crate::gate_name(name.map(str::to_owned), Some(&decl)) else {
        return Ok(());
    };
    let only: Vec<_> = only.iter().map(|&step| step.to_owned()).collect();
    for step in decl.gate_steps(&name, &only).unwrap_or_default() {
        let dir = &decl.steps[&step].dir;
        let what = format!("{}, the folder of step {step},", dir.display());
        // Where a folder that cannot be resolved yet will lead is not known.
        let found = repo.join(dir).canonicalize().map_err(|error| {
            ToolFailure::Failed(format!(
                "{what} cannot be resolved before the gate is submitted: {error}"
            ))
        })?;
        if !found.starts_with(root) {
            return Err(outside(&what, root));
        }
    }
    Ok(())
}

/// Submits through a client of its own, which outlives this server and rejoins a daemon that
/// restarts. The token that it submits with is the handle, so nothing has to be remembered here.
fn submit(call: &Call, verb: &str, folder: PathBuf, flags: Vec<OsString>) -> ReadResult {
    if std::env::var_os("AIRSPACE_JOB_ID").is_some_and(|id| !id.is_empty()) {
        return Err(ToolFailure::Failed(
            "this server runs inside an airspace job, so it cannot submit another".into(),
        ));
    }
    let cannot_start = |error: &dyn Display| {
        ToolFailure::Failed(format!(
            "cannot start aspc, so nothing was submitted: {error}"
        ))
    };
    let uuid = crate::submission_token(None).map_err(|failure| cannot_start(&failure.message))?;
    let handle = format!("{HANDLE_PREFIX}{uuid}");
    let program = std::env::current_exe().map_err(|error| cannot_start(&error))?;
    let mut client = Command::new(program);
    client
        .args(["--no-local", "--socket"])
        .arg(&call.session.socket)
        .args([verb, TOKEN_FLAG, &handle, "--rejoin-for", "30m"])
        .args(flags)
        .current_dir(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0);
    if call.cancelled.load(Ordering::Acquire) {
        return Err(ToolFailure::Failed("the call was cancelled".into()));
    }
    let until = Instant::now() + ACCEPT_LIMIT;
    let ended = start(client).map_err(|error| cannot_start(&error))?;
    let accepted = |id, state| {
        let mut answer = json!({"handle":handle,"id":id,"state":state});
        if state == AcceptedState::Queued
            && verb == "run"
            && ["threads", "cpus", "memory", "mem"]
                .iter()
                .any(|name| call.arguments.get(name).is_some())
            && let Some(reason) = read::profile_wait(call, &handle, until)
        {
            answer["reason"] = json!(reason);
        }
        Ok(answer)
    };
    loop {
        if let Attach::Accepted(id, state) = attach(call, &handle, until) {
            return accepted(id, state);
        }
        let left = until.saturating_duration_since(Instant::now());
        match ended.recv_timeout(left.min(ATTACH_AGAIN)) {
            Err(RecvTimeoutError::Timeout) if !left.is_zero() => {}
            Err(_) => return Ok(unconfirmed(&handle)),
            Ok(stderr) => {
                // The job may have ended since the last look.
                return match (attach(call, &handle, until), refusal(&stderr)) {
                    (Attach::Accepted(id, state), _) => accepted(id, state),
                    (_, Some(refusal)) if refusal.code == "daemon_unreachable" => {
                        Err(read::out_of_reach(&call.session))
                    }
                    (Attach::Unknown, refusal) => Err(refusal.map_or_else(
                        || {
                            ToolFailure::Failed(
                                "airspace did not take the job, and aspc did not say why".into(),
                            )
                        },
                        Refusal::into_failure,
                    )),
                    (Attach::NoAnswer, Some(refusal)) if refusal.nothing_was_accepted() => {
                        Err(refusal.into_failure())
                    }
                    (Attach::NoAnswer, _) => Ok(unconfirmed(&handle)),
                };
            }
        }
    }
}

/// Whether the text can be a handle that [`submit`] made.
pub(super) fn is_handle(text: &str) -> bool {
    let made = HANDLE_PREFIX.len() + "00000000-0000-0000-0000-000000000000".len();
    text.len() == made
        && text
            .strip_prefix(HANDLE_PREFIX)
            .is_some_and(|uuid| uuid.bytes().all(|c| c == b'-' || c.is_ascii_hexdigit()))
}

/// Whether a client with this handle still runs. During an upgrade it submits again until a daemon
/// takes the job. The process shows it to every server, as none keeps a table of handles.
pub(super) fn has_client(handle: &str) -> bool {
    if !handle.starts_with(HANDLE_PREFIX) {
        return false;
    }
    let Ok(processes) = fs::read_dir("/proc") else {
        return false;
    };
    processes.flatten().any(|process| {
        fs::read(process.path().join("cmdline")).is_ok_and(|line| {
            let mut words = line.split(|byte| *byte == 0);
            words.any(|word| word == TOKEN_FLAG.as_bytes())
                && words.next() == Some(handle.as_bytes())
        })
    })
}

fn unconfirmed(handle: &str) -> Value {
    json!({
        "handle":handle,"state":"unknown",
        "message":"airspace has not confirmed it yet; ask result with this handle and do not submit it again",
    })
}

enum Attach {
    Accepted(String, AcceptedState),
    /// The daemon has no submission with this handle.
    Unknown,
    /// Nothing that says whether it has.
    NoAnswer,
}

fn attach(call: &Call, handle: &str, until: Instant) -> Attach {
    let request = Request::AttachSubmission {
        submission_token: handle.into(),
        fingerprint: None,
    };
    match read::observe(call, &request, Some(until)) {
        Ok(Some(Response::Accepted { id, state, .. })) => Attach::Accepted(id, state),
        Ok(Some(Response::Error { code, .. })) if code == "unknown_id" => Attach::Unknown,
        _ => Attach::NoAnswer,
    }
}

/// Starts the client and gives the end of its stderr once it has ended. The thread comes first, so
/// that no client runs without one to read and wait for it.
fn start(mut client: Command) -> std::io::Result<Receiver<String>> {
    let (started, start) = mpsc::channel();
    let (ended, end) = mpsc::channel();
    thread::Builder::new().spawn(move || match client.spawn() {
        Ok(child) => {
            let _ = started.send(Ok(()));
            let _ = ended.send(wait(child));
        }
        Err(error) => {
            let _ = started.send(Err(error));
        }
    })?;
    start
        .recv()
        .unwrap_or_else(|_| Err(ErrorKind::BrokenPipe.into()))?;
    Ok(end)
}

fn wait(mut client: Child) -> String {
    let kept = client.stderr.take().map(last_bytes).unwrap_or_default();
    let _ = client.wait();
    String::from_utf8_lossy(&kept).into_owned()
}

fn last_bytes(mut stderr: impl Read) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut chunk = [0; 8 << 10];
    loop {
        match stderr.read(&mut chunk) {
            Ok(0) => return kept,
            Ok(read) => {
                kept.extend_from_slice(&chunk[..read]);
                kept.drain(..kept.len().saturating_sub(KEPT_STDERR));
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return kept,
        }
    }
}

struct Refusal {
    message: String,
    code: String,
}

/// What the client said last. A client whose job was accepted ends with other lines.
fn refusal(stderr: &str) -> Option<Refusal> {
    let (said, last) = stderr.trim_end().rsplit_once('\n')?;
    let code = last.strip_prefix("ERROR_CODE=")?;
    let message = said
        .rfind("\naspc: ")
        .map_or(said, |start| &said[start + 1..]);
    Some(Refusal {
        message: message.strip_prefix("aspc: ").unwrap_or(message).into(),
        code: code.into(),
    })
}

impl Refusal {
    fn into_failure(self) -> ToolFailure {
        ToolFailure::Failed(format!("{} (ERROR_CODE={})", self.message, self.code))
    }

    /// Whether the code alone shows it, for when no daemon is there to ask.
    fn nothing_was_accepted(&self) -> bool {
        [
            "usage",
            "decl_invalid",
            "maintenance",
            "version_skew",
            "inputs_full",
        ]
        .contains(&self.code.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_warning_is_not_part_of_the_refusal() {
        let stderr = "aspc: daemon version 9.9.9 differs from client version 0.1.0\n\
                      aspc: no such size\nERROR_CODE=usage\n";
        let ToolFailure::Failed(message) = refusal(stderr).unwrap().into_failure() else {
            panic!("not a tool error");
        };
        assert_eq!(message, "no such size (ERROR_CODE=usage)");
    }
}
