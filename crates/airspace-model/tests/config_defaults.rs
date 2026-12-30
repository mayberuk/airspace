use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::Duration;

use airspace_model::{
    CpuList, EnforcementMode, Guard, HostFacts, MachineConfig, MemoryMode, NewWork, Priority,
};

fn host(threads: u32, mem_total: u64) -> HostFacts {
    HostFacts {
        name: "workstation".into(),
        threads,
        mem_total,
        l3_cpu0: CpuList::parse("0-7,16-23").unwrap(),
    }
}

#[test]
fn no_file_resolves_every_published_default() {
    let facts = host(32, 64_424_509_440);
    let state_dir = Path::new("/nonexistent/airspace-state");
    let c = MachineConfig::resolve_with_state_dir(None, &facts, state_dir).unwrap();
    assert_eq!(
        MachineConfig::resolve_with_state_dir(Some(""), &facts, state_dir).unwrap(),
        c
    );

    assert_eq!(c.cpu.headroom_threads, 2);
    assert_eq!(c.cpu.window, Duration::from_secs(1));
    assert_eq!(c.cpu.start_charge, Duration::from_secs(1));
    assert_eq!(c.cpu.max_jobs, 48);
    assert!((c.cpu.crowded - 0.25).abs() < f64::EPSILON);

    assert_eq!(c.memory.mode, MemoryMode::Hold);
    assert_eq!(c.disk.blocked, 8);
    assert!((c.disk.full - 0.10).abs() < f64::EPSILON);
    assert_eq!(c.disk.heavy_gap, Duration::from_secs(10));
    assert_eq!(c.memory.desktop_cushion, 4_509_715_660);
    assert_eq!(c.memory.growth_horizon, Duration::from_secs(5));
    assert_eq!(c.memory.sample_interval, Duration::from_millis(250));
    assert_eq!(c.memory.idle_sample_interval, Duration::from_secs(1));
    assert_eq!(c.memory.startup_settle, Duration::from_secs(2));
    assert_eq!(c.memory.large_cutoff, 8_375_186_227);
    assert_eq!(c.memory.unknown_estimate, 4_509_715_660);
    assert_eq!(c.memory.estimate_percentile, 95);
    assert!((c.memory.estimate_margin - 0.15).abs() < f64::EPSILON);
    assert_eq!(c.memory.estimate_margin_min, 268_435_456);
    assert_eq!(c.memory.history_runs, 100);
    assert_eq!(c.memory.min_runs_for_tail, 40);
    assert!((c.memory.cap_margin - 0.25).abs() < f64::EPSILON);
    assert_eq!(c.memory.cap_margin_min, 536_870_912);
    assert!((c.memory.retry_factor - 1.25).abs() < f64::EPSILON);
    assert_eq!(c.memory.cap_retries, 1);
    assert_eq!(c.memory.unstated_ceiling, Some(36 << 30));

    assert_eq!(c.pressure.window, Duration::from_secs(2));
    assert!((c.pressure.pause_some - 0.05).abs() < f64::EPSILON);
    assert!((c.pressure.urgent_full - 0.02).abs() < f64::EPSILON);
    assert!((c.pressure.stop_some - 0.10).abs() < f64::EPSILON);
    assert_eq!(c.pressure.stop_windows, 2);
    assert!((c.pressure.resume_some - 0.02).abs() < f64::EPSILON);
    assert_eq!(c.pressure.resume_windows, 2);

    assert_eq!(c.queue.backfill_age_limit, Duration::from_secs(600));
    assert_eq!(c.queue.client_grace, Duration::from_secs(30));
    assert_eq!(c.queue.ready_hold, Duration::from_secs(120));
    assert_eq!(c.queue.result_retention, Duration::from_secs(86_400));
    assert_eq!(c.queue.max_requeues, 3);

    assert_eq!(c.profile.default, "desk");
    assert_eq!(
        c.profiles.keys().map(String::as_str).collect::<Vec<_>>(),
        ["desk", "gaming", "server"]
    );
    let desk = c.profile("desk").unwrap();
    assert_eq!(desk.keep_cpus.to_string(), "");
    assert!((desk.cpu - 30.0).abs() < f64::EPSILON);
    assert_eq!(desk.margin, 4_509_715_660);
    assert_eq!(desk.new_work, NewWork::Start);
    assert_eq!(desk.priority, BTreeMap::new());

    assert!(c.dashboard.enabled);
    assert_eq!(
        c.dashboard.listen,
        SocketAddr::from((Ipv4Addr::LOCALHOST, 7461))
    );
    assert_eq!(c.dashboard.lan, None);
    assert_eq!(c.dashboard.token_file, state_dir.join("dashboard.token"));
    assert_eq!(c.ports.range, 20_000..=29_999);
    assert_eq!(c.resources.setup_timeout, Duration::from_secs(300));
    assert_eq!(c.resources.teardown_timeout, Duration::from_secs(120));
    assert_eq!(c.resources.idle_teardown, Duration::from_secs(600));
    assert_eq!(c.gate.shard_target, Duration::from_secs(60));
    assert_eq!(c.gate.max_shards, 64);
    assert_eq!(c.gate.unknown_unit_duration, Duration::from_secs(5));
    assert_eq!(c.gate.default_timeout, Duration::from_secs(1800));
    assert_eq!(c.gate.guard, Guard::Report);
    assert_eq!(c.gate.guard_max_units, 32);
    assert_eq!(c.gate.prove_runs, 3);
    assert_eq!(c.stop.grace, Duration::from_secs(10));
    assert_eq!(c.sampler.history_interval, Duration::from_secs(60));
    assert_eq!(c.sampler.rotate_bytes, 67_108_864);
    assert_eq!(c.enforcement.mode, EnforcementMode::Auto);
    assert_eq!(c.enforcement.recheck, Duration::from_secs(30));
    assert_eq!(c.enforcement.conflicts, Vec::new());
    assert!(c.route.enabled);
    assert_eq!(c.route.heavy, Vec::<String>::new());
    assert_eq!(c.route.extra, Vec::<String>::new());
    assert_eq!(c.route.skip, Vec::<String>::new());
    assert_eq!(c.client.pass_env, Vec::<String>::new());
    assert_eq!(c.dashboard.hosts, Vec::<String>::new());
    assert_eq!(c.logs.max_bytes, Some(1 << 30));
    assert!((c.pressure.resume_full - 0.01).abs() < f64::EPSILON);
}

