//! The coding agents setup can connect: what each has under the name airspace, and the change that
//! connects it.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::{Value, json};

use super::apply::{State, ending};
use super::ask::Ask;
use super::plan::{Step, StepId, word};
use crate::layout::Layout;
use crate::{Failure, env_var};

const LIMIT: Duration = Duration::from_secs(60);
/// How long output may still arrive after a command has ended: a process it left behind can hold
/// the pipe open for good.
const DRAIN: Duration = Duration::from_secs(1);
const PLUGIN: &str = "airspace@airspace";
const MARKETPLACE: [&str; 5] = [
    "plugin",
    "marketplace",
    "add",
    "mayberuk/airspace",
    "--json",
];
const INSTALL: [&str; 4] = ["plugin", "install", PLUGIN, "--json"];
const CLAUDE_MCP_ADD: [&str; 6] = ["mcp", "add", "--scope", "user", "airspace", "--"];
const RUN_BY_HAND: &str = "to connect it by hand, run:\n  ";
const CHOICES: [&str; 3] = [
    "Yes, read only: it can see the queue, waits, results and logs (recommended)",
    "Yes, and it may start and cancel its own jobs\n     Those jobs run as you, outside the \
     agent's sandbox, and the agent may not ask you first.",
    "No",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Agent {
    Claude,
    Codex,
    Cursor,
    ClaudeMcp,
}

impl Agent {
    fn name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::ClaudeMcp => "Claude Code's MCP server",
            Self::Codex => "Codex",
            Self::Cursor => "Cursor",
        }
    }

    fn step(self) -> StepId {
        match self {
            Self::Claude | Self::ClaudeMcp => StepId::Claude,
            Self::Codex => StepId::Codex,
            Self::Cursor => StepId::Cursor,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Read,
    Submit,
    ClaudeMcp { plugin: bool, submit: bool },
}

pub type Chosen = [Option<Mode>; 3];

pub(super) fn claude_mcp_retry(detail: &str) -> Option<(&str, &str)> {
    let (failure, command) = detail.rsplit_once(RUN_BY_HAND)?;
    let failure = failure.strip_suffix("; ")?;
    command
        .starts_with("claude mcp add ")
        .then_some((failure, command))
}

fn claude_access(submit: bool) -> Mode {
    if submit { Mode::Submit } else { Mode::Read }
}

fn chosen_mode(agent: Agent, chosen: Chosen) -> Option<Mode> {
    let claude = chosen[Agent::Claude as usize];
    match (agent, claude) {
        (Agent::Claude, Some(Mode::ClaudeMcp { plugin, .. })) => plugin.then_some(Mode::Read),
        (Agent::ClaudeMcp, Some(Mode::ClaudeMcp { submit, .. })) => Some(claude_access(submit)),
        (Agent::ClaudeMcp, _) => None,
        _ => chosen[agent as usize],
    }
}

/// What an agent has under the name airspace.
pub enum Has {
    Nothing,
    Plugin,
    OtherPlugin(String),
    ClaudeMcp,
    /// The command and its arguments; `None` when the entry runs no command.
    Entry(Option<Vec<String>>),
    /// Cursor, where setup writes nothing: its file exists, or else its folder is a link.
    NoWrite {
        file_exists: bool,
    },
    Unread(String),
}

impl Has {
    fn asks(&self) -> bool {
        matches!(self, Self::Nothing | Self::Entry(_) | Self::NoWrite { .. })
    }
}

/// The agents that were found, and what each has.
pub type Seen = Vec<(Agent, Has)>;

pub fn ask(terminal: &mut impl Ask, seen: &Seen) -> Result<Chosen, Failure> {
    let mut chosen = Chosen::default();
    for (agent, has) in seen {
        if !has.asks() {
            continue;
        }
        let mode = if *agent == Agent::Claude {
            let question = "Connect Claude Code? Its plugin sends heavy builds and tests through \
                            airspace.";
            terminal.confirm(question, true)?.then_some(Mode::Read)
        } else {
            let question = format!("Connect {}?", agent.name());
            match terminal.choose(&question, &CHOICES, 0)? {
                0 => Some(Mode::Read),
                1 => Some(Mode::Submit),
                _ => None,
            }
        };
        if *agent == Agent::ClaudeMcp {
            if let Some(mode) = mode {
                let claude = &mut chosen[Agent::Claude as usize];
                *claude = Some(Mode::ClaudeMcp {
                    plugin: claude.is_some(),
                    submit: mode == Mode::Submit,
                });
            }
        } else {
            chosen[*agent as usize] = mode;
        }
    }
    Ok(chosen)
}

/// The group of the agent program being waited for. In a group of its own, the program gets no
/// Ctrl-C, so whoever ends setup on a signal has to end it.
#[derive(Clone, Default)]
pub struct Running(Arc<Mutex<Option<Pid>>>);

impl Running {
    /// Ends that group. No other program starts while the returned guard is held.
    pub fn end(&self) -> MutexGuard<'_, Option<Pid>> {
        let running = self.lock();
        if let Some(group) = *running {
            let _ = kill_process_group(group, Signal::KILL);
        }
        running
    }

    fn lock(&self) -> MutexGuard<'_, Option<Pid>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct Agents {
    claude: Option<PathBuf>,
    codex: Option<PathBuf>,
    /// The `~/.cursor` folder, when Cursor is there.
    cursor: Option<PathBuf>,
    /// Absolute, because an agent started from a desktop may not have `~/.local/bin` on `PATH`.
    aspc: PathBuf,
    limit: Duration,
    running: Running,
}

