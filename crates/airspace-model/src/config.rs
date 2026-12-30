use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::Duration;

use jiff::Timestamp;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use toml::Spanned;

use crate::{
    CpuList, HostFacts, format_size, parse_duration, parse_percent, parse_size, resolve_state_dir,
};

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MachineConfig {
    pub cpu: CpuConfig,
    pub memory: MemoryConfig,
    pub pressure: PressureConfig,
    pub disk: DiskConfig,
    pub queue: QueueConfig,
    pub profile: ProfileConfig,
    #[serde(serialize_with = "serialize_profiles")]
    pub profiles: BTreeMap<String, Profile>,
    pub dashboard: DashboardConfig,
    pub ports: PortConfig,
    pub resources: ResourceConfig,
    pub gate: GateConfig,
    pub stop: StopConfig,
    pub sampler: SamplerConfig,
    pub enforcement: EnforcementConfig,
    pub route: RouteConfig,
    pub client: ClientConfig,
    pub logs: LogsConfig,
}

impl MachineConfig {
    pub fn resolve(raw: Option<&str>, host: impl Borrow<HostFacts>) -> Result<Self, ConfigError> {
        let state_dir =
            resolve_state_dir(None, |name| env::var_os(name)).map_err(|error| ConfigError {
                line: 0,
                detail: error.to_string(),
            })?;
        Self::resolve_with_state_dir(raw, host.borrow(), &state_dir)
    }

    pub fn resolve_with_state_dir(
        raw: Option<&str>,
        host: &HostFacts,
        state_dir: &Path,
    ) -> Result<Self, ConfigError> {
        let raw = raw.unwrap_or_default();
        let table: MachineTable = toml::from_str(raw).map_err(|error| ConfigError {
            line: line_at(raw, error.span().map_or(0, |span| span.start)),
            // The full report quotes the source line, which for this key may hold a secret.
            detail: if error.message().starts_with("client.pass_env:") {
                error.message().to_owned()
            } else {
                error.to_string()
            },
        })?;
        let headroom_stated = table.cpu.headroom_threads.is_some();
        let charge_stated = table.cpu.start_charge.is_some();
        let mut cpu = table.cpu.resolve(host.threads);
        // A charge that ends before the average shows a job's whole use would let too many start.
        if !charge_stated {
            cpu.start_charge = cpu.start_charge.max(cpu.window);
        }
        let memory = table.memory.resolve(host.mem_total);
        let profiles = resolve_profiles(raw, host, table.profiles, &cpu, &memory, headroom_stated)?;
        let default = if let Some(default) = table.profile.default {
            if !profiles.contains_key(default.get_ref()) {
                return Err(ConfigError {
                    line: line_at(raw, default.span().start),
                    detail: format!(
                        "profile.default names unknown profile {:?}",
                        default.get_ref()
                    ),
                });
            }
            default.into_inner()
        } else {
            "desk".into()
        };

        Ok(Self {
            cpu,
            memory,
            pressure: table.pressure.resolve(),
            disk: table.disk.resolve(host.threads),
            queue: table.queue.resolve(),
            profile: ProfileConfig { default },
            profiles,
            dashboard: table.dashboard.resolve(state_dir),
            ports: table.ports.resolve(),
            resources: table.resources.resolve(),
            gate: table.gate.resolve(host.threads),
            stop: table.stop.resolve(),
            sampler: table.sampler.resolve(),
            enforcement: table.enforcement.resolve(),
            route: table.route.resolve(),
            client: table.client.resolve(),
            logs: table.logs.resolve(),
        })
    }

    pub fn profile(&self, name: &str) -> Option<&Profile> {
        self.profiles.get(name)
    }

