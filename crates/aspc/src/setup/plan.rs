//! The steps setup would take, decided from what was found and what was answered. No I/O.

use std::path::{Path, PathBuf};

use airspace_decl::shell_quote;
use serde::Serialize;

use super::agents::Chosen;
use super::checks::{Check, Installed};

pub const FIRST_JOB_LABEL: &str = "first job";
pub const FIRST_JOB: [&str; 2] = ["/bin/echo", "airspace ran this job"];

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Release {
    pub commit: String,
    pub version: String,
}

#[derive(Clone, Debug)]
pub struct Bundle {
    pub dir: PathBuf,
    pub licenses: Option<PathBuf>,
    pub release: Release,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum StepId {
    Limit,
    Install,
    Import,
    Switch,
    Start,
    Licenses,
    Linger,
    Claude,
    Codex,
    Cursor,
    Doctor,
    FirstJob,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Step {
    pub id: StepId,
    pub title: String,
    pub commands: Vec<String>,
    pub waits_for: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename = "setup_plan")]
pub struct Plan {
    pub from: Option<Release>,
    pub to: Option<Release>,
    pub checks: Vec<Check>,
    pub steps: Vec<Step>,
}

#[derive(Clone, Debug)]
pub struct Answers {
    pub limit: Option<Limit>,
    pub start: bool,
    pub linger: bool,
    pub switch: Switch,
    pub agents: Chosen,
}

#[derive(Clone, Debug)]
pub enum Limit {
    Server(f64),
    DeskCpu { value: String, cpus: f64 },
}

impl Limit {
    pub fn desk_cpu(text: &str, threads: u32) -> Option<Self> {
        let (value, cpus) = if text.ends_with('%') {
            let share = airspace_model::parse_percent(text)
                .ok()
                .filter(|share| *share > 0.0)?;
            (text.to_owned(), airspace_model::cpu_share(threads, share))
        } else {
            let cpu = crate::cli::positive_cpu(text)
                .ok()
                .filter(|cpu| *cpu <= f64::from(threads))?;
            (cpu.to_string(), cpu)
        };
        Some(Self::DeskCpu { value, cpus })
    }

    pub fn setting(&self) -> (&str, &str) {
        match self {
            Self::Server(_) => ("profile.default", "server"),
            Self::DeskCpu { value, .. } => ("profiles.desk.cpu", value),
        }
    }