impl Agents {
    pub fn find(layout: &Layout) -> Self {
        let path = env_var("PATH").unwrap_or_default();
        let on_path = |name: &str| {
            std::env::split_paths(&path)
                // A relative entry would run whatever the current folder holds.
                .filter(|folder| folder.is_absolute())
                .map(|folder| folder.join(name))
                .find(|file| {
                    file.metadata()
                        .is_ok_and(|data| data.is_file() && data.permissions().mode() & 0o111 != 0)
                })
        };
        let folder = layout.home.join(".cursor");
        let cursor =
            layout.home.is_absolute() && (folder.is_dir() || on_path("cursor-agent").is_some());
        Self {
            claude: on_path("claude"),
            codex: on_path("codex"),
            cursor: cursor.then_some(folder),
            aspc: layout.bin.join("aspc"),
            limit: LIMIT,
            running: Running::default(),
        }
    }

    pub fn watched(self, running: &Running) -> Self {
        Self {
            running: running.clone(),
            ..self
        }
    }

    /// Changes nothing.
    pub fn look(&self) -> Seen {
        [
            (Agent::Claude, self.claude.is_some()),
            (Agent::ClaudeMcp, self.claude.is_some()),
            (Agent::Codex, self.codex.is_some()),
            (Agent::Cursor, self.cursor.is_some()),
        ]
        .into_iter()
        .filter(|(_, found)| *found)
        .map(|(agent, _)| (agent, self.has(agent)))
        .collect()
    }

    /// The steps for what was chosen, and what to tell the person about the rest. `chosen` is
    /// `None` when nobody was asked, which connects nothing.
    pub fn plan(&self, seen: &Seen, chosen: Option<Chosen>) -> (Vec<Step>, Vec<String>) {
        let (mut steps, mut notes): (Vec<Step>, _) = (Vec::new(), Vec::new());
        for (agent, has) in seen {
            let agent = *agent;
            let mode = match chosen {
                Some(chosen) => match chosen_mode(agent, chosen) {
                    None if has.asks() => continue,
                    mode => mode.unwrap_or(Mode::Read),
                },
                None => match has {
                    Has::Entry(Some(entry)) if *entry == self.server(agent, Mode::Submit) => {
                        Mode::Submit
                    }
                    _ => Mode::Read,
                },
            };
            if let Some(note) = self.left_alone(agent, has, mode) {
                notes.push(note);
            } else if chosen.is_some() {
                if agent == Agent::ClaudeMcp
                    && let Some(plugin) = steps.last_mut().filter(|step| step.id == StepId::Claude)
                {
                    plugin.title.push_str(" and connect its MCP server");
                    plugin.commands.extend(self.commands(agent, mode));
                    continue;
                }
                steps.push(Step {
                    id: agent.step(),
                    title: self.title(agent, mode),
                    commands: self.commands(agent, mode),
                    waits_for: None,
                });
            } else {
                notes.push(format!("{}: {}", agent.name(), self.by_hand(agent, mode)));
            }
        }
        (steps, notes)
    }

