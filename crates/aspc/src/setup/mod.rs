//! `aspc setup`: checks the machine, asks what to do, shows every step and then takes them.

mod agents;
mod apply;
mod ask;
mod checks;
mod plan;

use std::fs;
use std::io::{self, IsTerminal as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use airspace_model::ProfileSettings;
use airspace_proto::ExitCode;
use airspace_term::Role;
use serde_json::json;

use self::agents::{Agents, Running};
use self::apply::{NOT_SWITCHED, State};
use self::ask::Ask;
use self::checks::{Check, Host, Installed};
use self::plan::{
    Answers, Bundle, Change, Limit, Machine, Plan, Release, Step, StepId, Switch, word,
};
use crate::cli::SetupArgs;
use crate::layout::{Layout, MANIFEST_FILE, Manifest, Version, io_failure, read_manifest};
use crate::output::{print_err, print_following, print_out};
use crate::upgrade::fence;
use crate::{Ctx, Done, Failure, env_var, local, render};

/// A host check failed, there is nothing setup can work from, or a step failed.
const REFUSED: ExitCode = ExitCode::Command(1);
const UNCHANGED: &str = "nothing was changed";
const CHANGED: &str = "the install changed while you were deciding; run setup again";

pub fn setup(ctx: &Ctx, args: &SetupArgs) -> Done {
    if env_var("AIRSPACE_JOB_ID").is_some_and(|id| !id.is_empty()) {
        return Err(Failure::usage(
            "aspc setup cannot run inside an airspace job; run it from your own shell",
        ));
    }
    let layout = Layout::from_env(env_var);
    let watch = Watch::start();
    let agreed = agree(ctx, args, &layout, &watch.running);
    watch.end();
    // A signal can also end what setup waited for, such as a read from a terminal that is gone.
    if let Some(code) = apply::interrupted() {
        return Err(Failure::new(code, UNCHANGED));
    }
    let Some(agreed) = agreed? else {
        return Ok(ExitCode::Success);
    };

    let mut claude_mcp_retry = None;
    let result = apply::apply(
        ctx,
        &agreed.plan,
        &agreed.answers,
        agreed.bundle.as_ref(),
        &mut |step, state, detail| {
            let detail = if !ctx.json
                && step == StepId::Claude
                && state == State::Failed
                && let Some((failure, command)) = agents::claude_mcp_retry(detail)
            {
                claude_mcp_retry = Some(command.to_owned());
                failure
            } else {
                detail
            };
            report(ctx, step, state, detail);
        },
    );
    let result = match result {
        // Whoever said that CI jobs may use airspace knows why the switch waits.
        Ok(NOT_SWITCHED) if agreed.asked => Ok(ExitCode::Success),
        other => other,
    };
    let result = finish(ctx, &layout, &agreed.plan, result);
    if let Some(command) = claude_mcp_retry {
        print_following(&format!(
            "To connect Claude Code's MCP server by hand, run:\n  {command}"
        ));
    }
    result
}

/// Ends setup when a signal comes while it may be waiting for an answer: the handler only
/// remembers the signal, and a read from the terminal goes on after it.
struct Watch {
    over: Arc<Mutex<bool>>,
    running: Running,
}

impl Watch {
    fn start() -> Self {
        let over = Arc::new(Mutex::new(false));
        let watched = Arc::clone(&over);
        let running = Running::default();
        let reading = running.clone();
        thread::spawn(move || {
            loop {
                {
                    // Held until the exit, so that no change can begin in between.
                    let over = watched.lock().unwrap_or_else(PoisonError::into_inner);
                    if *over {
                        return;
                    }
                    if let Some(code) = apply::interrupted() {
                        // Held until the exit too, so that no other program can start.
                        let _ended = reading.end();
                        // The terminal shows `^C` on the line of the question.
                        let line = if io::stderr().is_terminal() { "\n" } else { "" };
                        print_err(format_args!("{line}aspc: {UNCHANGED}"));
                        std::process::exit(code.code());
                    }
                }
                thread::sleep(Duration::from_millis(50));
            }
        });
        Self { over, running }
    }

    fn end(self) {
        *self.over.lock().unwrap_or_else(PoisonError::into_inner) = true;
    }
}

/// The steps to take now, and what they were made from.
struct Agreed {
    plan: Plan,
    answers: Answers,
    bundle: Option<Bundle>,
    asked: bool,
}

/// What is installed and what there is to install.
struct Look {
    installed: Installed,
    bundle: Option<Bundle>,
    manifest: Option<Manifest>,
}

impl Look {
    fn take(own: &Path, layout: &Layout) -> Result<Self, Failure> {
        let mut installed = checks::installed(layout);
        let (bundle, manifest) = find_bundle(own, layout, &installed)?.unzip();
        if installed == Installed::Nothing {
            installed = checks::unaccounted_unit(layout).unwrap_or(installed);
        }
        Ok(Self {
            installed,
            bundle,
            manifest,
        })
    }

    fn checks(&self, layout: &Layout) -> Vec<Check> {
        let host = Host::probe(layout, render::systemd_state());
        checks::run(&host, &self.installed)
    }

    fn plan(
        &self,
        own: &Path,
        layout: &Layout,
        found: &Found,
        checks: Vec<Check>,
        answers: &Answers,
        agent_steps: &[Step],
    ) -> Result<Plan, Failure> {
        let bundle = self.bundle.as_ref();
        let install_commands = match bundle {
            Some(bundle) => {
                let change = plan::change(&self.installed, Some(bundle));
                install_commands(&bundle.dir, change, answers.start)?
            }
            None => Vec::new(),
        };
        let newest = layout.newest_import().ok().flatten();
        let machine = Machine {
            installed: &self.installed,
            bundle,
            running: found.running,
            imported: newest.is_some_and(|newest| Some(&newest.manifest) == self.manifest.as_ref()),
            linger_on: found.linger_on,
            licenses: bundle
                .filter(|bundle| !licenses_kept(layout, bundle))
                .and_then(|bundle| bundle.licenses.as_deref()),
            lib: &layout.lib,
            bin: &layout.bin,
            unit: &layout.unit,
            own,
            upgrader: &upgrader(layout, &self.installed, bundle)?,
            install_commands,
            agent_steps: agent_steps.to_vec(),
            user: &user_name(),
        };
        Ok(plan::build(&machine, checks, answers))
    }
}

fn all_pass(checks: &[Check]) -> bool {
    checks.iter().all(|check| check.ok || !check.required)
}

/// Checks, asks and shows every step. `None` when none is to be taken. Changes nothing.
fn agree(
    ctx: &Ctx,
    args: &SetupArgs,
    layout: &Layout,
    running: &Running,
) -> Result<Option<Agreed>, Failure> {
    let own = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|error| io_failure(Path::new("/proc/self/exe"), &error))?;
    let look = Look::take(&own, layout)?;
    let checks = look.checks(layout);
    if !ctx.json {
        show_checks(ctx, &checks)?;
    }
    if !all_pass(&checks) {
        if ctx.json {
            ctx.print_json(&Plan {
                from: match look.installed {
                    Installed::Versioned(release) => Some(release),
                    _ => None,
                },
                to: look.bundle.map(|bundle| bundle.release),
                checks,
                steps: Vec::new(),
            })?;
        }
        return Err(Failure::new(REFUSED, UNCHANGED));
    }

    let found = Found::look(ctx)?;
    let bundle = look.bundle.as_ref();
    let older = plan::older(&look.installed, bundle);
    let change = plan::change(&look.installed, bundle);
    let fenced = change == Change::Update
        && !args.no_ci_fence
        && !fence::programs(&layout.fence_dir)?.is_empty();
    let mut terminal = if args.yes || args.dry_run || ctx.json {
        None
    } else {
        ask::tty()
    };
    let mut answers = match &mut terminal {
        Some(terminal) => found.ask(terminal, &look.installed, bundle, fenced, args.no_ci_fence)?,
        None => Answers {
            limit: None,
            start: true,
            linger: true,
            switch: if change == Change::Update {
                plan::assumed(fenced, args.no_ci_fence, older)
            } else {
                Switch::NotNeeded
            },
            agents: agents::Chosen::default(),
        },
    };
    let (agent_steps, notes) =
        offer_agents(layout, running, terminal.as_mut(), args.yes, &mut answers)?;
    let shown = look.plan(&own, layout, &found, checks, &answers, &agent_steps)?;
    if ctx.json {
        ctx.print_json(&shown)?;
    } else {
        show_steps(&shown, &layout.fence_dir)?;
    }
    for note in &notes {
        say_beside_the_plan(ctx, note)?;
    }
    if older && terminal.is_none() && answers.switch == Switch::Declined {
        say_how_to_go_back(ctx, shown.to.as_ref())?;
    }
    let installed = matches!(look.installed, Installed::Versioned(_) | Installed::Plain);
    if installed && found.running && !enabled(layout) {
        let note = format!(
            "airspace does not start when you log in; {}",
            how_to_enable(&layout.unit)
        );
        say_beside_the_plan(ctx, &note)?;
    }

    if args.dry_run || shown.steps.is_empty() {
        return Ok(None);
    }
    let asked = terminal.is_some();
    if let Some(terminal) = &mut terminal {
        if !terminal.confirm("Make these changes?", false)? {
            print_out(UNCHANGED)?;
            return Ok(None);
        }
    } else if !args.yes {
        return Err(Failure::usage(
            "nothing was changed; to make these changes without questions, add --yes",
        ));
    }

    let (plan, bundle) = look_again(ctx, &own, layout, &look, &shown, &answers, &agent_steps)?;
    Ok(Some(Agreed {
        plan,
        answers,
        bundle,
        asked,
    }))
}

