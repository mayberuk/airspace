use std::collections::BTreeMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::fd::FromRawFd as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use serde_json::{Value, json};
use tempfile::TempDir;

const NEW: &str = "1111111111111111111111111111111111111111";
const OLD: &str = "2222222222222222222222222222222222222222";
const READS: [&str; 2] = [
    "systemctl --user --version",
    "systemctl --user show -p ControlGroup --value",
];
const WAITS: &str = "a program that pauses CI jobs";
const PATH_LINE: &str = "add this line to your shell's start-up file: \
                         export PATH=\"$HOME/.local/bin:$PATH\"";
const ONLY_PLAN: &str = "aspc setup can only show its plan in this build; run it with --dry-run";

fn threads() -> u32 {
    let stat = fs::read_to_string("/proc/stat").unwrap();
    let cpus = stat.lines().filter(|line| {
        line.strip_prefix("cpu")
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
    });
    u32::try_from(cpus.count()).unwrap()
}

struct Fixture {
    /// Beside the build output, so the program can be linked into a bundle without being copied.
    root: TempDir,
    /// Outside `root`, for the stubs' call log and for a socket path short enough to bind.
    run: TempDir,
}

impl Fixture {
    /// A machine with nothing installed, where lingering is off.
    fn new() -> Self {
        let fixture = Self {
            root: tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap(),
            run: tempfile::tempdir().unwrap(),
        };
        for folder in ["home", "state", "xdg", "stubs", "prefix/bin"] {
            fs::create_dir_all(fixture.path(folder)).unwrap();
        }
        for tool in ["bash", "dirname", "basename", "readlink", "sleep"] {
            let found = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .map(|folder| folder.join(tool))
                .find(|path| path.is_file())
                .unwrap();
            symlink(found, fixture.path("stubs").join(tool)).unwrap();
        }
        fixture.systemctl("echo 'systemd 257 (257.1)'", "echo /");
        fixture.linger("no");
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(name)
    }