    /// Reads the agent again before writing, so that an entry made while the person was deciding
    /// is not overwritten.
    pub fn connect(&self, agent: Agent, mode: Mode) -> (State, String) {
        let Mode::ClaudeMcp { plugin, submit } = mode else {
            return self.connect_one(agent, mode);
        };
        let plugin = plugin.then(|| self.connect_one(Agent::Claude, Mode::Read));
        let (state, detail) = self.connect_one(Agent::ClaudeMcp, claude_access(submit));
        let Some((plugin_state, plugin_detail)) = plugin else {
            return (state, detail);
        };
        let state = match (plugin_state, state) {
            (State::Failed, _) | (_, State::Failed) => State::Failed,
            (State::Done, _) | (_, State::Done) => State::Done,
            _ => State::Skipped,
        };
        (state, format!("{plugin_detail}\n{detail}"))
    }

    fn connect_one(&self, agent: Agent, mode: Mode) -> (State, String) {
        let has = self.has(agent);
        if let Some(note) = self.left_alone(agent, &has, mode) {
            let state = if matches!(has, Has::Unread(_)) {
                State::Failed
            } else {
                State::Skipped
            };
            return (state, note);
        }
        let outcome = match agent {
            Agent::Claude => self.add_plugin(),
            Agent::ClaudeMcp => self.add_to_claude(mode),
            Agent::Codex => self.add_to_codex(mode),
            Agent::Cursor => self.create_for_cursor(mode),
        };
        match outcome {
            Ok(detail) => (State::Done, detail),
            Err(why) => (
                State::Failed,
                format!("{why}; {}", self.by_hand(agent, mode)),
            ),
        }
    }

    /// Why setup changes nothing for this agent, or `None` when it may connect it.
    fn left_alone(&self, agent: Agent, has: &Has, mode: Mode) -> Option<String> {
        let name = agent.name();
        Some(match has {
            Has::Nothing => return None,
            Has::Plugin => format!("{name} has the airspace plugin already."),
            Has::OtherPlugin(id) => format!(
                "{name} has another plugin named airspace, {}. Setup leaves the plugin as it is, \
                 because two hooks would both rewrite commands.",
                plain(id)
            ),
            Has::ClaudeMcp => "Claude Code already has an airspace MCP server.".to_owned(),
            Has::Entry(Some(entry)) if *entry == self.server(agent, mode) => {
                format!("{name} is connected already.")
            }
            Has::Entry(_) => {
                let change = if agent == Agent::Codex {
                    format!(
                        "to replace it, run:\n  {}",
                        self.commands(agent, mode).join("\n  ")
                    )
                } else {
                    format!(
                        "to change it, make the entry under \"mcpServers\" in {} this:\n  {}",
                        self.cursor_file().display(),
                        self.cursor_entry(mode)
                    )
                };
                // The entry's arguments, environment or URL can hold credentials.
                format!(
                    "{name} has another airspace entry, which differs from setup's and which \
                     setup leaves as it is.\n{change}"
                )
            }
            Has::NoWrite { file_exists: true } => format!(
                "{name}: setup does not write {}, because it exists. Add this under \
                 \"mcpServers\" in it:\n  {}",
                self.cursor_file().display(),
                self.cursor_entry(mode)
            ),
            Has::NoWrite { file_exists: false } => format!(
                "{name}: setup writes nothing through a linked folder; {}",
                self.by_hand(agent, mode)
            ),
            Has::Unread(why) => {
                let first = match agent {
                    Agent::Codex => {
                        "run `codex mcp get airspace` first, because adding replaces an \
                        entry of that name without asking; then "
                    }
                    Agent::ClaudeMcp => "check `claude mcp get airspace` first; then ",
                    _ => "",
                };
                format!("{name}: {why}; {first}{}", self.by_hand(agent, mode))
            }
        })
    }