#[test]
fn built_in_totals_scale_with_the_host() {
    const GIB: u64 = 1 << 30;
    for (threads, ram, free, desk, gaming, server) in [
        (8, 16, 1, (7.0, 14 * GIB), (2.0, 4 * GIB), (8.0, 15 * GIB)),
        (
            32,
            64,
            2,
            (30.0, 63_909_113_365),
            (8.0, 16 * GIB),
            (32.0, 66_314_295_051),
        ),
        (
            128,
            512,
            8,
            (120.0, 511_272_906_916),
            (32.0, 128 * GIB),
            (128.0, 530_514_360_402),
        ),
        (1, 2, 0, (1.0, 1792 << 20), (1.0, GIB), (1.0, 1920 << 20)),
    ] {
        let config = MachineConfig::resolve(None, host(threads, ram * GIB)).unwrap();
        for (name, totals, stated, kept, policy) in [
            ("desk", desk, false, free, NewWork::Start),
            ("gaming", gaming, true, free, NewWork::HoldHeavy),
            ("server", server, true, 0, NewWork::Start),
        ] {
            let p = &config.profiles[name];
            assert_eq!(
                (p.cpu, p.memory, p.cpu_stated, p.keep_free_cpu, p.new_work),
                (totals.0, totals.1, stated, kept, policy),
                "{name}, {threads} threads"
            );
        }
        assert_eq!(config.memory.heavy, ram * GIB / 64);
    }
}

#[test]
fn old_keys_and_overrides_resolve_per_profile() {
    let raw = "[cpu]\nheadroom_threads = 3\n[profiles.gaming]\nmax_threads = 7.5\nmargin = '2GiB'\nnew_work = 'start'\n[profiles.server]\nmemory = '12GiB'\ncpu = 'auto'\n[profiles.work]\nkeep_free = {cpu=5, memory='1GiB'}\n";
    let c = MachineConfig::resolve(Some(raw), host(32, 64 << 30)).unwrap();
    let gaming = &c.profiles["gaming"];
    assert_eq!(
        (gaming.cpu, gaming.memory, gaming.margin, gaming.new_work),
        (7.5, 16 << 30, 2 << 30, NewWork::Start)
    );
    for name in ["desk", "gaming", "server"] {
        assert_eq!(c.profiles[name].keep_free_cpu, 3);
    }
    let server = &c.profiles["server"];
    assert_eq!(
        (server.cpu, server.memory, server.cpu_stated),
        (29.0, 12 << 30, false)
    );
    let work = &c.profiles["work"];
    assert_eq!((work.cpu, work.memory), (27.0, 63 << 30));
    let printed = c.to_toml();
    for key in ["max_threads", "headroom_threads", "\nmargin ="] {
        assert!(!printed.contains(key), "{printed}");
    }
    let table: toml::Value = toml::from_str(&printed).unwrap();
    let p = &table["profiles"]["gaming"];
    assert_eq!(p["cpu"].as_float(), Some(7.5));
    assert_eq!(p["memory"].as_str(), Some("16GiB"));
    assert_eq!(p["keep_free"]["cpu"].as_integer(), Some(3));
    assert_eq!(p["keep_free"]["memory"].as_str(), Some("2GiB"));
}

#[test]
fn old_keys_alone_and_percentage_floors_work_for_defined_profiles() {
    let old = "[cpu]\nheadroom_threads=3\n[profiles.server]\nmax_threads=12\nmargin='4GiB'\n";
    let c = MachineConfig::resolve(Some(old), host(32, 64 << 30)).unwrap();
    let p = &c.profiles["server"];
    assert_eq!(
        (p.cpu, p.cpu_stated, p.memory, p.keep_free_cpu, p.margin),
        (12.0, true, 60 << 30, 3, 4 << 30)
    );
    let legacy_auto =
        MachineConfig::resolve(Some("[cpu]\nheadroom_threads='auto'"), host(32, 64 << 30)).unwrap();
    assert_eq!(legacy_auto.profiles["server"].keep_free_cpu, 2);
    for (value, cpu, memory) in [
        ("0.5%", 1.0, 1 << 30),
        ("12.5%", 4.0, 8 << 30),
        ("100%", 32.0, 64 << 30),
    ] {
        let raw = format!("[profiles.work]\ncpu='{value}'\nmemory='{value}'");
        let c = MachineConfig::resolve(Some(&raw), host(32, 64 << 30)).unwrap();
        let p = &c.profiles["work"];
        assert_eq!((p.cpu, p.memory, p.cpu_stated), (cpu, memory, true));
    }
}

#[test]
fn only_legacy_max_threads_can_set_a_zero_cpu_limit() {
    let facts = host(8, 16 << 30);
    let raw = "[profiles.desk]\nmax_threads = 0\n[profiles.quiet]\n";
    let config = MachineConfig::resolve(Some(raw), &facts).unwrap();
    let printed = config.to_toml();
    let reloaded = MachineConfig::resolve(Some(&printed), &facts).unwrap();
    for name in ["desk", "quiet"] {
        let profile = &config.profiles[name];
        assert_eq!((profile.cpu, profile.cpu_stated), (0.0, true));
        assert_eq!(&reloaded.profiles[name], profile);
    }
    for invalid in [
        "cpu = 0",
        "cpu = 0.0",
        "max_threads = -1",
        "max_threads = '0%'",
    ] {
        let raw = format!("[profiles.desk]\n{invalid}");
        let error = MachineConfig::resolve(Some(&raw), &facts).unwrap_err();
        assert_eq!(error.line(), 2, "{invalid}");
        assert!(error.to_string().contains("positive number"), "{error}");
    }
}