    fn text(&self, name: &str) -> String {
        self.path(name).display().to_string()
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

    fn systemctl(&self, version: &str, group: &str) {
        self.stub(
            "systemctl",
            &format!(
                "case \"$*\" in\n'--user --version') {version} ;;\n\
                 '--user show -p ControlGroup --value') {group} ;;\n*) exit 99 ;;\nesac"
            ),
        );
    }

    fn linger(&self, state: &str) {
        self.stub(
            "loginctl",
            &format!(
                "[ \"$*\" = 'show-user {} --property=Linger' ] || exit 99\necho Linger={state}",
                airspace_host::user_id()
            ),
        );
    }

    /// An unpacked release of version `version` at commit [`NEW`].
    fn bundle(&self, version: &str) {
        self.program("dist/bundle/bin/aspc");
        self.manifest("dist/bundle", NEW, version);
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/install.sh");
        fs::copy(script, self.path("dist/bundle/install.sh")).unwrap();
    }

    fn program(&self, name: &str) {
        let to = self.path(name);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::hard_link(env!("CARGO_BIN_EXE_aspc"), to).unwrap();
    }

    fn manifest(&self, folder: &str, commit: &str, version: &str) {
        fs::create_dir_all(self.path(folder)).unwrap();
        let manifest = json!({"format":1,"commit":commit,"version":version,"files":{},
            "restart_safe":true,"state_epoch":1,"shim_proto":1,"inputs_format":1});
        fs::write(
            self.path(folder).join("MANIFEST.json"),
            manifest.to_string(),
        )
        .unwrap();
    }

    fn installed(&self, commit: &str, version: &str) {
        self.manifest(&format!("lib/{commit}"), commit, version);
        symlink(commit, self.path("lib/current")).unwrap();
        for name in ["aspc", "airspaced"] {
            symlink(
                self.path("lib/current/bin").join(name),
                self.path("prefix/bin").join(name),
            )
            .unwrap();
        }
    }

    fn plain_install(&self) {
        for name in ["aspc", "airspaced"] {
            fs::write(self.path("prefix/bin").join(name), "old").unwrap();
        }
    }

    fn fence(&self) {
        let folder = self.path("xdg/airspace/upgrade.d");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("ci"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(folder.join("ci"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Enabled and answering, for as long as the listener is held.
    fn started(&self) -> UnixListener {
        let wants = self.path("units/default.target.wants");
        fs::create_dir_all(&wants).unwrap();
        symlink("../airspace.service", wants.join("airspace.service")).unwrap();
        UnixListener::bind(self.run.path().join("aspc.sock")).unwrap()
    }

    fn environment(&self, command: &mut Command) {
        let path =
            std::env::join_paths([self.path("stubs"), self.path("prefix/bin")].iter()).unwrap();
        command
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
    }

    fn command(&self, program: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(program);
        command.arg("setup").args(args);
        self.environment(&mut command);
        command
    }

    fn bundled(&self) -> PathBuf {
        self.path("dist/bundle/bin/aspc")
    }

    fn snapshot(&self) -> BTreeMap<PathBuf, (u32, u64, i64, i64, Option<PathBuf>)> {
        fn walk(
            folder: &Path,
            found: &mut BTreeMap<PathBuf, (u32, u64, i64, i64, Option<PathBuf>)>,
        ) {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                let data = path.symlink_metadata().unwrap();
                if data.is_dir() {
                    walk(&path, found);
                }
                let target = fs::read_link(&path).ok();
                found.insert(
                    path,
                    (
                        data.mode(),
                        data.len(),
                        data.mtime(),
                        data.mtime_nsec(),
                        target,
                    ),
                );
            }
        }
        let mut found = BTreeMap::new();
        walk(self.root.path(), &mut found);
        found
    }

    /// No file may change and `systemctl` may only be read.
    fn untouched<T>(&self, act: impl FnOnce() -> T) -> T {
        let before = self.snapshot();
        let result = act();
        assert_eq!(self.snapshot(), before);
        let calls = fs::read_to_string(self.run.path().join("calls")).unwrap_or_default();
        for call in calls.lines() {
            assert!(
                READS.contains(&call)
                    || call
                        == format!(
                            "loginctl show-user {} --property=Linger",
                            airspace_host::user_id()
                        ),
                "{call}"
            );
        }
        result
    }

    /// Runs setup with no controlling terminal.
    fn run(&self, program: &Path, args: &[&str]) -> (Option<i32>, String, String) {
        let mut command = self.command(program, args);
        command.stdin(Stdio::null());
        // A session of its own has no terminal, whatever runs the tests.
        unsafe {
            command.pre_exec(|| {
                rustix::process::setsid()?;
                Ok(())
            });
        }
        parts(&self.untouched(|| command.output().unwrap()))
    }

    fn plan(&self, args: &[&str]) -> Value {
        let mut all = vec!["--dry-run", "--json"];
        all.extend(args);
        let (code, stdout, stderr) = self.run(&self.bundled(), &all);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        assert_eq!(stdout.lines().count(), 1, "{stdout}");
        serde_json::from_str(&stdout).unwrap()
    }

    /// What the bundle's own installer says it would do.
    fn install_lines(&self, flag: Option<&str>) -> Vec<String> {
        let mut command = Command::new("bash");
        command
            .arg(self.path("dist/bundle/install.sh"))
            .arg("--dry-run")
            .args(flag)
            .arg("--bundle")
            .arg(self.path("dist/bundle"));
        self.environment(&mut command);
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("+ ").map(str::to_owned))
            .collect()
    }

    /// Runs setup on a new terminal. Each pair waits for a prompt and types a reply; `stdin`
    /// stands for the script that setup was started by.
    fn on_terminal(&self, args: &[&str], replies: &[(&str, &str)]) -> (i32, String, String) {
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
        let mut command = self.command(&self.bundled(), args);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(slave);
        unsafe {
            command.pre_exec(|| {
                rustix::process::setsid()?;
                if libc::ioctl(2, libc::TIOCSCTTY, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        self.untouched(|| {
            let mut child = command.spawn().unwrap();
            drop(command);
            // A run that asks nothing may be gone already.
            let _ = child.stdin.take().unwrap().write_all(b"n\nn\nn\n");
            let mut seen = Vec::new();
            let mut answered = 0;
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut replies = replies.iter();
            let mut next = replies.next();
            loop {
                if let Some((prompt, reply)) = next
                    && let Some(at) = find(&seen[answered..], prompt.as_bytes())
                {
                    answered += at + prompt.len();
                    master.write_all(reply.as_bytes()).unwrap();
                    next = replies.next();
                    continue;
                }
                let mut ready = [PollFd::new(&master, PollFlags::IN)];
                let wait = Timespec {
                    tv_sec: 1,
                    tv_nsec: 0,
                };
                poll(&mut ready, Some(&wait)).unwrap();
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    panic!("no {next:?} after {}", String::from_utf8_lossy(&seen));
                }
                if ready[0].revents().is_empty() {
                    continue;
                }
                let mut chunk = [0; 1024];
                match master.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    // The terminal ends each line with a carriage return too.
                    Ok(read) => seen.extend(chunk[..read].iter().filter(|&&byte| byte != b'\r')),
                }
            }
            assert_eq!(next, None, "{}", String::from_utf8_lossy(&seen));
            let output = child.wait_with_output().unwrap();
            (
                output.status.code().unwrap(),
                String::from_utf8(output.stdout).unwrap(),
                String::from_utf8(seen).unwrap(),
            )
        })
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn parts(output: &Output) -> (Option<i32>, String, String) {
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Commands as the text plan lists them.
fn indented(commands: &[String]) -> String {
    commands
        .iter()
        .map(|command| ["     ", command, "\n"].concat())
        .collect()
}

fn ids(plan: &Value) -> Vec<&str> {
    plan["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["id"].as_str().unwrap())
        .collect()
}

fn step<'a>(plan: &'a Value, id: &str) -> &'a Value {
    plan["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["id"] == id)
        .unwrap_or_else(|| panic!("no {id} step in {plan}"))
}

fn check(name: &str, detail: &str) -> Value {
    json!({"name":name,"ok":true,"required":name != "path","detail":detail,"fix":null})
}

#[test]
fn a_clean_machine_gets_every_check_and_step() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    let install = fixture.install_lines(Some("--enable"));
    assert!(install.contains(&"systemctl --user restart airspace.service".to_owned()));
    assert!(install.contains(&"systemctl --user enable airspace.service".to_owned()));
    let aspc = fixture.text("prefix/bin/aspc");
    let account = format!("user id {}; jobs will run as you", airspace_host::user_id());
    let account = if airspace_host::user_id() == 0 {
        "root; jobs will run as root".to_owned()
    } else {
        account
    };
    let on_path = format!("{} is on PATH", fixture.text("prefix/bin"));
    let checks = [
        ("platform", format!("{} Linux", std::env::consts::ARCH)),
        ("account", account),
        ("systemd", "version 257".to_owned()),
        (
            "user-manager",
            "the systemd user manager answers".to_owned(),
        ),
        (
            "cgroup",
            "cgroup v2 with the cpu and memory controllers".to_owned(),
        ),
        ("path", on_path),
        ("install", "nothing is installed".to_owned()),
    ];

    // The fixture clears the environment, so no user name is set and the id stands for it.
    let user = match airspace_host::user_id() {
        0 => "root".to_owned(),
        uid => uid.to_string(),
    };
    let linger = format!(
        "Turn lingering on, so airspace keeps running after you log out (to undo: loginctl \
         disable-linger {user})"
    );

    assert_eq!(
        fixture.plan(&[]),
        json!({"type":"setup_plan","from":null,"to":{"commit":NEW,"version":"0.1.0"},
        "checks": checks.iter().map(|(name, detail)| check(name, detail)).collect::<Vec<_>>(),
        "steps":[
            {"id":"install","title":"Install airspace 0.1.0 and start it",
                "commands":install,"waits_for":null},
            {"id":"linger","title":linger,
                "commands":["loginctl enable-linger"],"waits_for":null},
            {"id":"doctor","title":"Check the install",
                "commands":[format!("{aspc} doctor")],"waits_for":null},
            {"id":"first-job","title":"Run a first job",
                "commands":[format!("{aspc} run -- true")],"waits_for":null},
        ]})
    );

    let (code, stdout, stderr) = fixture.run(&fixture.bundled(), &["--dry-run"]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    let rows: String = checks
        .iter()
        .map(|(name, detail)| ["✓ ", name, " ", detail, "\n"].concat())
        .collect();
    let expected = format!(
        "{rows}This is what setup will do:\n1. Install airspace 0.1.0 and start it\n{}\
         2. {linger}\n     loginctl enable-linger\n\
         3. Check the install\n     {aspc} doctor\n\
         4. Run a first job\n     {aspc} run -- true\n",
        indented(&install)
    );
    assert_eq!(stdout, expected);
}

#[test]
fn an_existing_install_switches_only_with_a_fence_or_the_flag() {
    for (fence, flags, waits, upgrade_flag) in [
        (false, &[][..], Some(WAITS), ""),
        (false, &["--yes"][..], Some(WAITS), ""),
        (false, &["--no-ci-fence"][..], None, " --no-ci-fence"),
        (true, &[][..], None, ""),
        (true, &["--no-ci-fence"][..], None, " --no-ci-fence"),
    ] {
        let fixture = Fixture::new();
        fixture.bundle("0.1.0");
        fixture.installed(OLD, "0.0.9");
        if fence {
            fixture.fence();
        }

        let plan = fixture.plan(flags);

        assert_eq!(
            ids(&plan),
            ["import", "switch", "start", "linger", "doctor", "first-job"]
        );
        assert_eq!(plan["from"], json!({"commit":OLD,"version":"0.0.9"}));
        assert_eq!(
            step(&plan, "import")["commands"],
            json!(fixture.install_lines(None))
        );
        assert_eq!(
            step(&plan, "switch"),
            &json!({"id":"switch","title":"Switch to airspace 0.1.0","waits_for":waits,
            "commands":[format!(
                "{} upgrade --when-safe{upgrade_flag}",
                fixture.text("prefix/bin/aspc")
            )]}),
            "{fence} {flags:?}"
        );
        assert_eq!(
            step(&plan, "start")["commands"],
            json!([
                "systemctl --user daemon-reload",
                "systemctl --user enable --now airspace.service"
            ])
        );
    }
}

#[test]
fn yes_alone_shows_the_waiting_switch_and_exits_64() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fixture.installed(OLD, "0.0.9");
    let _daemon = fixture.started();

    let (code, stdout, stderr) = fixture.run(&fixture.bundled(), &["--yes"]);

    assert_eq!(code, Some(64), "{stdout}{stderr}");
    assert!(stderr.contains(ONLY_PLAN), "{stderr}");
    assert!(!stdout.contains("Start airspace now"), "{stdout}");
    let waiting = format!(
        "     {} upgrade --when-safe\n   waits for {WAITS}\n   put it in {}; docs/contract.md, \
         \"Install layout and upgrade\", says what it must do; then run the command above\n",
        fixture.text("prefix/bin/aspc"),
        fixture.text("xdg/airspace/upgrade.d")
    );
    assert!(stdout.contains(&waiting), "{stdout}");
}

#[test]
fn an_older_bundle_is_imported_and_not_switched_to() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fixture.installed(OLD, "0.2.0");
    let note = format!(
        "the bundle is older than what is installed; to go back, use: \
         aspc upgrade --when-safe --to {NEW}"
    );

    for (args, code) in [
        (&["--dry-run", "--no-ci-fence"][..], 0),
        (&["--yes"][..], 64),
    ] {
        let (status, stdout, stderr) = fixture.run(&fixture.bundled(), args);

        assert_eq!(status, Some(code), "{stdout}{stderr}");
        assert!(stdout.contains("Add airspace 0.1.0"), "{stdout}");
        assert!(!stdout.contains("Switch to"), "{stdout}");
        assert!(stdout.lines().any(|line| line == note), "{stdout}");
    }
}

#[test]
fn json_keeps_the_way_back_off_the_plan_line() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fixture.installed(OLD, "0.2.0");

    let (code, stdout, stderr) = fixture.run(&fixture.bundled(), &["--dry-run", "--json"]);

    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    assert_eq!(
        stderr,
        format!(
            "aspc: the bundle is older than what is installed; to go back, use: \
             aspc upgrade --when-safe --to {NEW}\n"
        )
    );
}

#[test]
fn what_setup_cannot_read_or_trust_stops_it() {
    for (case, code, said) in [
        ("damaged manifest", 65, "dist/bundle/MANIFEST.json"),
        (
            "failing installer",
            1,
            "install.sh --dry-run failed: broken\n",
        ),
        (
            "open fence program",
            64,
            "ci can be written by group or others\n",
        ),
    ] {
        let fixture = Fixture::new();
        fixture.bundle("0.1.0");
        match case {
            "damaged manifest" => {
                fs::write(fixture.path("dist/bundle/MANIFEST.json"), "{").unwrap();
            }
            "failing installer" => fs::write(
                fixture.path("dist/bundle/install.sh"),
                "echo broken >&2\nexit 3\n",
            )
            .unwrap(),
            _ => {
                fixture.installed(OLD, "0.0.9");
                fixture.fence();
                let program = fixture.path("xdg/airspace/upgrade.d/ci");
                fs::set_permissions(program, fs::Permissions::from_mode(0o775)).unwrap();
            }
        }

        let (status, stdout, stderr) = fixture.run(&fixture.bundled(), &["--dry-run"]);

        assert_eq!(status, Some(code), "{case}: {stdout}{stderr}");
        assert!(stderr.contains(said), "{case}: {stderr}");
        assert!(!stdout.contains("This is what setup will do"), "{stdout}");
    }
}

#[test]
fn a_plain_install_is_upgraded_by_the_imported_program() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fixture.plain_install();

    let plan = fixture.plan(&["--no-ci-fence"]);

    assert_eq!(plan["from"], Value::Null);
    assert_eq!(
        plan["checks"][6],
        check("install", "an older install without version folders")
    );
    assert_eq!(
        ids(&plan),
        ["import", "switch", "start", "linger", "doctor", "first-job"]
    );
    assert_eq!(
        step(&plan, "switch")["commands"],
        json!([format!(
            "{} upgrade --when-safe --no-ci-fence",
            fixture.text(&format!("lib/{NEW}/bin/aspc"))
        )])
    );
}

#[test]
fn the_installed_commit_adds_no_install_step_and_licenses_are_kept_once() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fixture.installed(NEW, "0.1.0");
    fs::create_dir_all(fixture.path("dist/licenses")).unwrap();
    fixture.linger("yes");
    let _daemon = fixture.started();

    let plan = fixture.plan(&[]);

    assert_eq!(ids(&plan), ["licenses", "doctor", "first-job"]);
    let kept = fixture.text(&format!("lib/licenses/{NEW}"));
    assert_eq!(
        step(&plan, "licenses")["commands"],
        json!([
            format!("mkdir -p {kept}"),
            format!("cp -R {}/. {kept}", fixture.text("dist/licenses"))
        ])
    );

    fs::create_dir_all(&kept).unwrap();
    let (code, stdout, stderr) = fixture.run(&fixture.bundled(), &["--dry-run"]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.ends_with("There is nothing to do.\n"), "{stdout}");
}

#[test]
fn the_installed_program_offers_only_what_is_missing() {
    let fixture = Fixture::new();
    fixture.installed(NEW, "0.1.0");
    fixture.program(&format!("lib/{NEW}/bin/aspc"));
    let installed = fixture.path("prefix/bin/aspc");

    let (code, stdout, stderr) = fixture.run(&installed, &["--dry-run", "--json"]);

    assert_eq!(code, Some(0), "{stdout}{stderr}");
    let plan: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(plan["to"], Value::Null);
    assert_eq!(ids(&plan), ["start", "linger", "doctor", "first-job"]);
}

#[test]
fn a_program_outside_any_release_is_refused_on_an_empty_machine() {
    let fixture = Fixture::new();
    fixture.program("elsewhere/aspc");

    let (code, stdout, stderr) = fixture.run(&fixture.path("elsewhere/aspc"), &["--dry-run"]);

    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "aspc: this aspc is not part of a release; in a checkout, run packaging/install.sh\n"
    );
}

#[test]
fn a_job_may_not_run_setup() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    let mut command = fixture.command(&fixture.bundled(), &["--dry-run"]);
    command.env("AIRSPACE_JOB_ID", "j-1");

    let (code, stdout, stderr) = parts(&fixture.untouched(|| command.output().unwrap()));

    assert_eq!(code, Some(64), "{stdout}{stderr}");
    assert_eq!(stdout, "");
    assert!(
        stderr.starts_with(
            "aspc: aspc setup cannot run inside an airspace job; run it from your own shell\n"
        ),
        "{stderr}"
    );
}

/// The failed checks' `[name, detail, fix]` of a run that must refuse, and its text output.
fn refused(fixture: &Fixture) -> (Vec<[String; 3]>, String) {
    let (code, stdout, stderr) = fixture.run(&fixture.bundled(), &["--dry-run"]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert_eq!(stderr, "aspc: nothing was changed\n");
    assert!(!stdout.contains("This is what setup will do"), "{stdout}");

    let (code, json, _) = fixture.run(&fixture.bundled(), &["--dry-run", "--json"]);
    assert_eq!(code, Some(1), "{json}");
    let plan: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(plan["steps"], json!([]));
    let checks = plan["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 7);
    let failed = checks
        .iter()
        .filter(|check| check["ok"] == false)
        .map(|check| {
            let fix = check["fix"].as_str().unwrap();
            assert!(stdout.contains(&format!("    fix: {fix}\n")), "{stdout}");
            ["name", "detail", "fix"].map(|key| check[key].as_str().unwrap().to_owned())
        })
        .collect();
    (failed, stdout)
}

fn failed(name: &str, detail: &str, fix: &str) -> [String; 3] {
    [name, detail, fix].map(str::to_owned)
}

#[test]
fn a_failed_check_stops_setup_and_says_why() {
    let new = "echo 'systemd 257 (x)'";
    let old = failed(
        "systemd",
        "version 253; 254 or newer is needed to keep jobs over a restart",
        "use a distribution release with systemd 254 or newer",
    );
    let silent = failed(
        "user-manager",
        "the systemd user manager does not answer",
        "log in directly (a console or SSH), not with su or sudo -i, then try again",
    );
    let undelegated = failed(
        "cgroup",
        "the user manager lacks these controllers: cpu, memory",
        "add Delegate=cpu memory pids in a drop-in for user@.service, then log in again",
    );
    let cases = [
        ("echo 'systemd 253 (x)'", "echo /", old),
        (new, "exit 1", silent.clone()),
        // Bounded by the five seconds that setup waits.
        (new, "exec sleep 30", silent),
        (new, "echo /airspace-test-absent", undelegated),
    ];
    for (version, group, expected) in cases {
        let fixture = Fixture::new();
        fixture.bundle("0.1.0");
        fixture.systemctl(version, group);

        assert_eq!(refused(&fixture).0, [expected]);
    }
}

#[test]
fn every_check_is_shown_when_two_fail() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fixture.systemctl("echo 'systemd 253 (x)'", "exit 1");

    let (found, stdout) = refused(&fixture);

    assert_eq!(
        found.iter().map(|[name, ..]| name).collect::<Vec<_>>(),
        ["systemd", "user-manager"]
    );
    assert!(
        stdout.contains("✓ install nothing is installed\n"),
        "{stdout}"
    );
}

#[test]
fn files_setup_does_not_know_stop_it() {
    for case in ["foreign link", "lone aspc", "current is a folder"] {
        let fixture = Fixture::new();
        fixture.bundle("0.1.0");
        let found = match case {
            "foreign link" => {
                symlink("/usr/bin/true", fixture.path("prefix/bin/aspc")).unwrap();
                "prefix/bin/aspc"
            }
            "lone aspc" => {
                fs::write(fixture.path("prefix/bin/aspc"), "other").unwrap();
                "prefix/bin/aspc"
            }
            _ => {
                fs::create_dir_all(fixture.path("lib/current")).unwrap();
                "lib/current"
            }
        };

        let detail = format!("setup does not know this file: {}", fixture.text(found));
        let expected = failed("install", &detail, "move it away, then run setup again");
        assert_eq!(refused(&fixture).0, [expected], "{case}");
    }
}

#[test]
fn a_missing_path_entry_prints_the_line_and_goes_on() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fs::write(fixture.path("home/.bashrc"), "# mine\n").unwrap();
    let mut command = fixture.command(&fixture.bundled(), &["--dry-run"]);
    command.env("PATH", fixture.path("stubs"));

    let (code, stdout, stderr) = parts(&fixture.untouched(|| command.output().unwrap()));

    assert_eq!(code, Some(0), "{stdout}{stderr}");
    let row = format!(
        "… path {} is not on PATH\n    fix: {PATH_LINE}\n",
        fixture.text("prefix/bin")
    );
    assert!(stdout.contains(&row), "{stdout}");
    assert!(stdout.contains("This is what setup will do:"), "{stdout}");
}

#[test]
fn without_a_terminal_the_plan_is_shown_and_the_exit_is_64() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");