    fn server(&self, agent: Agent, mode: Mode) -> Vec<String> {
        let mut server = vec![self.aspc.to_string_lossy().into_owned(), "mcp".to_owned()];
        if mode == Mode::Submit {
            server.push("--allow-submit".to_owned());
        }
        // Cursor does not start a server in the project's folder.
        if agent == Agent::Cursor {
            server.extend(["--root".to_owned(), "${workspaceFolder}".to_owned()]);
        }
        server
    }

    fn title(&self, agent: Agent, mode: Mode) -> String {
        let how = if mode == Mode::Submit {
            "and let it start and cancel jobs"
        } else {
            "read only"
        };
        match agent {
            Agent::Claude => "Connect Claude Code: add the airspace plugin".to_owned(),
            Agent::ClaudeMcp => format!("Connect Claude Code's MCP server, {how}"),
            Agent::Codex => format!("Connect Codex, {how}"),
            Agent::Cursor => format!(
                "Connect Cursor, {how}: create {} with",
                self.cursor_file().display()
            ),
        }
    }

    fn commands(&self, agent: Agent, mode: Mode) -> Vec<String> {
        match agent {
            Agent::Claude => vec![
                format!("claude {}", MARKETPLACE.join(" ")),
                format!("claude {}", INSTALL.join(" ")),
            ],
            Agent::ClaudeMcp => vec![format!(
                "claude {} {}",
                CLAUDE_MCP_ADD.join(" "),
                words(&self.server(agent, mode))
            )],
            Agent::Codex => vec![format!(
                "codex mcp add airspace -- {}",
                words(&self.server(agent, mode))
            )],
            Agent::Cursor => vec![self.cursor_json(mode).to_string()],
        }
    }

    fn by_hand(&self, agent: Agent, mode: Mode) -> String {
        let commands = self.commands(agent, mode).join("\n  ");
        if agent == Agent::Cursor {
            let file = self.cursor_file();
            format!(
                "to connect it by hand, put this in {}:\n  {commands}",
                file.display()
            )
        } else {
            format!("{RUN_BY_HAND}{commands}")
        }
    }

    fn cursor_file(&self) -> PathBuf {
        self.cursor.clone().unwrap_or_default().join("mcp.json")
    }

    fn cursor_server(&self, mode: Mode) -> Value {
        let server = self.server(Agent::Cursor, mode);
        json!({"command": server[0], "args": server[1..]})
    }

    fn cursor_json(&self, mode: Mode) -> Value {
        json!({"mcpServers": {"airspace": self.cursor_server(mode)}})
    }

    fn cursor_entry(&self, mode: Mode) -> String {
        format!("\"airspace\": {}", self.cursor_server(mode))
    }

    fn has(&self, agent: Agent) -> Has {
        match agent {
            Agent::Claude => self.claude_has(),
            Agent::ClaudeMcp => self.claude_mcp_has(),
            Agent::Codex => self.codex_has(),
            Agent::Cursor => self.cursor_has(),
        }
    }

    fn claude_has(&self) -> Has {
        let args = ["plugin", "list", "--json"];
        let what = "claude plugin list --json";
        let ran = match self.run(self.claude.as_deref(), what, &args) {
            Ok(ran) if ran.status.success() => ran,
            Ok(ran) => return Has::Unread(ran.failure(what)),
            Err(why) => return Has::Unread(why),
        };
        let Ok(plugins) = serde_json::from_str::<Vec<Value>>(&ran.stdout) else {
            return Has::Unread(format!("{what} gave no list"));
        };
        if plugins.iter().any(|plugin| plugin["id"] == PLUGIN) {
            return Has::Plugin;
        }
        plugins
            .iter()
            .filter(|plugin| plugin["enabled"] == true)
            .filter_map(|plugin| plugin["id"].as_str())
            .find(|id| id.starts_with("airspace@"))
            .map_or(Has::Nothing, |id| Has::OtherPlugin(id.to_owned()))
    }