#[test]
fn conflicting_profile_keys_name_both_and_the_second_line() {
    for (first, second, a, b) in [
        ("max_threads = 3", "cpu = 4", "max_threads", "cpu"),
        ("cpu = 4", "max_threads = 3", "max_threads", "cpu"),
        (
            "margin = 5",
            "keep_free = {memory = 6}",
            "margin",
            "keep_free.memory",
        ),
        (
            "keep_free.memory = 6",
            "margin = 5",
            "margin",
            "keep_free.memory",
        ),
    ] {
        let err = MachineConfig::resolve(
            Some(&format!("[profiles.desk]\n{first}\n{second}")),
            host(8, 16 << 30),
        )
        .unwrap_err();
        assert_eq!(err.line(), 3, "{err}");
        for key in [a, b] {
            assert!(err.to_string().contains(key), "{err}");
        }
    }
}

#[test]
fn invalid_totals_explain_the_forms() {
    for (key, form) in [("cpu", "number"), ("memory", "size")] {
        for bad in [
            "0", "-1", "'0%'", "'-5%'", "'101%'", "'lots'", "nan", "inf", "true",
        ] {
            let raw = format!("[profiles.desk]\n{key} = {bad}");
            let err = MachineConfig::resolve(Some(&raw), host(32, 64 << 30)).unwrap_err();
            assert_eq!(err.line(), 2, "{raw} {err}");
            for word in [key, form, "100%", "auto"] {
                assert!(err.to_string().contains(word), "{err}");
            }
        }
    }
}

const PUBLISHED_DEFAULTS: &str = r#"
[cpu]
window = "1s"
start_charge = "1s"
max_jobs = "auto"
crowded = "25%"

[memory]
mode = "hold"
desktop_cushion = "auto"
growth_horizon = "5s"
sample_interval = "250ms"
idle_sample_interval = "1s"
startup_settle = "2s"
large_cutoff = "auto"
unknown_estimate = "auto"
estimate_percentile = 95
estimate_margin = "15%"
estimate_margin_min = "256MiB"
history_runs = 100
min_runs_for_tail = 40
cap_margin = "25%"
cap_margin_min = "512MiB"
retry_factor = 1.25
cap_retries = 1
unstated_ceiling = "36GiB"

[pressure]
window = "2s"
pause_some = "5%"
urgent_full = "2%"
stop_some = "10%"
stop_windows = 2
resume_some = "2%"
resume_full = "1%"
resume_windows = 2

[disk]
blocked = "auto"
full = "10%"
heavy_gap = "10s"

[queue]
backfill_age_limit = "10m"
client_grace = "30s"
ready_hold = "2m"
result_retention = "24h"
max_requeues = 3

[profile]
default = "desk"

[profiles.desk]
keep_cpus = ""
cpu = "auto"
memory = "auto"
keep_free = { cpu = "auto", memory = "auto" }
new_work = "start"
priority = {}

[dashboard]
enabled = true
listen = "127.0.0.1:7461" # // airspace-lint: allow fixed-port parsed, never bound
lan = ""
token_file = "auto"
hosts = []

[ports]
range = "20000-29999"

[resources]
setup_timeout = "5m"
teardown_timeout = "2m"
idle_teardown = "10m"

[gate]
shard_target = "60s"
max_shards = "auto"
unknown_unit_duration = "5s"
default_timeout = "30m"
guard = "report"
guard_max_units = 32
prove_runs = 3

[stop]
grace = "10s"

[sampler]
history_interval = "60s"
rotate_bytes = "64MiB"

[enforcement]
mode = "auto"
recheck = "30s"
conflicts = []

[route]
enabled = true
heavy = []
extra = []
skip = []

[client]
pass_env = []

[logs]
max_bytes = "1GiB"
"#;

#[test]
fn disk_limits_follow_the_machine_or_the_file() {
    let resolve = |text: &str, threads| {
        MachineConfig::resolve_with_state_dir(
            Some(text),
            &host(threads, 60 << 30),
            Path::new("/state"),
        )
    };
    for (threads, blocked) in [(1, 4), (31, 8), (32, 8), (64, 16)] {
        let config = resolve("disk.blocked='auto'", threads).unwrap();
        assert_eq!(config.disk.blocked, blocked);
    }
    let config = resolve("disk.blocked=5\ndisk.full='13%'\ndisk.heavy_gap='5s'", 32).unwrap();
    assert_eq!(config.disk.blocked, 5);
    assert!((config.disk.full - 0.13).abs() < f64::EPSILON);
    assert_eq!(config.disk.heavy_gap, Duration::from_secs(5));
    for bad in [
        "disk.blocked=0",
        "disk.full='0%'",
        "disk.full='101%'",
        "disk.heavy_gap='soon'",
    ] {
        assert!(resolve(bad, 32).is_err(), "{bad}");
    }
}

#[test]
fn the_most_jobs_at_once_follows_the_threads_and_is_never_zero() {
    let most = |threads, raw: &str| {
        MachineConfig::resolve(Some(raw), host(threads, 60 << 30)).map(|c| c.cpu.max_jobs)
    };
    for (threads, jobs) in [(1, 4), (2, 4), (3, 4), (4, 6), (5, 7), (8, 12), (32, 48)] {
        assert_eq!(most(threads, "").unwrap(), jobs, "{threads} threads");
    }
    assert_eq!(most(32, "[cpu]\nmax_jobs = 1\n").unwrap(), 1);
    assert!(most(32, "[cpu]\nmax_jobs = 0\n").is_err());
}

#[test]
fn a_stated_window_or_start_charge_is_kept_and_the_charge_covers_the_window() {
    for (raw, window, start_charge) in [
        ("[cpu]\nwindow = '10s'\n", 10, 10),
        ("[cpu]\nstart_charge = '10s'\n", 1, 10),
        ("[cpu]\nwindow = '3s'\nstart_charge = '7s'\n", 3, 7),
        ("[cpu]\nwindow = '3s'\nstart_charge = '2s'\n", 3, 2),
    ] {
        let config = MachineConfig::resolve(Some(raw), host(32, 60 << 30)).unwrap();
        assert_eq!(config.cpu.window, Duration::from_secs(window), "{raw}");
        assert_eq!(
            config.cpu.start_charge,
            Duration::from_secs(start_charge),
            "{raw}"
        );
    }
}