    let (code, stdout, stderr) = fixture.run(&fixture.bundled(), &[]);

    assert_eq!(code, Some(64), "{stdout}{stderr}");
    assert!(stdout.contains("1. Install airspace 0.1.0"), "{stdout}");
    assert!(stderr.contains(ONLY_PLAN), "{stderr}");
}

const START: &str = "Start airspace now, and each time you log in? [Y/n]";
const LINGER: &str =
    "Keep airspace running after you log out? Agents and jobs over SSH need this. [Y/n]";
const RUNNERS: &str = "Do CI runners on this machine start jobs through airspace?\n  1  No\n  \
                       2  Yes\n  3  I am not sure\nChoice [3]:";

fn switch_question(hint: &str) -> String {
    format!(
        "Switch from 0.0.9 to 0.1.0 now? Running jobs are not lost. It can wait up to 15 minutes. \
         {hint}"
    )
}

/// The limit question of a machine whose config leaves one thread free.
fn limit_question() -> String {
    let limit = threads() - 1;
    let half = (threads() / 2).max(1);
    format!(
        "How much of this machine may airspace use?\n  1  Most of it: {limit} threads, with 1 \
         left for you (recommended)\n  2  Half of it: {half} threads\n  3  Another number of \
         threads\nChoice [1]:"
    )
}