    fn claude_mcp_has(&self) -> Has {
        let what = "claude mcp get airspace";
        let ran = match self.run(self.claude.as_deref(), what, &["mcp", "get", "airspace"]) {
            Ok(ran) => ran,
            Err(why) => return Has::Unread(why),
        };
        match ran.status.code() {
            Some(0) => Has::ClaudeMcp,
            Some(1)
                if [&ran.stdout, &ran.stderr].iter().any(|output| {
                    last_line(output)
                        .is_some_and(|line| line.starts_with("No MCP server named \"airspace\"."))
                }) =>
            {
                Has::Nothing
            }
            _ => Has::Unread(ran.failure(what)),
        }
    }

    fn codex_has(&self) -> Has {
        let args = ["mcp", "get", "airspace", "--json"];
        let what = "codex mcp get airspace --json";
        let ran = match self.run(self.codex.as_deref(), what, &args) {
            Ok(ran) => ran,
            Err(why) => return Has::Unread(why),
        };
        match ran.status.code() {
            Some(0) => serde_json::from_str::<Value>(&ran.stdout).map_or_else(
                |_| Has::Unread(format!("{what} gave no entry")),
                |entry| Has::Entry(command_line(&entry["transport"])),
            ),
            Some(1) => Has::Nothing,
            _ => Has::Unread(ran.failure(what)),
        }
    }

    fn cursor_has(&self) -> Has {
        let file = self.cursor_file();
        if file.symlink_metadata().is_ok() {
            // Reading a pipe would never end.
            let settings: Value = file
                .is_file()
                .then(|| fs::read(&file).ok())
                .flatten()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default();
            return match settings["mcpServers"].get("airspace") {
                Some(entry) => Has::Entry(command_line(entry)),
                None => Has::NoWrite { file_exists: true },
            };
        }
        let linked = self
            .cursor
            .as_ref()
            .is_some_and(|folder| folder.is_symlink());
        if linked {
            Has::NoWrite { file_exists: false }
        } else {
            Has::Nothing
        }
    }

    fn add_plugin(&self) -> Result<String, String> {
        for args in [&MARKETPLACE[..], &INSTALL] {
            let what = format!("claude {}", args.join(" "));
            let ran = self.run(self.claude.as_deref(), &what, args)?;
            let said: Value = last_line(&ran.stdout)
                .and_then(|line| serde_json::from_str(line).ok())
                .unwrap_or_default();
            if !(ran.status.success() && said["outcome"] == "ok") {
                return Err(ran.failure(&what));
            }
        }
        Ok("Claude Code has the airspace plugin; new sessions load it".to_owned())
    }

    fn add_to_claude(&self, mode: Mode) -> Result<String, String> {
        let server = self.server(Agent::ClaudeMcp, mode);
        let mut args = CLAUDE_MCP_ADD.to_vec();
        args.extend(server.iter().map(String::as_str));
        let what = "claude mcp add";
        let ran = self.run(self.claude.as_deref(), what, &args)?;
        if ran.status.success() {
            Ok("Claude Code is connected to the airspace MCP server".to_owned())
        } else {
            Err(ran.failure(what))
        }
    }

    fn add_to_codex(&self, mode: Mode) -> Result<String, String> {
        let server = self.server(Agent::Codex, mode);
        let mut args = vec!["mcp", "add", "airspace", "--"];
        args.extend(server.iter().map(String::as_str));
        let what = "codex mcp add";
        let ran = self.run(self.codex.as_deref(), what, &args)?;
        if ran.status.success() {
            Ok("Codex is connected".to_owned())
        } else {
            Err(ran.failure(what))
        }
    }

