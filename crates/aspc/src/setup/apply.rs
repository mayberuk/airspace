//! Takes the planned steps, one after the other. A signal is noticed between two steps, so that
//! none is left half-way.

use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader, Read};
use std::os::fd::AsFd as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::Duration;

use airspace_host::SystemClock;
use airspace_proto::ExitCode;
use airspace_term::Role;
use serde::Serialize;
use serde_json::Value;

use super::agents::{Agent, Agents, Mode};
use super::plan::{Answers, Bundle, FIRST_JOB, FIRST_JOB_LABEL, Plan, Step, StepId, Switch, word};
use super::{CHANGED, REFUSED, enabled, licenses_folder, licenses_kept, user_name};
use crate::layout::{Layout, copy_file, publish, sync_dir};
use crate::output::{print_err, print_following};
use crate::upgrade::service::{Service as _, Systemd};
use crate::upgrade::{Timer, health};
use crate::{Ctx, Done, Failure, SystemTimer, env_var, interrupt, render};

/// The new version is there, and nothing switched to it because CI jobs could be lost.
pub const NOT_SWITCHED: ExitCode = ExitCode::Command(75);
const START_LIMIT: Duration = Duration::from_secs(30);
const START_POLL: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Done,
    Failed,
    Skipped,
}

type Ended = (State, String);
type Outcome = Result<Ended, Failure>;

/// Ends with [`NOT_SWITCHED`] when everything went well but the switch still waits.
pub fn apply(
    ctx: &Ctx,
    plan: &Plan,
    answers: &Answers,
    bundle: Option<&Bundle>,
    report: &mut dyn FnMut(StepId, State, &str),
) -> Done {
    let work = Work {
        ctx,
        layout: Layout::from_env(env_var),
        answers,
        bundle,
    };
    let mut done = Vec::new();
    let mut end = ExitCode::Success;
    for step in &plan.steps {
        if let Some(code) = interrupted() {
            return Err(Failure::new(code, stopped(&done)));
        }
        if !ctx.json {
            print_following(&step.title);
        }
        match work.carry_out(step) {
            Ok((state, detail)) => {
                report(step.id, state, &detail);
                // An install that failed at its very end was made all the same.
                let kept = step.id == StepId::Install && state == State::Failed;
                if state == State::Done || kept {
                    done.push(step.title.as_str());
                }
                if kept {
                    let code = interrupted().unwrap_or(REFUSED);
                    let before = before_that(&done);
                    return Err(Failure::new(code, format!("{detail}\n{before}")));
                }
            }
            Err(failure) => {
                report(step.id, State::Failed, &failure.message);
                // A switch that went on after a signal ends with its own code.
                let own = step.id == StepId::Switch && failure.code != ExitCode::Cancelled;
                let code = if own {
                    failure.code
                } else {
                    interrupted().unwrap_or(REFUSED)
                };
                let before = before_that(&done);
                return Err(Failure::new(code, format!("{}\n{before}", failure.message)));
            }
        }
        if step.id == StepId::Switch && step.waits_for.is_some() {
            end = NOT_SWITCHED;
        }
        if matches!(step.id, StepId::Install | StepId::Import)
            && let Some(bundle) = bundle
            && bundle.licenses.is_none()
            && !licenses_kept(&work.layout, bundle)
        {
            report(StepId::Licenses, State::Skipped, NO_LICENSES);
        }
    }
    Ok(end)
}

const NO_LICENSES: &str = "warning: the release has no license files beside it, so none were kept";

pub fn interrupted() -> Option<ExitCode> {
    interrupt::pending().map(|signal| ExitCode::Command(128 + signal.as_raw()))
}

fn stopped(done: &[&str]) -> String {
    if done.is_empty() {
        "nothing was changed".to_owned()
    } else {
        format!("interrupted\n{}", before_that(done))
    }
}

fn before_that(done: &[&str]) -> String {
    if done.is_empty() {
        return "no step was done before that; running setup again is safe".to_owned();
    }
    format!(
        "done before that:\n  {}\nrunning setup again is safe",
        done.join("\n  ")
    )
}

struct Work<'a> {
    ctx: &'a Ctx,
    layout: Layout,
    answers: &'a Answers,
    bundle: Option<&'a Bundle>,
}

fn failed(why: impl Into<String>) -> Failure {
    Failure::new(REFUSED, why)
}

fn done(detail: impl Into<String>) -> Ended {
    (State::Done, detail.into())
}

