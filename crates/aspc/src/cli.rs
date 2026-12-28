use std::path::PathBuf;
use std::time::Duration;

use airspace_model::parse_duration;
use clap::{Args, Parser, Subcommand, ValueEnum};

const REASON_HELP: &str = "Why, shown to whoever finds the change (1 to 200 characters)";

#[derive(Debug, Parser)]
#[command(
    name = "aspc",
    version,
    about = "Submit work to airspace, steer it and display its state"
)]
pub struct Cli {
    /// Print machine-readable JSON instead of human text.
    #[arg(long, global = true)]
    pub json: bool,
    /// Require a daemon and exit 69 without local fallback if it is unreachable.
    #[arg(long, global = true)]
    pub no_local: bool,
    /// Daemon socket path (default: `$AIRSPACE_SOCKET` or the runtime directory).
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Queue CMD as one job and run it with this shell's cwd, environment and stdio.
    Run(RunArgs),
    /// Run a gate of the repository's airspace.toml.
    Gate(GateArgs),
    /// Re-attach to a queued, running or finished request.
    Attach(AttachArgs),
    /// Cancel a request; running jobs are stopped.
    Cancel {
        /// The id of the request to cancel
        id: String,
        #[arg(long, value_name = "TEXT", help = REASON_HELP)]
        reason: Option<String>,
    },
    /// Host use, active profile, holds, running jobs and the queue.
    Status {
        /// Print the one-line status segment.
        #[arg(long)]
        line: bool,
        /// With --json, print every row and every argument rather than the short form.
        #[arg(long, conflicts_with_all = ["line", "section"])]
        full: bool,
        /// Print every row of one list as one JSON document.
        #[arg(long, value_name = "NAME", conflicts_with = "line")]
        section: Option<Section>,
    },
    /// The ordered queue.
    Queue,
    /// Serve Model Context Protocol tools over standard input and output.
    Mcp(McpArgs),
    /// Every wait record of a request.
    Why {
        /// The id of the request
        id: String,
    },
    /// Validate airspace.toml and airspace.serial.toml and print the resolved plan.
    Check(RepoArg),
    /// Flag unsafe test patterns.
    Lint(LintArgs),
    /// Read or edit the serial lane.
    #[command(subcommand)]
    Serial(SerialCommand),
    /// List, show or switch profiles.
    Profile(ProfileArgs),
    /// Hold new starts or reserve threads for another purpose.
    #[command(subcommand)]
    Hold(HoldCommand),
    /// End a hold early.
    #[command(subcommand)]
    Release(ReleaseCommand),
    /// Update the thread limit for a gate.
    Limit {
        /// The id of the gate
        id: String,
        /// The most threads the gate may use, or none to lift the limit
        #[arg(long, value_name = "N|none")]
        threads: String,
        #[arg(long, value_name = "TEXT", help = REASON_HELP)]
        reason: Option<String>,
    },
    /// Edit machine configuration.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Manage the dashboard write token.
    #[command(subcommand)]
    Dashboard(DashboardCommand),
    /// Manage state files.
    #[command(subcommand)]
    State(StateCommand),
    /// Show a live board of host use and work.
    Top {
        /// How often to redraw
        #[arg(long, value_name = "DUR", default_value = "1s")]
        interval: String,
        /// Print one frame and exit
        #[arg(long)]
        once: bool,
    },
    /// Summarise recent scheduler history.
    Report {
        /// How many days of history to summarise
        #[arg(long, default_value_t = 7)]
        days: u32,
    },
    /// Re-run one shard of a gate alone.
    Repro(ReproArgs),
    /// Check the host, the daemon and the configuration.
    Doctor,
    /// Check this machine, ask how airspace should be set up and show every step.
    Setup(SetupArgs),
    /// Verify a bundle and copy it into the versioned install; nothing active changes.
    Import {
        /// A folder made by packaging/bundle.sh.
        dir: PathBuf,
    },
    /// Switch to an imported version, and back if it is not healthy.
    Upgrade {
        /// Wait up to 15 minutes until no work can be lost; exit 75 if that never happens.
        #[arg(long, required = true)]
        when_safe: bool,
        /// The version to switch to (default: the newest import).
        #[arg(long, value_name = "COMMIT")]
        to: Option<String>,
        /// Skip the CI fence programs in the airspace/upgrade.d config folder.
        #[arg(long)]
        no_ci_fence: bool,
    },
    /// Claude Code hook bodies.
    #[command(subcommand)]
    Hook(HookCommand),
    /// Client, protocol and daemon versions.
    Version,
}