/// Plans once more right before the first change, because another install, or another setup, can
/// have run while the person was reading.
fn look_again(
    ctx: &Ctx,
    own: &Path,
    layout: &Layout,
    look: &Look,
    shown: &Plan,
    answers: &Answers,
    agent_steps: &[Step],
) -> Result<(Plan, Option<Bundle>), Failure> {
    let changed = || Failure::new(REFUSED, CHANGED);
    let now = Look::take(own, layout).map_err(|_| changed())?;
    if now.installed != look.installed || now.manifest != look.manifest {
        return Err(changed());
    }
    let checks = now.checks(layout);
    if !all_pass(&checks) {
        if !ctx.json {
            show_checks(ctx, &checks)?;
        }
        return Err(Failure::new(REFUSED, UNCHANGED));
    }
    let found = Found::look(ctx)?;
    if answers.limit.is_some() && found.limit_stated {
        return Err(changed());
    }
    let plan = now.plan(own, layout, &found, checks, answers, agent_steps)?;
    // Only what was shown was agreed to.
    if plan.steps.iter().any(|step| !shown.steps.contains(step)) {
        return Err(changed());
    }
    // An import checks the release before it writes anything. A plan that starts with any other
    // step changes the machine without that check.
    let imports_first = |step: &Step| matches!(step.id, StepId::Import | StepId::Switch);
    if plan.steps.first().is_some_and(|step| !imports_first(step))
        && let Some(bundle) = &now.bundle
        && let Some(manifest) = now.manifest
    {
        let release = Version {
            name: bundle.release.commit.clone(),
            dir: bundle.dir.clone(),
            manifest,
        };
        release.verify().map_err(|failure| {
            Failure::new(failure.code, format!("{}\n{UNCHANGED}", failure.message))
        })?;
    }
    Ok((plan, now.bundle))
}