#[test]
fn the_ceiling_takes_a_size_or_off_and_round_trips() {
    let facts = host(32, 60 << 30);
    for (value, expected) in [("\"12GiB\"", Some(12 << 30)), ("\"off\"", None)] {
        let raw = format!("[memory]\nunstated_ceiling = {value}\n");
        let config = MachineConfig::resolve(Some(&raw), facts.clone()).unwrap();
        assert_eq!(config.memory.unstated_ceiling, expected);
        let rendered = MachineConfig::resolve(Some(&config.to_toml()), facts.clone()).unwrap();
        assert_eq!(rendered.memory.unstated_ceiling, expected);
    }
    for value in ["0", "\"0GiB\"", "\"none\""] {
        let raw = format!("[memory]\nunstated_ceiling = {value}\n");
        assert!(
            MachineConfig::resolve(Some(&raw), facts.clone()).is_err(),
            "{value}"
        );
    }
}

#[test]
fn default_config_round_trips_through_toml() {
    let defaults = MachineConfig::resolve_with_state_dir(
        None,
        &host(32, 60 << 30),
        Path::new("/state/original"),
    )
    .unwrap();
    let rendered = defaults.to_toml();
    let reparsed = MachineConfig::resolve_with_state_dir(
        Some(&rendered),
        &host(8, 20 << 30),
        Path::new("/state/other"),
    )
    .unwrap();
    assert_eq!(reparsed.to_toml(), rendered);
    assert!(!defaults.profiles["desk"].cpu_stated);
    assert!(reparsed.profiles["desk"].cpu_stated);
    let mut expected = defaults;
    expected.cpu.headroom_threads = 1;
    expected.profiles.get_mut("desk").unwrap().cpu_stated = true;
    assert_eq!(reparsed, expected);
}

#[test]
fn rendered_default_config_contains_every_documented_key() {
    let facts = host(32, 60 << 30);
    let config = MachineConfig::resolve_with_state_dir(None, &facts, Path::new("/state")).unwrap();
    let rendered = toml::from_str(&config.to_toml()).unwrap();
    let documented = toml::from_str(PUBLISHED_DEFAULTS).unwrap();
    assert_documented_keys(&documented, &rendered, "machine");
}

fn assert_documented_keys(documented: &toml::Value, rendered: &toml::Value, path: &str) {
    if let Some(table) = documented.as_table() {
        for (key, value) in table {
            let path = format!("{path}.{key}");
            let child = rendered
                .get(key)
                .unwrap_or_else(|| panic!("missing documented key {path}"));
            assert_documented_keys(value, child, &path);
        }
    } else if let Some(array) = documented.as_array() {
        for (index, value) in array.iter().enumerate() {
            let path = format!("{path}[{index}]");
            let child = rendered
                .get(index)
                .unwrap_or_else(|| panic!("missing documented entry {path}"));
            assert_documented_keys(value, child, &path);
        }
    }
}

#[test]
fn fully_overridden_config_round_trips_through_toml() {
    let input = r#"
[cpu]
headroom_threads = 4
window = "7s"
start_charge = "1500ms"
max_jobs = 20
crowded = "12.5%"

[memory]
mode = "enforce"
desktop_cushion = "3GiB"
growth_horizon = "8s"
sample_interval = "125ms"
idle_sample_interval = "750ms"
startup_settle = "4s"
large_cutoff = "6GiB"
unknown_estimate = "1536MiB"
estimate_percentile = 90
estimate_margin = "12.5%"
estimate_margin_min = "192MiB"
history_runs = 80
min_runs_for_tail = 24
cap_margin = "37.5%"
cap_margin_min = "768MiB"
retry_factor = 1.5
cap_retries = 2

[pressure]
window = "3s"
pause_some = "6.25%"
urgent_full = "3.125%"
stop_some = "18.75%"
stop_windows = 4
resume_some = "1.5625%"
resume_windows = 3

[queue]
backfill_age_limit = "8m"
client_grace = "20s"
ready_hold = "90s"
result_retention = "12h"
max_requeues = 5

[profile]
default = "gaming"

[profiles.desk]
keep_cpus = "0-1"
max_threads = 24
margin = "5GiB"
new_work = "hold-heavy"
priority = { "team.tools" = "low" }

[profiles.gaming]
keep_cpus = "0-7,16-23"
max_threads = 12
margin = "8GiB"
new_work = "hold-all"
priority = { "team.tools" = "high" }

[dashboard]
enabled = false
listen = "[::1]:8541" # // airspace-lint: allow fixed-port parsed, never bound
lan = "192.168.1.20:8541"
token_file = "/state/custom token"

[ports]
range = "31000-31999"

[resources]
setup_timeout = "6m"
teardown_timeout = "3m"
idle_teardown = "12m"

[gate]
shard_target = "45s"
max_shards = 20
unknown_unit_duration = "7s"
default_timeout = "40m"
guard = "write"
guard_max_units = 20
prove_runs = 4

[stop]
grace = "15s"

[sampler]
history_interval = "45s"
rotate_bytes = "80MiB"

[enforcement]
mode = "advisory"
recheck = "45s"
conflicts = [{ name = "local-scheduler", socket = "/state/local.sock" }]

[route]
enabled = false
heavy = ["cargo test", "cargo build"]
"#;
    let facts = host(32, 60 << 30);
    let state_dir = Path::new("/state");
    let config = MachineConfig::resolve_with_state_dir(Some(input), &facts, state_dir).unwrap();
    let rendered = config.to_toml();
    let reparsed =
        MachineConfig::resolve_with_state_dir(Some(&rendered), &facts, state_dir).unwrap();
    assert_eq!(reparsed.to_toml(), rendered);
    let mut expected = config;
    expected.cpu.headroom_threads = 2;
    assert_eq!(reparsed, expected);
}