#[derive(Debug, Subcommand)]
pub enum StateCommand {
    #[command(
        about = "Delete quarantined legacy hook logs and clear stored environment values",
        long_about = "Delete quarantined legacy hook logs and clear the environment values that \
            older versions stored in the ledger. The daemon must be stopped. On a terminal it asks \
            before it changes anything."
    )]
    PurgeLegacy {
        #[arg(long, help = "Delete and clear without asking; this cannot be undone")]
        yes: bool,
    },
}

#[derive(Debug, Args)]
pub struct SetupArgs {
    /// Take the default answers and ask nothing.
    #[arg(long)]
    pub yes: bool,
    /// Show the checks and steps, and change nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Switch an existing install although no program pauses CI jobs.
    #[arg(long)]
    pub no_ci_fence: bool,
}

#[derive(Debug, Args)]
pub struct McpArgs {
    /// Also offer the tools that submit and cancel jobs, which run as you.
    #[arg(long)]
    pub allow_submit: bool,
    /// The folder those jobs may run in (default: the working directory)
    #[arg(long, value_name = "DIR")]
    pub root: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct RejoinArgs {
    /// How long to look for a daemon that went away, from 1s to 30m
    #[arg(long, value_name = "DURATION", value_parser = rejoin_duration)]
    pub rejoin_for: Option<Duration>,
}

fn rejoin_duration(text: &str) -> Result<Duration, String> {
    let duration = parse_duration(text).map_err(|error| error.to_string())?;
    let allowed = Duration::from_secs(1)..=Duration::from_secs(30 * 60);
    if !allowed.contains(&duration) {
        return Err("the rejoin time is from 1s to 30m".into());
    }
    Ok(duration)
}

#[derive(Debug, Args)]
pub struct SubmissionArgs {
    #[arg(
        long = "submission-token",
        value_name = "TOKEN",
        help = "Reuse a unique submission token across retries (requires a daemon)"
    )]
    pub token: Option<String>,
}

#[derive(Debug, Args)]
pub struct LimitArgs {
    /// Limit the request to N CPUs (a decimal above 0)
    #[arg(long, value_name = "N", value_parser = positive_cpu, allow_hyphen_values = true)]
    pub cpus: Option<f64>,
    /// Limit the request's memory to SIZE (for example 2GiB)
    #[arg(long, value_name = "SIZE")]
    pub memory: Option<String>,
}

pub fn positive_cpu(text: &str) -> Result<f64, &'static str> {
    const FORM: &str = "expected a decimal above 0, such as 4 or 2.5";
    if !text
        .bytes()
        .all(|byte| byte.is_ascii_digit() || byte == b'.')
    {
        return Err(FORM);
    }
    text.parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value > 0.0)
        .ok_or(FORM)
}