/// Asks about the agents that are there, and gives the steps and what else to say about them.
/// Without questions and without `--yes` nothing is taken, so no agent is run.
fn offer_agents(
    layout: &Layout,
    running: &Running,
    terminal: Option<&mut impl Ask>,
    yes: bool,
    answers: &mut Answers,
) -> Result<(Vec<Step>, Vec<String>), Failure> {
    if terminal.is_none() && !yes {
        return Ok((Vec::new(), Vec::new()));
    }
    let agents = Agents::find(layout).watched(running);
    let seen = agents.look();
    let chosen = match terminal {
        Some(terminal) => Some(agents::ask(terminal, &seen)?),
        None => None,
    };
    answers.agents = chosen.unwrap_or_default();
    Ok(agents.plan(&seen, chosen))
}

/// Says how a step ended. A lost reader must not end setup half-way.
fn report(ctx: &Ctx, step: StepId, state: State, detail: &str) {
    if ctx.json {
        let line = json!({"type": "step", "step": step, "state": state, "detail": detail});
        print_following(&line.to_string());
        return;
    }
    let role = match state {
        State::Done => Role::Passed,
        State::Failed => Role::Failed,
        State::Skipped => Role::Waiting,
    };
    let name = json!(step);
    let name = name.as_str().unwrap_or_default();
    // The commands to run by hand keep their own lines; a check line would swallow the breaks.
    let (detail, more) = match step {
        StepId::Claude | StepId::Codex | StepId::Cursor => detail
            .split_once('\n')
            .map_or((detail, None), |(first, more)| (first, Some(more))),
        _ => (detail, None),
    };
    print_following(&render::check_line(ctx.out_level, role, name, detail));
    if let Some(more) = more {
        print_following(more);
    }
}