    fn create_for_cursor(&self, mode: Mode) -> Result<String, String> {
        let file = self.cursor_file();
        let failed = |error: std::io::Error| format!("{}: {error}", file.display());
        if let Some(folder) = file.parent() {
            fs::create_dir_all(folder).map_err(failed)?;
        }
        let mut created = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file)
            .map_err(failed)?;
        let text = format!("{:#}\n", self.cursor_json(mode));
        created
            .set_permissions(fs::Permissions::from_mode(0o600))
            .and_then(|()| created.write_all(text.as_bytes()))
            .and_then(|()| created.sync_all())
            .map_err(|error| {
                // This call created it, and half a file would stop every later setup.
                let _ = fs::remove_file(&file);
                failed(error)
            })?;
        Ok(format!("created {}", file.display()))
    }

    /// Runs an agent's program within the time limit. Its output is returned and never
    /// shown, because it can hold other servers' settings.
    fn run(&self, program: Option<&Path>, what: &str, args: &[&str]) -> Result<Ran, String> {
        let program = program.ok_or_else(|| format!("{what}: the program is gone"))?;
        let not_run = |error: std::io::Error| format!("{what} did not run: {error}");
        let deadline = Instant::now() + self.limit;
        // Held over the spawn, so that no program can start unseen.
        let mut running = self.running.lock();
        // In a group of its own, so that the limit ends what it started too.
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(not_run)?;
        *running = Some(Pid::from_child(&child));
        drop(running);
        let stdout = child.stdout.take().map(drain);
        let stderr = child.stderr.take().map(drain);
        let status = loop {
            // Held while the child may be reaped: after that its id can name another group.
            let mut running = self.running.lock();
            let ended = child.try_wait().map_err(not_run)?;
            if ended.is_some() || Instant::now() >= deadline {
                if ended.is_none() {
                    // Not yet waited for, so the id still names this group.
                    let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
                    let _ = child.wait();
                }
                *running = None;
                break ended;
            }
            drop(running);
            thread::sleep(Duration::from_millis(10));
        };
        let Some(status) = status else {
            return Err(format!("{what} took over {} seconds", self.limit.as_secs()));
        };
        let until = Instant::now() + DRAIN;
        Ok(Ran {
            status,
            stdout: collect(stdout.as_ref(), until),
            stderr: collect(stderr.as_ref(), until),
        })
    }
}

struct Ran {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

impl Ran {
    /// Only the last line of what the program said.
    fn failure(&self, what: &str) -> String {
        let why = last_line(&self.stderr)
            .or_else(|| last_line(&self.stdout))
            .map_or_else(|| ending(self.status), str::to_owned);
        format!("{what} failed: {}", plain(&why))
    }
}

fn drain(mut pipe: impl Read + Send + 'static) -> Receiver<Vec<u8>> {
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let mut chunk = [0; 4096];
        while let Ok(read @ 1..) = pipe.read(&mut chunk) {
            if send.send(chunk[..read].to_vec()).is_err() {
                break;
            }
        }
    });
    receive
}

fn collect(from: Option<&Receiver<Vec<u8>>>, until: Instant) -> String {
    let mut all = Vec::new();
    if let Some(from) = from {
        while let Ok(chunk) = from.recv_timeout(until.saturating_duration_since(Instant::now())) {
            all.extend(chunk);
        }
    }
    String::from_utf8_lossy(&all).into_owned()
}

fn last_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).rfind(|line| !line.is_empty())
}

/// What another program said must not steer the person's terminal.
fn plain(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}

/// The `command` and `args` of a server entry. Its other keys, such as `env`, can hold secrets.
fn command_line(entry: &Value) -> Option<Vec<String>> {
    let mut line = vec![entry["command"].as_str()?.to_owned()];
    for arg in entry["args"].as_array().into_iter().flatten() {
        line.push(arg.as_str()?.to_owned());
    }
    Some(line)
}