fn existing() -> Fixture {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fixture.installed(OLD, "0.0.9");
    fs::write(
        fixture.path("machine.toml"),
        "[cpu]\nheadroom_threads = 1\n",
    )
    .unwrap();
    fixture
}

#[test]
fn a_terminal_asks_each_question_in_order_and_plans_the_answers() {
    let fixture = existing();
    let limit = threads() - 1;
    let how_many = format!("How many threads (1 to {limit})?");
    let switch = switch_question("[Y/n]");

    let (code, stdout, seen) = fixture.on_terminal(
        &[],
        &[
            ("Choice [1]:", "3\n"),
            (&how_many, "1\n"),
            (START, "n\n"),
            (LINGER, "y\n"),
            (&switch, "yes\n"),
            ("Choice [3]:", "1\n"),
        ],
    );

    assert_eq!(code, 64, "{stdout}{seen}");
    let expected = format!(
        "{} 3\n{how_many} 1\n{START} n\n{LINGER} y\n{switch} yes\n{RUNNERS} 1\n\
         aspc: {ONLY_PLAN}\nERROR_CODE=usage\n",
        limit_question()
    );
    assert_eq!(seen, expected);
    assert!(
        stdout.contains("config set profiles.desk.max_threads 1\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("upgrade --when-safe --no-ci-fence\n"),
        "{stdout}"
    );
    assert!(!stdout.contains("Start airspace now"), "{stdout}");
    assert!(stdout.contains("loginctl enable-linger"), "{stdout}");
}

#[test]
fn only_a_clear_no_about_ci_runners_plans_the_switch() {
    for runners in ["\n", "2\n", "3\n"] {
        let fixture = existing();
        let switch = switch_question("[Y/n]");

        let (code, stdout, seen) = fixture.on_terminal(
            &[],
            &[
                ("Choice [1]:", "2\n"),
                (START, "\n"),
                (LINGER, "n\n"),
                (&switch, "\n"),
                ("Choice [3]:", runners),
            ],
        );

        assert_eq!(code, 64, "{stdout}{seen}");
        assert!(stdout.contains(&format!("waits for {WAITS}")), "{stdout}");
        let half = (threads() / 2).max(1);
        assert_eq!(
            stdout.contains(&format!("max_threads {half}\n")),
            half != threads() - 1,
            "{stdout}"
        );
        assert!(stdout.contains("Start airspace now"), "{stdout}");
        assert!(!stdout.contains("enable-linger"), "{stdout}");
    }
}

#[test]
fn a_declined_switch_or_a_fence_asks_nothing_about_ci() {
    for (fence, flags, answer, switches) in [
        (false, &[][..], "n\n", false),
        (true, &[][..], "y\n", true),
        (false, &["--no-ci-fence"][..], "y\n", true),
    ] {
        let fixture = existing();
        if fence {
            fixture.fence();
        }
        let switch = switch_question("[Y/n]");

        let (code, stdout, seen) = fixture.on_terminal(
            flags,
            &[
                ("Choice [1]:", "\n"),
                (START, "\n"),
                (LINGER, "\n"),
                (&switch, answer),
            ],
        );

        assert_eq!(code, 64, "{stdout}{seen}");
        assert!(!seen.contains("CI runners"), "{seen}");
        assert_eq!(stdout.contains("Switch to airspace"), switches, "{stdout}");
        assert!(!stdout.contains("waits for"), "{stdout}");
        assert!(!stdout.contains("max_threads"), "{stdout}");
    }
}

#[test]
fn a_switch_between_builds_of_one_version_names_the_commits() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fixture.installed(OLD, "0.1.0");
    fixture.linger("yes");
    let switch = "Switch from 222222222222 to 111111111111 now? Running jobs are not lost. It can \
                  wait up to 15 minutes. [Y/n]";

    let (code, stdout, seen) = fixture.on_terminal(
        &[],
        &[("Choice [1]:", "\n"), (START, "\n"), (switch, "n\n")],
    );

    assert_eq!(code, 64, "{stdout}{seen}");
}