#[test]
fn overridden_lists_limits_and_the_full_stall_share_round_trip() {
    let input = r#"
[pressure]
resume_full = "0.78125%"

[dashboard]
hosts = ["desk.lan", "desk.lan:8541"]

[route]
extra = ["make check"]
skip = ["cargo build"]

[client]
pass_env = ["CARGO_HOME", "MY_AIRSPACE_DIR", "airspace_lower"]

[logs]
max_bytes = "80MiB"
"#;
    let facts = host(32, 60 << 30);
    let config = MachineConfig::resolve(Some(input), &facts).unwrap();
    assert!((config.pressure.resume_full - 0.007_812_5).abs() < f64::EPSILON);
    assert_eq!(config.dashboard.hosts, ["desk.lan", "desk.lan:8541"]);
    assert_eq!(config.route.extra, ["make check"]);
    assert_eq!(config.route.skip, ["cargo build"]);
    assert_eq!(
        config.client.pass_env,
        ["CARGO_HOME", "MY_AIRSPACE_DIR", "airspace_lower"]
    );
    assert_eq!(config.logs.max_bytes, Some(80 << 20));
    let reparsed = MachineConfig::resolve(Some(&config.to_toml()), &facts).unwrap();
    assert_eq!(reparsed.to_toml(), config.to_toml());
    let mut expected = config;
    expected.profiles.get_mut("desk").unwrap().cpu_stated = true;
    assert_eq!(reparsed, expected);
}

#[test]
fn automatically_computed_defaults_follow_host_capacity() {
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    for (threads, ram_gib, headroom, cushion, cutoff, unknown, ceiling, shards) in [
        (1, 4, 0, 512 * MIB, GIB, 512 * MIB, 2_576_980_377, 2),
        (2, 4, 1, 512 * MIB, GIB, 512 * MIB, 2_576_980_377, 4),
        (8, 8, 1, GIB, 2 * GIB, GIB, 5_153_960_755, 16),
        (
            16,
            16,
            1,
            2 * GIB,
            4 * GIB,
            1_202_590_842,
            10_307_921_510,
            32,
        ),
        (8, 20, 1, 2 * GIB, 4 * GIB, 1_503_238_553, 12 * GIB, 16),
        (
            32,
            60,
            2,
            4_509_715_660,
            8_375_186_227,
            4_509_715_660,
            36 * GIB,
            64,
        ),
        (
            48,
            100,
            3,
            7_516_192_768,
            13_958_643_712,
            7_516_192_768,
            60 * GIB,
            96,
        ),
    ] {
        let facts = host(threads, ram_gib << 30);
        let defaults = MachineConfig::resolve(None, &facts).unwrap();
        // The ceiling has no `auto` spelling, so the published file leaves it to the host.
        let published = PUBLISHED_DEFAULTS.replace("unstated_ceiling = \"36GiB\"\n", "");
        let explicit = MachineConfig::resolve(Some(&published), &facts).unwrap();
        assert_eq!(explicit, defaults);
        assert_eq!(defaults.cpu.headroom_threads, headroom);
        assert_eq!(defaults.memory.desktop_cushion, cushion);
        assert_eq!(defaults.memory.large_cutoff, cutoff);
        assert_eq!(defaults.memory.unknown_estimate, unknown);
        assert_eq!(defaults.memory.unstated_ceiling, Some(ceiling));
        assert_eq!(defaults.gate.max_shards, shards);
        let desk = defaults.profile("desk").unwrap();
        assert!((desk.cpu - f64::from(threads - headroom)).abs() < f64::EPSILON);
        assert_eq!(desk.margin, cushion);
    }
}

#[test]
fn automatic_token_path_uses_the_state_directory() {
    let facts = host(32, 64_424_509_440);
    for input in [None, Some("[dashboard]\ntoken_file = 'auto'")] {
        let config =
            MachineConfig::resolve_with_state_dir(input, &facts, Path::new("/state/airspace"))
                .unwrap();
        assert_eq!(
            config.dashboard.token_file,
            Path::new("/state/airspace/dashboard.token")
        );
    }
}

#[test]
fn few_threads_keep_one_usable_and_zero_threads_do_not_underflow() {
    for (threads, headroom, usable) in [
        (0, 0, 0),
        (1, 0, 1),
        (2, 1, 1),
        (15, 1, 14),
        (16, 1, 15),
        (31, 1, 30),
        (32, 2, 30),
    ] {
        let config = MachineConfig::resolve(None, host(threads, 16 << 30)).unwrap();
        assert_eq!(config.cpu.headroom_threads, headroom, "{threads} threads");
        assert!((config.profile("desk").unwrap().cpu - f64::from(usable)).abs() < f64::EPSILON);
    }
}