fn words(line: &[String]) -> String {
    line.iter()
        .map(|part| word(Path::new(part)))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Claude Code and Codex as one stub, which hangs on the arguments that match `hangs`.
    fn hanging(folder: &Path, hangs: &str) -> Agents {
        let stub = folder.join("stub");
        let pid = folder.join("pid");
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in\n{hangs}) sleep 30 & echo $! >'{}'; wait ;;\n\
             'plugin list --json') echo '[]' ;;\n'mcp get '*) exit 1 ;;\n*) exit 99 ;;\nesac\n",
            pid.display()
        );
        fs::write(&stub, script).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        Agents {
            claude: Some(stub.clone()),
            codex: Some(stub),
            cursor: None,
            aspc: "/p/bin/aspc".into(),
            limit: Duration::from_secs(1),
            running: Running::default(),
        }
    }

    /// Whether the process the stub left running has ended. It may stay a zombie for a while.
    fn ended(folder: &Path) -> bool {
        let pid = fs::read_to_string(folder.join("pid")).unwrap();
        let stat = format!("/proc/{}/stat", pid.trim());
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            match fs::read_to_string(&stat) {
                Ok(text) if !text.contains(") Z ") => thread::yield_now(),
                _ => return true,
            }
        }
        false
    }

    #[test]
    fn a_command_that_hangs_is_ended_and_the_command_to_run_by_hand_is_given() {
        for (hangs, agent, why, by_hand) in [
            (
                "'plugin list --json'",
                Agent::Claude,
                "claude plugin list --json took over 1 seconds",
                "claude plugin install airspace@airspace --json",
            ),
            (
                "'plugin marketplace add '*",
                Agent::Claude,
                "claude plugin marketplace add mayberuk/airspace --json took over 1 seconds",
                "claude plugin install airspace@airspace --json",
            ),
            (
                "'mcp get '*",
                Agent::Codex,
                "codex mcp get airspace --json took over 1 seconds",
                "codex mcp add airspace -- /p/bin/aspc mcp",
            ),
            (
                "'mcp add '*",
                Agent::Codex,
                "codex mcp add took over 1 seconds",
                "codex mcp add airspace -- /p/bin/aspc mcp",
            ),
        ] {
            let folder = tempfile::tempdir().unwrap();
            let agents = hanging(folder.path(), hangs);

            let (state, detail) = agents.connect(agent, Mode::Read);

            assert_eq!(state, State::Failed, "{hangs}: {detail}");
            assert!(detail.contains(why), "{hangs}: {detail}");
            assert!(detail.ends_with(by_hand), "{hangs}: {detail}");
            assert!(ended(folder.path()), "{hangs}");
        }
    }

    /// A signal ends the whole process, so it takes one of its own: this test again, as a child.
    #[test]
    fn a_signal_during_a_read_ends_the_program_before_setup_exits() {
        const FOLDER: &str = "AIRSPACE_TEST_INTERRUPTED_READ";
        if let Some(folder) = env_var(FOLDER) {
            crate::interrupt::install(false).unwrap();
            let watch = crate::setup::Watch::start();
            let mut agents = hanging(Path::new(&folder), "'plugin list --json'");
            agents.limit = LIMIT;
            agents.watched(&watch.running).look();
            watch.end();
            return;
        }
        let folder = tempfile::tempdir().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "setup::agents::tests::a_signal_during_a_read_ends_the_program_before_setup_exits",
            ])
            .env(FOLDER, folder.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while !fs::read_to_string(folder.path().join("pid")).is_ok_and(|pid| pid.ends_with('\n')) {
            assert!(Instant::now() < until, "the read did not start");
            thread::sleep(Duration::from_millis(10));
        }

        rustix::process::kill_process(Pid::from_child(&child), Signal::INT).unwrap();

        assert_eq!(child.wait().unwrap().code(), Some(130));
        assert!(ended(folder.path()));
    }

    #[test]
    fn an_agent_gets_60_seconds() {
        let layout = Layout::from_env(|_| None);
        assert_eq!(Agents::find(&layout).limit, Duration::from_secs(60));
    }
}