#[test]
fn an_older_bundle_is_announced_and_defaults_to_no() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fixture.installed(OLD, "0.2.0");
    fixture.linger("yes");
    let switch = "Switch from 0.2.0 to 0.1.0 now? Running jobs are not lost. It can wait up to 15 \
                  minutes. [y/N]";

    let (code, stdout, seen) =
        fixture.on_terminal(&[], &[("Choice [1]:", "\n"), (START, "\n"), (switch, "\n")]);

    assert_eq!(code, 64, "{stdout}{seen}");
    assert!(!seen.contains("after you log out"), "{seen}");
    assert!(
        stdout.contains("The bundle (0.1.0) is older than what is installed (0.2.0).\n"),
        "{stdout}"
    );
    assert!(!stdout.contains("Switch to"), "{stdout}");
}

#[test]
fn a_clean_machine_can_be_left_stopped_and_a_stated_limit_is_offered() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fs::write(
        fixture.path("machine.toml"),
        "[profiles.desk]\nmax_threads = 1\n",
    )
    .unwrap();
    let install = fixture.install_lines(Some("--no-start"));
    let half = (threads() / 2).max(1);
    let limit = format!(
        "How much of this machine may airspace use?\n  1  Keep the present limit: 1 threads \
         (recommended)\n  2  Half of it: {half} threads\n  3  Another number of threads\n\
         Choice [1]:"
    );

    let (code, stdout, seen) =
        fixture.on_terminal(&[], &[(&limit, "\n"), (START, "no\n"), (LINGER, "n\n")]);

    assert_eq!(code, 64, "{stdout}{seen}");
    let steps = indented(&install);
    assert!(
        stdout.ends_with(&format!(
            "This is what setup will do:\n1. Install airspace 0.1.0 without starting it\n{steps}"
        )),
        "{stdout}"
    );
}