#[test]
fn list_settings_refuse_unusable_names_and_say_which_key() {
    for (table, key, value) in [
        ("client", "pass_env", r#"[""]"#),
        ("client", "pass_env", r#"["HOME", "A=hunter2"]"#),
        ("client", "pass_env", r#"["AIRSPACE_SOCKET"]"#),
        ("client", "pass_env", r#"["AIRSPACE_"]"#),
        ("route", "extra", r#"["make", ""]"#),
        ("route", "skip", r#"[""]"#),
        ("dashboard", "hosts", r#"[""]"#),
    ] {
        let raw = format!("[{table}]\n{key} = {value}\n");
        let error = MachineConfig::resolve(Some(&raw), host(32, 60 << 30)).unwrap_err();
        assert_eq!(error.line(), 2, "{error}");
        assert!(
            error.to_string().contains(&format!("{table}.{key}:")),
            "{raw}: {error}"
        );
        assert!(!error.to_string().contains("hunter2"), "{error}");
    }
}

#[test]
fn the_log_cap_takes_a_size_or_off_and_round_trips() {
    let facts = host(32, 60 << 30);
    for (value, expected) in [
        ("\"12MiB\"", Some(12 << 20)),
        ("4096", Some(4096)),
        ("\"off\"", None),
    ] {
        let raw = format!("[logs]\nmax_bytes = {value}\n");
        let config = MachineConfig::resolve(Some(&raw), facts.clone()).unwrap();
        assert_eq!(config.logs.max_bytes, expected);
        let rendered = MachineConfig::resolve(Some(&config.to_toml()), facts.clone()).unwrap();
        assert_eq!(rendered.logs.max_bytes, expected);
    }
    for value in ["0", "\"none\""] {
        let raw = format!("[logs]\nmax_bytes = {value}\n");
        let error = MachineConfig::resolve(Some(&raw), facts.clone()).unwrap_err();
        assert!(error.to_string().contains("max_bytes"), "{value}: {error}");
    }
}

#[test]
fn gaming_resolves_with_only_one_dial_and_inherits_resolved_desk() {
    let before_desk = r#"
[profiles.gaming]
max_threads = 12
[profiles.desk]
keep_free.cpu = 4
margin = "3GiB"
"#;
    for (input, keep_free_cpu, margin) in [
        ("[profiles.gaming]\nmax_threads = 12", 2, 4_509_715_660),
        (before_desk, 4, 3 << 30),
    ] {
        let config = MachineConfig::resolve(Some(input), host(32, 60 << 30)).unwrap();
        let gaming = config.profile("gaming").unwrap();
        assert!((gaming.cpu - 12.0).abs() < f64::EPSILON);
        assert_eq!(gaming.keep_free_cpu, keep_free_cpu);
        assert_eq!(gaming.margin, margin);
        assert_eq!(gaming.new_work, NewWork::HoldHeavy);
    }
}

#[test]
fn quiet_resolves_with_only_one_dial_and_inherits_resolved_desk() {
    let before_desk = r#"
[profiles.quiet]
max_threads = 12
[profiles.desk]
keep_cpus = "0-1"
margin = "3GiB"
new_work = "hold-all"
priority = { dp = "high" }
"#;
    let defaults = MachineConfig::resolve(
        Some("[profiles.quiet]\nmax_threads = 12"),
        host(32, 64_424_509_440),
    )
    .unwrap();
    let configured = MachineConfig::resolve(Some(before_desk), host(32, 64_424_509_440)).unwrap();
    for (config, cpus, margin, new_work, priority) in [
        (defaults, "", 4_509_715_660, NewWork::Start, BTreeMap::new()),
        (
            configured,
            "0-1",
            3_221_225_472,
            NewWork::HoldAll,
            BTreeMap::from([("dp".to_owned(), Priority::High)]),
        ),
    ] {
        let quiet = config.profile("quiet").unwrap();
        assert!((quiet.cpu - 12.0).abs() < f64::EPSILON);
        assert_eq!(quiet.keep_cpus.to_string(), cpus);
        assert_eq!(quiet.margin, margin);
        assert_eq!(quiet.new_work, new_work);
        assert_eq!(quiet.priority, priority);
    }
}

#[test]
fn gaming_example_uses_overrides_and_inherits_omitted_values() {
    let input = r#"
[profile]
default = "gaming"
[profiles.gaming]
keep_cpus = "0-7,16-23"
max_threads = 12
margin = "8GiB"
"#;
    let c = MachineConfig::resolve(Some(input), host(32, 64_424_509_440)).unwrap();
    assert_eq!(c.profile.default, "gaming");
    let gaming = c.profile("gaming").unwrap();
    assert_eq!(gaming.keep_cpus.to_string(), "0-7,16-23");
    assert_eq!(gaming.keep_cpus.count(), 16);
    assert!((gaming.cpu - 12.0).abs() < f64::EPSILON);
    assert_eq!(gaming.margin, 8_589_934_592);
    assert_eq!(gaming.new_work, NewWork::HoldHeavy);
    assert_eq!(gaming.priority, BTreeMap::new());

    let configured = MachineConfig::resolve(
        Some(&format!(
            "{input}new_work = \"hold-heavy\"\npriority = {{ webapp = \"low\" }}"
        )),
        host(32, 64_424_509_440),
    )
    .unwrap();
    let gaming = configured.profile("gaming").unwrap();
    assert_eq!(gaming.new_work, NewWork::HoldHeavy);
    assert_eq!(
        gaming.priority,
        BTreeMap::from([("webapp".into(), Priority::Low)])
    );
}

#[test]
fn profile_without_a_thread_dial_inherits_desk_and_empty_priority_clears_it() {
    let input = r#"
[profiles.desk]
max_threads = 21
priority = { dp = "high" }

[profiles.quiet]
priority = {}
"#;
    let config = MachineConfig::resolve(Some(input), host(32, 64_424_509_440)).unwrap();
    let desk = config.profile("desk").unwrap();
    let quiet = config.profile("quiet").unwrap();
    assert!((desk.cpu - 21.0).abs() < f64::EPSILON);
    assert_eq!(desk.priority["dp"], Priority::High);
    assert!((quiet.cpu - 21.0).abs() < f64::EPSILON);
    assert_eq!(quiet.priority, BTreeMap::new());
}

#[test]
fn explicit_values_and_auto_references_resolve() {
    let input = r#"
[cpu]
headroom_threads = 3
[memory]
desktop_cushion = "3GiB"
[dashboard]
enabled = false
listen = "[::1]:80" # // airspace-lint: allow fixed-port parsed, never bound
lan = "192.168.1.20:7461"
token_file = "/state/token"
[enforcement]
conflicts = []
[gate]
max_shards = 7
[profiles.other]
max_threads = "auto"
margin = "auto"
priority = {}
"#;
    let c = MachineConfig::resolve(Some(input), host(32, 64_424_509_440)).unwrap();
    assert!((c.profile("other").unwrap().cpu - 29.0).abs() < f64::EPSILON);
    assert_eq!(c.profile("other").unwrap().margin, 3_221_225_472);
    assert!(!c.dashboard.enabled);
    assert_eq!(
        c.dashboard.listen,
        "[::1]:80".parse::<SocketAddr>().unwrap()
    );
    assert_eq!(
        c.dashboard.lan,
        Some(SocketAddr::from(([192, 168, 1, 20], 7461)))
    );
    assert_eq!(c.dashboard.token_file, Path::new("/state/token"));
    assert_eq!(c.enforcement.conflicts, Vec::new());
    assert_eq!(c.gate.max_shards, 7);
}

#[test]
fn config_errors_name_the_unknown_key_and_its_line() {
    for (input, key, line) in [
        ("sudden = 1\n", "sudden", 1),
        ("[profile]\ndefualt = 'desk'\n", "defualt", 2),
        (
            "# start\n\n[cpu]\nwindow = '5s'\nwidnow = '5s'\n",
            "widnow",
            5,
        ),
        (
            "[profiles.gaming]\nmax_threads = 12\nboost = 'auto'\n",
            "boost",
            3,
        ),
        ("[profiles.desk]\n# comment\nboost = 1\n", "boost", 3),
        (
            "[[enforcement.conflicts]]\nname = 'old'\nsocket = '/socket'\nunknown = true\n",
            "unknown",
            4,
        ),
    ] {
        let error = MachineConfig::resolve(Some(input), host(32, 64_424_509_440)).unwrap_err();
        assert_eq!(error.line(), line, "{error}");
        assert!(
            error
                .to_string()
                .contains(&format!("unknown field `{key}`")),
            "{error}"
        );
    }
}

#[test]
fn config_rejects_malformed_and_invalid_known_values() {
    for (input, key) in [
        ("[cpu\n", "cpu"),
        ("[cpu]\nheadroom_threads = -1\n", "headroom_threads"),
        ("[memory]\ndesktop_cushion = '3GB'\n", "desktop_cushion"),
        ("[memory]\nmode = 'other'\n", "mode"),
        ("[pressure]\npause_some = '101%'\n", "pause_some"),
        ("[pressure]\nresume_full = '101%'\n", "resume_full"),
        ("[profile]\ndefault = 'unknown'\n", "unknown"),
        ("[profiles.gaming]\nkeep_cpus = '4-2'\n", "keep_cpus"),
        ("[profiles.gaming]\nnew_work = 'stop'\n", "new_work"),
        ("[profiles.gaming.priority]\ndp = 'higher'\n", "higher"),
        ("[ports]\nrange = '29999-20000'\n", "range"),
        ("[dashboard]\nlisten = '127.0.0.1'\n", "listen"),
        ("[cpu]\nwindow = 'tomorrow'\n", "window"),
    ] {
        let error = MachineConfig::resolve(Some(input), host(32, 64_424_509_440)).unwrap_err();
        assert!(error.to_string().contains(key), "{error}");
    }
}

mod workspace {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::Path;

    use toml::{Table, Value};

    const PACKAGES: &[(&str, &str, &str)] = &[
        ("airspace-build", "", "tempfile"),
        (
            "airspace-decl",
            "airspace-model blake3 globset serde toml toml_edit",
            "proptest tempfile",
        ),
        (
            "airspace-engine",
            "airspace-decl airspace-gate airspace-host airspace-lint airspace-memory airspace-model \
             airspace-proto airspace-provision airspace-sched airspace-store jiff rustix serde \
             serde_json",
            "tempfile",
        ),
        (
            "airspace-gate",
            "airspace-decl airspace-model",
            "proptest tempfile",
        ),
        (
            "airspace-host",
            "airspace-model blake3 jiff libc rustix serde serde_json",
            "tempfile",
        ),
        ("airspace-lint", "airspace-proto globset", "tempfile"),
        ("airspace-memory", "airspace-model", ""),
        ("airspace-model", "jiff serde toml", "proptest"),
        ("airspace-proto", "blake3 serde serde_json", ""),
        (
            "airspace-provision",
            "airspace-decl airspace-model",
            "tempfile",
        ),
        ("airspace-sched", "airspace-model", "proptest"),
        (
            "airspace-server",
            "airspace-build airspace-engine airspace-host airspace-model airspace-proto airspace-store rustix",
            "airspace-decl jiff serde_json tempfile",
        ),
        (
            "airspace-store",
            "airspace-model airspace-proto jiff quick-xml rustix serde serde_json",
            "tempfile",
        ),
        ("airspace-term", "airspace-proto", "insta"),
        (
            "airspace-web",
            "airspace-model airspace-proto airspace-server airspace-store httparse jiff rustix serde serde_json",
            "airspace-decl airspace-engine airspace-host tempfile",
        ),
        (
            "airspaced",
            "airspace-decl airspace-engine airspace-host airspace-model airspace-server \
             airspace-web jiff",
            "rustix serde_json tempfile",
        ),
        (
            "aspc",
            "airspace-build airspace-decl airspace-engine airspace-gate airspace-host airspace-lint \
             airspace-model airspace-proto airspace-sched airspace-store airspace-term clap jiff libc rustix serde serde_json",
            "insta proptest tempfile trycmd",
        ),
    ];

    #[test]
    fn workspace_and_format_settings_match_the_architecture() {
        let root = workspace_root();
        let manifest = read_table(&root.join("Cargo.toml"));
        assert_eq!(
            manifest,
            toml::from_str::<Table>(
                &r#"
[workspace]
resolver = "3"
members = ["crates/*"]

[workspace.package]
version = "@VERSION@"
edition = "2024"
publish = false
rust-version = "1.88"
license = "AGPL-3.0-only"

[workspace.dependencies]
blake3 = "=1.8.7"
serde = { version = "=1.0.230", features = ["derive"] }
serde_json = "=1.0.157"
toml = "=1.2.3"
toml_edit = "=0.25.21"
clap = { version = "=4.6.10", features = ["derive"] }
rustix = "=1.1.6"
globset = "=0.4.22"
jiff = { version = "=1.1.1", features = ["serde"] }
libc = "=0.2.191"
tempfile = "=3.27.0"
insta = "=1.49.0"
proptest = "=1.12.0"
trycmd = "=1.2.1"
httparse = "1.10"
quick-xml = "=0.43.0"

[workspace.lints.clippy]
pedantic = { level = "warn", priority = -1 }
missing_errors_doc = "allow"
missing_panics_doc = "allow"
must_use_candidate = "allow"
"#
                .replace("@VERSION@", env!("CARGO_PKG_VERSION"))
            )
            .unwrap()
        );
        let rustfmt = read_table(&root.join("rustfmt.toml"));
        assert_eq!(
            rustfmt,
            toml::from_str::<Table>(
                r#"
style_edition = "2024"
max_width = 100
newline_style = "Unix"
use_field_init_shorthand = true
use_try_shorthand = true
"#
            )
            .unwrap()
        );
    }

    #[test]
    fn workspace_members_have_their_final_dependencies_and_inherit_lints() {
        let crates = workspace_root().join("crates");
        let directories: BTreeSet<_> = fs::read_dir(&crates)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.path().join("Cargo.toml").is_file())
            .map(|entry| entry.file_name().into_string().unwrap())
            .collect();
        assert_eq!(
            directories
                .iter()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            PACKAGES.iter().map(|&(name, _, _)| name).collect()
        );

        let inherited = toml::from_str::<Value>("workspace = true").unwrap();
        for &(name, runtime, dev) in PACKAGES {
            let manifest = read_table(&crates.join(name).join("Cargo.toml"));
            let package = manifest["package"].as_table().unwrap();
            assert_eq!(package["name"].as_str(), Some(name));
            for key in ["edition", "publish", "rust-version", "version"] {
                assert_eq!(package[key], inherited, "{name} package.{key}");
            }
            assert_eq!(manifest["lints"], inherited, "{name} lints");

            assert_dependencies(&manifest, name, "dependencies", runtime);
            assert_dependencies(&manifest, name, "dev-dependencies", dev);
            assert_dependencies(&manifest, name, "build-dependencies", "");
            assert!(
                manifest.get("target").is_none(),
                "{name} target dependencies"
            );
        }
    }

    #[test]
    fn generated_lockfile_records_every_workspace_package() {
        let path = workspace_root().join("Cargo.lock");
        let text = fs::read_to_string(path).unwrap();
        assert!(text.starts_with("# This file is automatically @generated by Cargo.\n"));
        let lockfile: Table = toml::from_str(&text).unwrap();
        assert_eq!(lockfile["version"].as_integer(), Some(4));
        let local_packages: Vec<_> = lockfile["package"]
            .as_array()
            .unwrap()
            .iter()
            .map(|package| package.as_table().unwrap())
            .filter(|package| !package.contains_key("source"))
            .collect();
        assert_eq!(local_packages.len(), PACKAGES.len());
        for &(name, runtime, dev) in PACKAGES {
            let package = local_packages
                .iter()
                .find(|package| package["name"].as_str() == Some(name))
                .unwrap_or_else(|| panic!("{name} missing from Cargo.lock"));
            assert_eq!(
                package["version"].as_str(),
                Some(env!("CARGO_PKG_VERSION")),
                "{name}"
            );
            let dependencies: BTreeSet<_> = package["dependencies"]
                .as_array()
                .unwrap()
                .iter()
                .map(|dependency| {
                    dependency
                        .as_str()
                        .unwrap()
                        .split_whitespace()
                        .next()
                        .unwrap()
                })
                .collect();
            assert_eq!(
                dependencies,
                runtime
                    .split_whitespace()
                    .chain(dev.split_whitespace())
                    .collect(),
                "{name} Cargo.lock dependencies"
            );
        }
    }

    fn assert_dependencies(manifest: &Table, package: &str, section: &str, expected: &str) {
        let empty = Table::new();
        let actual = manifest
            .get(section)
            .map_or(&empty, |value| value.as_table().unwrap());
        assert_eq!(
            actual.keys().map(String::as_str).collect::<BTreeSet<_>>(),
            expected.split_whitespace().collect(),
            "{package} {section}"
        );
        for (name, dependency) in actual {
            let options = dependency.as_table().unwrap();
            if PACKAGES.iter().any(|&(member, _, _)| member == name) {
                let path = format!("../{name}");
                assert_eq!(options.len(), 1, "{package} {name}: {options:?}");
                assert_eq!(options["path"].as_str(), Some(path.as_str()));
            } else {
                let options_expected = match (package, name.as_str()) {
                    ("airspace-engine", "rustix") => {
                        "workspace = true\nfeatures = ['event', 'fs', 'pipe']"
                    }
                    ("airspace-host", "rustix") => {
                        r#"workspace = true
features = ["event", "fs", "mm", "net", "param", "pipe", "process", "rand", "thread", "time"]"#
                    }
                    ("airspace-server" | "airspaced", "rustix") => {
                        "workspace = true\nfeatures = ['event', 'net', 'process']"
                    }
                    ("airspace-store", "rustix") => "workspace = true\nfeatures = ['fs', 'rand']",
                    ("airspace-web", "rustix") => "workspace = true\nfeatures = ['net']",
                    ("aspc", "rustix") => {
                        "workspace = true\nfeatures = ['event', 'net', 'termios']"
                    }
                    _ => "workspace = true",
                };
                assert_eq!(
                    options,
                    &toml::from_str::<Table>(options_expected).unwrap(),
                    "{package} {name}"
                );
            }
        }
    }

    fn workspace_root() -> &'static Path {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
    }

    fn read_table(path: &Path) -> Table {
        let text =
            fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        toml::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }
}

#[test]
fn a_percentage_of_the_threads_loses_no_processor_to_rounding() {
    for (threads, percent, whole) in [(100, 29, 29), (100, 57, 57), (100, 58, 58), (32, 50, 16)] {
        let share = airspace_model::cpu_share(threads, f64::from(percent) / 100.0);
        assert_eq!(share.floor(), f64::from(whole), "{percent}% of {threads}");
    }
    assert_eq!(airspace_model::cpu_share(10, 0.25).floor(), 2.0);
}