    pub fn description(&self) -> String {
        match self {
            Self::Server(cpus) => format!("Use the server profile ({cpus} CPUs)"),
            Self::DeskCpu { value, cpus } if value.ends_with('%') => {
                format!("Limit airspace to {value} ({cpus} CPUs)")
            }
            Self::DeskCpu { cpus, .. } => format!("Limit airspace to {cpus} CPUs"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Switch {
    NotNeeded,
    Declined,
    /// Wanted, but CI jobs may use airspace and nothing can pause them.
    NoFence,
    Fenced,
    Unfenced,
}

/// What the bundle does to the install.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Change {
    None,
    Install,
    Update,
}

pub fn change(installed: &Installed, bundle: Option<&Bundle>) -> Change {
    let Some(bundle) = bundle else {
        return Change::None;
    };
    match installed {
        Installed::Nothing => Change::Install,
        Installed::Versioned(release) if release.commit == bundle.release.commit => Change::None,
        _ => Change::Update,
    }
}

pub fn older(installed: &Installed, bundle: Option<&Bundle>) -> bool {
    match (installed, bundle) {
        (Installed::Versioned(release), Some(bundle)) => {
            precedence(&bundle.release.version) < precedence(&release.version)
        }
        _ => false,
    }
}

/// Declared in this order so that a numeric identifier sorts before a textual one.
#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum Identifier<'a> {
    Number(u64),
    Text(&'a str),
}

/// Semantic version order: `1.0.0-rc.1` comes before `1.0.0-rc.2`, which comes before `1.0.0`.
fn precedence(version: &str) -> (Vec<u64>, bool, Vec<Identifier<'_>>) {
    let version = version
        .split_once('+')
        .map_or(version, |(version, _)| version);
    let (numbers, pre) = version
        .split_once('-')
        .map_or((version, None), |(numbers, pre)| (numbers, Some(pre)));
    let numbers = numbers
        .split('.')
        .map(|part| part.parse().unwrap_or(0))
        .collect();
    let identifiers = pre
        .into_iter()
        .flat_map(|pre| pre.split('.'))
        .map(|part| {
            part.parse()
                .map_or(Identifier::Text(part), Identifier::Number)
        })
        .collect();
    (numbers, pre.is_none(), identifiers)
}

/// What a yes to switching means, or `None` when only the person can say whether CI jobs use
/// airspace.
pub fn consented(fence: bool, no_ci_fence: bool) -> Option<Switch> {
    if no_ci_fence {
        Some(Switch::Unfenced)
    } else if fence {
        Some(Switch::Fenced)
    } else {
        None
    }
}

/// The switch answer of `--yes`, which every plan made without questions shows.
pub fn assumed(fence: bool, no_ci_fence: bool, older: bool) -> Switch {
    if older {
        Switch::Declined
    } else {
        consented(fence, no_ci_fence).unwrap_or(Switch::NoFence)
    }
}

/// What was found, as far as the steps depend on it.
pub struct Machine<'a> {
    pub installed: &'a Installed,
    pub bundle: Option<&'a Bundle>,
    /// The daemon answers.
    pub running: bool,
    /// The bundle is the version that was imported last.
    pub imported: bool,
    pub linger_on: bool,
    /// The release's license files, unless they are kept already.
    pub licenses: Option<&'a Path>,
    pub lib: &'a Path,
    pub bin: &'a Path,
    pub unit: &'a str,
    /// The running program.
    pub own: &'a Path,
    /// The program that can run `upgrade` after an import.
    pub upgrader: &'a Path,
    /// What `install.sh --dry-run` says it would run.
    pub install_commands: Vec<String>,
    /// The agents to connect.
    pub agent_steps: Vec<Step>,
    /// Who the lingering setting belongs to, as `loginctl` takes it.
    pub user: &'a str,
}

pub fn word(path: &Path) -> String {
    let text = path.to_string_lossy();
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+@%=:,".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        text.into_owned()
    } else {
        shell_quote(&text)
    }
}

fn step(id: StepId, title: impl Into<String>, commands: Vec<String>) -> Step {
    Step {
        id,
        title: title.into(),
        commands,
        waits_for: None,
    }
}

/// The install, or the import and the switch.
fn bundle_steps(
    machine: &Machine<'_>,
    change: Change,
    version: &str,
    answers: &Answers,
) -> Vec<Step> {
    let commands = machine.install_commands.clone();
    match change {
        Change::None => Vec::new(),
        Change::Install => {
            let how = if answers.start {
                "and start it"
            } else {
                "without starting it"
            };
            let title = format!("Install airspace {version} {how}");
            vec![step(StepId::Install, title, commands)]
        }
        Change::Update => {
            let mut steps = Vec::new();
            if !machine.imported {
                let title = format!("Add airspace {version} beside the installed version");
                steps.push(step(StepId::Import, title, commands));
            }
            let flag = match answers.switch {
                Switch::Fenced | Switch::NoFence => "",
                Switch::Unfenced => " --no-ci-fence",
                Switch::NotNeeded | Switch::Declined => return steps,
            };
            let command = format!("{} upgrade --when-safe{flag}", word(machine.upgrader));
            let starts = if answers.start {
                ""
            } else {
                ", which also starts airspace"
            };
            let title = format!("Switch to airspace {version}{starts}");
            steps.push(Step {
                waits_for: (answers.switch == Switch::NoFence)
                    .then(|| "a program that pauses CI jobs".to_owned()),
                ..step(StepId::Switch, title, vec![command])
            });
            steps
        }
    }
}

pub fn build(machine: &Machine<'_>, checks: Vec<Check>, answers: &Answers) -> Plan {
    let change = change(machine.installed, machine.bundle);
    let to = machine.bundle.map(|bundle| bundle.release.clone());
    let version = to.as_ref().map_or("", |release| release.version.as_str());
    let mut steps = Vec::new();

    if let Some(limit) = &answers.limit {
        let (key, value) = limit.setting();
        steps.push(step(
            StepId::Limit,
            limit.description(),
            vec![format!(
                "{} config set {key} {}",
                word(machine.own),
                word(Path::new(value))
            )],
        ));
    }
    steps.extend(bundle_steps(machine, change, version, answers));
    let installed = matches!(
        machine.installed,
        Installed::Versioned(_) | Installed::Plain
    );
    let start = installed && answers.start && !machine.running;
    if start {
        steps.push(step(
            StepId::Start,
            "Start airspace now, and each time you log in",
            vec![
                "systemctl --user daemon-reload".to_owned(),
                format!("systemctl --user enable --now {}", machine.unit),
            ],
        ));
    }
    if let Some(bundle) = machine.bundle
        && let Some(licenses) = machine.licenses
    {
        let kept = machine.lib.join("licenses").join(&bundle.release.commit);
        steps.push(step(
            StepId::Licenses,
            "Keep the license files",
            vec![
                format!("mkdir -p {}", word(&kept)),
                format!("cp -R {} {}", word(&licenses.join(".")), word(&kept)),
            ],
        ));
    }
    if answers.linger && !machine.linger_on {
        let title = format!(
            "Turn lingering on, so airspace keeps running after you log out (to undo: \
             loginctl disable-linger {})",
            word(Path::new(machine.user))
        );
        steps.push(step(
            StepId::Linger,
            title,
            vec!["loginctl enable-linger".to_owned()],
        ));
    }
    steps.extend(machine.agent_steps.iter().cloned());
    let switches =
        change == Change::Update && matches!(answers.switch, Switch::Fenced | Switch::Unfenced);
    let runs = machine.running || start || switches || (change == Change::Install && answers.start);
    if runs && steps.iter().any(|step| step.waits_for.is_none()) {
        let aspc = word(&machine.bin.join("aspc"));
        steps.push(step(
            StepId::Doctor,
            "Check the install",
            vec![format!("{aspc} doctor")],
        ));
        steps.push(step(
            StepId::FirstJob,
            "Run a first job",
            vec![format!(
                "{aspc} run --label \"{FIRST_JOB_LABEL}\" -- {} \"{}\"",
                FIRST_JOB[0], FIRST_JOB[1]
            )],
        ));
    }

    let from = match machine.installed {
        Installed::Versioned(release) => Some(release.clone()),
        _ => None,
    };
    Plan {
        from,
        to,
        checks,
        steps,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(commit: &str, version: &str) -> Release {
        Release {
            commit: commit.into(),
            version: version.into(),
        }
    }

    /// The plan of an update from 0.1.0 to 0.2.0 where lingering is on.
    fn update(running: bool, imported: bool, start: bool, switch: Switch) -> Vec<Step> {
        let installed = Installed::Versioned(release("old", "0.1.0"));
        let bundle = Bundle {
            dir: "/b".into(),
            licenses: None,
            release: release("new", "0.2.0"),
        };
        let machine = Machine {
            installed: &installed,
            bundle: Some(&bundle),
            running,
            imported,
            linger_on: true,
            licenses: None,
            lib: Path::new("/lib"),
            bin: Path::new("/bin"),
            unit: "airspace.service",
            own: Path::new("/b/bin/aspc"),
            upgrader: Path::new("/bin/aspc"),
            install_commands: Vec::new(),
            agent_steps: Vec::new(),
            user: "alice",
        };
        let answers = Answers {
            limit: None,
            start,
            linger: true,
            switch,
            agents: [None; 3],
        };
        build(&machine, Vec::new(), &answers).steps
    }

    #[test]
    fn a_quarter_of_32_threads_is_shown_as_eight_cpus() {
        let limit = Limit::desk_cpu("25%", 32).unwrap();
        assert_eq!(limit.setting(), ("profiles.desk.cpu", "25%"));
        assert_eq!(limit.description(), "Limit airspace to 25% (8 CPUs)");
    }

    fn switch_commands(switch: Switch) -> Vec<(Vec<String>, Option<String>)> {
        update(true, false, true, switch)
            .into_iter()
            .filter(|step| step.id == StepId::Switch)
            .map(|step| (step.commands, step.waits_for))
            .collect()
    }

    #[test]
    fn fence_yes_and_no_ci_fence_decide_the_switch() {
        // (fence programs, --no-ci-fence, older bundle) -> answer of --yes, answer after a yes
        for (fence, flag, older, unasked, asked) in [
            (false, false, false, Switch::NoFence, None),
            (false, true, false, Switch::Unfenced, Some(Switch::Unfenced)),
            (true, false, false, Switch::Fenced, Some(Switch::Fenced)),
            (true, true, false, Switch::Unfenced, Some(Switch::Unfenced)),
            (false, false, true, Switch::Declined, None),
            (false, true, true, Switch::Declined, Some(Switch::Unfenced)),
            (true, false, true, Switch::Declined, Some(Switch::Fenced)),
            (true, true, true, Switch::Declined, Some(Switch::Unfenced)),
        ] {
            let row = (fence, flag, older);
            assert_eq!(assumed(fence, flag, older), unasked, "{row:?}");
            assert_eq!(consented(fence, flag), asked, "{row:?}");
        }
    }

    #[test]
    fn each_switch_answer_plans_its_own_step() {
        let plain = "/bin/aspc upgrade --when-safe".to_owned();
        let waits = "a program that pauses CI jobs".to_owned();
        for (switch, expected) in [
            (Switch::NotNeeded, vec![]),
            (Switch::Declined, vec![]),
            (Switch::NoFence, vec![(vec![plain.clone()], Some(waits))]),
            (Switch::Fenced, vec![(vec![plain.clone()], None)]),
            (
                Switch::Unfenced,
                vec![(vec![format!("{plain} --no-ci-fence")], None)],
            ),
        ] {
            assert_eq!(switch_commands(switch), expected, "{switch:?}");
        }
    }

    #[test]
    fn the_checks_are_planned_only_when_something_changes_and_airspace_will_run() {
        use StepId::{Doctor, FirstJob, Import, Start, Switch as Move};
        // (running, imported, start, switch)
        for (row, expected) in [
            // Starting was declined, and the switch starts it all the same.
            (
                (false, false, false, Switch::Unfenced),
                &[Import, Move, Doctor, FirstJob][..],
            ),
            (
                (false, false, false, Switch::Fenced),
                &[Import, Move, Doctor, FirstJob],
            ),
            ((false, false, false, Switch::NoFence), &[Import, Move]),
            ((false, false, false, Switch::Declined), &[Import]),
            (
                (false, false, true, Switch::Declined),
                &[Import, Start, Doctor, FirstJob],
            ),
            (
                (true, false, true, Switch::NoFence),
                &[Import, Move, Doctor, FirstJob],
            ),
            // A second run has nothing left to change.
            ((true, true, true, Switch::NoFence), &[Move]),
            ((true, true, true, Switch::Declined), &[]),
            (
                (true, true, true, Switch::Fenced),
                &[Move, Doctor, FirstJob],
            ),
        ] {
            let (running, imported, start, switch) = row;
            let steps = update(running, imported, start, switch);
            let ids: Vec<_> = steps.iter().map(|step| step.id).collect();
            assert_eq!(ids, expected, "{row:?}");
        }
    }

    #[test]
    fn a_bundle_is_older_only_by_its_version() {
        for (installed, bundled, expected) in [
            ("0.2.0", "0.1.9", true),
            ("0.10.0", "0.9.0", true),
            ("1.0.0", "1.0.0-rc1", true),
            ("1.0.0-rc1", "1.0.0", false),
            ("0.1.0", "0.1.0", false),
            ("0.1.0", "0.2.0", false),
        ] {
            let bundle = Bundle {
                dir: "/b".into(),
                licenses: None,
                release: release("new", bundled),
            };
            let installed_release = Installed::Versioned(release("old", installed));
            assert_eq!(
                older(&installed_release, Some(&bundle)),
                expected,
                "{installed} -> {bundled}"
            );
        }
    }
}