fn finish(ctx: &Ctx, layout: &Layout, plan: &Plan, result: Done) -> Done {
    if ctx.json {
        let (code, message) = match &result {
            Ok(NOT_SWITCHED) => (NOT_SWITCHED, "the switch waits; every other step ended"),
            Ok(code) => (*code, "setup is done"),
            Err(failure) => (failure.code, failure.message.as_str()),
        };
        let line = json!({"type": "result", "exit_code": code.code(), "message": message});
        print_following(&line.to_string());
    } else if result.is_ok() {
        for line in next_commands(layout, plan) {
            print_following(&line);
        }
    }
    result
}

fn next_commands(layout: &Layout, plan: &Plan) -> Vec<String> {
    let off_path = plan
        .checks
        .iter()
        .find(|check| check.name == "path" && !check.ok);
    let aspc = match off_path {
        Some(_) => word(&layout.bin.join("aspc")),
        None => "aspc".to_owned(),
    };
    let mut lines = vec!["What you can do next:".to_owned()];
    for (command, what) in [
        ("status", "see what runs and waits"),
        ("run -- COMMAND", "run a command through airspace"),
        ("top", "watch the machine"),
    ] {
        lines.push(format!("  {aspc} {command}    {what}"));
    }
    let uninstall = layout.lib.join("current/uninstall.sh");
    if uninstall.is_file() {
        let shown = match uninstall.strip_prefix(&layout.home) {
            Ok(rest) if word(rest) == rest.to_string_lossy() => format!("~/{}", rest.display()),
            _ => word(&uninstall),
        };
        lines.push(format!("  bash {shown}    uninstall airspace"));
    }
    if let Some(fix) = off_path.and_then(|check| check.fix.as_ref()) {
        lines.push(format!("To type aspc alone, {fix}"));
    }
    lines
}

fn enabled(layout: &Layout) -> bool {
    layout
        .units
        .join("default.target.wants")
        .join(&layout.unit)
        .symlink_metadata()
        .is_ok()
}

fn how_to_enable(unit: &str) -> String {
    format!("to start it at each login, run: systemctl --user enable {unit}")
}

fn say_how_to_go_back(ctx: &Ctx, to: Option<&Release>) -> Result<(), Failure> {
    let Some(release) = to else {
        return Ok(());
    };
    say_beside_the_plan(
        ctx,
        &format!(
            "the bundle is older than what is installed; to go back, use: \
             aspc upgrade --when-safe --to {}",
            release.commit
        ),
    )
}

/// With `--json`, stdout holds only the lines of the format.
fn say_beside_the_plan(ctx: &Ctx, note: &str) -> Result<(), Failure> {
    if ctx.json {
        print_err(format_args!("aspc: {note}"));
        return Ok(());
    }
    print_out(note)
}

fn install_commands(bundle: &Path, change: Change, start: bool) -> Result<Vec<String>, Failure> {
    let flag = match change {
        Change::None => return Ok(Vec::new()),
        Change::Install if start => Some("--enable"),
        Change::Install => Some("--no-start"),
        Change::Update => None,
    };
    install_dry_run(bundle, flag)
}

fn licenses_folder(layout: &Layout, bundle: &Bundle) -> PathBuf {
    layout.lib.join("licenses").join(&bundle.release.commit)
}

/// Uninstalling removes files only, so an empty folder is what an earlier install left.
fn licenses_kept(layout: &Layout, bundle: &Bundle) -> bool {
    fs::read_dir(licenses_folder(layout, bundle)).is_ok_and(|mut files| files.next().is_some())
}

