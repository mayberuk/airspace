//! `aspc setup` connecting agents: an installed, stopped airspace with stub agent programs.

use std::fs;
use std::io::{Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use serde_json::{Value, json};
use tempfile::TempDir;

const COMMIT: &str = "1111111111111111111111111111111111111111";
const START: &str = "Start airspace now, and each time you log in? [Y/n]";
const CLAUDE: &str =
    "Connect Claude Code? Its plugin sends heavy builds and tests through airspace. [Y/n]";
const AGREE: &str = "Make these changes? [y/N]";
const SECRET: &str = "sk-very-secret";

const LIST: &str = "claude plugin list --json";
const MARKETPLACE: &str = "claude plugin marketplace add mayberuk/airspace --json";
const INSTALL: &str = "claude plugin install airspace@airspace --json";
const GET: &str = "codex mcp get airspace --json";
const CLAUDE_GET: &str = "claude mcp get airspace";
const CLAUDE_MCP: &str = "Claude Code's MCP server";
const NO_CLAUDE_SERVER: &str =
    r#"echo 'No MCP server named "airspace". Run `claude mcp add` to add one.' >&2; exit 1"#;
const CLAUDE_SERVER: &str = "echo 'airspace:\n  Scope: User config\n  Command: existing'";

const OK: &str = "echo '{\"outcome\":\"ok\"}'";
const EMPTY: &str = "echo '[]'";
const ABSENT: &str = "echo \"Error: No MCP server named 'airspace' found.\" >&2; exit 1";
const ADDED: &str = "echo Added";

fn choice_question(name: &str) -> String {
    format!(
        "Connect {name}?\n  \
         1  Yes, read only: it can see the queue, waits, results and logs (recommended)\n  \
         2  Yes, and it may start and cancel its own jobs\n     \
         Those jobs run as you, outside the agent's sandbox, and the agent may not ask you \
         first.\n  \
         3  No\n\
         Choice [1]:"
    )
}

struct Fixture {
    /// Beside the build output, so the program can be linked in without being copied.
    root: TempDir,
    /// For the call log and for a socket path short enough to bind.
    run: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            root: tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap(),
            run: tempfile::tempdir().unwrap(),
        };
        let version = format!("lib/{COMMIT}");
        for folder in ["home", "state", "xdg", "stubs", "prefix/bin"] {
            fs::create_dir_all(fixture.path(folder)).unwrap();
        }
        fs::create_dir_all(fixture.path(&version).join("bin")).unwrap();
        fs::hard_link(
            env!("CARGO_BIN_EXE_aspc"),
            fixture.path(&version).join("bin/aspc"),
        )
        .unwrap();
        let manifest = json!({"format":1,"commit":COMMIT,"version":"0.1.0","files":{},
            "restart_safe":true,"state_epoch":1,"shim_proto":1,"inputs_format":1});
        fs::write(
            fixture.path(&version).join("MANIFEST.json"),
            manifest.to_string(),
        )
        .unwrap();
        symlink(COMMIT, fixture.path("lib/current")).unwrap();
        for name in ["aspc", "airspaced"] {
            symlink(
                fixture.path("lib/current/bin").join(name),
                fixture.path("prefix/bin").join(name),
            )
            .unwrap();
        }
        // A stated limit, so that the installed program does not ask about it.
        fs::write(
            fixture.path("machine.toml"),
            "[profiles.desk]\nmax_threads = 1\n",
        )
        .unwrap();
        let cat = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|folder| folder.join("cat"))
            .find(|path| path.is_file())
            .unwrap();
        symlink(cat, fixture.path("stubs/cat")).unwrap();
        fixture.stub(
            "systemctl",
            "case \"$*\" in\n'--user --version') echo 'systemd 257 (257.1)' ;;\n\
             '--user show -p ControlGroup --value') echo / ;;\n'--user show -p UnitPath --value') echo /absent ;;\n\
             '--user show -p Id --value -- airspace.service') echo airspace.service ;;\n\
             '--user show -p LoadState --value -- airspace.service') echo not-found ;;\n\
             '--user show -p ActiveState --value -- airspace.service') echo inactive ;;\n\
             '--user show -p FragmentPath --value -- airspace.service') echo ;;\n*) exit 99 ;;\nesac",
        );
        fixture.stub(
            "loginctl",
            "case \"$1\" in\nshow-user) echo Linger=yes ;;\n*) exit 99 ;;\nesac",
        );
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(name)
    }

    fn aspc(&self) -> String {
        self.path("prefix/bin/aspc").display().to_string()
    }

    fn cursor_file(&self) -> PathBuf {
        self.path("home/.cursor/mcp.json")
    }

    fn stub(&self, program: &str, body: &str) {
        let path = self.path("stubs").join(program);
        let calls = self.run.path().join("calls");
        fs::write(
            &path,
            format!(
                "#!/bin/sh\necho \"{program} $*\" >>'{}'\n{body}\n",
                calls.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// An agent's stub: any other call, or a stdin that is not `/dev/null`, fails the test.
    fn agent(&self, program: &str, cases: &[(&str, &str)]) {
        let unexpected = self.run.path().join("unexpected");
        let unexpected = unexpected.display();
        let cases = cases
            .iter()
            .map(|(args, body)| format!("{args}) {body} ;;\n"))
            .collect::<Vec<_>>()
            .concat();
        self.stub(
            program,
            &format!(
                "[ /dev/stdin -ef /dev/null ] || echo stdin >>'{unexpected}'\n\
                 case \"$*\" in\n{cases}*) echo \"$0 $*\" >>'{unexpected}'; exit 99 ;;\nesac"
            ),
        );
    }

    fn claude(&self, list: &str, marketplace: &str, install: &str) {
        self.claude_with_mcp(list, marketplace, install, NO_CLAUDE_SERVER, ADDED);
    }

    fn claude_mcp_command(&self, submit: bool) -> String {
        format!(
            "claude mcp add --scope user airspace -- {} mcp{}",
            self.aspc(),
            if submit { " --allow-submit" } else { "" }
        )
    }

    fn claude_with_mcp(&self, list: &str, marketplace: &str, install: &str, get: &str, add: &str) {
        let read = self.claude_mcp_command(false);
        let submit = self.claude_mcp_command(true);
        let exact = format!("'{}'|'{}'", &read[7..], &submit[7..]);
        self.agent(
            "claude",
            &[
                ("'plugin list --json'", list),
                (
                    "'plugin marketplace add mayberuk/airspace --json'",
                    marketplace,
                ),
                ("'plugin install airspace@airspace --json'", install),
                ("'mcp get airspace'", get),
                (&exact, add),
            ],
        );
    }

    fn codex(&self, get: &str, add: &str) {
        let aspc = self.aspc();
        let exact = format!(
            "'mcp add airspace -- {aspc} mcp'|'mcp add airspace -- {aspc} mcp --allow-submit'"
        );
        self.agent(
            "codex",
            &[("'mcp get airspace --json'", get), (&exact, add)],
        );
    }

    /// All three agents, none of them connected.
    fn all(&self) {
        self.claude(EMPTY, OK, OK);
        self.codex(ABSENT, ADDED);
        self.agent("cursor-agent", &[]);
    }

    fn codex_entry(command: &str, args: &[&str]) -> String {
        let entry = json!({"name":"airspace","transport":{"type":"stdio","command":command,
            "args":args,"env":{"TOKEN":SECRET}}});
        format!("echo '{entry}'")
    }

    fn cursor_settings(&self, text: &str) {
        fs::create_dir_all(self.path("home/.cursor")).unwrap();
        fs::write(self.cursor_file(), text).unwrap();
    }

    fn calls(&self) -> Vec<String> {
        let calls = fs::read_to_string(self.run.path().join("calls")).unwrap_or_default();
        calls.lines().map(str::to_owned).collect()
    }

    fn agent_calls(&self) -> Vec<String> {
        let mut calls = self.calls();
        calls.retain(|call| !call.starts_with("systemctl ") && !call.starts_with("loginctl "));
        calls
    }

    fn assert_expected_calls(&self) {
        let unexpected = fs::read_to_string(self.run.path().join("unexpected")).unwrap_or_default();
        assert_eq!(unexpected, "");
    }

    fn command(&self, args: &[&str]) -> Command {
        let path =
            std::env::join_paths([self.path("stubs"), self.path("prefix/bin")].iter()).unwrap();
        let mut command = Command::new(self.path("prefix/bin/aspc"));
        command
            .arg("setup")
            .args(args)
            .env_clear()
            .current_dir(self.path("home"))
            .env("HOME", self.path("home"))
            .env("AIRSPACE_STATE_DIR", self.path("state"))
            .env("AIRSPACE_SOCKET", self.run.path().join("aspc.sock"))
            .env("AIRSPACE_CONFIG", self.path("machine.toml"))
            .env("AIRSPACE_LIB_DIR", self.path("lib"))
            .env("PREFIX", self.path("prefix"))
            .env("SYSTEMD_USER_DIR", self.path("units"))
            .env("XDG_RUNTIME_DIR", self.run.path())
            .env("XDG_CONFIG_HOME", self.path("xdg"))
            .env("PATH", path)
            .env("NO_COLOR", "1");
        command
    }

    /// Runs setup with no controlling terminal.
    fn run(&self, args: &[&str]) -> (Option<i32>, String, String) {
        let mut command = self.command(args);
        command.stdin(Stdio::null());
        unsafe {
            command.pre_exec(|| {
                rustix::process::setsid()?;
                Ok(())
            });
        }
        let output = command.output().unwrap();
        self.assert_expected_calls();
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    }

    /// Runs setup on a new terminal. Each pair waits for a prompt and types a reply; `before` is
    /// called with each prompt, before its reply.
    fn talk_with(
        &self,
        args: &[&str],
        replies: &[(&str, &str)],
        before: impl Fn(&str),
    ) -> (i32, String, String) {
        let (mut master, mut slave) = (-1, -1);
        let (mut master, slave) = unsafe {
            assert_eq!(
                libc::openpty(
                    &raw mut master,
                    &raw mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null()
                ),
                0
            );
            (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave))
        };
        for end in [&master, &slave] {
            rustix::io::fcntl_setfd(end, rustix::io::FdFlags::CLOEXEC).unwrap();
        }
        let terminal = slave.as_raw_fd();
        let mut command = self.command(args);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(slave.try_clone().unwrap());
        unsafe {
            command.pre_exec(move || {
                rustix::process::setsid()?;
                if libc::ioctl(terminal, libc::TIOCSCTTY, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        drop((command, slave));
        let mut seen = Vec::new();
        let mut answered = 0;
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut replies = replies.iter();
        let mut next = replies.next();
        loop {
            let text = String::from_utf8_lossy(&seen).into_owned();
            if let Some((prompt, reply)) = next
                && let Some(at) = text[answered..].find(prompt)
                && text.len() > answered + at + prompt.len()
            {
                answered += at + prompt.len();
                before(prompt);
                master.write_all(reply.as_bytes()).unwrap();
                next = replies.next();
                continue;
            }
            assert!(Instant::now() < deadline, "no {next:?} after {text}");
            let mut ready = [PollFd::new(&master, PollFlags::IN)];
            let wait = Timespec {
                tv_sec: 1,
                tv_nsec: 0,
            };
            poll(&mut ready, Some(&wait)).unwrap();
            if ready[0].revents().is_empty() {
                continue;
            }
            let mut chunk = [0; 1024];
            match master.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => seen.extend(chunk[..read].iter().filter(|&&byte| byte != b'\r')),
            }
        }
        let seen = String::from_utf8(seen).unwrap();
        assert_eq!(next, None, "{seen}");
        let output = child.wait_with_output().unwrap();
        self.assert_expected_calls();
        let stdout = String::from_utf8(output.stdout).unwrap();
        (output.status.code().unwrap(), stdout, seen)
    }

    fn talk(&self, replies: &[(&str, &str)]) -> (i32, String, String) {
        self.talk_with(&[], replies, |_| {})
    }
}

fn parsed(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn each_found_agent_is_connected_as_answered_and_only_after_the_last_yes() {
    for (reply, flags) in [("\n", &[][..]), ("2\n", &["--allow-submit"])] {
        let fixture = Fixture::new();
        fixture.all();
        let (codex, cursor) = (choice_question("Codex"), choice_question("Cursor"));
        let claude_mcp = choice_question(CLAUDE_MCP);

        let (code, stdout, seen) = fixture.talk_with(
            &[],
            &[
                (START, "n\n"),
                (CLAUDE, "\n"),
                (&claude_mcp, reply),
                (&codex, reply),
                (&cursor, reply),
                (AGREE, "y\n"),
            ],
            |prompt| {
                if prompt == AGREE {
                    assert_eq!(fixture.agent_calls(), [LIST, CLAUDE_GET, GET]);
                    assert!(!fixture.path("home/.cursor").exists());
                }
            },
        );

        assert_eq!(code, 0, "{stdout}{seen}");
        let typed = reply.trim_end();
        assert_eq!(
            seen,
            format!(
                "{START} n\n{CLAUDE} \n{claude_mcp} {typed}\n{codex} {typed}\n{cursor} {typed}\n{AGREE} y\n"
            )
        );
        let aspc = fixture.aspc();
        let mut server = vec!["mcp"];
        server.extend(flags);
        let add = format!("codex mcp add airspace -- {aspc} {}", server.join(" "));
        let claude_add = fixture.claude_mcp_command(!flags.is_empty());
        assert_eq!(
            fixture.agent_calls(),
            [
                LIST,
                CLAUDE_GET,
                GET,
                LIST,
                MARKETPLACE,
                INSTALL,
                CLAUDE_GET,
                &claude_add,
                GET,
                &add
            ]
        );

        server.extend(["--root", "${workspaceFolder}"]);
        let settings = json!({"mcpServers":{"airspace":{"command":aspc,"args":server}}});
        assert_eq!(parsed(&fixture.cursor_file()), settings);
        let mode = fs::metadata(fixture.cursor_file()).unwrap().mode();
        assert_eq!(mode & 0o7777, 0o600);

        for planned in [
            MARKETPLACE,
            INSTALL,
            &claude_add,
            &add,
            &settings.to_string(),
        ] {
            assert!(stdout.contains(&format!("     {planned}\n")), "{stdout}");
        }
        for ended in [
            "claude Claude Code has the airspace plugin; new sessions load it\n".to_owned(),
            "Claude Code is connected to the airspace MCP server\n".to_owned(),
            "codex Codex is connected\n".to_owned(),
            format!("cursor created {}\n", fixture.cursor_file().display()),
        ] {
            assert!(stdout.contains(&ended), "{stdout}");
        }
    }
}

#[test]
fn an_agent_that_is_not_there_is_not_mentioned() {
    let fixture = Fixture::new();

    let (code, stdout, seen) = fixture.talk(&[(START, "n\n")]);

    assert_eq!(code, 0, "{stdout}{seen}");
    assert_eq!(seen, format!("{START} n\n"));
    for name in ["Claude", "Codex", "Cursor"] {
        assert!(!stdout.contains(name), "{stdout}");
    }
    assert_eq!(fixture.agent_calls(), [""; 0]);
}

#[test]
fn a_no_to_an_agent_or_to_the_changes_connects_nothing() {
    let (codex, cursor) = (choice_question("Codex"), choice_question("Cursor"));
    let claude_mcp = choice_question(CLAUDE_MCP);
    for (claude, reply, agree) in [("n\n", "3\n", None), ("y\n", "1\n", Some("\n"))] {
        let fixture = Fixture::new();
        fixture.all();
        let mut replies = vec![
            (START, "n\n"),
            (CLAUDE, claude),
            (&claude_mcp, reply),
            (&codex, reply),
            (&cursor, reply),
        ];
        replies.extend(agree.map(|reply| (AGREE, reply)));

        let (code, stdout, seen) = fixture.talk(&replies);

        assert_eq!(code, 0, "{stdout}{seen}");
        assert_eq!(seen.contains(AGREE), agree.is_some(), "{seen}");
        assert_eq!(fixture.agent_calls(), [LIST, CLAUDE_GET, GET]);
        assert!(!fixture.cursor_file().exists());
    }
}

#[test]
fn yes_connects_no_agent_and_prints_how_to() {
    let fixture = Fixture::new();
    fixture.all();
    let _listener = UnixListener::bind(fixture.run.path().join("aspc.sock")).unwrap();
    fs::create_dir_all(fixture.path("units/default.target.wants")).unwrap();
    symlink(
        "x",
        fixture.path("units/default.target.wants/airspace.service"),
    )
    .unwrap();
    let aspc = fixture.aspc();
    let file = fixture.cursor_file();
    let settings = json!({"mcpServers":{"airspace":{"command":aspc,
        "args":["mcp","--root","${workspaceFolder}"]}}});
    let claude_add = fixture.claude_mcp_command(false);
    let notes = format!(
        "Claude Code: to connect it by hand, run:\n  {MARKETPLACE}\n  {INSTALL}\n\
         Claude Code's MCP server: to connect it by hand, run:\n  {claude_add}\n\
         Codex: to connect it by hand, run:\n  codex mcp add airspace -- {aspc} mcp\n\
         Cursor: to connect it by hand, put this in {}:\n  {settings}\n",
        file.display()
    );

    let (code, stdout, stderr) = fixture.run(&["--yes"]);

    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(
        stdout.ends_with(&format!("There is nothing to do.\n{notes}")),
        "{stdout}"
    );
    assert_eq!(fixture.agent_calls(), [LIST, CLAUDE_GET, GET]);
    assert!(!file.exists());

    let (code, stdout, stderr) = fixture.run(&["--yes", "--json"]);

    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    assert!(
        stderr.contains("aspc: Codex: to connect it by hand"),
        "{stderr}"
    );
}

#[test]
fn without_questions_or_yes_no_agent_is_run() {
    for (args, code) in [(&[][..], 64), (&["--dry-run"], 0)] {
        let fixture = Fixture::new();
        fixture.all();

        let (status, stdout, stderr) = fixture.run(args);

        assert_eq!(status, Some(code), "{stdout}{stderr}");
        assert_eq!(fixture.agent_calls(), [""; 0]);
    }
}

#[test]
fn an_agent_that_is_connected_is_left_alone() {
    for submit in [false, true] {
        let fixture = Fixture::new();
        let aspc = fixture.aspc();
        let mut server = vec!["mcp"];
        server.extend(submit.then_some("--allow-submit"));
        // Even one that is turned off counts as there.
        let list = "echo '[{\"id\":\"airspace@airspace\",\"enabled\":false}]'";
        fixture.claude_with_mcp(list, OK, OK, CLAUDE_SERVER, "exit 99");
        fixture.codex(&Fixture::codex_entry(&aspc, &server), ADDED);
        server.extend(["--root", "${workspaceFolder}"]);
        let settings = json!({"mcpServers":{"airspace":{"command":aspc,"args":server}}});
        fixture.cursor_settings(&settings.to_string());
        let reply = if submit { "2\n" } else { "1\n" };
        let (codex, cursor) = (choice_question("Codex"), choice_question("Cursor"));
        let connected = "Claude Code has the airspace plugin already.\n\
                         Claude Code already has an airspace MCP server.\n\
                         Codex is connected already.\nCursor is connected already.\n";

        let (code, stdout, seen) =
            fixture.talk(&[(START, "n\n"), (&codex, reply), (&cursor, reply)]);

        assert_eq!(code, 0, "{stdout}{seen}");
        assert!(
            !seen.contains(CLAUDE) && !seen.contains(CLAUDE_MCP) && !seen.contains(AGREE),
            "{seen}"
        );
        assert!(stdout.ends_with(connected), "{stdout}");
        assert_eq!(fixture.agent_calls(), [LIST, CLAUDE_GET, GET]);

        let (code, stdout, stderr) = fixture.run(&["--yes", "--dry-run"]);

        assert_eq!(code, Some(0), "{stdout}{stderr}");
        assert!(stdout.ends_with(connected), "{stdout}");
        assert_eq!(
            fs::read_to_string(fixture.cursor_file()).unwrap(),
            settings.to_string()
        );
    }
}

#[test]
fn failed_claude_mcp_registration_reports_the_command_and_setup_continues() {
    let fixture = Fixture::new();
    fixture.claude_with_mcp(
        EMPTY,
        OK,
        OK,
        NO_CLAUDE_SERVER,
        "echo 'permission denied' >&2; exit 1",
    );
    fixture.codex(ABSENT, ADDED);
    let (code, stdout, seen) = fixture.talk(&[
        (START, "n\n"),
        (CLAUDE, "n\n"),
        (&choice_question(CLAUDE_MCP), "1\n"),
        (&choice_question("Codex"), "1\n"),
        (AGREE, "y\n"),
    ]);
    assert_eq!(code, 0, "{stdout}{seen}");
    let command = fixture.claude_mcp_command(false);
    let codex_add = format!("codex mcp add airspace -- {} mcp", fixture.aspc());
    assert_eq!(
        fixture.agent_calls(),
        [LIST, CLAUDE_GET, GET, CLAUDE_GET, &command, GET, &codex_add]
    );
    let (plan, continued) = stdout
        .split_once("claude claude mcp add failed: permission denied\n")
        .expect(&stdout);
    assert!(plan.contains(&format!("     {command}\n")), "{stdout}");
    assert!(continued.contains("codex Codex is connected\n"), "{stdout}");
    assert!(
        continued.ends_with(&format!(
            "To connect Claude Code's MCP server by hand, run:\n  {command}\n"
        )),
        "{stdout}"
    );
}

#[test]
fn failed_claude_mcp_registration_leaves_the_manual_command_last() {
    let fixture = Fixture::new();
    fixture.claude_with_mcp(
        EMPTY,
        OK,
        OK,
        NO_CLAUDE_SERVER,
        "echo 'permission denied' >&2; exit 1",
    );

    let (code, stdout, seen) = fixture.talk(&[
        (START, "n\n"),
        (CLAUDE, "y\n"),
        (&choice_question(CLAUDE_MCP), "2\n"),
        (AGREE, "y\n"),
    ]);

    assert_eq!(code, 0, "{stdout}{seen}");
    assert!(
        stdout.contains("Claude Code has the airspace plugin; new sessions load it\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("claude mcp add failed: permission denied"),
        "{stdout}"
    );
    let command = fixture.claude_mcp_command(true);
    assert_eq!(
        stdout.lines().last().map(str::trim_start),
        Some(command.as_str()),
        "{stdout}"
    );
}

#[test]
fn claude_mcp_lookup_errors_do_not_authorize_an_add() {
    let fixture = Fixture::new();
    fixture.claude_with_mcp(
        EMPTY,
        OK,
        OK,
        "echo 'configuration unreadable' >&2; exit 1",
        "exit 99",
    );
    let (code, stdout, seen) = fixture.talk(&[(START, "n\n"), (CLAUDE, "n\n")]);
    assert_eq!(code, 0, "{stdout}{seen}");
    assert_eq!(seen, format!("{START} n\n{CLAUDE} n\n"));
    assert_eq!(fixture.agent_calls(), [LIST, CLAUDE_GET]);
    assert!(
        stdout.contains("claude mcp get airspace failed: configuration unreadable"),
        "{stdout}"
    );
}

#[test]
fn another_codex_entry_is_left_and_the_replacing_command_is_printed() {
    for (entry, submit, reply) in [
        (("/other/aspc", &["mcp"][..]), false, "1\n"),
        (("", &["mcp"]), true, "2\n"),
        (("", &["mcp", "--allow-submit"]), false, "1\n"),
        (("url", &[]), false, "1\n"),
        (("/other/aspc", &["--token", SECRET]), false, "1\n"),
    ] {
        let fixture = Fixture::new();
        let aspc = fixture.aspc();
        let get = match entry.0 {
            "url" => format!("echo '{{\"transport\":{{\"url\":\"http://x/?k={SECRET}\"}}}}'"),
            "" => Fixture::codex_entry(&aspc, entry.1),
            command => Fixture::codex_entry(command, entry.1),
        };
        fixture.codex(&get, ADDED);
        let flag = if submit { " --allow-submit" } else { "" };

        let (code, stdout, seen) =
            fixture.talk(&[(START, "n\n"), (&choice_question("Codex"), reply)]);

        assert_eq!(code, 0, "{stdout}{seen}");
        let note = format!(
            "Codex has another airspace entry, which differs from setup's and which setup \
             leaves as it is.\nto replace it, run:\n  codex mcp add airspace -- {aspc} mcp{flag}\n"
        );
        assert!(stdout.ends_with(&note), "{stdout}");
        assert!(!stdout.contains("/other/aspc"), "{stdout}");
        assert!(
            !format!("{stdout}{seen}").contains(SECRET),
            "{stdout}{seen}"
        );
        assert_eq!(fixture.agent_calls(), [GET]);
    }
}

#[test]
fn an_existing_cursor_file_is_never_written() {
    let other = format!(r#"{{"mcpServers":{{"db":{{"env":{{"K":"{SECRET}"}}}}}}}}"#);
    let differs = r#"{"mcpServers":{"airspace":{"command":"/other/aspc","args":["mcp"]}}}"#;
    for (before, said) in [
        (
            other.as_str(),
            "because it exists. Add this under \"mcpServers\" in it:",
        ),
        (
            "{ // not JSON",
            "because it exists. Add this under \"mcpServers\" in it:",
        ),
        (
            "",
            "because it exists. Add this under \"mcpServers\" in it:",
        ),
        (differs, "leaves as it is.\nto change it, make the entry"),
    ] {
        let fixture = Fixture::new();
        fixture.cursor_settings(before);

        let (code, stdout, seen) =
            fixture.talk(&[(START, "n\n"), (&choice_question("Cursor"), "2\n")]);

        assert_eq!(code, 0, "{stdout}{seen}");
        assert!(stdout.contains(said), "{stdout}");
        let entry = stdout.lines().last().unwrap().trim();
        let entry: Value = serde_json::from_str(&format!("{{{entry}}}")).unwrap();
        assert_eq!(
            entry,
            json!({"airspace":{"command":fixture.aspc(),
                "args":["mcp","--allow-submit","--root","${workspaceFolder}"]}})
        );
        assert_eq!(fs::read_to_string(fixture.cursor_file()).unwrap(), before);
        assert!(!seen.contains(AGREE), "{seen}");
        assert!(
            !format!("{stdout}{seen}").contains(SECRET),
            "{stdout}{seen}"
        );
    }
}

#[test]
fn nothing_is_written_through_a_linked_cursor_folder() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.path("dotfiles")).unwrap();
    symlink(fixture.path("dotfiles"), fixture.path("home/.cursor")).unwrap();

    let (code, stdout, seen) = fixture.talk(&[(START, "n\n"), (&choice_question("Cursor"), "1\n")]);

    assert_eq!(code, 0, "{stdout}{seen}");
    let note = format!(
        "Cursor: setup writes nothing through a linked folder; to connect it by hand, put this \
         in {}:\n",
        fixture.cursor_file().display()
    );
    assert!(stdout.contains(&note), "{stdout}");
    assert_eq!(fs::read_dir(fixture.path("dotfiles")).unwrap().count(), 0);
}

#[test]
fn another_airspace_plugin_stops_the_claude_plugin_only_when_it_is_enabled() {
    for enabled in [true, false] {
        let fixture = Fixture::new();
        let list = format!("echo '[{{\"id\":\"airspace@fork\",\"enabled\":{enabled}}}]'");
        fixture.claude(&list, OK, OK);
        let claude_mcp = choice_question(CLAUDE_MCP);
        let mut replies = vec![(START, "n\n")];
        if !enabled {
            replies.push((CLAUDE, "y\n"));
        }
        replies.push((&claude_mcp, "3\n"));
        if !enabled {
            replies.push((AGREE, "y\n"));
        }

        let (code, stdout, seen) = fixture.talk(&replies);

        assert_eq!(code, 0, "{stdout}{seen}");
        let note = "Claude Code has another plugin named airspace, airspace@fork. Setup leaves the \
                    plugin as it is, because two hooks would both rewrite commands.\n";
        assert_eq!(stdout.contains(note), enabled, "{stdout}");
        assert_eq!(seen.contains(CLAUDE), !enabled, "{seen}");
        let added: &[&str] = if enabled {
            &[LIST, CLAUDE_GET]
        } else {
            &[LIST, CLAUDE_GET, LIST, MARKETPLACE, INSTALL]
        };
        assert_eq!(fixture.agent_calls(), added);
    }
}

#[test]
fn a_change_that_fails_is_said_and_the_other_agents_are_still_connected() {
    let loud = format!("echo '{SECRET}' >&2; echo 'last words' >&2; exit 1");
    let refused = format!("echo '{SECRET}'; echo '{{\"outcome\":\"failed\"}}'");
    let escaping = "printf 'clear\\033[2J\\n' >&2; exit 1";
    for (marketplace, install, ran, why) in [
        (
            loud.as_str(),
            OK,
            &[MARKETPLACE][..],
            format!("{MARKETPLACE} failed: last words"),
        ),
        (
            OK,
            refused.as_str(),
            &[MARKETPLACE, INSTALL],
            format!("{INSTALL} failed: {{\"outcome\":\"failed\"}}"),
        ),
        (
            escaping,
            OK,
            &[MARKETPLACE],
            format!("{MARKETPLACE} failed: clear\u{fffd}[2J"),
        ),
    ] {
        let fixture = Fixture::new();
        fixture.claude(EMPTY, marketplace, install);
        fixture.codex(ABSENT, &loud);
        // A file where the folder belongs, so that nothing can be created in it.
        fixture.agent("cursor-agent", &[]);
        fs::write(fixture.path("home/.cursor"), "").unwrap();

        let (code, stdout, seen) = fixture.talk(&[
            (START, "n\n"),
            (CLAUDE, "y\n"),
            (&choice_question(CLAUDE_MCP), "3\n"),
            (&choice_question("Codex"), "1\n"),
            (&choice_question("Cursor"), "1\n"),
            (AGREE, "y\n"),
        ]);

        assert_eq!(code, 0, "{stdout}{seen}");
        let aspc = fixture.aspc();
        let by_hand = "to connect it by hand, run:";
        for said in [
            format!("claude {why}; {by_hand}\n  {MARKETPLACE}\n  {INSTALL}\n"),
            format!(
                "codex codex mcp add failed: last words; {by_hand}\n  \
                 codex mcp add airspace -- {aspc} mcp\n"
            ),
            format!("cursor {}: ", fixture.cursor_file().display()),
        ] {
            assert!(stdout.contains(&said), "{said}\n{stdout}");
        }
        assert!(
            !format!("{stdout}{seen}").contains(SECRET),
            "{stdout}{seen}"
        );
        let add = format!("codex mcp add airspace -- {aspc} mcp");
        let calls = [&[LIST, CLAUDE_GET, GET, LIST][..], ran, &[GET, &add]].concat();
        assert_eq!(fixture.agent_calls(), calls);
    }
}

#[test]
fn an_agent_that_cannot_be_read_is_not_asked_about() {
    let loud = format!("echo '{SECRET}' >&2; echo 'last words' >&2; exit 2");
    let garbage = "echo garbage";
    for (read, claude_why, codex_why) in [
        (
            loud.as_str(),
            format!("{LIST} failed: last words"),
            format!("{GET} failed: last words"),
        ),
        (
            garbage,
            format!("{LIST} gave no list"),
            format!("{GET} gave no entry"),
        ),
    ] {
        let fixture = Fixture::new();
        fixture.claude_with_mcp(read, OK, OK, CLAUDE_SERVER, "exit 99");
        fixture.codex(read, ADDED);

        let (code, stdout, seen) = fixture.talk(&[(START, "n\n")]);

        assert_eq!(code, 0, "{stdout}{seen}");
        assert_eq!(seen, format!("{START} n\n"));
        let aspc = fixture.aspc();
        let notes = format!(
            "Claude Code: {claude_why}; to connect it by hand, run:\n  {MARKETPLACE}\n  \
             {INSTALL}\n\
             Claude Code already has an airspace MCP server.\n\
             Codex: {codex_why}; run `codex mcp get airspace` first, because adding replaces an \
             entry of that name without asking; then to connect it by hand, run:\n  \
             codex mcp add airspace -- {aspc} mcp\n"
        );
        assert!(stdout.ends_with(&notes), "{stdout}");
        assert!(!stdout.contains(SECRET), "{stdout}");
        assert_eq!(fixture.agent_calls(), [LIST, CLAUDE_GET, GET]);
    }
}

#[test]
fn what_appears_while_the_person_decides_is_not_overwritten() {
    let fixture = Fixture::new();
    let entry = fixture.run.path().join("entry");
    let get = format!(
        "if [ -e '{0}' ]; then cat '{0}'; else exit 1; fi",
        entry.display()
    );
    fixture.codex(&get, ADDED);
    let claude = format!(
        "if [ -e '{}' ]; then {CLAUDE_SERVER}; else {NO_CLAUDE_SERVER}; fi",
        entry.display()
    );
    fixture.claude_with_mcp(EMPTY, OK, OK, &claude, "exit 99");
    fixture.agent("cursor-agent", &[]);

    let (code, stdout, seen) = fixture.talk_with(
        &[],
        &[
            (START, "n\n"),
            (CLAUDE, "n\n"),
            (&choice_question(CLAUDE_MCP), "1\n"),
            (&choice_question("Codex"), "1\n"),
            (&choice_question("Cursor"), "1\n"),
            (AGREE, "y\n"),
        ],
        |prompt| {
            if prompt == AGREE {
                let other = json!({"transport":{"command":"/other/aspc","args":["mcp"]}});
                fs::write(&entry, other.to_string()).unwrap();
                fixture.cursor_settings("{}");
            }
        },
    );

    assert_eq!(code, 0, "{stdout}{seen}");
    assert_eq!(
        fixture.agent_calls(),
        [LIST, CLAUDE_GET, GET, CLAUDE_GET, GET]
    );
    assert!(
        stdout.contains("claude Claude Code already has an airspace MCP server."),
        "{stdout}"
    );
    assert_eq!(fs::read_to_string(fixture.cursor_file()).unwrap(), "{}");
    assert!(
        stdout.contains("codex Codex has another airspace entry"),
        "{stdout}"
    );
    assert!(
        stdout.contains("cursor Cursor: setup does not write"),
        "{stdout}"
    );
}

#[test]
fn yes_never_prints_what_another_entry_runs() {
    let fixture = Fixture::new();
    fixture.codex(
        &Fixture::codex_entry("/other/aspc", &["--token", SECRET]),
        ADDED,
    );
    let other = json!({"mcpServers":{"airspace":{"command":"/other/aspc",
        "args":["--token", SECRET],"url":SECRET}}});
    fixture.cursor_settings(&other.to_string());

    let (code, stdout, stderr) = fixture.run(&["--yes", "--dry-run"]);

    assert_eq!(code, Some(0), "{stdout}{stderr}");
    let said = format!("{stdout}{stderr}");
    for name in ["Codex", "Cursor"] {
        assert!(
            said.contains(&format!("{name} has another airspace entry")),
            "{said}"
        );
    }
    assert!(!said.contains(SECRET), "{said}");
    assert!(!said.contains("/other/aspc"), "{said}");
}