impl Work<'_> {
    fn carry_out(&self, step: &Step) -> Outcome {
        match step.id {
            StepId::Limit => self.limit(),
            StepId::Install => self.install(self.bundle()?),
            StepId::Import => self.import(self.bundle()?),
            StepId::Switch => self.switch(self.bundle()?, step),
            StepId::Start => self.start(),
            StepId::Licenses => self.licenses(self.bundle()?),
            StepId::Linger => Ok(linger()),
            StepId::Doctor => self.doctor(),
            StepId::FirstJob => self.first_job(),
            StepId::Claude => Ok(self.connect(Agent::Claude)),
            StepId::Codex => Ok(self.connect(Agent::Codex)),
            StepId::Cursor => Ok(self.connect(Agent::Cursor)),
        }
    }

    fn bundle(&self) -> Result<&Bundle, Failure> {
        self.bundle
            .ok_or_else(|| failed("there is no release to install from"))
    }

    /// A failure here ends neither setup nor its success: the person can connect the agent later.
    fn connect(&self, agent: Agent) -> Ended {
        let mode = self.answers.agents[agent as usize].unwrap_or(Mode::Read);
        Agents::find(&self.layout).connect(agent, mode)
    }

    fn limit(&self) -> Outcome {
        let Some(threads) = self.answers.max_threads else {
            return Ok((State::Skipped, "the present limit stays".to_owned()));
        };
        let program = std::env::current_exe()
            .map_err(|error| failed(format!("this program was not found: {error}")))?;
        // `config set` panics when its stderr has no reader, so it gets one here. In its own
        // group, Ctrl-C cannot cut it short.
        let mut command = self.aspc(&program);
        command
            .args(["config", "set", "profiles.desk.max_threads"])
            .arg(threads.to_string())
            .process_group(0);
        run(&mut command, "aspc config set", self.shown())?;
        Ok(done(format!("airspace may use {threads} threads")))
    }

    fn install(&self, bundle: &Bundle) -> Outcome {
        let mut command = Command::new("bash");
        command
            .arg(bundle.dir.join("install.sh"))
            .arg("--bundle")
            .arg(&bundle.dir)
            .arg(if self.answers.start {
                "--enable"
            } else {
                "--no-start"
            });
        if let Err(why) = run_to_end(&mut command, self.shown()) {
            if !(self.answers.start && self.serves(bundle)) {
                return Err(failed(format!("the install failed: {why}")));
            }
            // The installer enables the unit last, and keeps what it started when that fails.
            if !enabled(&self.layout) {
                let detail = format!(
                    "airspace {} is installed and running but not enabled at login: {why}; {}",
                    bundle.release.version,
                    super::how_to_enable(&self.layout.unit)
                );
                return Ok((State::Failed, detail));
            }
        }
        // It only imports when it finds an install, which can have come since setup looked.
        let current = self.layout.current()?.map(|version| version.name);
        if current.as_ref() != Some(&bundle.release.commit) {
            return Err(failed(CHANGED));
        }
        let how = if self.answers.start {
            "runs"
        } else {
            "is installed and not started"
        };
        Ok(done(format!("airspace {} {how}", bundle.release.version)))
    }

    /// Whether the release is the installed version and answers.
    fn serves(&self, bundle: &Bundle) -> bool {
        let commit = &bundle.release.commit;
        let current = self.layout.current().ok().flatten();
        current.is_some_and(|version| version.name == *commit)
            && health::hello(&self.ctx.socket)
                .is_ok_and(|hello| hello.server.commit.as_ref() == Some(commit))
    }

    /// Where the output of a command goes: with `--json`, stdout holds only setup's own lines.
    fn shown(&self) -> fn(&str) {
        if self.ctx.json {
            |line| print_err(format_args!("{line}"))
        } else {
            print_following
        }
    }

    fn import(&self, bundle: &Bundle) -> Outcome {
        let mut command = self.aspc(&bundle.dir.join("bin/aspc"));
        command.arg("import").arg(&bundle.dir);
        run(&mut command, "the import", |_| {})?;
        Ok(done(format!(
            "airspace {} is beside the installed version",
            bundle.release.version
        )))
    }

    fn switch(&self, bundle: &Bundle, step: &Step) -> Outcome {
        if let Some(missing) = &step.waits_for {
            let detail = format!(
                "airspace {} is not switched to; once there is {missing}, run: {}",
                bundle.release.version,
                step.commands.join(" && ")
            );
            return Ok((State::Skipped, detail));
        }
        let ctx = self.ctx.again()?;
        let no_ci_fence = self.answers.switch == Switch::Unfenced;
        let to = Some(bundle.release.commit.clone());
        let ended = crate::switch_version(&ctx, to, no_ci_fence);
        crate::say_outside(&ended);
        ended.result.map(done)
    }

    fn start(&self) -> Outcome {
        let unit = &self.layout.unit;
        // A switch starts the service too.
        if UnixStream::connect(&self.ctx.socket).is_ok() {
            let mut detail = "airspace runs already".to_owned();
            if !enabled(&self.layout) {
                detail.push_str("; ");
                detail.push_str(&super::how_to_enable(unit));
            }
            return Ok((State::Skipped, detail));
        }
        // It can serve another socket than the one setup was told of, so it is left alone.
        let systemd = Systemd {
            mount: "/sys/fs/cgroup".into(),
        };
        if systemd.show(unit, "ActiveState").as_deref() == Ok("active") {
            return Err(failed(format!(
                "{unit} is active, but airspace is unreachable at {}; see: \
                 journalctl --user -u {unit}",
                self.ctx.socket.display()
            )));
        }
        for args in [&["daemon-reload"][..], &["enable", "--now", unit]] {
            let mut command = Command::new("systemctl");
            command.arg("--user").args(args);
            let what = format!("systemctl --user {}", args.join(" "));
            run(&mut command, &what, self.shown())?;
        }
        let timer = SystemTimer(SystemClock::new());
        let answers = || health::hello(&self.ctx.socket).is_ok();
        if comes_up(&timer, || answers() || interrupted().is_some()) {
            Ok(done(if interrupted().is_some() {
                "started, but setup did not wait for its answer"
            } else {
                "airspace runs, and starts each time you log in"
            }))
        } else {
            Err(failed(format!(
                "{unit} was started and airspace did not answer within 30 seconds; see: \
                 journalctl --user -u {unit}"
            )))
        }
    }

    fn licenses(&self, bundle: &Bundle) -> Outcome {
        let to = licenses_folder(&self.layout, bundle);
        let kept = match &bundle.licenses {
            Some(from) => keep_licenses(from, &to)
                .map_err(|why| failed(format!("the license files were not kept: {why}")))?,
            None => false,
        };
        if kept {
            Ok(done(format!("kept in {}", to.display())))
        } else {
            Ok((State::Skipped, NO_LICENSES.to_owned()))
        }
    }

    /// `aspc` against the daemon this command looks at.
    fn aspc(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env("AIRSPACE_SOCKET", &self.ctx.socket)
            .stdin(Stdio::null());
        command
    }

    fn installed_aspc(&self) -> Command {
        self.aspc(&self.layout.bin.join("aspc"))
    }

    fn doctor(&self) -> Outcome {
        let output = self
            .installed_aspc()
            .args(["doctor", "--json"])
            .stderr(Stdio::inherit())
            .output()
            .map_err(|error| failed(format!("aspc doctor: {error}")))?;
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
        let mut wrong = Vec::new();
        for check in reply["checks"].as_array().into_iter().flatten() {
            let ok = check["ok"] == true;
            let name = check["name"].as_str().unwrap_or_default();
            let detail = check["detail"].as_str().unwrap_or_default();
            if !ok {
                wrong.push(format!("{name} ({detail})"));
            }
            if !self.ctx.json {
                let role = if ok { Role::Passed } else { Role::Failed };
                print_following(&render::check_line(self.ctx.out_level, role, name, detail));
            }
        }
        if !wrong.is_empty() {
            return Err(failed(format!(
                "aspc doctor found a fault: {}",
                wrong.join(", ")
            )));
        }
        if !output.status.success() {
            return Err(failed(format!(
                "aspc doctor failed: {}",
                ending(output.status)
            )));
        }
        Ok(done("every check of aspc doctor passed"))
    }

    fn first_job(&self) -> Outcome {
        let mut command = self.installed_aspc();
        command
            .args(["run", "--label", FIRST_JOB_LABEL, "--"])
            .args(FIRST_JOB);
        if self.ctx.json {
            let stderr = io::stderr().as_fd().try_clone_to_owned();
            command.stdout(stderr.map_or_else(|_| Stdio::null(), Stdio::from));
        }
        let status = command
            .status()
            .map_err(|error| failed(format!("the first job: {error}")))?;
        if status.success() {
            Ok(done("airspace ran it"))
        } else {
            Err(failed(format!("the first job failed: {}", ending(status))))
        }
    }
}