/// A switch does what the program running it does, so the new version's `aspc` runs it. For an older
/// bundle the installed one does, unless it is too old to know the command.
fn upgrader(
    layout: &Layout,
    installed: &Installed,
    bundle: Option<&Bundle>,
) -> Result<PathBuf, Failure> {
    let Some(bundle) = bundle else {
        return Ok(layout.bin.join("aspc"));
    };
    let too_old = *installed == Installed::Plain
        || layout.current()?.is_none_or(|current| current.is_legacy());
    Ok(if too_old || !plan::older(installed, Some(bundle)) {
        layout.lib.join(&bundle.release.commit).join("bin/aspc")
    } else {
        layout.bin.join("aspc")
    })
}

/// `$USER` can name another account than root after `su`, and `loginctl` also takes a user id.
fn user_name() -> String {
    match airspace_host::user_id() {
        0 => "root".to_owned(),
        uid => env_var("USER")
            .and_then(|user| user.into_string().ok())
            .filter(|user| !user.is_empty())
            .unwrap_or_else(|| uid.to_string()),
    }
}

/// The release the running program belongs to, unless it is the installed one.
fn find_bundle(
    own: &Path,
    layout: &Layout,
    installed: &Installed,
) -> Result<Option<(Bundle, Manifest)>, Failure> {
    let lib = fs::canonicalize(&layout.lib).unwrap_or_else(|_| layout.lib.clone());
    if own.starts_with(&lib) {
        return Ok(None);
    }
    let folder = own
        .parent()
        .filter(|folder| folder.ends_with("bin"))
        .and_then(Path::parent)
        .filter(|folder| folder.join(MANIFEST_FILE).is_file());
    let Some(dir) = folder else {
        if *installed == Installed::Nothing {
            return Err(Failure::new(
                REFUSED,
                "this aspc is not part of a release; in a checkout, run packaging/install.sh",
            ));
        }
        return Ok(None);
    };
    let manifest = read_manifest(dir)?;
    let licenses = dir.with_file_name("licenses");
    let bundle = Bundle {
        dir: dir.to_owned(),
        licenses: licenses
            .symlink_metadata()
            .is_ok_and(|folder| folder.is_dir())
            .then_some(licenses),
        release: Release {
            commit: manifest.commit.clone(),
            version: manifest.version.clone(),
        },
    };
    Ok(Some((bundle, manifest)))
}

/// What the questions and steps need beyond the checks.
struct Found {
    threads: u32,
    desk: f64,
    server: f64,
    limit_stated: bool,
    /// A daemon answers.
    running: bool,
    linger_on: bool,
}

impl Found {
    fn look(ctx: &Ctx) -> Result<Self, Failure> {
        let facts = local::host_facts()?;
        let text = local::read_config_text(&ctx.paths.config)?;
        let config = local::resolve_config(&ctx.paths, &facts, text.as_deref())?;
        let limit_stated = text
            .as_deref()
            .and_then(ProfileSettings::from_toml)
            .is_some_and(|settings| settings.default_or_desk_cpu_stated());
        Ok(Self {
            threads: facts.threads,
            limit_stated,
            desk: config.profiles["desk"].cpu,
            server: config.profiles["server"].cpu,
            running: UnixStream::connect(&ctx.socket).is_ok(),
            linger_on: render::linger_state() == "on",
        })
    }

    fn ask(
        &self,
        terminal: &mut impl Ask,
        installed: &Installed,
        bundle: Option<&Bundle>,
        fenced: bool,
        no_ci_fence: bool,
    ) -> Result<Answers, Failure> {
        let limit = if !self.limit_stated {
            self.ask_limit(terminal)?
        } else {
            None
        };
        let change = plan::change(installed, bundle);
        let startable = change == Change::Install
            || (matches!(installed, Installed::Versioned(_) | Installed::Plain) && !self.running);
        let start = if startable {
            terminal.confirm("Start airspace now, and each time you log in?", true)?
        } else {
            true
        };
        let linger = self.linger_on
            || terminal.confirm(
                "Keep airspace running after you log out? Agents and jobs over SSH need this.",
                true,
            )?;
        let switch = match bundle {
            Some(bundle) if change == Change::Update => {
                ask_switch(terminal, installed, bundle, fenced, no_ci_fence)?
            }
            _ => Switch::NotNeeded,
        };
        Ok(Answers {
            limit,
            start,
            linger,
            switch,
            agents: agents::Chosen::default(),
        })
    }