    /// Renders resolved values using the machine configuration's input format.
    pub fn to_toml(&self) -> String {
        toml::to_string(self).expect("resolved machine config is representable as TOML")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigError {
    line: usize,
    detail: String,
}

impl ConfigError {
    pub fn line(&self) -> usize {
        self.line
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Line 0 marks an error that does not come from machine.toml.
        if self.line == 0 {
            return f.write_str(&self.detail);
        }
        write!(f, "machine.toml line {}: {}", self.line, self.detail)
    }
}

impl std::error::Error for ConfigError {}

fn line_at(raw: &str, offset: usize) -> usize {
    raw.as_bytes()[..offset]
        .split(|&byte| byte == b'\n')
        .count()
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct MachineTable {
    cpu: CpuTable,
    memory: MemoryTable,
    pressure: PressureTable,
    disk: DiskTable,
    queue: QueueTable,
    profile: ProfileSelection,
    profiles: BTreeMap<String, ProfileTable>,
    dashboard: DashboardTable,
    ports: PortTable,
    resources: ResourceTable,
    gate: GateTable,
    stop: StopTable,
    sampler: SamplerTable,
    enforcement: EnforcementTable,
    route: RouteTable,
    client: ClientTable,
    logs: LogsTable,
}

macro_rules! config_table {
    (
        $config:ident, $table:ident $(, $context:ident: $context_ty:ty)? {
            $($(#[$attr:meta])* $key:ident: $ty:ty $(as $input:ty)? => $resolve:expr,)*
        }
    ) => {
        #[derive(Clone, Debug, PartialEq, Serialize)]
        pub struct $config {
            $($(#[$attr])* pub $key: $ty,)*
        }

        #[derive(Default, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        struct $table {
            $($key: Option<config_table!(@input $ty $(as $input)?)>,)*
        }

        impl $table {
            fn resolve(self $(, $context: $context_ty)?) -> $config {
                let Self { $($key,)* } = self;
                $config { $($key: $resolve,)* }
            }
        }
    };
    (@input $ty:ty as $input:ty) => { $input };
    (@input $ty:ty) => { $ty };
}

config_table! {
    CpuConfig, CpuTable, threads: u32 {
        #[serde(skip)]
        headroom_threads: u32 as Auto<u32> => auto(headroom_threads, (threads / 16).max(1).min(threads.saturating_sub(1))),
        #[serde(serialize_with = "serialize_time")]
        window: Duration as Time => value(window, Duration::from_secs(1)),
        #[serde(serialize_with = "serialize_time")]
        start_charge: Duration as Time => value(start_charge, Duration::from_secs(1)),
        max_jobs: u32 as Auto<MaxJobs> => auto(max_jobs, threads.saturating_add(threads / 2).max(4)),
        #[serde(serialize_with = "serialize_percent")]
        crowded: f64 as Percent => value(crowded, 0.25),
    }
}

config_table! {
    MemoryConfig, MemoryTable, total: u64 {
        mode: MemoryMode => mode.unwrap_or(MemoryMode::Hold),
        #[serde(serialize_with = "serialize_size")]
        desktop_cushion: u64 as Auto<Size> => auto(desktop_cushion, share_or_floor(total, 7, 2 * GIB, 8)),
        #[serde(serialize_with = "serialize_time")]
        growth_horizon: Duration as Time => value(growth_horizon, Duration::from_secs(5)),
        #[serde(serialize_with = "serialize_time")]
        sample_interval: Duration as Time => value(sample_interval, Duration::from_millis(250)),
        #[serde(serialize_with = "serialize_time")]
        idle_sample_interval: Duration as Time => value(idle_sample_interval, Duration::from_secs(1)),
        #[serde(serialize_with = "serialize_time")]
        startup_settle: Duration as Time => value(startup_settle, Duration::from_secs(2)),
        #[serde(serialize_with = "serialize_size")]
        large_cutoff: u64 as Auto<Size> => auto(large_cutoff, share_or_floor(total, 13, 4 * GIB, 4)),
        #[serde(serialize_with = "serialize_size")]
        heavy: u64 as Auto<Size> => auto(heavy,total.div_ceil(64)),
        #[serde(serialize_with = "serialize_size")]
        unknown_estimate: u64 as Auto<Size> => auto(unknown_estimate, share_or_floor(total, 7, GIB, 8)),
        estimate_percentile: u32 as Percentile => value(estimate_percentile, 95),
        #[serde(serialize_with = "serialize_percent")]
        estimate_margin: f64 as Percent => value(estimate_margin, 0.15),
        #[serde(serialize_with = "serialize_size")]
        estimate_margin_min: u64 as Size => value(estimate_margin_min, 256 * MIB),
        history_runs: u32 => history_runs.unwrap_or(100),
        min_runs_for_tail: u32 => min_runs_for_tail.unwrap_or(40),
        #[serde(serialize_with = "serialize_percent")]
        cap_margin: f64 as Percent => value(cap_margin, 0.25),
        #[serde(serialize_with = "serialize_size")]
        cap_margin_min: u64 as Size => value(cap_margin_min, 512 * MIB),
        retry_factor: f64 as RetryFactor => value(retry_factor, 1.25),
        cap_retries: u32 => cap_retries.unwrap_or(1),
        // 60% of a 60 GiB host is 36 GiB, above the 29.5 GiB highest peak recorded on one, swap aside.
        #[serde(serialize_with = "serialize_ceiling")]
        unstated_ceiling: Option<u64> as Ceiling => value(unstated_ceiling, Some(percent_bytes(total, 60))),
    }
}

config_table! {
    PressureConfig, PressureTable {
        #[serde(serialize_with = "serialize_time")]
        window: Duration as Time => value(window, Duration::from_secs(2)),
        #[serde(serialize_with = "serialize_percent")]
        pause_some: f64 as Percent => value(pause_some, 0.05),
        #[serde(serialize_with = "serialize_percent")]
        urgent_full: f64 as Percent => value(urgent_full, 0.02),
        #[serde(serialize_with = "serialize_percent")]
        stop_some: f64 as Percent => value(stop_some, 0.10),
        stop_windows: u32 => stop_windows.unwrap_or(2),
        #[serde(serialize_with = "serialize_percent")]
        resume_some: f64 as Percent => value(resume_some, 0.02),
        // Zero would leave admission closed for ever over a single microsecond of stall.
        #[serde(serialize_with = "serialize_percent")]
        resume_full: f64 as Percent => value(resume_full, 0.01),
        resume_windows: u32 => resume_windows.unwrap_or(2),
    }
}

config_table! {
    DiskConfig, DiskTable, threads: u32 {
        blocked: u32 as Auto<std::num::NonZeroU32> => auto(blocked, threads.div_ceil(4).max(4)),
        #[serde(serialize_with = "serialize_percent")]
        full: f64 as DiskFull => value(full, 0.10),
        #[serde(serialize_with = "serialize_time")]
        heavy_gap: Duration as Time => value(heavy_gap, Duration::from_secs(10)),
    }
}

config_table! {
    QueueConfig, QueueTable {
        #[serde(serialize_with = "serialize_time")]
        backfill_age_limit: Duration as Time => value(backfill_age_limit, Duration::from_secs(600)),
        #[serde(serialize_with = "serialize_time")]
        client_grace: Duration as Time => value(client_grace, Duration::from_secs(30)),
        #[serde(serialize_with = "serialize_time")]
        ready_hold: Duration as Time => value(ready_hold, Duration::from_secs(120)),
        #[serde(serialize_with = "serialize_time")]
        result_retention: Duration as Time => value(result_retention, Duration::from_secs(86_400)),
        max_requeues: u32 => max_requeues.unwrap_or(3),
    }
}

config_table! {
    DashboardConfig, DashboardTable, state_dir: &Path {
        enabled: bool => enabled.unwrap_or(true),
        listen: SocketAddr => listen.unwrap_or_else(|| SocketAddr::from((Ipv4Addr::LOCALHOST, 7461))),
        #[serde(serialize_with = "serialize_lan")]
        lan: Option<SocketAddr> as Lan => value(lan, None),
        #[serde(serialize_with = "serialize_token_file")]
        token_file: PathBuf as TokenFile => match token_file {
            Some(TokenFile(path)) if path != Path::new("auto") => path,
            _ => state_dir.join("dashboard.token"),
        },
        #[serde(serialize_with = "serialize_time")]
        session_absolute_timeout: Duration as Time => value(session_absolute_timeout, Duration::from_secs(12 * 3600)),
        #[serde(serialize_with = "serialize_time")]
        session_idle_timeout: Duration as Time => value(session_idle_timeout, Duration::from_secs(3600)),
        hosts: Vec<String> as Hosts => value(hosts, Vec::new()),
    }
}

config_table! {
    PortConfig, PortTable {
        #[serde(serialize_with = "serialize_ports")]
        range: RangeInclusive<u16> as Ports => value(range, 20_000..=29_999),
    }
}

config_table! {
    ResourceConfig, ResourceTable {
        #[serde(serialize_with = "serialize_time")]
        setup_timeout: Duration as Time => value(setup_timeout, Duration::from_secs(300)),
        #[serde(serialize_with = "serialize_time")]
        teardown_timeout: Duration as Time => value(teardown_timeout, Duration::from_secs(120)),
        #[serde(serialize_with = "serialize_time")]
        idle_teardown: Duration as Time => value(idle_teardown, Duration::from_secs(600)),
    }
}

config_table! {
    GateConfig, GateTable, threads: u32 {
        #[serde(serialize_with = "serialize_time")]
        shard_target: Duration as Time => value(shard_target, Duration::from_secs(60)),
        max_shards: u32 as Auto<u32> => auto(max_shards, threads.saturating_mul(2)),
        #[serde(serialize_with = "serialize_time")]
        unknown_unit_duration: Duration as Time => value(unknown_unit_duration, Duration::from_secs(5)),
        #[serde(serialize_with = "serialize_time")]
        default_timeout: Duration as Time => value(default_timeout, Duration::from_secs(1800)),
        guard: Guard => guard.unwrap_or(Guard::Report),
        guard_max_units: u32 => guard_max_units.unwrap_or(32),
        prove_runs: u32 => prove_runs.unwrap_or(3),
    }
}

config_table! {
    StopConfig, StopTable {
        #[serde(serialize_with = "serialize_time")]
        grace: Duration as Time => value(grace, Duration::from_secs(10)),
    }
}

config_table! {
    SamplerConfig, SamplerTable {
        #[serde(serialize_with = "serialize_time")]
        history_interval: Duration as Time => value(history_interval, Duration::from_secs(60)),
        #[serde(serialize_with = "serialize_size")]
        rotate_bytes: u64 as Size => value(rotate_bytes, 64 * MIB),
    }
}

config_table! {
    EnforcementConfig, EnforcementTable {
        mode: EnforcementMode => mode.unwrap_or(EnforcementMode::Auto),
        #[serde(serialize_with = "serialize_time")]
        recheck: Duration as Time => value(recheck, Duration::from_secs(30)),
        conflicts: Vec<Conflict> => conflicts.unwrap_or_default(),
    }
}

config_table! {
    RouteConfig, RouteTable {
        enabled: bool => enabled.unwrap_or(true),
        heavy: Vec<String> => heavy.unwrap_or_default(),
        extra: Vec<String> as RouteExtra => value(extra, Vec::new()),
        skip: Vec<String> as RouteSkip => value(skip, Vec::new()),
    }
}

config_table! {
    ClientConfig, ClientTable {
        pass_env: Vec<String> as PassEnv => value(pass_env, Vec::new()),
    }
}

config_table! {
    LogsConfig, LogsTable {
        #[serde(serialize_with = "serialize_ceiling")]
        max_bytes: Option<u64> as LogCap => value(max_bytes, Some(GIB)),
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Conflict {
    pub name: String,
    pub socket: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MemoryMode {
    Shadow,
    Hold,
    Enforce,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EnforcementMode {
    Auto,
    Advisory,
    Cgroup,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Guard {
    Write,
    Report,
    Off,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ProfileConfig {
    pub default: String,
}

#[derive(Default)]
pub struct ProfileSettings {
    default_stated: bool,
    profiles: BTreeMap<String, ProfileTable>,
}

impl ProfileSettings {
    pub fn from_toml(text: &str) -> Option<Self> {
        let table: MachineTable = toml::from_str(text).ok()?;
        Some(Self {
            default_stated: table.profile.default.is_some(),
            profiles: table.profiles,
        })
    }

    pub fn default_or_desk_cpu_stated(&self) -> bool {
        self.default_stated
            || self
                .profiles
                .get("desk")
                .is_some_and(|desk| desk.cpu.is_some() || desk.max_threads.is_some())
    }

    pub fn percentages(&self, name: &str) -> (Option<&str>, Option<&str>) {
        let source = self.profiles.get(name);
        let desk = self.profiles.get("desk");
        let inherited = desk.filter(|_| !matches!(name, "gaming" | "desk" | "server"));
        let cpu = source
            .and_then(ProfileTable::cpu_setting)
            .or_else(|| inherited.and_then(ProfileTable::cpu_setting));
        let memory = source
            .and_then(|table| table.memory.as_ref())
            .or_else(|| inherited.and_then(|table| table.memory.as_ref()));
        let display = |value| {
            percent_text(value).or_else(|| (name == "gaming" && value.is_none()).then_some("25%"))
        };
        (display(cpu), display(memory))
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ProfileSelection {
    default: Option<Spanned<String>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub keep_cpus: CpuList,
    #[serde(default)]
    pub cpu: f64,
    #[serde(default)]
    pub cpu_stated: bool,
    #[serde(default)]
    pub memory: u64,
    #[serde(default)]
    pub keep_free_cpu: u32,
    pub margin: u64,
    pub new_work: NewWork,
    pub priority: BTreeMap<String, Priority>,
}

impl Profile {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn whole_cpus(&self) -> u32 {
        self.cpu as u32
    }
}

pub fn cpu_share(threads: u32, fraction: f64) -> f64 {
    let share = f64::from(threads) * fraction;
    // 29% of 100 threads multiplies to 28.999999999999996, which `whole_cpus` would cut to 28.
    let nearest = share.round();
    if (share - nearest).abs() < 1e-9 {
        nearest.max(1.0)
    } else {
        share.max(1.0)
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
pub fn memory_share(total: u64, fraction: f64) -> u64 {
    ((total as f64 * fraction) as u64).max(GIB)
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct KeepFree {
    cpu: Option<Auto<u32>>,
    memory: Option<Spanned<Auto<Size>>>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ProfileTable {
    keep_cpus: Option<CpuList>,
    cpu: Option<Spanned<toml::Value>>,
    memory: Option<Spanned<toml::Value>>,
    max_threads: Option<Spanned<toml::Value>>,
    margin: Option<Spanned<Auto<Size>>>,
    keep_free: KeepFree,
    new_work: Option<NewWork>,
    priority: Option<BTreeMap<String, Priority>>,
}

fn aliases<T>(
    raw: &str,
    old: Option<Spanned<T>>,
    new: Option<Spanned<T>>,
    names: &str,
) -> Result<Option<Spanned<T>>, ConfigError> {
    match (old, new) {
        (Some(a), Some(b)) => Err(ConfigError {
            line: line_at(raw, a.span().start.max(b.span().start)),
            detail: format!("cannot set both {names}"),
        }),
        (a, b) => Ok(a.or(b)),
    }
}

#[derive(Clone)]
struct ProfileDefaults {
    cpu: Option<f64>,
    memory: Option<u64>,
    keep_free_cpu: u32,
    margin: u64,
    new_work: NewWork,
    keep_cpus: CpuList,
    priority: BTreeMap<String, Priority>,
}

fn resolve_profiles(
    raw: &str,
    host: &HostFacts,
    mut tables: BTreeMap<String, ProfileTable>,
    cpu: &CpuConfig,
    memory: &MemoryConfig,
    headroom_stated: bool,
) -> Result<BTreeMap<String, Profile>, ConfigError> {
    let base = ProfileDefaults {
        cpu: None,
        memory: None,
        keep_free_cpu: cpu.headroom_threads,
        margin: memory.desktop_cushion,
        new_work: NewWork::Start,
        keep_cpus: CpuList::default(),
        priority: BTreeMap::new(),
    };
    let desk_table = tables.remove("desk").unwrap_or_default();
    let desk_memory = desk_table
        .memory
        .as_ref()
        .is_some_and(|m| m.get_ref().as_str() != Some("auto"));
    let desk = desk_table.resolve(raw, host, &base, &base)?;
    let headroom = headroom_stated.then_some(cpu.headroom_threads);
    let gaming = ProfileDefaults {
        cpu: Some(cpu_share(host.threads, 0.25)),
        memory: Some(memory_share(host.mem_total, 0.25)),
        keep_free_cpu: headroom.unwrap_or(desk.keep_free_cpu),
        margin: desk.margin,
        new_work: NewWork::HoldHeavy,
        ..base.clone()
    };
    let server = ProfileDefaults {
        cpu: Some(f64::from(host.threads)),
        keep_free_cpu: headroom.unwrap_or(0),
        margin: desk.margin / 2,
        ..base.clone()
    };
    let mut profiles = BTreeMap::new();
    for (name, defaults) in [("gaming", gaming), ("server", server)] {
        let profile = tables
            .remove(name)
            .unwrap_or_default()
            .resolve(raw, host, &defaults, &base)?;
        profiles.insert(name.into(), profile);
    }
    let inherited = ProfileDefaults {
        cpu: desk.cpu_stated.then_some(desk.cpu),
        memory: desk_memory.then_some(desk.memory),
        keep_free_cpu: headroom.unwrap_or(desk.keep_free_cpu),
        margin: desk.margin,
        new_work: desk.new_work,
        keep_cpus: desk.keep_cpus.clone(),
        priority: desk.priority.clone(),
    };
    for (name, dials) in tables {
        profiles.insert(name, dials.resolve(raw, host, &inherited, &base)?);
    }
    profiles.insert("desk".into(), desk);
    Ok(profiles)
}

fn percent_text(value: Option<&Spanned<toml::Value>>) -> Option<&str> {
    value
        .and_then(|value| value.get_ref().as_str())
        .filter(|text| text.ends_with('%'))
}

impl ProfileTable {
    fn cpu_setting(&self) -> Option<&Spanned<toml::Value>> {
        self.cpu.as_ref().or(self.max_threads.as_ref())
    }

    fn resolve(
        self,
        raw: &str,
        host: &HostFacts,
        defaults: &ProfileDefaults,
        base: &ProfileDefaults,
    ) -> Result<Profile, ConfigError> {
        let legacy_threads = self.max_threads.is_some();
        let cpu = aliases(raw, self.max_threads, self.cpu, "max_threads and cpu")?;
        let margin = aliases(
            raw,
            self.margin,
            self.keep_free.memory,
            "margin and keep_free.memory",
        )?;
        let keep_free_cpu = self.keep_free.cpu.map_or(defaults.keep_free_cpu, |v| {
            auto(Some(v), base.keep_free_cpu)
        });
        let margin = margin.map_or(defaults.margin, |v| auto(Some(v.into_inner()), base.margin));
        let free = f64::from(host.threads.saturating_sub(keep_free_cpu));
        let (cpu, cpu_stated) = if let Some(value) = cpu {
            let invalid = || ConfigError {
                line: line_at(raw, value.span().start),
                detail: "cpu must be a positive number, a percentage above 0% through 100% or auto"
                    .into(),
            };
            match value.get_ref() {
                toml::Value::Integer(0) if legacy_threads => (0.0, true),
                toml::Value::String(s) if s == "auto" => (free, false),
                toml::Value::String(s) => (
                    cpu_share(host.threads, positive_percent(s).ok_or_else(invalid)?),
                    true,
                ),
                #[allow(clippy::cast_precision_loss)]
                toml::Value::Integer(n) if *n > 0 => (*n as f64, true),
                toml::Value::Float(n) if n.is_finite() && *n > 0.0 => (*n, true),
                _ => return Err(invalid()),
            }
        } else if let Some(cpu) = defaults.cpu {
            (cpu, true)
        } else {
            (free, false)
        };
        let memory = match self.memory {
            None => defaults
                .memory
                .unwrap_or_else(|| host.mem_total.saturating_sub(margin)),
            Some(value) => {
                let invalid = || ConfigError {
                    line: line_at(raw, value.span().start),
                    detail:
                        "memory must be a positive size, a percentage above 0% through 100% or auto"
                            .into(),
                };
                match value.get_ref() {
                    toml::Value::String(s) if s == "auto" => host.mem_total.saturating_sub(margin),
                    toml::Value::String(s) if s.ends_with('%') => {
                        memory_share(host.mem_total, positive_percent(s).ok_or_else(invalid)?)
                    }
                    toml::Value::String(s) => {
                        parse_size(s).ok().filter(|&n| n > 0).ok_or_else(invalid)?
                    }
                    toml::Value::Integer(n) if *n > 0 => n.unsigned_abs(),
                    _ => return Err(invalid()),
                }
            }
        };
        Ok(Profile {
            keep_cpus: self.keep_cpus.unwrap_or_else(|| defaults.keep_cpus.clone()),
            cpu,
            cpu_stated,
            memory,
            keep_free_cpu,
            margin,
            new_work: self.new_work.unwrap_or(defaults.new_work),
            priority: self.priority.unwrap_or_else(|| defaults.priority.clone()),
        })
    }
}

fn positive_percent(s: &str) -> Option<f64> {
    parse_percent(s).ok().filter(|&n| n > 0.0)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NewWork {
    Start,
    HoldHeavy,
    HoldAll,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Priority {
    Low,
    Normal,
    High,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ActiveProfile {
    pub name: String,
    pub source: ProfileSource,
    pub until: Option<Timestamp>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProfileSource {
    Default,
    Set,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Holds {
    pub starts: Option<StartsHold>,
    pub threads: BTreeMap<String, ThreadsHold>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StartsHold {
    pub until: Option<Timestamp>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ThreadsHold {
    pub threads: u32,
    pub until: Timestamp,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Auto<T> {
    Explicit(T),
    Keyword(AutoKeyword),
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum AutoKeyword {
    Auto,
}

fn value<T: Into<U>, U>(input: Option<T>, default: U) -> U {
    input.map_or(default, Into::into)
}

fn auto<T: Into<U>, U>(input: Option<Auto<T>>, default: U) -> U {
    match input {
        Some(Auto::Explicit(value)) => value.into(),
        Some(Auto::Keyword(AutoKeyword::Auto)) | None => default,
    }
}

/// A share of RAM, raised to `floor` except where that is more than one `limit`th of the host.
fn share_or_floor(total: u64, percent: u64, floor: u64, limit: u64) -> u64 {
    percent_bytes(total, percent).max(floor.min(total / limit))
}

fn percent_bytes(total: u64, percent: u64) -> u64 {
    total / 100 * percent + total % 100 * percent / 100
}

fn serialize_profiles<S: Serializer>(
    profiles: &BTreeMap<String, Profile>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Reserves {
        cpu: u32,
        #[serde(serialize_with = "serialize_size")]
        memory: u64,
    }

    #[derive(Serialize)]
    struct ConfigProfile<'a> {
        keep_cpus: &'a CpuList,
        #[serde(skip_serializing_if = "Option::is_none")]
        cpu: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_threads: Option<u32>,
        #[serde(serialize_with = "serialize_size")]
        memory: u64,
        keep_free: Reserves,
        new_work: NewWork,
        priority: &'a BTreeMap<String, Priority>,
    }

    serializer.collect_map(profiles.iter().map(|(name, profile)| {
        (
            name,
            ConfigProfile {
                keep_cpus: &profile.keep_cpus,
                cpu: (profile.cpu > 0.0).then_some(profile.cpu),
                max_threads: (profile.cpu == 0.0).then_some(0),
                memory: profile.memory,
                keep_free: Reserves {
                    cpu: profile.keep_free_cpu,
                    memory: profile.margin,
                },
                new_work: profile.new_work,
                priority: &profile.priority,
            },
        )
    }))
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "Serde passes fields by reference"
)]
fn serialize_size<S: Serializer>(bytes: &u64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&format_size(*bytes))
}

#[expect(clippy::ref_option, reason = "Serde passes fields by reference")]
fn serialize_ceiling<S: Serializer>(
    ceiling: &Option<u64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match ceiling {
        Some(bytes) => serialize_size(bytes, serializer),
        None => serializer.serialize_str("off"),
    }
}

fn serialize_time<S: Serializer>(time: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
    let seconds = time.as_secs();
    let nanos = time.subsec_nanos();
    if nanos == 0 {
        serializer.collect_str(&format_args!("{seconds}s"))
    } else {
        let seconds = format!("{seconds}.{nanos:09}");
        serializer.collect_str(&format_args!("{}s", seconds.trim_end_matches('0')))
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "Serde passes fields by reference"
)]
fn serialize_percent<S: Serializer>(fraction: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    let percent = fraction * 100.0;
    let decoded = percent / 100.0;
    // Scaling back to a percentage can round to a neighbor of the original input.
    let percent = if decoded < *fraction {
        percent.next_up()
    } else if decoded > *fraction {
        percent.next_down()
    } else {
        percent
    };
    serializer.collect_str(&format_args!("{percent}%"))
}

#[expect(clippy::ref_option, reason = "Serde passes fields by reference")]
fn serialize_lan<S: Serializer>(
    address: &Option<SocketAddr>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match address {
        Some(address) => serializer.collect_str(address),
        None => serializer.serialize_str(""),
    }
}

fn serialize_token_file<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    // A non-Unicode token path can only come from the state directory default.
    serializer.serialize_str(path.to_str().unwrap_or("auto"))
}

fn serialize_ports<S: Serializer>(
    range: &RangeInclusive<u16>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&format_args!("{}-{}", range.start(), range.end()))
}

macro_rules! config_value {
    ($name:ident($ty:ty), $input:ty, $parse:expr) => {
        struct $name($ty);

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let input = <$input>::deserialize(deserializer)?;
                ($parse)(input).map(Self).map_err(de::Error::custom)
            }
        }

        impl From<$name> for $ty {
            fn from(value: $name) -> Self {
                value.0
            }
        }
    };
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SizeInput {
    Bytes(u64),
    Text(String),
}

config_value!(Size(u64), SizeInput, |input| match input {
    SizeInput::Bytes(bytes) => Ok(bytes),
    SizeInput::Text(text) => parse_size(&text),
});
config_value!(Ceiling(Option<u64>), SizeInput, |input| match input {
    SizeInput::Text(text) if text == "off" => Ok(None),
    SizeInput::Bytes(bytes) => ceiling(bytes),
    SizeInput::Text(text) => parse_size(&text)
        .map_err(|error| error.to_string())
        .and_then(ceiling),
});

config_value!(MaxJobs(u32), u32, |jobs| if jobs == 0 {
    Err("max_jobs of 0 would start nothing")
} else {
    Ok(jobs)
});

config_value!(LogCap(Option<u64>), SizeInput, |input| {
    let bytes = match input {
        SizeInput::Text(text) if text == "off" => return Ok(None),
        SizeInput::Bytes(bytes) => bytes,
        SizeInput::Text(text) => parse_size(&text).map_err(|error| error.to_string())?,
    };
    if bytes == 0 {
        return Err("max_bytes of 0 would keep no output; write \"off\" for no cap".to_owned());
    }
    Ok(Some(bytes))
});

config_value!(PassEnv(Vec<String>), Vec<String>, |names: Vec<String>| {
    if let Some(name) = names
        .iter()
        .find(|name| name.contains('=') || name.starts_with("AIRSPACE_"))
    {
        // What follows `=` may be a value, which is never printed.
        let name = name.split('=').next().unwrap_or_default();
        return Err(format!(
            "client.pass_env: {name:?} is not a variable a job may be given; \
             leave out `=` and the AIRSPACE_ prefix"
        ));
    }
    non_empty("client.pass_env", names)
});
config_value!(RouteExtra(Vec<String>), Vec<String>, |entries| non_empty(
    "route.extra",
    entries
));
config_value!(RouteSkip(Vec<String>), Vec<String>, |entries| non_empty(
    "route.skip",
    entries
));
config_value!(Hosts(Vec<String>), Vec<String>, |entries| {
    let entries = non_empty("dashboard.hosts", entries)?;
    match entries
        .iter()
        .find(|entry| parse_dashboard_host(entry).is_none())
    {
        Some(entry) => Err(format!(
            "dashboard.hosts: {entry:?} must be a host name or host:port"
        )),
        None => Ok(entries),
    }
});

/// The name and port of a `dashboard.hosts` entry, or `None` when it is not `name` or `name:port`.
/// An IPv6 name keeps its brackets, as a Host header writes it.
pub fn parse_dashboard_host(entry: &str) -> Option<(&str, Option<u16>)> {
    let (name, port) = match entry.rsplit_once(':') {
        Some((name, port)) if !port.ends_with(']') => (name, Some(port)),
        _ => (entry, None),
    };
    let port = match port {
        // `u16` parsing alone would take a leading `+`.
        Some(port) if port.bytes().all(|byte| byte.is_ascii_digit()) => {
            Some(port.parse().ok().filter(|&port| port != 0)?)
        }
        Some(_) => return None,
        None => None,
    };
    let valid = match name
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        Some(address) => address.parse::<Ipv6Addr>().is_ok(),
        None => {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-._".contains(&byte))
        }
    };
    valid.then_some((name, port))
}

fn non_empty(key: &str, entries: Vec<String>) -> Result<Vec<String>, String> {
    if entries.iter().any(String::is_empty) {
        return Err(format!("{key}: an entry may not be empty"));
    }
    Ok(entries)
}

fn ceiling(bytes: u64) -> Result<Option<u64>, String> {
    if bytes == 0 {
        return Err("a ceiling of 0 would stop every job; write \"off\" for none".into());
    }
    Ok(Some(bytes))
}
config_value!(Time(Duration), String, |text: String| parse_duration(&text));
config_value!(Percent(f64), String, |text: String| parse_percent(&text));
config_value!(DiskFull(f64), String, |text: String| {
    positive_percent(&text).ok_or("disk.full must be above 0% through 100%")
});
config_value!(Percentile(u32), u32, |value| {
    if (1..=100).contains(&value) {
        Ok(value)
    } else {
        Err("estimate_percentile must be between 1 and 100")
    }
});
config_value!(RetryFactor(f64), f64, |value: f64| {
    if value.is_finite() && value > 0.0 {
        Ok(value)
    } else {
        Err("retry_factor must be finite and positive")
    }
});
config_value!(Lan(Option<SocketAddr>), String, |value: String| {
    if value.is_empty() {
        Ok(None)
    } else {
        value.parse::<SocketAddr>().map(Some)
    }
});
config_value!(Ports(RangeInclusive<u16>), String, |text: String| {
    parse_ports(&text)
});
config_value!(TokenFile(PathBuf), String, |value: String| {
    if value.is_empty() {
        Err("token_file must be a path or auto")
    } else {
        Ok(PathBuf::from(value))
    }
});

fn parse_ports(text: &str) -> Result<RangeInclusive<u16>, &'static str> {
    let invalid = "expected a port range between 1 and 65535";
    let (start, end) = text.split_once('-').ok_or(invalid)?;
    let start = start.parse::<u16>().map_err(|_| invalid)?;
    let end = end.parse::<u16>().map_err(|_| invalid)?;
    if start == 0 || start > end {
        return Err(invalid);
    }
    Ok(start..=end)
}