#[test]
fn three_unusable_answers_or_the_end_of_input_stop_setup() {
    let limit = "Choice [1]:";
    let cases: [&[(&str, &str)]; 4] = [
        &[(limit, "x\n"), (limit, "0\n"), (limit, "4\n")],
        &[
            (limit, "\n"),
            (START, "maybe\n"),
            (START, "1\n"),
            (START, "nope\n"),
        ],
        &[(limit, "3\n"), ("?", "0\n"), ("?", "all\n"), ("?", "-1\n")],
        // Ctrl-D.
        &[(limit, "\x04")],
    ];
    for replies in cases {
        let fixture = existing();

        let (code, stdout, seen) = fixture.on_terminal(&[], replies);

        assert_eq!(code, 64, "{stdout}{seen}");
        assert!(
            seen.ends_with("aspc: no usable answer; nothing was changed\nERROR_CODE=usage\n"),
            "{seen}"
        );
        assert!(!stdout.contains("This is what setup will do"), "{stdout}");
    }
}

#[test]
fn a_usable_answer_after_two_bad_ones_goes_on() {
    let fixture = existing();
    let switch = switch_question("[Y/n]");

    let (code, stdout, seen) = fixture.on_terminal(
        &[],
        &[
            ("Choice [1]:", "x\n"),
            ("Choice [1]:", "9\n"),
            ("Choice [1]:", "1\n"),
            (START, "?\n"),
            (START, "?\n"),
            (START, "y\n"),
            (LINGER, "\n"),
            (&switch, "n\n"),
        ],
    );

    assert_eq!(code, 64, "{stdout}{seen}");
    assert!(stdout.contains("This is what setup will do:"), "{stdout}");
}