/// [`run_to_end`], where `what` names the command when it fails.
fn run(command: &mut Command, what: &str, show: fn(&str)) -> Result<(), Failure> {
    run_to_end(command, show).map_err(|why| failed(format!("{what} failed: {why}")))
}

/// Runs a command to its end, passing on what it says. The error is the last thing it said on
/// stderr.
fn run_to_end(command: &mut Command, show: fn(&str)) -> Result<(), String> {
    // Read here and not inherited, so that a reader of setup that goes away cannot end it.
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let mut last = None;
    thread::scope(|scope| {
        scope.spawn(|| each_line(stdout, show));
        each_line(stderr, |line| {
            print_err(format_args!("{line}"));
            if !line.is_empty() && !line.starts_with("ERROR_CODE=") {
                last = Some(line.to_owned());
            }
        });
    });
    let status = child.wait().map_err(|error| error.to_string())?;
    if status.success() {
        return Ok(());
    }
    Err(last.unwrap_or_else(|| ending(status)))
}

fn each_line(stream: Option<impl Read>, mut act: impl FnMut(&str)) {
    let Some(stream) = stream else { return };
    for line in BufReader::new(stream).split(b'\n').map_while(Result::ok) {
        act(&String::from_utf8_lossy(&line));
    }
}

pub fn ending(status: ExitStatus) -> String {
    status
        .code()
        .map_or_else(|| status.to_string(), |code| format!("exit {code}"))
}