#[derive(Debug, Args)]
pub struct RunArgs {
    #[command(flatten)]
    pub rejoin: RejoinArgs,
    #[command(flatten)]
    pub submission: SubmissionArgs,
    /// Threads as N or A..B.
    #[arg(long, value_name = "N|A..B")]
    pub threads: Option<String>,
    #[command(flatten)]
    pub limits: LimitArgs,
    /// Another name for --memory
    #[arg(long, value_name = "SIZE", conflicts_with = "memory")]
    pub mem: Option<String>,
    /// Name the job in status and history
    #[arg(long, value_name = "TEXT")]
    pub label: Option<String>,
    /// Exit 75 with the id on stdout when the job cannot start at once.
    #[arg(long)]
    pub fail_fast: bool,
    /// Use this id for the request instead of a generated one
    #[arg(long, value_name = "ID")]
    pub id: Option<String>,
    /// Exclude CMD when airspace picks a job to stop for memory pressure in enforce mode
    #[arg(long)]
    pub no_preempt: bool,
    /// Exit 69 instead of running CMD directly when no daemon answers.
    #[arg(long)]
    pub no_fallback: bool,
    /// Write the result as JSON to FILE when the run ends
    #[arg(long, value_name = "FILE")]
    pub report: Option<PathBuf>,
    /// The command to run and its arguments
    #[arg(last = true, required = true, value_name = "CMD")]
    pub command: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum GuardArg {
    Write,
    Report,
    Off,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum PrintLogs {
    #[default]
    Failed,
    All,
    None,
}

#[derive(Debug, Args)]
pub struct GateArgs {
    #[command(flatten)]
    pub rejoin: RejoinArgs,
    #[command(flatten)]
    pub submission: SubmissionArgs,
    #[command(flatten)]
    pub limits: LimitArgs,
    /// The gate to run, as airspace.toml declares it
    pub name: Option<String>,
    /// The repository to run in (default: the one holding the working directory)
    #[arg(long, value_name = "DIR")]
    pub repo: Option<PathBuf>,
    /// Run only this step and what it needs; repeatable
    #[arg(long = "step", value_name = "ID")]
    pub steps: Vec<String>,
    /// Also check the test files changed since REV
    #[arg(long, value_name = "REV")]
    pub base: Option<String>,
    /// Set a variable for the steps; repeatable
    #[arg(long = "env", value_name = "K=V")]
    pub env: Vec<String>,
    /// Read variables for the steps from FILE
    #[arg(long, value_name = "FILE")]
    pub env_file: Option<PathBuf>,
    /// Exit 75 with the id on stdout when the gate cannot start at once
    #[arg(long)]
    pub fail_fast: bool,
    /// Cancel the gate if it has not finished within DUR
    #[arg(long, value_name = "DUR")]
    pub deadline: Option<String>,
    /// What to do with a unit that fails among parallel shards and passes alone
    #[arg(long, value_enum)]
    pub guard: Option<GuardArg>,
    /// Which step logs to print when the gate ends
    #[arg(long, value_enum, default_value_t = PrintLogs::Failed)]
    pub print_logs: PrintLogs,
    /// Name the gate in status and history
    #[arg(long, value_name = "TEXT")]
    pub label: Option<String>,
    /// Name the program that submits the gate
    #[arg(long, value_name = "NAME")]
    pub client: Option<String>,
    /// Write the result as JSON to FILE when the gate ends
    #[arg(long, value_name = "FILE")]
    pub report: Option<PathBuf>,
    /// Fallback single step when the repository does not declare the gate.
    #[arg(last = true, value_name = "CMD")]
    pub command: Vec<String>,
}

#[derive(Debug, Args)]
pub struct AttachArgs {
    #[command(flatten)]
    pub rejoin: RejoinArgs,
    /// The id of the request to attach to
    #[arg(
        required_unless_present = "submission_token",
        conflicts_with = "submission_token"
    )]
    pub id: Option<String>,
    /// Attach to the request submitted with this token instead of by id
    #[arg(long, value_name = "TOKEN")]
    pub submission_token: Option<String>,
    /// Write the result as JSON to FILE when the request ends
    #[arg(long, value_name = "FILE")]
    pub report: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct RepoArg {
    /// The repository (default: the one holding the working directory)
    #[arg(long, value_name = "DIR")]
    pub repo: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct LintArgs {
    /// The test files to check
    pub paths: Vec<PathBuf>,
    /// The repository to check (default: the one holding the working directory)
    #[arg(long, value_name = "DIR")]
    pub repo: Option<PathBuf>,
    /// Check the test files changed since REV
    #[arg(long, value_name = "REV")]
    pub base: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum SerialCommand {
    /// Entries and pending proposals.
    List(RepoArg),
    Add {
        /// The step the unit belongs to
        #[arg(long)]
        step: String,
        /// The unit to run alone
        #[arg(long)]
        unit: String,
        /// Why the unit has to run alone
        #[arg(long)]
        reason: String,
        /// What showed it, such as a run id
        #[arg(long)]
        evidence: Option<String>,
        /// A remark kept with the entry
        #[arg(long)]
        note: Option<String>,
        #[command(flatten)]
        repo: RepoArg,
    },
    Remove {
        /// The step the entry names
        #[arg(long)]
        step: String,
        /// The unit the entry names
        #[arg(long)]
        unit: String,
        #[command(flatten)]
        repo: RepoArg,
    },
    /// Drop a pending proposal.
    Dismiss {
        /// The step the proposal names
        #[arg(long)]
        step: String,
        /// The unit the proposal names
        #[arg(long)]
        unit: String,
        #[command(flatten)]
        repo: RepoArg,
    },
    /// Run the unit among the parallel shards and remove it if every run passes.
    Prove {
        #[command(flatten)]
        submission: SubmissionArgs,
        /// The step the unit belongs to
        #[arg(long)]
        step: String,
        /// The unit to prove
        #[arg(long)]
        unit: String,
        /// How many runs have to pass (default: set in the machine config)
        #[arg(long)]
        runs: Option<u32>,
        /// The seed of the first run, to replay an earlier one
        #[arg(long)]
        seed: Option<u64>,
        #[command(flatten)]
        repo: RepoArg,
    },
}

#[derive(Debug, Args)]
pub struct ProfileArgs {
    #[command(subcommand)]
    pub command: Option<ProfileCommand>,
}

#[derive(Debug, Subcommand)]
pub enum ProfileCommand {
    List,
    /// One profile; the active one by default.
    Show {
        /// The profile to show
        name: Option<String>,
    },
    /// Switch profile, optionally until a time.
    Use {
        /// The profile to switch to or use as the base for custom limits (default: active profile)
        name: Option<String>,
        /// Custom CPU limit as a number, percentage or auto
        #[arg(long, value_name = "AMOUNT")]
        cpu: Option<String>,
        /// Custom memory limit as a size, percentage or auto
        #[arg(long, value_name = "AMOUNT")]
        memory: Option<String>,
        /// Switch back after DUR
        #[arg(long = "for", value_name = "DUR", conflicts_with = "until")]
        for_: Option<String>,
        /// Switch back at TIME
        #[arg(long, value_name = "TIME")]
        until: Option<String>,
        #[arg(long, value_name = "TEXT", help = REASON_HELP)]
        reason: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum HoldCommand {
    Starts {
        /// Hold for DUR
        #[arg(long = "for", value_name = "DUR", conflicts_with = "until")]
        for_: Option<String>,
        /// Hold until TIME
        #[arg(long, value_name = "TIME")]
        until: Option<String>,
        #[arg(long, value_name = "TEXT", help = REASON_HELP)]
        reason: Option<String>,
    },
    Threads {
        /// How many threads to keep out of use
        #[arg(value_parser = clap::value_parser!(u32).range(1..))]
        threads: u32,
        /// What the threads are held for; release them by this name
        #[arg(long, value_name = "NAME")]
        purpose: String,
        /// Hold for DUR
        #[arg(
            long = "for",
            value_name = "DUR",
            conflicts_with = "until",
            required_unless_present = "until"
        )]
        for_: Option<String>,
        /// Hold until TIME
        #[arg(long, value_name = "TIME")]
        until: Option<String>,
        #[arg(long, value_name = "TEXT", help = REASON_HELP)]
        reason: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ReleaseCommand {
    Starts {
        #[arg(long, value_name = "TEXT", help = REASON_HELP)]
        reason: Option<String>,
    },
    Threads {
        /// The name the threads were held under
        purpose: String,
        #[arg(long, value_name = "TEXT", help = REASON_HELP)]
        reason: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum Section {
    Running,
    Queued,
    Gates,
    Serial,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    Set {
        /// The dotted name of the setting, such as profiles.gaming.cpu
        #[arg(
            long_help = "The dotted name of the setting, such as profiles.gaming.cpu, profiles.gaming.memory, profiles.gaming.keep_free.cpu, profiles.gaming.keep_free.memory or profile.default"
        )]
        key: String,
        /// The new value
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum DashboardCommand {
    Token {
        /// Replace the token with a new one
        #[arg(long)]
        rotate: bool,
    },
}

#[derive(Debug, Args)]
pub struct ReproArgs {
    #[command(flatten)]
    pub rejoin: RejoinArgs,
    #[command(flatten)]
    pub submission: SubmissionArgs,
    /// The id of the gate to take the shard from
    pub id: String,
    /// The shard number
    #[arg(long)]
    pub shard: u32,
    /// The step the shard belongs to
    #[arg(long)]
    pub step: Option<String>,
    /// Write the result as JSON to FILE when the repro ends
    #[arg(long, value_name = "FILE")]
    pub report: Option<PathBuf>,
    /// Which step logs to print when the run ends
    #[arg(long, value_enum, default_value_t = PrintLogs::Failed)]
    pub print_logs: PrintLogs,
}

#[derive(Debug, Subcommand)]
pub enum HookCommand {
    /// Claude Code `PreToolUse` body: routes heavy Bash commands through `aspc run`.
    PreToolUse,
}
