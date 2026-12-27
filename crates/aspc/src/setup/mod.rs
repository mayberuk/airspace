//! `aspc setup`: checks the machine, asks what to do and shows every step.

mod ask;
mod checks;
mod plan;

use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use airspace_model::{HostFacts, MachineConfig};
use airspace_proto::ExitCode;
use airspace_term::Role;

use self::ask::Ask;
use self::checks::{Check, Host, Installed};
use self::plan::{Answers, Bundle, Change, Machine, Plan, Release, StepId, Switch};
use crate::cli::SetupArgs;
use crate::layout::{Layout, MANIFEST_FILE, io_failure, read_manifest};
use crate::output::{print_err, print_out};
use crate::upgrade::fence;
use crate::{Ctx, Done, Failure, env_var, local, render};

/// A host check failed, or there is nothing setup can work from.
const REFUSED: ExitCode = ExitCode::Command(1);

pub fn setup(ctx: &Ctx, args: &SetupArgs) -> Done {
    if env_var("AIRSPACE_JOB_ID").is_some_and(|id| !id.is_empty()) {
        return Err(Failure::usage(
            "aspc setup cannot run inside an airspace job; run it from your own shell",
        ));
    }
    let layout = Layout::from_env(env_var);
    let installed = checks::installed(&layout);
    let own = std::env::current_exe()
        .and_then(fs::canonicalize)
        .map_err(|error| io_failure(Path::new("/proc/self/exe"), &error))?;
    let bundle = find_bundle(&own, &layout, &installed)?;
    let host = Host::probe(&layout, render::systemd_state());
    let checks = checks::run(&host, &installed);
    if !ctx.json {
        show_checks(ctx, &checks)?;
    }
    if checks.iter().any(|check| check.required && !check.ok) {
        if ctx.json {
            ctx.print_json(&Plan {
                from: match installed {
                    Installed::Versioned(release) => Some(release),
                    _ => None,
                },
                to: bundle.map(|bundle| bundle.release),
                checks,
                steps: Vec::new(),
            })?;
        }
        return Err(Failure::new(REFUSED, "nothing was changed"));
    }

    let found = Found::look(ctx, &layout)?;
    let older = plan::older(&installed, bundle.as_ref());
    let fenced = plan::change(&installed, bundle.as_ref()) == Change::Update
        && !args.no_ci_fence
        && !fence::programs(&layout.fence_dir)?.is_empty();
    let terminal = if args.yes || args.dry_run || ctx.json {
        None
    } else {
        ask::tty()
    };
    let asked = terminal.is_some();
    let change = plan::change(&installed, bundle.as_ref());
    let answers = match terminal {
        Some(mut terminal) => found.ask(
            &mut terminal,
            &installed,
            bundle.as_ref(),
            fenced,
            args.no_ci_fence,
        )?,
        None => Answers {
            max_threads: None,
            start: true,
            linger: true,
            switch: if change == Change::Update {
                plan::assumed(fenced, args.no_ci_fence, older)
            } else {
                Switch::NotNeeded
            },
        },
    };
    let install_commands = match &bundle {
        Some(bundle) => install_commands(&bundle.dir, change, answers.start)?,
        None => Vec::new(),
    };
    let upgrader = upgrader(&layout, &installed, bundle.as_ref())?;
    let user = user_name();
    let machine = Machine {
        installed: &installed,
        bundle: bundle.as_ref(),
        started: found.started,
        linger_on: found.linger_on,
        licenses_kept: bundle
            .as_ref()
            .is_some_and(|bundle| licenses_folder(&layout, bundle).is_dir()),
        lib: &layout.lib,
        bin: &layout.bin,
        unit: &layout.unit,
        own: &own,
        upgrader: &upgrader,
        install_commands,
        user: &user,
    };
    let plan = plan::build(&machine, checks, &answers);

    if ctx.json {
        ctx.print_json(&plan)?;
    } else {
        show_steps(&plan, &layout.fence_dir)?;
    }
    if older && !asked && answers.switch == Switch::Declined {
        say_how_to_go_back(ctx, plan.to.as_ref())?;
    }
    if args.dry_run {
        Ok(ExitCode::Success)
    } else {
        Err(Failure::usage(
            "aspc setup can only show its plan in this build; run it with --dry-run",
        ))
    }
}

fn say_how_to_go_back(ctx: &Ctx, to: Option<&Release>) -> Result<(), Failure> {
    let Some(release) = to else {
        return Ok(());
    };
    let note = format!(
        "the bundle is older than what is installed; to go back, use: \
         aspc upgrade --when-safe --to {}",
        release.commit
    );
    if ctx.json {
        print_err(format_args!("aspc: {note}"));
        return Ok(());
    }
    print_out(&note)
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

/// The `aspc` of a plain install, or of the version captured from one, may not know the upgrade
/// command.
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
    Ok(if too_old {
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
) -> Result<Option<Bundle>, Failure> {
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
    Ok(Some(Bundle {
        dir: dir.to_owned(),
        licenses: fs::canonicalize(dir.join("../licenses"))
            .ok()
            .filter(|folder| folder.is_dir()),
        release: Release {
            commit: manifest.commit,
            version: manifest.version,
        },
    }))
}

/// What the questions and steps need beyond the checks.
struct Found {
    threads: u32,
    /// The present thread limit, and whether machine.toml states it.
    limit: u32,
    limit_stated: bool,
    started: bool,
    linger_on: bool,
}

impl Found {
    fn look(ctx: &Ctx, layout: &Layout) -> Result<Self, Failure> {
        let facts = local::host_facts()?;
        let limit = desk_limit(&local::load_config(&ctx.paths, &facts)?);
        // Only an explicit number stays the same on a host with more threads.
        let larger = HostFacts {
            threads: facts.threads.saturating_add(1024),
            ..facts.clone()
        };
        let limit_stated = desk_limit(&local::load_config(&ctx.paths, &larger)?) == limit;
        let enabled = layout
            .units
            .join("default.target.wants")
            .join(&layout.unit)
            .symlink_metadata()
            .is_ok();
        Ok(Self {
            threads: facts.threads,
            limit_stated,
            limit,
            started: enabled && UnixStream::connect(&ctx.socket).is_ok(),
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
        let max_threads = if bundle.is_some() || !self.limit_stated {
            self.ask_limit(terminal)?
        } else {
            None
        };
        let change = plan::change(installed, bundle);
        let startable = change == Change::Install
            || matches!(installed, Installed::Versioned(_) | Installed::Plain);
        let start = if startable && !self.started {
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
            max_threads,
            start,
            linger,
            switch,
        })
    }

    fn ask_limit(&self, terminal: &mut impl Ask) -> Result<Option<u32>, Failure> {
        let limit = self.limit;
        let half = (self.threads / 2).max(1);
        let keep = if self.limit_stated {
            format!("Keep the present limit: {limit} threads (recommended)")
        } else {
            let left = self.threads.saturating_sub(limit);
            format!("Most of it: {limit} threads, with {left} left for you (recommended)")
        };
        let halved = format!("Half of it: {half} threads");
        let chosen = match terminal.choose(
            "How much of this machine may airspace use?",
            &[&keep, &halved, "Another number of threads"],
            0,
        )? {
            0 => limit,
            1 => half,
            _ => terminal.number(&format!("How many threads (1 to {limit})?"), 1..=limit)?,
        };
        Ok((chosen != limit).then_some(chosen))
    }
}

fn desk_limit(config: &MachineConfig) -> u32 {
    config
        .profiles
        .get("desk")
        .map_or(0, |desk| desk.max_threads)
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