/// Asks until the answer is yes, for as long as a start may take.
fn comes_up(timer: &dyn Timer, mut answers: impl FnMut() -> bool) -> bool {
    let limit = u64::try_from(START_LIMIT.as_millis()).unwrap_or(u64::MAX);
    let until = timer.now_ms() + limit;
    loop {
        if answers() {
            return true;
        }
        if timer.now_ms() >= until {
            return false;
        }
        timer.sleep(START_POLL);
    }
}

fn linger() -> Ended {
    let user = word(Path::new(&user_name()));
    let mut command = Command::new("loginctl");
    command.arg("enable-linger");
    // The person can be asked for a password only on a terminal, which `loginctl` looks for on its
    // stdin.
    match File::open("/dev/tty") {
        Ok(terminal) => command.stdin(terminal),
        Err(_) => command.arg("--no-ask-password").stdin(Stdio::null()),
    };
    match run(&mut command, "loginctl enable-linger", |_| {}) {
        Ok(()) => (
            State::Done,
            format!("setup turned lingering on; to undo it, run: loginctl disable-linger {user}"),
        ),
        Err(_) => (
            State::Failed,
            format!(
                "airspace will stop when you log out; an administrator can run: \
                 loginctl enable-linger {user}"
            ),
        ),
    }
}

/// Copies the regular files of `from` to a new folder `to`, all or none. False when there are none.
fn keep_licenses(from: &Path, to: &Path) -> Result<bool, String> {
    let said = |path: &Path, error: &io::Error| format!("{}: {error}", path.display());
    let entries = match fs::read_dir(from) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(said(from, &error)),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| said(from, &error))?;
        let kind = entry
            .file_type()
            .map_err(|error| said(&entry.path(), &error))?;
        if kind.is_symlink() {
            return Err(format!("{} is a link", entry.path().display()));
        }
        if kind.is_file() {
            files.push(entry.file_name());
        }
    }
    let (Some(parent), Some(name)) = (to.parent(), to.file_name()) else {
        return Err(format!("{} is not a folder path", to.display()));
    };
    if files.is_empty() {
        return Ok(false);
    }
    let staging: PathBuf = parent.join(format!(
        ".{}-{}",
        name.to_string_lossy(),
        std::process::id()
    ));
    let copy = || -> io::Result<()> {
        fs::create_dir(&staging)?;
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o755))?;
        for file in &files {
            copy_file(&from.join(file), &staging.join(file), 0o644)?;
        }
        sync_dir(&staging)?;
        publish(&staging, to)
    };
    fs::create_dir_all(parent).map_err(|error| said(parent, &error))?;
    copy().map(|()| true).map_err(|error| {
        // Only this process uses the staging folder, so nothing but copies is lost.
        let _ = fs::remove_dir_all(&staging);
        said(to, &error)
    })
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use airspace_host::Clock;
    use airspace_host::fake::FakeClock;

    use super::*;

    struct Fake(FakeClock);

    impl Clock for Fake {
        fn now_ms(&self) -> u64 {
            self.0.now_ms()
        }

        fn wall(&self) -> std::time::SystemTime {
            self.0.wall()
        }
    }

    impl Timer for Fake {
        fn sleep(&self, time: Duration) {
            self.0.advance(time);
        }
    }

    #[test]
    fn a_start_is_waited_for_no_longer_than_30_seconds() {
        for (answers_at, expected, ended_at) in [
            (0, true, 0),
            (29_900, true, 30_000),
            (30_000, true, 30_000),
            (30_001, false, 30_000),
        ] {
            let timer = Fake(FakeClock::new(UNIX_EPOCH));
            let up = comes_up(&timer, || timer.now_ms() >= answers_at);
            assert_eq!((up, timer.now_ms()), (expected, ended_at), "{answers_at}");
        }
    }
}