#[test]
fn json_dry_run_and_yes_ask_nothing_on_a_terminal() {
    for (args, code) in [
        (&["--json"][..], 64),
        (&["--dry-run"][..], 0),
        (&["--yes"][..], 64),
    ] {
        let fixture = existing();

        let (status, stdout, seen) = fixture.on_terminal(args, &[]);

        assert_eq!(status, code, "{stdout}{seen}");
        assert!(!seen.contains('?'), "{seen}");
        if args == ["--json"] {
            assert_eq!(stdout.lines().count(), 1, "{stdout}");
            let plan: Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(plan["type"], "setup_plan");
        }
    }
}

#[test]
fn a_lower_release_candidate_is_not_switched_to() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0-rc.1");
    fixture.installed(OLD, "0.1.0-rc.2");

    let (code, stdout, stderr) = fixture.run(&fixture.bundled(), &["--yes", "--no-ci-fence"]);

    assert_eq!(code, Some(64), "{stdout}{stderr}");
    assert!(stdout.contains("Add airspace 0.1.0-rc.1"), "{stdout}");
    assert!(!stdout.contains("Switch to"), "{stdout}");
    let note = format!("aspc upgrade --when-safe --to {NEW}\n");
    assert!(stdout.contains(&note), "{stdout}");
}

#[test]
fn a_captured_install_is_upgraded_by_the_imported_program() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fixture.manifest("lib/legacy-0123abcd", "", "legacy");
    symlink("legacy-0123abcd", fixture.path("lib/current")).unwrap();
    for name in ["aspc", "airspaced"] {
        symlink(
            fixture.path("lib/current/bin").join(name),
            fixture.path("prefix/bin").join(name),
        )
        .unwrap();
    }

    let plan = fixture.plan(&["--no-ci-fence"]);

    assert_eq!(
        step(&plan, "switch")["commands"],
        json!([format!(
            "{} upgrade --when-safe --no-ci-fence",
            fixture.text(&format!("lib/{NEW}/bin/aspc"))
        )])
    );
}