    fn ask_limit(&self, terminal: &mut impl Ask) -> Result<Option<Limit>, Failure> {
        let desk = format!("desk ({} CPUs, recommended)", self.desk);
        let half = airspace_model::cpu_share(self.threads, 0.5);
        let fifty = format!("50% ({half} CPUs)");
        let server = format!("server ({} CPUs)", self.server);
        match terminal.choose(
            "How much of this machine may airspace use?",
            &[&desk, &fifty, "A percentage or number of CPUs", &server],
            0,
        )? {
            0 => Ok(None),
            1 => Ok(Limit::desk_cpu("50%", self.threads)),
            2 => terminal
                .amount("CPU limit (for example 25% or 4)?", |text| {
                    Limit::desk_cpu(text, self.threads)
                })
                .map(Some),
            _ => Ok(Some(Limit::Server(self.server))),
        }
    }
}

fn ask_switch(
    terminal: &mut impl Ask,
    installed: &Installed,
    bundle: &Bundle,
    fenced: bool,
    no_ci_fence: bool,
) -> Result<Switch, Failure> {
    let to = &bundle.release;
    let (from, to) = match installed {
        Installed::Versioned(from) if from.version != to.version => {
            (from.version.clone(), to.version.clone())
        }
        Installed::Versioned(from) => (short(from), short(to)),
        _ => ("the older install".to_owned(), to.version.clone()),
    };
    let older = plan::older(installed, Some(bundle));
    if older {
        print_out(&format!(
            "The bundle ({to}) is older than what is installed ({from})."
        ))?;
    }
    let question = format!(
        "Switch from {from} to {to} now? Running jobs are not lost. It can wait up to 15 minutes."
    );
    if !terminal.confirm(&question, !older)? {
        return Ok(Switch::Declined);
    }
    if let Some(switch) = plan::consented(fenced, no_ci_fence) {
        return Ok(switch);
    }
    let runners = terminal.choose(
        "Do CI runners on this machine start jobs through airspace?",
        &["No", "Yes", "I am not sure"],
        2,
    )?;
    Ok(if runners == 0 {
        Switch::Unfenced
    } else {
        Switch::NoFence
    })
}

fn short(release: &Release) -> String {
    release.commit.chars().take(12).collect()
}

/// The commands `install.sh --dry-run` says it would run; its other lines are advice for someone
/// who runs it by hand.
fn install_dry_run(bundle: &Path, flag: Option<&str>) -> Result<Vec<String>, Failure> {
    let script = bundle.join("install.sh");
    let output = Command::new("bash")
        .arg(&script)
        .arg("--dry-run")
        .args(flag)
        .arg("--bundle")
        .arg(bundle)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| io_failure(&script, &error))?;
    if !output.status.success() {
        return Err(Failure::new(
            REFUSED,
            format!(
                "{} --dry-run failed: {}",
                script.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix("+ "))
        .map(str::to_owned)
        .collect())
}

fn show_checks(ctx: &Ctx, checks: &[Check]) -> Result<(), Failure> {
    for check in checks {
        let role = match (check.ok, check.required) {
            (true, _) => Role::Passed,
            (false, true) => Role::Failed,
            (false, false) => Role::Waiting,
        };
        print_out(&render::check_line(
            ctx.out_level,
            role,
            check.name,
            &check.detail,
        ))?;
        if let Some(fix) = &check.fix {
            print_out(&format!("    fix: {fix}"))?;
        }
    }
    Ok(())
}

fn show_steps(plan: &Plan, fence_dir: &Path) -> Result<(), Failure> {
    if plan.steps.is_empty() {
        return print_out("There is nothing to do.");
    }
    print_out("This is what setup will do:")?;
    for (number, step) in (1..).zip(&plan.steps) {
        print_out(&format!("{number}. {}", step.title))?;
        for command in &step.commands {
            print_out(&format!("     {command}"))?;
        }
        if let Some(missing) = &step.waits_for {
            print_out(&format!("   waits for {missing}"))?;
            if step.id == StepId::Switch {
                print_out(&format!(
                    "   put it in {}; docs/contract.md, \"Install layout and upgrade\", says what \
                     it must do; then run the command above",
                    fence_dir.display()
                ))?;
            }
        }
    }
    Ok(())
}
