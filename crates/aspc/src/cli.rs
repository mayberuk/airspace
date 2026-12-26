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
    /// Every wait record of a request.
    Why { id: String },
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
        id: String,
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
        #[arg(long, value_name = "DUR", default_value = "1s")]
        interval: String,
        #[arg(long)]
        once: bool,
    },
    /// Summarise recent scheduler history.
    Report {
        #[arg(long, default_value_t = 7)]
        days: u32,
    },
    /// Re-run one shard of a gate alone.
    Repro(ReproArgs),
    /// Check the host, the daemon and the configuration.
    Doctor,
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
pub struct RunArgs {
    #[command(flatten)]
    pub rejoin: RejoinArgs,
    #[command(flatten)]
    pub submission: SubmissionArgs,
    /// Threads as N or A..B.
    #[arg(long, value_name = "N|A..B")]
    pub threads: Option<String>,
    /// Memory CMD needs, such as 8GiB; above it plus a margin the daemon's cgroup limit kills CMD.
    /// Without it, the machine config's `unstated_ceiling` is the limit.
    #[arg(long, value_name = "SIZE")]
    pub mem: Option<String>,
    #[arg(long, value_name = "TEXT")]
    pub label: Option<String>,
    /// Exit 75 with the id on stdout when the job cannot start at once.
    #[arg(long)]
    pub fail_fast: bool,
    #[arg(long, value_name = "ID")]
    pub id: Option<String>,
    #[arg(long)]
    pub no_preempt: bool,
    /// Exit 69 instead of running CMD directly when no daemon answers.
    #[arg(long)]
    pub no_fallback: bool,
    #[arg(long, value_name = "FILE")]
    pub report: Option<PathBuf>,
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
    pub name: Option<String>,
    #[arg(long, value_name = "DIR")]
    pub repo: Option<PathBuf>,
    #[arg(long = "step", value_name = "ID")]
    pub steps: Vec<String>,
    #[arg(long, value_name = "REV")]
    pub base: Option<String>,
    #[arg(long = "env", value_name = "K=V")]
    pub env: Vec<String>,
    #[arg(long, value_name = "FILE")]
    pub env_file: Option<PathBuf>,
    #[arg(long)]
    pub fail_fast: bool,
    #[arg(long, value_name = "DUR")]
    pub deadline: Option<String>,
    #[arg(long, value_enum)]
    pub guard: Option<GuardArg>,
    #[arg(long, value_enum, default_value_t = PrintLogs::Failed)]
    pub print_logs: PrintLogs,
    #[arg(long, value_name = "TEXT")]
    pub label: Option<String>,
    #[arg(long, value_name = "NAME")]
    pub client: Option<String>,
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
    #[arg(
        required_unless_present = "submission_token",
        conflicts_with = "submission_token"
    )]
    pub id: Option<String>,
    #[arg(long, value_name = "TOKEN")]
    pub submission_token: Option<String>,
    #[arg(long, value_name = "FILE")]
    pub report: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct RepoArg {
    #[arg(long, value_name = "DIR")]
    pub repo: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct LintArgs {
    pub paths: Vec<PathBuf>,
    #[arg(long, value_name = "DIR")]
    pub repo: Option<PathBuf>,
    #[arg(long, value_name = "REV")]
    pub base: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum SerialCommand {
    /// Entries and pending proposals.
    List(RepoArg),
    Add {
        #[arg(long)]
        step: String,
        #[arg(long)]
        unit: String,
        #[arg(long)]
        reason: String,
        #[arg(long)]
        evidence: Option<String>,
        #[arg(long)]
        note: Option<String>,
        #[command(flatten)]
        repo: RepoArg,
    },
    Remove {
        #[arg(long)]
        step: String,
        #[arg(long)]
        unit: String,
        #[command(flatten)]
        repo: RepoArg,
    },
    /// Drop a pending proposal.
    Dismiss {
        #[arg(long)]
        step: String,
        #[arg(long)]
        unit: String,
        #[command(flatten)]
        repo: RepoArg,
    },
    /// Run the unit among the parallel shards and remove it if every run passes.
    Prove {
        #[command(flatten)]
        submission: SubmissionArgs,
        #[arg(long)]
        step: String,
        #[arg(long)]
        unit: String,
        #[arg(long)]
        runs: Option<u32>,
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
        name: Option<String>,
    },
    /// Switch profile, optionally until a time.
    Use {
        name: String,
        #[arg(long = "for", value_name = "DUR", conflicts_with = "until")]
        for_: Option<String>,
        #[arg(long, value_name = "TIME")]
        until: Option<String>,
        #[arg(long, value_name = "TEXT", help = REASON_HELP)]
        reason: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum HoldCommand {
    Starts {
        #[arg(long = "for", value_name = "DUR", conflicts_with = "until")]
        for_: Option<String>,
        #[arg(long, value_name = "TIME")]
        until: Option<String>,
        #[arg(long, value_name = "TEXT", help = REASON_HELP)]
        reason: Option<String>,
    },
    Threads {
        #[arg(value_parser = clap::value_parser!(u32).range(1..))]
        threads: u32,
        #[arg(long, value_name = "NAME")]
        purpose: String,
        #[arg(
            long = "for",
            value_name = "DUR",
            conflicts_with = "until",
            required_unless_present = "until"
        )]
        for_: Option<String>,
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
        key: String,
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum DashboardCommand {
    Token {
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
    pub id: String,
    #[arg(long)]
    pub shard: u32,
    #[arg(long)]
    pub step: Option<String>,
    #[arg(long, value_name = "FILE")]
    pub report: Option<PathBuf>,
    #[arg(long, value_enum, default_value_t = PrintLogs::Failed)]
    pub print_logs: PrintLogs,
}

#[derive(Debug, Subcommand)]
pub enum HookCommand {
    /// Claude Code `PreToolUse` body: routes heavy Bash commands through `aspc run`.
    PreToolUse,
}
