use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead as _, BufReader, IoSliceMut, Read as _, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{FlockOperation, flock};
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use tempfile::TempDir;

const NEW: &str = "1111111111111111111111111111111111111111";
const OLD: &str = "2222222222222222222222222222222222222222";
const READS: [&str; 7] = [
    "systemctl --user --version",
    "systemctl --user show -p ControlGroup --value",
    "systemctl --user show -p UnitPath --value",
    "systemctl --user show -p Id --value -- airspace.service",
    "systemctl --user show -p LoadState --value -- airspace.service",
    "systemctl --user show -p ActiveState --value -- airspace.service",
    "systemctl --user show -p FragmentPath --value -- airspace.service",
];
const WAITS: &str = "a program that pauses CI jobs";
const PATH_LINE: &str = "add this line to your shell's start-up file: \
                         export PATH=\"$HOME/.local/bin:$PATH\"";
const NEEDS_YES: &str =
    "aspc: nothing was changed; to make these changes without questions, add --yes\n";
const CHANGED: &str = "aspc: the install changed while you were deciding; run setup again\n";
const AGREE: &str = "Make these changes? [y/N]";
const UNIT: &str = "airspace.service";
const FIRST_JOB: &str = "run --label \"first job\" -- /bin/echo \"airspace ran this job\"";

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
        for tool in [
            "bash",
            "basename",
            "cp",
            "dirname",
            "install",
            "ln",
            "mkdir",
            "mv",
            "readlink",
            "rm",
            "sha256sum",
            "sleep",
        ] {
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
        let units = self.text("units");
        self.stub(
            "systemctl",
            &format!(
                "case \"$*\" in\n'--user --version') {version} ;;\n\
                 '--user show -p ControlGroup --value') {group} ;;\n\
                 '--user show -p UnitPath --value') echo '{units}' ;;\n\
                 '--user show -p Id --value -- airspace.service') echo airspace.service ;;\n\
                 '--user show -p LoadState --value -- airspace.service') echo not-found ;;\n\
                 '--user show -p ActiveState --value -- airspace.service') echo inactive ;;\n\
                 '--user show -p FragmentPath --value -- airspace.service') echo ;;\n*) exit 99 ;;\nesac"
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
        self.release("dist/bundle", NEW, version);
    }

    /// Every file of a release, with the real client and the real scripts and units.
    fn release(&self, folder: &str, commit: &str, version: &str) {
        self.program(&format!("{folder}/bin/aspc"));
        let mut files = json!({"bin/aspc": own_sum()});
        let packaging = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging");
        let read = |name: &str| fs::read_to_string(packaging.join(name)).unwrap();
        for (name, text) in [
            ("bin/airspaced", format!("daemon {commit}\n")),
            ("units/airspace.service", read("airspace.service")),
            ("units/airspace-jobs.service", read("airspace-jobs.service")),
            ("install.sh", read("install.sh")),
            ("uninstall.sh", read("uninstall.sh")),
        ] {
            let path = self.path(folder).join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            files[name] = sum(&path).into();
        }
        self.manifest(folder, commit, version);
        let path = self.path(folder).join("MANIFEST.json");
        let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        manifest["files"] = files;
        fs::write(path, manifest.to_string()).unwrap();
    }

    fn licenses(&self) {
        fs::create_dir_all(self.path("dist/licenses")).unwrap();
        for name in ["LICENSE", "NOTICE"] {
            let path = self.path("dist/licenses").join(name);
            fs::write(&path, format!("text of {name}\n")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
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
        self.linked(commit);
    }

    fn linked(&self, commit: &str) {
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

    /// Runs setup with no controlling terminal, where it may change nothing.
    fn run(&self, program: &Path, args: &[&str]) -> (Option<i32>, String, String) {
        self.untouched(|| self.apply(program, args))
    }

    /// The same where it may change things.
    fn apply(&self, program: &Path, args: &[&str]) -> (Option<i32>, String, String) {
        let mut command = self.command(program, args);
        command.stdin(Stdio::null());
        // A session of its own has no terminal, whatever runs the tests.
        unsafe {
            command.pre_exec(|| {
                rustix::process::setsid()?;
                Ok(())
            });
        }
        let output = command.output().unwrap();
        self.assert_expected_calls();
        parts(&output)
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

    /// Runs setup on a new terminal, where it may change nothing.
    fn on_terminal(&self, args: &[&str], replies: &[(&str, &str)]) -> (i32, String, String) {
        self.untouched(|| self.talk(args, replies, |_, _| {}))
    }

    fn on_terminal_with(
        &self,
        replies: &[(&str, &str)],
        before: impl Fn(&str, Pid),
    ) -> (i32, String, String) {
        self.untouched(|| self.talk(&[], replies, before))
    }

    /// Runs setup on a new terminal. Each pair waits for a prompt and types a reply; `stdin`
    /// stands for the script that setup was started by. `before` is called with each prompt, before
    /// its reply, and with the process.
    fn talk(
        &self,
        args: &[&str],
        replies: &[(&str, &str)],
        before: impl Fn(&str, Pid),
    ) -> (i32, String, String) {
        let (mut child, mut master) = self.on_new_terminal(args);
        // A run that asks nothing may be gone already.
        let _ = child.stdin.take().unwrap().write_all(b"n\nn\nn\n");
        let mut seen = Vec::new();
        let mut answered = 0;
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut replies = replies.iter();
        let mut next = replies.next();
        loop {
            if let Some((prompt, reply)) = next
                && let Some(at) = find(&seen[answered..], prompt.as_bytes())
                // A reply typed before the rest of the prompt arrives is echoed inside it.
                && seen.len() > answered + at + prompt.len()
            {
                answered += at + prompt.len();
                before(prompt, Pid::from_child(&child));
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
        self.assert_expected_calls();
        (
            output.status.code().unwrap(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(seen).unwrap(),
        )
    }

    /// Starts setup as the leader of a new terminal, and gives the other end of it.
    fn on_new_terminal(&self, args: &[&str]) -> (Child, fs::File) {
        self.on_new_terminal_with(args, None)
    }

    /// The same with stderr going elsewhere than to the terminal.
    fn on_new_terminal_with(&self, args: &[&str], stderr: Option<Stdio>) -> (Child, fs::File) {
        let (mut master, mut slave) = (-1, -1);
        let (master, slave) = unsafe {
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
        // A copy in the child would keep the terminal alive.
        for end in [&master, &slave] {
            rustix::io::fcntl_setfd(end, rustix::io::FdFlags::CLOEXEC).unwrap();
        }
        let terminal = slave.as_raw_fd();
        let mut command = self.command(&self.bundled(), args);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr.unwrap_or_else(|| slave.try_clone().unwrap().into()));
        unsafe {
            command.pre_exec(move || {
                rustix::process::setsid()?;
                if libc::ioctl(terminal, libc::TIOCSCTTY, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        (command.spawn().unwrap(), master)
    }
}

/// In place while the scripted daemon runs.
const SOCKET: &str = "aspc.sock";

impl Fixture {
    fn run_file(&self, name: &str) -> PathBuf {
        self.run.path().join(name)
    }

    /// Makes the service manager act: a start puts the socket of a scripted daemon in place, which
    /// then answers as the version that `current` named. `refuse` holds the words of a call that
    /// fails, `broken` a commit whose daemon does not start, and `during` a call and a command to
    /// run in the middle of it.
    fn acting(&self) {
        let run = self.run.path().display();
        fs::write(self.run_file("pid"), "5000000\n").unwrap();
        fs::write(self.run_file("linger"), "no\n").unwrap();
        let shared = format!(
            "run='{run}'\n\
             word() {{ if [ -e \"$run/$1\" ]; then read -r word <\"$run/$1\"; else word=; fi; }}\n\
             word refuse\n\
             if [ -n \"$word\" ]; then case \"$*\" in *\"$word\"*)\n\
               echo \"refused: $*\" >&2; exit 1 ;; esac; fi\n\
             if [ -e \"$run/during\" ]; then\n\
               {{ read -r call; read -r act; }} <\"$run/during\"\n\
               case \"$*\" in \"$call\"*) rm -f \"$run/during\"; eval \"$act\" ;; esac\n\
             fi\n"
        );
        let unexpected = "*) echo \"$0 $*\" >>\"$run/unexpected\"; exit 99 ;;\nesac";
        self.stub(
            "systemctl",
            &format!(
                "{shared}unit=${{AIRSPACE_UNIT:-airspace.service}}\n\
                 holder=${{unit%.service}}-jobs.service\n\
                 start() {{\n\
                   version=$(readlink '{lib}/current') || version=plain\n\
                   word broken\n\
                   if [ \"$word\" = \"$version\" ]; then rm -f \"$run/{SOCKET}\"; exit 1; fi\n\
                   word pid; echo $((word + 1)) >\"$run/pid\"\n\
                   echo \"$version\" >\"$run/commit\"\n\
                   if [ -e '{config}' ]; then cp '{config}' \"$run/config-at-start\"; fi\n\
                   ln -sfn daemon.sock \"$run/{SOCKET}\"\n\
                 }}\n\
                 enable() {{\n\
                   mkdir -p '{units}/default.target.wants'\n\
                   ln -sfn \"../$unit\" '{units}/default.target.wants/'\"$unit\"\n\
                 }}\n\
                 case \"$*\" in\n\
                 '--user --version') echo 'systemd 257 (257.1)' ;;\n\
                 'is-active systemd-oomd') echo active ;;\n\
                 '--user show -p ControlGroup --value') echo / ;;\n\
                 '--user show -p UnitPath --value') echo '{units}' ;;\n\
                 \"--user show -p Id --value -- $unit\") echo \"$unit\" ;;\n\
                 '--user daemon-reload'|\"--user reset-failed -- $unit\") ;;\n\
                 \"--user show -p ControlGroup --value -- $unit\") echo \"/airspace-absent/$unit\" ;;\n\
                 \"--user show -p ControlGroup --value -- $holder\") echo \"/airspace-absent/$holder\" ;;\n\
                 \"--user show -p ActiveState --value -- $holder\") echo active ;;\n\
                 \"--user show -p ActiveState --value -- $unit\")\n\
                   if [ -e \"$run/{SOCKET}\" ]; then echo active; else echo failed; fi ;;\n\
                 \"--user show -p LoadState --value -- $unit\")\n\
                   if [ -e '{units}/'\"$unit\" ]; then echo loaded; else echo not-found; fi ;;\n\
                 \"--user show -p FragmentPath --value -- $unit\")\n\
                   if [ -e '{units}/'\"$unit\" ]; then echo '{units}/'\"$unit\"; else echo; fi ;;\n\
                 \"--user show -p MainPID --value -- $unit\")\n\
                   word pid; if [ -e \"$run/{SOCKET}\" ]; then echo \"$word\"; else echo 0; fi ;;\n\
                 \"--user restart $unit\"|\"--user restart -- $unit\"|\"--user start -- $unit\") start ;;\n\
                 \"--user stop $unit\"|\"--user stop -- $unit\") rm -f \"$run/{SOCKET}\" ;;\n\
                 \"--user enable $unit\") enable ;;\n\
                 \"--user enable --now $unit\") enable; start ;;\n\
                 {unexpected}",
                lib = self.text("lib"),
                units = self.text("units"),
                config = self.text("machine.toml"),
            ),
        );
        let uid = airspace_host::user_id();
        self.stub(
            "loginctl",
            &format!(
                "{shared}case \"$*\" in\n\
                 'show-user {uid} --property=Linger') word linger; echo \"Linger=$word\" ;;\n\
                 'enable-linger'|'enable-linger --no-ask-password') echo yes >\"$run/linger\" ;;\n\
                 {unexpected}"
            ),
        );
        let listener = UnixListener::bind(self.run_file("daemon.sock")).unwrap();
        let (run, state) = (self.run.path().to_path_buf(), self.path("state"));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (run, state) = (run.clone(), state.clone());
                std::thread::spawn(move || serve(&stream.unwrap(), &run, &state));
            }
        });
    }

    /// A machine that acts, runs version `version` at commit [`OLD`] and starts it at login.
    fn serving(&self, version: &str) {
        self.acting();
        self.stopped(version);
        symlink("daemon.sock", self.run_file(SOCKET)).unwrap();
        fs::write(self.run_file("commit"), format!("{OLD}\n")).unwrap();
        let wants = self.path("units/default.target.wants");
        fs::create_dir_all(&wants).unwrap();
        symlink("../airspace.service", wants.join(UNIT)).unwrap();
    }

    /// A machine that acts and runs an install from before version folders, whose `aspc` knows no
    /// `import`.
    fn serving_plain(&self) {
        self.acting();
        for (name, text) in [
            (
                "aspc",
                "#!/bin/sh\necho \"error: unrecognized subcommand '$1'\" >&2\nexit 64\n",
            ),
            ("airspaced", "old\n"),
        ] {
            let path = self.path("prefix/bin").join(name);
            fs::write(&path, text).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        symlink("daemon.sock", self.run_file(SOCKET)).unwrap();
        fs::write(self.run_file("commit"), "plain\n").unwrap();
        let wants = self.path("units/default.target.wants");
        fs::create_dir_all(&wants).unwrap();
        symlink("../airspace.service", wants.join(UNIT)).unwrap();
        for unit in [UNIT, "airspace-jobs.service"] {
            let from = self.path("dist/bundle/units").join(unit);
            fs::copy(from, self.path("units").join(unit)).unwrap();
        }
    }

    /// Version `version` at commit [`OLD`], installed and not running.
    fn stopped(&self, version: &str) {
        self.release(&format!("lib/{OLD}"), OLD, version);
        self.linked(OLD);
        fs::create_dir_all(self.path("units")).unwrap();
        for unit in [UNIT, "airspace-jobs.service"] {
            let from = self.path(&format!("lib/{OLD}/units")).join(unit);
            fs::copy(from, self.path("units").join(unit)).unwrap();
        }
    }

    fn calls(&self) -> Vec<String> {
        let calls = fs::read_to_string(self.run_file("calls")).unwrap_or_default();
        calls.lines().map(str::to_owned).collect()
    }

    /// The calls that ask the stubs to change something.
    fn changes(&self) -> Vec<String> {
        let mut calls = self.calls();
        calls.retain(|call| {
            !(call == READS[0]
                || call.starts_with("systemctl --user show ")
                || call == "systemctl is-active systemd-oomd"
                || call.starts_with("loginctl show-user "))
        });
        calls
    }

    fn forget_calls(&self) {
        fs::write(self.run_file("calls"), "").unwrap();
    }

    /// What was asked of the daemon that changes something.
    fn requests(&self) -> Vec<String> {
        let requests = fs::read_to_string(self.run_file("requests")).unwrap_or_default();
        requests.lines().map(str::to_owned).collect()
    }

    fn links(&self) -> [Option<PathBuf>; 3] {
        ["lib/current", "prefix/bin/aspc", "prefix/bin/airspaced"]
            .map(|link| fs::read_link(self.path(link)).ok())
    }

    fn links_to(&self, commit: &str) -> [Option<PathBuf>; 3] {
        [
            Some(commit.into()),
            Some(self.path("lib/current/bin/aspc")),
            Some(self.path("lib/current/bin/airspaced")),
        ]
    }

    /// The commit and process of the daemon that answers.
    fn running(&self) -> Option<(String, String)> {
        let word = |name| {
            let text = fs::read_to_string(self.run_file(name)).unwrap();
            text.trim().to_owned()
        };
        self.run_file(SOCKET)
            .exists()
            .then(|| (word("commit"), word("pid")))
    }

    fn files_in(&self, folder: &str) -> Vec<String> {
        let entries = fs::read_dir(self.path(folder)).into_iter().flatten();
        let mut names: Vec<_> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn assert_expected_calls(&self) {
        let unexpected = fs::read_to_string(self.run_file("unexpected")).unwrap_or_default();
        assert_eq!(unexpected, "");
    }
}

/// Reads one line with the descriptors sent along, or `None` when the client is gone.
fn receive(stream: &UnixStream) -> Option<(Value, Vec<OwnedFd>)> {
    let (mut line, mut files) = (Vec::new(), Vec::new());
    loop {
        let mut byte = [0; 1];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(3))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let mut parts = [IoSliceMut::new(&mut byte)];
        let received =
            rustix::net::recvmsg(stream, &mut parts, &mut control, RecvFlags::empty()).ok()?;
        for message in control.drain() {
            if let RecvAncillaryMessage::ScmRights(rights) = message {
                files.extend(rights);
            }
        }
        match (received.bytes, byte[0]) {
            (0, _) => return None,
            (_, b'\n') => return Some((serde_json::from_slice(&line).unwrap(), files)),
            (_, byte) => line.push(byte),
        }
    }
}

fn note(file: &Path, line: &str) {
    let mut options = fs::OpenOptions::new();
    let mut file = options.create(true).append(true).open(file).unwrap();
    writeln!(file, "{line}").unwrap();
}

/// The scripted daemon, for one connection.
fn serve(mut stream: &UnixStream, run: &Path, state: &Path) {
    let word = |name: &str| {
        fs::read_to_string(run.join(name))
            .unwrap()
            .trim()
            .to_owned()
    };
    while let Some((request, files)) = receive(stream) {
        let applied = || json!({"type":"applied","op":"scripted","detail":"done"});
        let reply = match request["type"].as_str().unwrap() {
            "hello" => json!({"type":"hello","proto":1,"min_proto":1,"submission_tokens":true,
                "submission_fingerprints":true,"server_version":env!("CARGO_PKG_VERSION"),
                "pid":word("pid").parse::<u32>().unwrap(),
                "server":{"commit":word("commit"),"maintenance":true,"state_dir":state,
                    "options":[]}}),
            "status" => json!({"type":"status","server_version":"0.1.0","proto":1,"mode":"day",
                "enforcement":{"state":"cgroup","reason":""},"memory_model":"shadow",
                "pressure":"open","host":{"name":"h","threads":4,"busy_threads":0.0,
                    "mem_total":1,"mem_available":1,"mem_used":0,"psi_mem_some_avg10":null,
                    "psi_mem_full_avg10":null},
                "running":[],"queued":[],"conflicts":[],"sampled_at":"","free_threads":4,
                "kept_threads":0,"margin_bytes":0,
                "profile":{"name":"day","source":"default","until":null},
                "holds":{"starts":null,"threads":[]},"gates":[],"serial":[],
                "facts":{"queued_survives_restart":{"ok":true}}}),
            "queue" => json!({"type":"queue","entries":[]}),
            "maintenance" => {
                if request["action"] == "open" {
                    let _ = fs::remove_file(state.join("maintenance.json"));
                }
                applied()
            }
            "config_set" => {
                let (key, value) = (&request["key"], &request["value"]);
                note(&run.join("requests"), &format!("set {key} {value}"));
                applied()
            }
            "doctor" if run.join("doctor-lost").exists() => return,
            "doctor" => json!({"type":"doctor","checks":[
                {"name":"delegation","ok":!run.join("doctor-fails").exists(),
                    "detail":"scripted"}]}),
            "submit_run" => {
                let (label, argv) = (&request["label"], &request["argv"]);
                note(&run.join("requests"), &format!("run {label} {argv}"));
                let accepted = json!({"type":"accepted","id":"r-1","state":"running","run":true});
                writeln!(stream, "{accepted}").unwrap();
                let (outcome, code) = if run.join("job-fails").exists() {
                    ("failed", 3)
                } else {
                    let argv: Vec<String> = serde_json::from_value(argv.clone()).unwrap();
                    let stdout = files.into_iter().nth(1).unwrap();
                    let mut job = Command::new(&argv[0]);
                    job.args(&argv[1..]).stdin(Stdio::null()).stdout(stdout);
                    assert!(job.status().unwrap().success());
                    ("passed", 0)
                };
                json!({"type":"run_finished","id":"r-1","outcome":outcome,"exit_code":code,
                    "waited_ms":0,"wall_ms":0,"peak_bytes":0})
            }
            other => {
                note(&run.join("unexpected"), &format!("request {other}"));
                json!({"type":"error","code":"bad_request","message":"not scripted"})
            }
        };
        if writeln!(stream, "{reply}").is_err() {
            return;
        }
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

fn sum(path: &Path) -> String {
    let file = fs::File::open(path).unwrap();
    let output = Command::new("sha256sum").stdin(file).output().unwrap();
    String::from_utf8(output.stdout).unwrap()[..64].to_owned()
}

fn own_sum() -> &'static str {
    static SUM: OnceLock<String> = OnceLock::new();
    SUM.get_or_init(|| sum(Path::new(env!("CARGO_BIN_EXE_aspc"))))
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
                "commands":[format!("{aspc} {FIRST_JOB}")],"waits_for":null},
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
         4. Run a first job\n     {aspc} {FIRST_JOB}\n",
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
                fixture.text(&format!("lib/{NEW}/bin/aspc"))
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
fn the_waiting_switch_says_what_it_waits_for() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fixture.installed(OLD, "0.0.9");
    let _daemon = fixture.started();

    let (code, stdout, stderr) = fixture.run(&fixture.bundled(), &["--yes", "--dry-run"]);

    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(!stdout.contains("Start airspace now"), "{stdout}");
    let waiting = format!(
        "     {} upgrade --when-safe\n   waits for {WAITS}\n   put it in {}; docs/contract.md, \
         \"Install layout and upgrade\", says what it must do; then run the command above\n",
        fixture.text(&format!("lib/{NEW}/bin/aspc")),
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
        (&["--dry-run", "--yes"][..], 0),
        (&[][..], 64),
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
    fixture.licenses();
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
    // What an uninstall leaves.
    assert_eq!(ids(&fixture.plan(&[])), ["licenses", "doctor", "first-job"]);

    fs::write(Path::new(&kept).join("LICENSE"), "text").unwrap();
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
fn a_name_that_is_held_is_refused_with_what_to_do_next() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    let elsewhere = fixture.path("admin/airspace.service");
    fs::create_dir(fixture.path("admin")).unwrap();
    let ours = fixture.text("units/airspace.service");
    // The fake systemctl answers from the files `id`, `load` and `active`.
    fixture.stub(
        "systemctl",
        &format!(
            "case \"$*\" in\n'--user --version') echo 'systemd 257 (x)' ;;\n\
             '--user show -p ControlGroup --value') echo / ;;\n\
             '--user show -p UnitPath --value') echo '{units} {admin}' ;;\n\
             '--user show -p Id --value -- airspace.service') read -r word <'{id}'; echo \"$word\" ;;\n\
             '--user show -p LoadState --value -- airspace.service') echo not-found ;;\n\
             '--user show -p ActiveState --value -- airspace.service') read -r word <'{active}'; echo \"$word\" ;;\n\
             '--user show -p FragmentPath --value -- airspace.service') echo ;;\n*) exit 99 ;;\nesac",
            units = fixture.text("units"),
            admin = fixture.text("admin"),
            id = fixture.text("id"),
            active = fixture.text("active"),
        ),
    );
    let answers = |id: &str, active: &str| {
        fs::write(fixture.path("id"), format!("{id}\n")).unwrap();
        fs::write(fixture.path("active"), format!("{active}\n")).unwrap();
    };
    let held = |found: &str, fix: &str| {
        let detail = format!("airspace is not installed, but {found}");
        assert_eq!(refused(&fixture).0, [failed("install", &detail, fix)]);
    };
    let leave = "leave that service as it is, free the name airspace.service (see systemctl \
                 --user cat airspace.service), then run setup again";

    answers("airspace.service", "active");
    held(
        "airspace.service is running, but its file is gone",
        "if a first setup that stopped halfway started it, run: systemctl --user stop \
         airspace.service; then run setup again; otherwise airspace needs the name \
         airspace.service free",
    );

    answers("other.service", "inactive");
    held(
        "the name airspace.service belongs to another service: other.service",
        leave,
    );

    answers("airspace.service", "inactive");
    fs::write(&elsewhere, "[Service]\n").unwrap();
    held(
        &format!("there is a service file at {}", elsewhere.display()),
        leave,
    );

    fs::remove_file(&elsewhere).unwrap();
    fs::create_dir_all(fixture.path("units")).unwrap();
    fs::write(&ours, "[Service]\n").unwrap();
    held(
        &format!("there is a service file at {ours}"),
        &format!(
            "if a first setup that stopped halfway left it, run: systemctl --user stop \
             airspace.service; remove {ours}; run systemctl --user daemon-reload; then run setup \
             again; otherwise airspace needs the name airspace.service free"
        ),
    );

    fs::remove_file(&ours).unwrap();
    let (code, stdout, stderr) = fixture.run(&fixture.bundled(), &["--dry-run"]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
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
    assert_eq!(stderr, format!("{NEEDS_YES}ERROR_CODE=usage\n"));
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
    let server = threads();
    let limit = server - 1;
    let half = (f64::from(server) / 2.0).max(1.0);
    format!(
        "How much of this machine may airspace use?\n  1  desk ({limit} CPUs, recommended)\n  2  50% ({half} CPUs)\n  3  A percentage or number of CPUs\n  4  server ({server} CPUs)\nChoice [1]:"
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
    let how_many = "CPU limit (for example 25% or 4)?";
    let switch = switch_question("[Y/n]");

    let (code, stdout, seen) = fixture.on_terminal(
        &[],
        &[
            ("Choice [1]:", "3\n"),
            (how_many, "1.5\n"),
            (START, "n\n"),
            (LINGER, "y\n"),
            (&switch, "yes\n"),
            ("Choice [3]:", "1\n"),
            (AGREE, "\n"),
        ],
    );

    assert_eq!(code, 0, "{stdout}{seen}");
    let expected = format!(
        "{} 3\n{how_many} 1.5\n{START} n\n{LINGER} y\n{switch} yes\n{RUNNERS} 1\n{AGREE} \n",
        limit_question()
    );
    assert_eq!(seen, expected);
    assert!(
        stdout.contains("config set profiles.desk.cpu 1.5\n"),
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
                (AGREE, "\n"),
            ],
        );

        assert_eq!(code, 0, "{stdout}{seen}");
        assert!(stdout.contains(&format!("waits for {WAITS}")), "{stdout}");
        assert!(
            stdout.contains("config set profiles.desk.cpu 50%\n"),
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
                (AGREE, "n\n"),
            ],
        );

        assert_eq!(code, 0, "{stdout}{seen}");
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
        &[
            ("Choice [1]:", "\n"),
            (START, "\n"),
            (switch, "n\n"),
            (AGREE, "n\n"),
        ],
    );

    assert_eq!(code, 0, "{stdout}{seen}");
}

#[test]
fn an_older_bundle_is_announced_and_defaults_to_no() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fixture.installed(OLD, "0.2.0");
    fixture.linger("yes");
    let switch = "Switch from 0.2.0 to 0.1.0 now? Running jobs are not lost. It can wait up to 15 \
                  minutes. [y/N]";

    let (code, stdout, seen) = fixture.on_terminal(
        &[],
        &[
            ("Choice [1]:", "\n"),
            (START, "\n"),
            (switch, "\n"),
            (AGREE, "n\n"),
        ],
    );

    assert_eq!(code, 0, "{stdout}{seen}");
    assert!(!seen.contains("after you log out"), "{seen}");
    assert!(
        stdout.contains("The bundle (0.1.0) is older than what is installed (0.2.0).\n"),
        "{stdout}"
    );
    assert!(!stdout.contains("Switch to"), "{stdout}");
}

#[test]
fn a_bundle_keeps_a_stated_profile_or_cpu_limit_without_asking() {
    for config in [
        "[profiles.desk]\nmax_threads = 1\n",
        "profiles.desk.cpu = \"25%\"\n",
        "[profiles.desk]\ncpu = 2.5\n",
        "[profiles.desk]\ncpu = \"auto\"\n",
        "profile.default = 'server'\n",
        "[profile]\ndefault = 'desk'\n",
    ] {
        let fixture = Fixture::new();
        fixture.bundle("0.1.0");
        fs::write(fixture.path("machine.toml"), config).unwrap();
        let install = fixture.install_lines(Some("--no-start"));

        let (code, stdout, seen) =
            fixture.on_terminal(&[], &[(START, "no\n"), (LINGER, "n\n"), (AGREE, "no\n")]);

        assert_eq!(code, 0, "{stdout}{seen}");
        assert!(!seen.contains("How much of this machine"), "{seen}");
        let steps = indented(&install);
        assert!(
            stdout.ends_with(&format!(
                "This is what setup will do:\n1. Install airspace 0.1.0 without starting it\n{steps}\
                 nothing was changed\n"
            )),
            "{stdout}"
        );
        assert_eq!(
            fs::read_to_string(fixture.path("machine.toml")).unwrap(),
            config
        );
    }
}

#[test]
fn three_unusable_answers_or_the_end_of_input_stop_setup() {
    let limit = "Choice [1]:";
    let cases: [&[(&str, &str)]; 4] = [
        &[(limit, "x\n"), (limit, "0\n"), (limit, "5\n")],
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

/// How many writes the main thread of `process` has made, once it sleeps. The kernel counts a write
/// only after its bytes can be read.
fn writes_before_waiting(process: Pid) -> u64 {
    let id = process.as_raw_nonzero();
    let thread = PathBuf::from(format!("/proc/{id}/task/{id}"));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let stat = fs::read_to_string(thread.join("stat")).unwrap();
        if stat.rsplit_once(") ").unwrap().1.starts_with('S') {
            break;
        }
        assert!(Instant::now() < deadline, "still busy: {stat}");
        std::thread::sleep(Duration::from_millis(1));
    }
    let io = fs::read_to_string(thread.join("io")).unwrap();
    let writes = io.lines().find_map(|line| line.strip_prefix("syscw: "));
    writes.unwrap().parse().unwrap()
}

#[test]
fn a_prompt_and_the_space_after_it_are_one_write() {
    let fixture = existing();
    let writes = std::cell::RefCell::new(Vec::new());

    let (code, stdout, seen) = fixture.on_terminal_with(
        &[("Choice [1]:", "x\n"), ("Choice [1]:", "\x04")],
        |_, setup| writes.borrow_mut().push(writes_before_waiting(setup)),
    );

    assert_eq!(code, 64, "{stdout}{seen}");
    let writes = writes.into_inner();
    assert_eq!(writes[1] - writes[0], 1, "{seen}");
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
            (AGREE, "n\n"),
        ],
    );

    assert_eq!(code, 0, "{stdout}{seen}");
    assert!(stdout.contains("This is what setup will do:"), "{stdout}");
}

#[test]
fn json_dry_run_and_yes_ask_nothing_on_a_terminal() {
    for (args, code) in [
        (&["--json"][..], 64),
        (&["--dry-run"][..], 0),
        (&["--yes", "--dry-run"][..], 0),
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

    let (code, stdout, stderr) =
        fixture.run(&fixture.bundled(), &["--yes", "--no-ci-fence", "--dry-run"]);

    assert_eq!(code, Some(0), "{stdout}{stderr}");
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
            (AGREE, "n\n"),
        ],
    );

    assert_eq!(code, 0, "{stdout}{seen}");
    assert!(
        stdout.contains("Switch to airspace 0.1.0, which also starts airspace\n"),
        "{stdout}"
    );
    assert!(stdout.contains(FIRST_JOB), "{stdout}");
}

#[test]
fn the_linger_step_says_what_it_turns_on_and_how_to_undo_it() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    let mut command = fixture.command(&fixture.bundled(), &["--yes", "--dry-run"]);
    command.env("USER", "alice");

    let (code, stdout, stderr) = parts(&fixture.untouched(|| command.output().unwrap()));

    assert_eq!(code, Some(0), "{stdout}{stderr}");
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

const RUN_FIRST_JOB: &str = r#"run "first job" ["/bin/echo","airspace ran this job"]"#;
const JOB_OUTPUT: &str = "\nairspace ran this job\n";
const NEXT: &str = "What you can do next:\n";
const DOWN_AND_UP: [&str; 2] = [
    "systemctl --user daemon-reload",
    "systemctl --user restart airspace.service",
];
const SWITCH_CALLS: [&str; 3] = [
    "systemctl --user daemon-reload",
    "systemctl --user reset-failed -- airspace.service",
    "systemctl --user restart -- airspace.service",
];
const STOP_AND_START: [&str; 4] = [
    "systemctl --user stop -- airspace.service",
    "systemctl --user daemon-reload",
    "systemctl --user reset-failed -- airspace.service",
    "systemctl --user start -- airspace.service",
];

/// A clean machine that acts, with a release and its license files.
fn clean() -> Fixture {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fixture.licenses();
    fixture.acting();
    fixture
}

/// A machine that runs version 0.0.9, with the release 0.1.0 beside it.
fn serving() -> Fixture {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fixture.licenses();
    fixture.serving("0.0.9");
    fixture
}

fn user() -> String {
    match airspace_host::user_id() {
        0 => "root".to_owned(),
        uid => uid.to_string(),
    }
}

fn undo_linger() -> String {
    format!(
        "setup turned lingering on; to undo it, run: loginctl disable-linger {}",
        user()
    )
}

fn upgrade_command(fixture: &Fixture) -> String {
    format!(
        "{} upgrade --when-safe",
        fixture.text(&format!("lib/{NEW}/bin/aspc"))
    )
}

#[test]
fn a_yes_installs_starts_checks_and_runs_a_first_job() {
    let fixture = clean();
    let how_many = "CPU limit (for example 25% or 4)?";
    fs::write(
        fixture.path("machine.toml"),
        "[cpu]\nheadroom_threads = 1\n",
    )
    .unwrap();

    let (code, stdout, seen) = fixture.talk(
        &[],
        &[
            ("Choice [1]:", "3\n"),
            (how_many, "25%\n"),
            (START, "\n"),
            (LINGER, "\n"),
            (AGREE, "yes\n"),
        ],
        |_, _| {},
    );

    assert_eq!(code, 0, "{stdout}{seen}");
    assert_eq!(fixture.links(), fixture.links_to(NEW));
    assert_eq!(fixture.running().unwrap().0, NEW);
    let linger = format!(
        "loginctl show-user {} --property=Linger",
        airspace_host::user_id()
    );
    // The unit is judged first, then the machine is checked.
    let look: Vec<_> = (READS[2..].iter().chain(&READS[..2]))
        .map(|&call| call.to_owned())
        .chain([linger.clone()])
        .collect();
    let changes = [
        DOWN_AND_UP[0],
        DOWN_AND_UP[1],
        "systemctl --user enable airspace.service",
        "loginctl enable-linger",
    ]
    .map(str::to_owned);
    let doctor = [
        "systemctl is-active systemd-oomd".to_owned(),
        READS[0].to_owned(),
        linger,
    ];
    assert_eq!(
        fixture.calls(),
        [&look[..], &look, &changes, &doctor].concat()
    );
    // The daemon starts with the limit.
    let at_start = fs::read_to_string(fixture.run_file("config-at-start")).unwrap();
    assert!(at_start.contains("cpu = \"25%\"\n"), "{at_start}");
    let cpus = (f64::from(threads()) / 4.0).max(1.0);
    assert!(stdout.contains(&format!("25% ({cpus} CPUs)")), "{stdout}");
    assert_eq!(fixture.requests(), [RUN_FIRST_JOB]);

    let kept = format!("lib/licenses/{NEW}");
    assert_eq!(fixture.files_in("lib/licenses"), [NEW]);
    assert_eq!(fixture.files_in(&kept), ["LICENSE", "NOTICE"]);
    for name in ["LICENSE", "NOTICE"] {
        let path = fixture.path(&kept).join(name);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("text of {name}\n")
        );
        assert_eq!(fs::metadata(path).unwrap().mode() & 0o7777, 0o644);
    }

    assert!(stdout.contains(JOB_OUTPUT), "{stdout}");
    assert!(stdout.contains("✓ delegation scripted\n"), "{stdout}");
    assert!(stdout.contains(&undo_linger()), "{stdout}");
    let uninstall = fixture.text("lib/current/uninstall.sh");
    let (_, next) = stdout.split_once(NEXT).unwrap();
    let commands: Vec<_> = next
        .lines()
        .map(|line| line.trim_start().split_once("    ").unwrap().0)
        .collect();
    assert_eq!(
        commands,
        [
            "aspc status",
            "aspc run -- COMMAND",
            "aspc top",
            &format!("bash {uninstall}")
        ]
    );
}

#[test]
fn a_new_install_is_started_and_kept_running_only_as_answered() {
    for (start, linger) in [("y\n", "n\n"), ("n\n", "y\n"), ("n\n", "n\n")] {
        let fixture = clean();

        let (code, stdout, seen) = fixture.talk(
            &[],
            &[
                ("Choice [1]:", "\n"),
                (START, start),
                (LINGER, linger),
                (AGREE, "y\n"),
            ],
            |_, _| {},
        );

        assert_eq!(code, 0, "{stdout}{seen}");
        assert_eq!(fixture.links(), fixture.links_to(NEW));
        let mut expected = Vec::new();
        if start == "y\n" {
            expected.extend(DOWN_AND_UP);
            expected.push("systemctl --user enable airspace.service");
        }
        if linger == "y\n" {
            expected.push("loginctl enable-linger");
        }
        assert_eq!(fixture.changes(), expected);
        let ran: &[&str] = if start == "y\n" {
            &[RUN_FIRST_JOB]
        } else {
            &[]
        };
        assert_eq!(fixture.requests(), ran);
        assert_eq!(fixture.running().is_some(), start == "y\n");
        assert_eq!(
            stdout.contains("airspace is installed and not started; to start it, run:"),
            start == "n\n",
            "{stdout}"
        );
        assert!(!fixture.path("machine.toml").exists());
    }
}

#[test]
fn anything_but_yes_at_the_end_changes_nothing() {
    for (replies, code, said) in [
        (&["\n"][..], 0, ""),
        (&["n\n"], 0, ""),
        (&["No\n"], 0, ""),
        (
            &["ok\n", "yy\n", "1\n"],
            64,
            "aspc: no usable answer; nothing was changed\nERROR_CODE=usage\n",
        ),
    ] {
        let fixture = clean();
        let mut all = vec![("Choice [1]:", "2\n"), (START, "\n"), (LINGER, "\n")];
        all.extend(replies.iter().map(|reply| (AGREE, *reply)));

        let (status, stdout, seen) = fixture.on_terminal(&[], &all);

        assert_eq!(status, code, "{stdout}{seen}");
        assert_eq!(stdout.ends_with("\nnothing was changed\n"), code == 0);
        assert!(seen.ends_with(said), "{seen}");
        assert_eq!(fixture.running(), None);
    }
}

#[test]
fn json_without_yes_shows_the_plan_and_exits_64() {
    let fixture = clean();

    let (code, stdout, stderr) = fixture.run(&fixture.bundled(), &["--json"]);

    assert_eq!(code, Some(64), "{stdout}{stderr}");
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    assert_eq!(stderr, format!("{NEEDS_YES}ERROR_CODE=usage\n"));
}

#[test]
fn yes_takes_the_defaults_and_a_second_run_changes_nothing() {
    let fixture = clean();

    let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes"]);

    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert_eq!(
        fixture.changes(),
        [
            DOWN_AND_UP[0],
            DOWN_AND_UP[1],
            "systemctl --user enable airspace.service",
            "loginctl enable-linger --no-ask-password",
        ]
    );
    assert!(!fixture.path("machine.toml").exists());
    assert!(
        stdout
            .lines()
            .any(|line| line == format!("✓ linger {}", undo_linger())),
        "{stdout}"
    );
    assert!(stdout.contains(JOB_OUTPUT), "{stdout}");

    let installed = fixture.path("prefix/bin/aspc");
    for (program, args) in [(fixture.bundled(), &["--yes"][..]), (installed, &[])] {
        fixture.forget_calls();
        let running = fixture.running();

        let (code, stdout, stderr) = fixture.run(&program, args);

        assert_eq!(code, Some(0), "{stdout}{stderr}");
        assert!(stdout.ends_with("There is nothing to do.\n"), "{stdout}");
        assert_eq!(fixture.running(), running);
        assert_eq!(fixture.requests(), [RUN_FIRST_JOB]);
    }
}

#[test]
fn the_same_answers_a_second_time_change_nothing() {
    let fixture = clean();
    let answers = [("Choice [1]:", "2\n"), (START, "\n"), (LINGER, "\n")];
    let first = [&answers[..], &[(AGREE, "y\n")]].concat();
    let (code, stdout, seen) = fixture.talk(&[], &first, |_, _| {});
    assert_eq!(code, 0, "{stdout}{seen}");
    fixture.forget_calls();

    let (code, stdout, seen) = fixture.on_terminal(&[], &[]);
    assert!(!seen.contains("How much of this machine"), "{seen}");

    assert_eq!(code, 0, "{stdout}{seen}");
    assert!(stdout.ends_with("There is nothing to do.\n"), "{stdout}");
    assert!(!seen.contains(AGREE), "{seen}");
}

/// Every line of stdout as JSON.
fn lines(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("{line}")))
        .collect()
}

fn ended(step: &str, state: &str, detail: &str) -> Value {
    json!({"type":"step","step":step,"state":state,"detail":detail})
}

#[test]
fn json_reports_each_step_and_the_result() {
    let fixture = clean();

    let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes", "--json"]);

    assert_eq!(code, Some(0), "{stdout}{stderr}");
    let lines = lines(&stdout);
    assert_eq!(lines[0]["type"], "setup_plan");
    let kept = format!("kept in {}", fixture.text(&format!("lib/licenses/{NEW}")));
    assert_eq!(
        lines[1..],
        [
            ended("install", "done", "airspace 0.1.0 runs"),
            ended("licenses", "done", &kept),
            ended("linger", "done", &undo_linger()),
            ended("doctor", "done", "every check of aspc doctor passed"),
            ended("first-job", "done", "airspace ran it"),
            json!({"type":"result","exit_code":0,"message":"setup is done"}),
        ]
    );
    // The output of the commands goes where it cannot break the lines.
    assert!(
        stderr.contains("+ systemctl --user daemon-reload\n"),
        "{stderr}"
    );
    assert!(stderr.contains(JOB_OUTPUT), "{stderr}");
}

#[test]
fn json_passes_the_lines_of_the_switch_on_except_its_result() {
    let fixture = serving();

    let (code, stdout, stderr) =
        fixture.apply(&fixture.bundled(), &["--yes", "--no-ci-fence", "--json"]);

    assert_eq!(code, Some(0), "{stdout}{stderr}");
    let lines = lines(&stdout);
    let import = "airspace 0.1.0 is beside the installed version";
    assert_eq!(lines[1], ended("import", "done", import));
    let own = |line: &Value| line.get("state").is_some();
    let after = 2 + lines[2..].iter().position(own).unwrap();
    let steps: Vec<_> = lines[2..after].iter().map(|line| &line["step"]).collect();
    assert_eq!(
        steps,
        [
            "fence", "block", "save", "stop", "replace", "start", "health", "open"
        ]
    );
    let switched = format!("switched from {OLD} to {NEW}");
    assert_eq!(lines[after], ended("switch", "done", &switched));
    let results = lines.iter().filter(|line| line["type"] == "result");
    assert_eq!(
        results.collect::<Vec<_>>(),
        [&json!({"type":"result","exit_code":0,"message":"setup is done"})]
    );
}

#[test]
fn a_failed_installer_ends_setup_and_leaves_no_link() {
    let fixture = clean();
    fs::write(fixture.run_file("refuse"), "restart\n").unwrap();
    let half = (f64::from(threads()) / 2.0).max(1.0);

    let (code, stdout, seen) = fixture.talk(
        &[],
        &[
            ("Choice [1]:", "2\n"),
            (START, "\n"),
            (LINGER, "\n"),
            (AGREE, "y\n"),
        ],
        |_, _| {},
    );

    assert_eq!(code, 1, "{stdout}{seen}");
    let why = "install.sh: airspaced did not start, so the links were removed";
    assert!(
        seen.ends_with(&format!(
            "aspc: the install failed: {why}\ndone before that:\n  Limit airspace to 50% ({half} CPUs)\nrunning setup again is safe\n"
        )),
        "{seen}"
    );
    assert_eq!(fixture.links(), [None, None, None]);
    assert_eq!(
        fixture.changes(),
        [
            DOWN_AND_UP[0],
            DOWN_AND_UP[1],
            "systemctl --user stop airspace.service"
        ]
    );
    assert_eq!(fixture.requests(), [""; 0]);
    assert!(!fixture.path("lib/licenses").exists());
    assert!(!stdout.contains(NEXT), "{stdout}");

    // The unit file that the failed install left now holds the name.
    let unit = fixture.text("units/airspace.service");
    let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes"]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(
        stdout.contains(&format!("there is a service file at {unit}")),
        "{stdout}"
    );
    assert_eq!(stderr, "aspc: nothing was changed\n");
    assert_eq!(fixture.links(), [None, None, None]);
}

#[test]
fn an_install_that_cannot_be_enabled_is_said_to_run() {
    for (file, text, code, why) in [
        (
            "refuse",
            "--user enable\n",
            1,
            "refused: --user enable airspace.service",
        ),
        (
            "during",
            "--user enable\nkill -s INT 0\n",
            130,
            "signal: 2 (SIGINT)",
        ),
    ] {
        let fixture = clean();
        fs::write(fixture.run_file(file), text).unwrap();

        let (status, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes"]);

        assert_eq!(status, Some(code), "{stdout}{stderr}");
        assert!(
            stderr.ends_with(&format!(
                "aspc: airspace 0.1.0 is installed and running but not enabled at login: {why}; to \
                 start it at each login, run: systemctl --user enable airspace.service\ndone before \
                 that:\n  Install airspace 0.1.0 and start it\nrunning setup again is safe\n"
            )),
            "{stderr}"
        );
        assert_eq!(fixture.links(), fixture.links_to(NEW));
        assert_eq!(fixture.running().unwrap().0, NEW);
        assert_eq!(fixture.requests(), [""; 0]);
        assert!(!stdout.contains(NEXT), "{stdout}");
    }
}

#[test]
fn a_limit_is_set_when_nobody_reads_stderr() {
    let fixture = clean();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let (child, mut terminal) = fixture.on_new_terminal_with(&[], Some(writer.into()));
    terminal.write_all(b"2\n\n\ny\n").unwrap();

    let (code, stdout, _) = parts(&child.wait_with_output().unwrap());

    assert_eq!(code, Some(0), "{stdout}");
    let config = fs::read_to_string(fixture.path("machine.toml")).unwrap();
    assert_eq!(config, "[profiles.desk]\ncpu = \"50%\"\n");
    assert_eq!(fixture.links(), fixture.links_to(NEW));
    assert_eq!(fixture.requests(), [RUN_FIRST_JOB]);
}

#[test]
fn an_installer_that_links_nothing_is_not_taken_for_an_install() {
    let fixture = clean();
    let script = fixture.path("dist/bundle/install.sh");
    fs::write(&script, "exit 0\n").unwrap();
    let path = fixture.path("dist/bundle/MANIFEST.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest["files"]["install.sh"] = sum(&script).into();
    fs::write(path, manifest.to_string()).unwrap();

    let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes"]);

    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(stderr.starts_with(CHANGED), "{stderr}");
    assert_eq!(fixture.changes(), [""; 0]);
}

#[test]
fn an_existing_install_is_switched_by_the_upgrade_alone() {
    for (plain, fence, flags) in [
        (false, true, &["--yes"][..]),
        (false, true, &["--yes", "--no-ci-fence"]),
        (false, false, &["--yes", "--no-ci-fence"]),
        (true, false, &["--yes", "--no-ci-fence"]),
    ] {
        let fixture = if plain {
            let fixture = Fixture::new();
            fixture.bundle("0.1.0");
            fixture.licenses();
            fixture.serving_plain();
            fixture
        } else {
            serving()
        };
        if fence {
            fixture.fence();
            let program = fixture.path("xdg/airspace/upgrade.d/ci");
            let calls = fixture.run_file("fence-calls");
            fs::write(
                program,
                format!("#!/bin/sh\necho \"$1\" >>'{}'\n", calls.display()),
            )
            .unwrap();
        }
        let (_, before) = fixture.running().unwrap();

        let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), flags);

        assert_eq!(code, Some(0), "{stdout}{stderr}");
        assert_eq!(fixture.links(), fixture.links_to(NEW));
        let previous = fs::read_link(fixture.path("lib/previous")).unwrap();
        let previous = previous.to_str().unwrap();
        if plain {
            assert!(previous.starts_with("legacy-"), "{previous}");
        } else {
            assert_eq!(previous, OLD);
        }
        let (commit, pid) = fixture.running().unwrap();
        assert_eq!(commit, NEW);
        assert_ne!(pid, before);
        let linger = "loginctl enable-linger --no-ask-password";
        let calls = if plain {
            // Its running jobs are not known to survive a restart.
            &STOP_AND_START[..]
        } else {
            &SWITCH_CALLS
        };
        assert_eq!(fixture.changes(), [calls, &[linger]].concat());
        let fenced = fs::read_to_string(fixture.run_file("fence-calls")).unwrap_or_default();
        let expected = if fence && flags.len() == 1 {
            "fence\nstatus\n"
        } else {
            ""
        };
        assert!(fenced.starts_with(expected), "{fenced}");
        assert_eq!(fenced.is_empty(), expected.is_empty(), "{fenced}");
        assert_eq!(fixture.files_in(&format!("lib/licenses/{NEW}")).len(), 2);
        assert!(
            stdout.contains(&format!("✓ switch switched from {previous} to {NEW}\n")),
            "{stdout}"
        );
        assert!(!stdout.contains("\n+ "), "{stdout}");
        assert_eq!(fixture.requests(), [RUN_FIRST_JOB]);
    }
}

#[test]
fn a_no_about_ci_runners_switches_and_a_limit_goes_to_the_daemon() {
    let fixture = serving();
    let switch = switch_question("[Y/n]");

    let (code, stdout, seen) = fixture.talk(
        &[],
        &[
            ("Choice [1]:", "4\n"),
            (LINGER, "n\n"),
            (&switch, "\n"),
            ("Choice [3]:", "1\n"),
            (AGREE, "y\n"),
        ],
        |_, _| {},
    );

    assert_eq!(code, 0, "{stdout}{seen}");
    assert_eq!(fixture.links(), fixture.links_to(NEW));
    assert_eq!(fixture.changes(), SWITCH_CALLS);
    assert_eq!(
        fixture.requests(),
        ["set \"profile.default\" \"server\"", RUN_FIRST_JOB]
    );
}

#[test]
fn without_a_fence_the_new_version_only_waits_beside_the_running_one() {
    let switch = switch_question("[Y/n]");
    let unsure = [
        ("Choice [1]:", "\n"),
        (LINGER, "\n"),
        (&*switch, "\n"),
        ("Choice [3]:", "3\n"),
        (AGREE, "y\n"),
    ];
    for asked in [false, true] {
        let fixture = serving();
        let units = fs::read(fixture.path("units").join(UNIT)).unwrap();
        let (links, running) = (fixture.links(), fixture.running());

        let (code, stdout, said) = if asked {
            let (code, stdout, seen) = fixture.talk(&[], &unsure, |_, _| {});
            (Some(code), stdout, seen)
        } else {
            fixture.apply(&fixture.bundled(), &["--yes"])
        };

        assert_eq!(code, Some(if asked { 0 } else { 75 }), "{stdout}{said}");
        assert_eq!(fixture.links(), links);
        assert_eq!(links, fixture.links_to(OLD));
        assert_eq!(fixture.running(), running);
        assert_eq!(fs::read(fixture.path("units").join(UNIT)).unwrap(), units);
        assert!(!fixture.path("lib/previous").exists());
        assert!(fixture.path(&format!("lib/{NEW}/MANIFEST.json")).is_file());
        let linger = if asked {
            "loginctl enable-linger"
        } else {
            "loginctl enable-linger --no-ask-password"
        };
        assert_eq!(fixture.changes(), [linger]);
        let later = format!(
            "… switch airspace 0.1.0 is not switched to; once there is {WAITS}, run: {}\n",
            upgrade_command(&fixture)
        );
        assert!(stdout.contains(&later), "{stdout}");

        // The same again finds the version where it is and has nothing to change.
        fixture.forget_calls();
        let (code, stdout, stderr) = fixture.run(&fixture.bundled(), &["--yes"]);
        assert_eq!(code, Some(75), "{stdout}{stderr}");
        assert!(stdout.contains(&later), "{stdout}");
        assert_eq!(fixture.requests(), [RUN_FIRST_JOB]);
    }
}

#[test]
fn an_older_release_is_added_and_left_there() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fixture.serving("0.2.0");

    let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes", "--no-ci-fence"]);

    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert_eq!(fixture.links(), fixture.links_to(OLD));
    assert!(fixture.path(&format!("lib/{NEW}/MANIFEST.json")).is_file());
}

#[test]
fn the_exit_code_of_a_failed_switch_ends_setup() {
    let imported = "done before that:\n  Add airspace 0.1.0 beside the installed version\n\
                    running setup again is safe\n";

    let fixture = serving();
    let lib = fs::File::open(fixture.path("lib")).unwrap();
    flock(&lib, FlockOperation::LockExclusive).unwrap();
    let running = fixture.running();
    let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes", "--no-ci-fence"]);
    assert_eq!(code, Some(75), "{stdout}{stderr}");
    assert!(
        stderr.ends_with(&format!(
            "aspc: another aspc upgrade is running\n{imported}"
        )),
        "{stderr}"
    );
    assert_eq!(fixture.links(), fixture.links_to(OLD));
    assert_eq!(fixture.running(), running);
    assert_eq!(fixture.changes(), [""; 0]);
    assert_eq!(fixture.requests(), [""; 0]);

    let fixture = serving();
    fs::write(fixture.run_file("broken"), format!("{NEW}\n")).unwrap();
    let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes", "--no-ci-fence"]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(
        stderr.ends_with(&format!("; {OLD} is running\n{imported}")),
        "{stderr}"
    );
    assert_eq!(fixture.links(), fixture.links_to(OLD));
    assert_eq!(fixture.running().unwrap().0, OLD);
    assert_eq!(fixture.requests(), [""; 0]);
    assert!(!stdout.contains(NEXT), "{stdout}");
}

#[test]
fn a_damaged_release_is_not_imported() {
    let fixture = serving();
    fs::write(fixture.path("dist/bundle/bin/airspaced"), "changed\n").unwrap();

    let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes", "--no-ci-fence"]);

    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(
        stderr.ends_with(&format!(
            "aspc: the import failed: aspc: {} does not match its checksum\nno step was done \
             before that; running setup again is safe\n",
            fixture.text("dist/bundle/bin/airspaced")
        )),
        "{stderr}"
    );
    assert!(!fixture.path(&format!("lib/{NEW}")).exists());
    assert_eq!(fixture.changes(), [""; 0]);
}

#[test]
fn an_install_that_changed_during_the_question_stops_setup() {
    type Change = fn(&Fixture);
    let relink: Change = |fixture| {
        fixture.release(&format!("lib/{NEW}"), NEW, "0.1.0");
        fs::remove_file(fixture.path("lib/current")).unwrap();
        symlink(NEW, fixture.path("lib/current")).unwrap();
    };
    let rebuild: Change = |fixture| {
        let path = fixture.path("dist/bundle/MANIFEST.json");
        let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        manifest["files"]["bin/airspaced"] = "0".repeat(64).into();
        fs::write(path, manifest.to_string()).unwrap();
    };
    let damage: Change =
        |fixture| fs::write(fixture.path("dist/bundle/MANIFEST.json"), "{").unwrap();
    let appear: Change = Fixture::plain_install;
    let stop: Change = |fixture| fs::remove_file(fixture.run_file(SOCKET)).unwrap();
    let switch = switch_question("[Y/n]");
    let update = [
        ("Choice [1]:", "\n"),
        (LINGER, "\n"),
        (&*switch, "n\n"),
        (AGREE, "y\n"),
    ];
    let fresh = [
        ("Choice [1]:", "\n"),
        (START, "\n"),
        (LINGER, "\n"),
        (AGREE, "y\n"),
    ];
    for (name, installed, change) in [
        ("another version", true, relink),
        ("another build of the release", true, rebuild),
        ("a damaged release", true, damage),
        // The start that this needs was never shown.
        ("the daemon stopped", true, stop),
        ("a first install", false, appear),
    ] {
        let fixture = if installed { serving() } else { clean() };
        let replies = if installed { &update } else { &fresh };
        let changed = std::cell::RefCell::new(None);

        let (code, stdout, seen) = fixture.talk(&[], replies, |prompt, _| {
            if prompt == AGREE {
                change(&fixture);
                changed.replace(Some(fixture.snapshot()));
            }
        });

        assert_eq!(code, 1, "{name}: {stdout}{seen}");
        assert!(
            seen.ends_with(&format!("{AGREE} y\n{CHANGED}")),
            "{name}: {seen}"
        );
        assert_eq!(Some(fixture.snapshot()), changed.into_inner(), "{name}");
        assert_eq!(fixture.changes(), [""; 0], "{name}");
    }
}

#[test]
fn a_check_that_fails_after_the_yes_stops_setup() {
    let fixture = clean();

    let (code, stdout, seen) = fixture.on_terminal_with(
        &[
            ("Choice [1]:", "\n"),
            (START, "\n"),
            (LINGER, "\n"),
            (AGREE, "y\n"),
        ],
        |prompt, _| {
            if prompt == AGREE {
                fs::write(fixture.run_file("refuse"), "ControlGroup\n").unwrap();
            }
        },
    );

    assert_eq!(code, 1, "{stdout}{seen}");
    assert!(seen.ends_with("aspc: nothing was changed\n"), "{seen}");
    assert!(
        stdout.contains("✗ user-manager the systemd user manager does not answer\n"),
        "{stdout}"
    );
}

#[test]
fn refused_lingering_is_said_and_setup_goes_on() {
    let fixture = clean();
    fs::write(fixture.run_file("refuse"), "enable-linger\n").unwrap();

    let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes"]);

    assert_eq!(code, Some(0), "{stdout}{stderr}");
    let row = format!(
        "✗ linger airspace will stop when you log out; an administrator can run: loginctl \
         enable-linger {}\n",
        user()
    );
    assert!(stdout.contains(&row), "{stdout}");
    assert!(!stdout.contains("setup turned lingering on"), "{stdout}");
    assert_eq!(fixture.requests(), [RUN_FIRST_JOB]);
    assert!(stdout.contains(NEXT), "{stdout}");
}

#[test]
fn a_failed_doctor_check_is_named_and_skips_the_first_job() {
    let fixture = clean();
    fs::write(fixture.run_file("doctor-fails"), "").unwrap();

    let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes"]);

    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(stdout.contains("✗ delegation scripted\n"), "{stdout}");
    assert!(
        stderr.contains("aspc: aspc doctor found a fault: delegation (scripted)\ndone before that:\n  Install airspace 0.1.0 and start it\n  Keep the license files\n"),
        "{stderr}"
    );
    assert_eq!(fixture.requests(), [""; 0]);
    assert_eq!(fixture.links(), fixture.links_to(NEW));
}

#[test]
fn a_doctor_that_loses_the_daemon_skips_the_first_job() {
    let fixture = clean();
    fs::write(fixture.run_file("doctor-lost"), "").unwrap();

    let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes"]);

    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(
        stderr.contains("aspc: aspc doctor failed: exit "),
        "{stdout}{stderr}"
    );
    assert!(!stdout.contains(JOB_OUTPUT), "{stdout}");
    assert!(!stdout.contains("first-job"), "{stdout}");
    assert!(!stdout.contains(NEXT), "{stdout}");
    assert_eq!(fixture.requests(), [""; 0]);
}

#[test]
fn a_first_job_that_fails_ends_setup_with_1() {
    let fixture = clean();
    fs::write(fixture.run_file("job-fails"), "").unwrap();

    let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes"]);

    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(
        stderr.contains("aspc: the first job failed: exit 3\ndone before that:\n"),
        "{stderr}"
    );
}

#[test]
fn a_signal_before_the_first_change_changes_nothing() {
    for (signal, code) in [(Signal::INT, 130), (Signal::TERM, 143), (Signal::HUP, 129)] {
        for prompt in ["Choice [1]:", AGREE] {
            let fixture = clean();
            let all = [
                ("Choice [1]:", "\n"),
                (START, "\n"),
                (LINGER, "\n"),
                (AGREE, ""),
            ];
            let replies = if prompt == AGREE {
                &all[..]
            } else {
                &[(prompt, "")]
            };

            let (status, stdout, seen) = fixture.on_terminal_with(replies, |at, setup| {
                if at == prompt {
                    kill_process(setup, signal).unwrap();
                }
            });

            assert_eq!(status, code, "{stdout}{seen}");
            assert!(seen.ends_with("\naspc: nothing was changed\n"), "{seen}");
        }
    }
}

#[test]
fn a_terminal_that_goes_away_during_a_question_changes_nothing() {
    let fixture = clean();

    let status = fixture.untouched(|| {
        let (mut child, mut master) = fixture.on_new_terminal(&[]);
        let mut seen = Vec::new();
        while find(&seen, b"Choice [1]:").is_none() {
            let mut chunk = [0; 1024];
            let read = master.read(&mut chunk).unwrap();
            seen.extend(&chunk[..read]);
        }
        drop(master);
        child.wait().unwrap()
    });

    assert_eq!(status.code(), Some(129));
}

#[test]
fn a_signal_during_a_step_stops_setup_before_the_next_one() {
    for (signal, code) in [("INT", 130), ("TERM", 143), ("HUP", 129)] {
        let fixture = clean();
        // Setup itself runs this step, so it is the parent of the stub.
        fs::write(
            fixture.run_file("during"),
            format!("enable-linger\nkill -s {signal} $PPID\n"),
        )
        .unwrap();

        let (status, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes"]);

        assert_eq!(status, Some(code), "{stdout}{stderr}");
        let linger = format!(
            "Turn lingering on, so airspace keeps running after you log out (to undo: loginctl \
             disable-linger {})",
            user()
        );
        assert!(
            stderr.ends_with(&format!(
                "aspc: interrupted\ndone before that:\n  Install airspace 0.1.0 and start it\n  \
                 Keep the license files\n  {linger}\nrunning setup again is safe\n"
            )),
            "{stderr}"
        );
        assert!(stdout.ends_with(&format!("✓ linger {}\n", undo_linger())));
        assert_eq!(fixture.requests(), [""; 0]);
    }
}

#[test]
fn a_ctrl_c_during_the_install_lets_the_installer_take_its_links_back() {
    let fixture = clean();
    // The group that a terminal signals.
    fs::write(
        fixture.run_file("during"),
        "--user restart\nkill -s INT 0\n",
    )
    .unwrap();

    let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes"]);

    assert_eq!(code, Some(130), "{stdout}{stderr}");
    assert_eq!(fixture.links(), [None, None, None]);
    assert!(
        stderr.ends_with("no step was done before that; running setup again is safe\n"),
        "{stderr}"
    );
    assert_eq!(fixture.requests(), [""; 0]);
    assert!(!fixture.path("lib/licenses").exists());
}

#[test]
fn a_reader_that_goes_away_does_not_stop_the_install() {
    let fixture = clean();
    let mut command = fixture.command(&fixture.bundled(), &["--yes"]);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while !line.starts_with("+ ") {
        line.clear();
        assert_ne!(stdout.read_line(&mut line).unwrap(), 0, "it ended early");
    }
    drop(stdout);

    child.wait().unwrap();

    assert_eq!(fixture.links(), fixture.links_to(NEW));
    assert_eq!(fixture.files_in(&format!("lib/licenses/{NEW}")).len(), 2);
    assert_eq!(fixture.requests(), [RUN_FIRST_JOB]);
}

#[test]
fn a_link_among_the_license_files_is_refused() {
    let fixture = clean();
    symlink("/etc/passwd", fixture.path("dist/licenses/OTHER")).unwrap();

    let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes"]);

    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(
        stderr.contains(&format!(
            "aspc: the license files were not kept: {} is a link\ndone before that:\n  Install",
            fixture.text("dist/licenses/OTHER")
        )),
        "{stderr}"
    );
    assert!(!fixture.path("lib/licenses").exists());
}

#[test]
fn only_regular_license_files_are_kept_and_a_missing_folder_is_a_warning() {
    let fixture = clean();
    fs::create_dir(fixture.path("dist/licenses/more")).unwrap();
    // What an uninstall leaves.
    let kept = format!("lib/licenses/{NEW}");
    fs::create_dir_all(fixture.path(&kept)).unwrap();
    let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes"]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert_eq!(fixture.files_in(&kept), ["LICENSE", "NOTICE"]);
    assert_eq!(fixture.files_in("lib/licenses"), [NEW]);

    for linked in [false, true] {
        let fixture = clean();
        let folder = fixture.path("dist/licenses");
        fs::rename(&folder, fixture.path("elsewhere")).unwrap();
        if linked {
            symlink(fixture.path("elsewhere"), folder).unwrap();
        }
        let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes"]);
        assert_eq!(code, Some(0), "{stdout}{stderr}");
        assert!(
            stdout.contains(
                "… licenses warning: the release has no license files beside it, so none were \
                 kept\n"
            ),
            "{stdout}"
        );
        assert!(!fixture.path("lib/licenses").exists());
        assert_eq!(fixture.requests(), [RUN_FIRST_JOB]);
    }
}

#[test]
fn a_stopped_install_is_started_and_enabled() {
    for unit in [UNIT, "trial.service"] {
        let fixture = Fixture::new();
        fixture.acting();
        fixture.stopped("0.0.9");
        let mut command = fixture.command(&fixture.path("prefix/bin/aspc"), &["--yes"]);
        command.env("AIRSPACE_UNIT", unit);

        let (code, stdout, stderr) = parts(&command.output().unwrap());

        assert_eq!(code, Some(0), "{stdout}{stderr}");
        fixture.assert_expected_calls();
        assert_eq!(
            fixture.changes()[..2],
            [
                "systemctl --user daemon-reload".to_owned(),
                format!("systemctl --user enable --now {unit}")
            ]
        );
        assert_eq!(fixture.changes().len(), 3, "{:?}", fixture.changes());
        assert_eq!(fixture.running().unwrap().0, OLD);
        assert_eq!(fixture.links(), fixture.links_to(OLD));
        assert_eq!(fixture.requests(), [RUN_FIRST_JOB]);
    }
}

#[test]
fn a_start_that_fails_ends_setup() {
    let fixture = Fixture::new();
    fixture.acting();
    fixture.stopped("0.0.9");
    fs::write(fixture.run_file("refuse"), "enable --now\n").unwrap();

    let (code, stdout, stderr) = fixture.apply(&fixture.path("prefix/bin/aspc"), &["--yes"]);

    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(
        stderr.contains(
            "aspc: systemctl --user enable --now airspace.service failed: refused: --user enable \
             --now airspace.service\n"
        ),
        "{stderr}"
    );
    assert_eq!(fixture.requests(), [""; 0]);
}

#[test]
fn an_active_unit_is_never_enabled_or_started() {
    let enable = "to start it at each login, run: systemctl --user enable airspace.service\n";

    // It runs, but not from login on.
    let fixture = serving();
    fs::remove_file(fixture.path("units/default.target.wants/airspace.service")).unwrap();
    fs::write(fixture.run_file("linger"), "yes\n").unwrap();
    let installed = fixture.path("prefix/bin/aspc");
    let (code, stdout, stderr) = fixture.run(&installed, &["--yes"]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(
        stdout.ends_with(&format!(
            "There is nothing to do.\nairspace does not start when you log in; {enable}"
        )),
        "{stdout}"
    );

    // The switch starts it.
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fixture.acting();
    fixture.stopped("0.0.9");
    fs::write(fixture.run_file("linger"), "yes\n").unwrap();
    let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes", "--no-ci-fence"]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert_eq!(fixture.running().unwrap().0, NEW);
    assert_eq!(
        fixture.changes(),
        [
            "systemctl --user daemon-reload",
            "systemctl --user reset-failed -- airspace.service",
            "systemctl --user start -- airspace.service"
        ]
    );
    assert!(
        stdout.contains(&format!("… start airspace runs already; {enable}")),
        "{stdout}"
    );
}

#[test]
fn an_active_unit_that_does_not_answer_is_left_alone() {
    let fixture = Fixture::new();
    fixture.acting();
    fixture.stopped("0.0.9");
    // The unit counts as active, and a connection to this file is refused.
    fs::write(fixture.run_file(SOCKET), "").unwrap();

    let (code, stdout, stderr) = fixture.apply(&fixture.path("prefix/bin/aspc"), &["--yes"]);

    assert_eq!(code, Some(1), "{stdout}{stderr}");
    let socket = fixture.run_file(SOCKET);
    assert!(
        stderr.contains(&format!(
            "aspc: airspace.service is active, but airspace is unreachable at {}; ",
            socket.display()
        )),
        "{stderr}"
    );
    assert_eq!(fixture.changes(), [""; 0]);
    assert_eq!(fixture.requests(), [""; 0]);
    assert_eq!(fixture.links(), fixture.links_to(OLD));
}

#[test]
fn a_switch_after_a_declined_start_still_checks_the_install() {
    let fixture = Fixture::new();
    fixture.bundle("0.1.0");
    fixture.acting();
    fixture.stopped("0.0.9");
    let switch = switch_question("[Y/n]");

    let (code, stdout, seen) = fixture.talk(
        &["--no-ci-fence"],
        &[
            ("Choice [1]:", "\n"),
            (START, "n\n"),
            (LINGER, "n\n"),
            (&switch, "y\n"),
            (AGREE, "y\n"),
        ],
        |_, _| {},
    );

    assert_eq!(code, 0, "{stdout}{seen}");
    assert_eq!(fixture.running().unwrap().0, NEW);
    assert!(stdout.contains("✓ delegation scripted\n"), "{stdout}");
    assert_eq!(fixture.requests(), [RUN_FIRST_JOB]);
}

#[test]
fn next_commands_are_whole_paths_when_the_folder_is_not_on_path() {
    let fixture = clean();
    let mut command = fixture.command(&fixture.bundled(), &["--yes"]);
    command
        .env("PATH", fixture.path("stubs"))
        .env("AIRSPACE_LIB_DIR", fixture.path("home/.local/lib/airspace"));

    let (code, stdout, stderr) = parts(&command.output().unwrap());

    assert_eq!(code, Some(0), "{stdout}{stderr}");
    let (_, next) = stdout.split_once(NEXT).unwrap();
    let aspc = fixture.text("prefix/bin/aspc");
    for command in [
        format!("  {aspc} status "),
        format!("  {aspc} run -- COMMAND "),
        format!("  {aspc} top "),
        "  bash ~/.local/lib/airspace/current/uninstall.sh ".to_owned(),
    ] {
        assert!(
            next.lines().any(|line| line.starts_with(&command)),
            "{command}: {next}"
        );
    }
    assert!(
        next.ends_with(&format!("To type aspc alone, {PATH_LINE}\n")),
        "{next}"
    );
}

#[test]
fn a_unit_file_left_where_nothing_is_installed_stops_setup_and_is_left_alone() {
    for case in [
        "another unit",
        "this release's, stopped",
        "this release's, running",
    ] {
        let fixture = clean();
        let unit = fixture.path("units").join(UNIT);
        fs::create_dir_all(fixture.path("units")).unwrap();
        if case == "another unit" {
            fs::write(&unit, "[Service]\nExecStart=/opt/other\n").unwrap();
        } else {
            fs::copy(fixture.path("dist/bundle/units").join(UNIT), &unit).unwrap();
        }
        if case == "this release's, running" {
            symlink("daemon.sock", fixture.run_file(SOCKET)).unwrap();
        }
        let before = fixture.snapshot();

        let (code, stdout, stderr) = fixture.apply(&fixture.bundled(), &["--yes"]);

        assert_eq!(code, Some(1), "{case}: {stdout}{stderr}");
        assert!(
            stdout.contains(&format!("there is a service file at {}", unit.display())),
            "{case}: {stdout}"
        );
        assert_eq!(stderr, "aspc: nothing was changed\n", "{case}");
        assert_eq!(fixture.snapshot(), before, "{case}");
        assert_eq!(fixture.changes(), [""; 0], "{case}");
    }
}

#[test]
fn a_damaged_release_stops_setup_before_the_limit_is_written() {
    let fixture = clean();
    fs::write(fixture.path("dist/bundle/bin/airspaced"), "changed\n").unwrap();

    let (code, stdout, seen) = fixture.talk(
        &[],
        &[
            ("Choice [1]:", "2\n"),
            (START, "\n"),
            (LINGER, "\n"),
            (AGREE, "y\n"),
        ],
        |_, _| {},
    );

    assert_eq!(code, 65, "{stdout}{seen}");
    assert!(
        seen.contains(&format!(
            "aspc: {} is missing or does not match its checksum\nnothing was changed\n",
            fixture.text("dist/bundle/bin/airspaced")
        )),
        "{seen}"
    );
    // With one thread there is no smaller limit, and then no limit is planned at all.
    assert!(!fixture.path("machine.toml").exists());
    assert_eq!(fixture.changes(), [""; 0]);
}