#[test]
fn a_switch_with_starting_declined_says_it_starts_airspace() {
    let fixture = existing();
    let switch = switch_question("[Y/n]");

    let (code, stdout, seen) = fixture.on_terminal(
        &["--no-ci-fence"],
        &[
            ("Choice [1]:", "\n"),
            (START, "n\n"),
            (LINGER, "n\n"),
            (&switch, "y\n"),
        ],
    );

    assert_eq!(code, 64, "{stdout}{seen}");
    assert!(
        stdout.contains("Switch to airspace 0.1.0, which also starts airspace\n"),
        "{stdout}"
    );
}

#[test]
fn the_linger_step_says_what_it_turns_on_and_how_to_undo_it() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    let mut command = fixture.command(&fixture.bundled(), &["--yes"]);
    command.env("USER", "alice");

    let (code, stdout, stderr) = parts(&fixture.untouched(|| command.output().unwrap()));

    assert_eq!(code, Some(64), "{stdout}{stderr}");
    let user = if airspace_host::user_id() == 0 {
        "root"
    } else {
        "alice"
    };
    let step = format!(
        "Turn lingering on, so airspace keeps running after you log out (to undo: loginctl \
         disable-linger {user})\n     loginctl enable-linger\n"
    );
    assert!(stdout.contains(&step), "{stdout}");
}
