use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use airspace_model::{
    CounterIds, CpuList, HostSnapshot, IdSource, JobKind, JobSpec, ManifestShard, PressureLine,
    PressureSample, RequestKind, ThreadRange, WaitReason, WallIds, class_key_for, fingerprint,
    format_size, parse_duration, parse_percent, parse_size, parse_until,
};
use jiff::{Timestamp, ZonedDateTime as Zoned};
use proptest::prelude::*;

#[test]
fn size_parsing_uses_binary_units_and_checks_overflow() {
    for (text, expected) in [
        ("0", 0),
        ("512", 512),
        ("0.5KiB", 512),
        ("512MiB", 536_870_912),
        ("1.5GiB", 1_610_612_736),
        ("4.2GiB", 4_509_715_660),
        (" 4 GiB ", 4_294_967_296),
        ("18446744073709551615", u64::MAX),
        ("8G", 8_589_934_592),
        ("8GiB", 8_589_934_592),
        ("2K", 2_048),
        ("3M", 3_145_728),
        ("1.5G", 1_610_612_736),
        (" 4 G ", 4_294_967_296),
        ("2T", 2_199_023_255_552),
        ("2TiB", 2_199_023_255_552),
        ("16777215T", 18_446_742_974_197_923_840),
        ("2Ki", 2_048),
        ("400Mi", 419_430_400),
        ("8Gi", 8_589_934_592),
        ("1.5 Gi", 1_610_612_736),
        ("2Ti", 2_199_023_255_552),
    ] {
        assert_eq!(parse_size(text).unwrap(), expected, "{text}");
    }
    for text in [
        "",
        "-1",
        "KiB",
        "G",
        "8g",
        "8k",
        "8gib",
        "8gi",
        "Gi",
        "m",
        "0.5m",
        "1.2",
        "1.2.3KiB",
        "1e3KiB",
        "18446744073709551616",
        "17179869184GiB",
    ] {
        assert!(parse_size(text).is_err(), "{text}");
    }
    for text in ["1GB", "1 MB", "1.5KB", "1TB"] {
        let error = parse_size(text).unwrap_err().to_string();
        assert!(error.contains("use GiB or G"), "{text}: {error}");
    }
    for text in ["16777216T", "17179869184G", "18446744073709551615K"] {
        assert_eq!(
            parse_size(text).unwrap_err().to_string(),
            "size exceeds the maximum byte count",
            "{text}"
        );
    }
    for (text, bytes, size) in [
        ("400m", "0.4", "400MiB"),
        ("1500m", "1.5", "1500MiB"),
        ("5 m", "0.005", "5MiB"),
        ("2000m", "2", "2000MiB"),
    ] {
        let number = size.trim_end_matches("MiB");
        assert_eq!(
            parse_size(text).unwrap_err().to_string(),
            format!("{number}m means {bytes} bytes in Kubernetes; write {size}"),
            "{text}"
        );
    }
    assert_eq!(format_size(1 << 40), "1024GiB");
    assert_eq!(format_size(0), "0");
    assert_eq!(format_size(1024), "1KiB");
    assert_eq!(format_size(1_610_612_736), "1.5GiB");
}

#[test]
fn percentages_are_fractions_with_inclusive_bounds() {
    for (text, expected) in [("0%", 0.0), ("15%", 0.15), ("12.5%", 0.125), ("100%", 1.0)] {
        assert!(
            (parse_percent(text).unwrap() - expected).abs() < f64::EPSILON,
            "{text}"
        );
    }
    for text in ["", "-1%", "101%", "5", "x%", "NaN%", "inf%"] {
        assert!(parse_percent(text).is_err(), "{text}");
    }
}

#[test]
fn durations_accept_friendly_units_and_reject_larger_units() {
    for (text, expected) in [
        ("0s", Duration::ZERO),
        ("90s", Duration::from_secs(90)),
        ("10m", Duration::from_secs(600)),
        ("1h30m", Duration::from_secs(5400)),
        ("250ms", Duration::from_millis(250)),
        ("1ms250us", Duration::from_micros(1250)),
        ("125ns", Duration::from_nanos(125)),
        ("24h", Duration::from_secs(86_400)),
    ] {
        assert_eq!(parse_duration(text).unwrap(), expected);
    }
    for text in [
        "",
        "1",
        "-1s",
        "1d",
        "1w",
        "1mo",
        "1y",
        "not a time",
        "999999999999999999999h",
    ] {
        assert!(parse_duration(text).is_err(), "{text}");
    }
}

#[test]
fn until_is_local_and_rolls_to_tomorrow_only_when_past() {
    let now: Zoned = "2026-12-11T16:00:00-06:00[America/Chicago]"
        .parse()
        .unwrap();
    for (text, expected) in [
        ("15:40", "2026-12-12T21:40:00Z"),
        ("16:00", "2026-12-11T22:00:00Z"),
        ("16:01", "2026-12-11T22:01:00Z"),
        ("00:00", "2026-12-12T06:00:00Z"),
        ("23:59", "2026-12-12T05:59:00Z"),
        ("2026-12-11T16:01:00-06:00", "2026-12-11T22:01:00Z"),
        ("2026-12-11T22:00:00Z", "2026-12-11T22:00:00Z"),
        ("2026-12-11T22:00:00.5Z", "2026-12-11T22:00:00.5Z"),
    ] {
        assert_eq!(
            parse_until(text, now.clone()).unwrap().timestamp(),
            expected.parse::<Timestamp>().unwrap(),
            "{text}"
        );
    }
    let rollover = parse_until("15:40", &now).unwrap();
    assert_eq!(rollover.date().to_string(), "2026-12-12");
    assert_eq!(rollover.time().to_string(), "15:40:00");
    assert_eq!(rollover.time_zone(), now.time_zone());

    let after_minute: Zoned = "2026-12-11T16:00:01-06:00[America/Chicago]"
        .parse()
        .unwrap();
    let rollover = parse_until("16:00", &after_minute).unwrap();
    assert_eq!(rollover.date().to_string(), "2026-12-12");
    assert_eq!(rollover.time().to_string(), "16:00:00");

    for text in [
        "",
        "1:00",
        "16:0",
        "24:00",
        "23:60",
        "-1:00",
        "16:00:00",
        "2026-12-11T15:40:00-06:00",
        "2026-12-12T16:00:00",
    ] {
        assert!(parse_until(text, now.clone()).is_err(), "{text}");
    }
}

#[test]
fn until_uses_calendar_days_and_can_select_the_second_fall_back_hour() {
    let before_spring: Zoned = "2026-03-07T16:00:00-06:00[America/Chicago]"
        .parse()
        .unwrap();
    let after_first_fall: Zoned = "2026-11-01T01:40:00-05:00[America/Chicago]"
        .parse()
        .unwrap();
    for (now, text, timestamp) in [
        (before_spring, "15:40", "2026-03-08T20:40:00Z"),
        (after_first_fall, "01:30", "2026-11-01T07:30:00Z"),
    ] {
        assert_eq!(
            parse_until(text, now).unwrap().timestamp(),
            timestamp.parse::<Timestamp>().unwrap()
        );
    }
}

#[test]
fn cpu_lists_and_thread_ranges_validate_and_normalize() {
    for (input, normalized, count) in [
        ("", "", 0),
        ("0", "0", 1),
        ("0-7,16-23", "0-7,16-23", 16),
        ("5,2-4,3,0", "0,2-5", 5),
        ("4294967295", "4294967295", 1),
    ] {
        let list = CpuList::parse(input).unwrap();
        assert_eq!(list.to_string(), normalized);
        assert_eq!(list.count(), count);
    }
    for input in ["-1", "3-2", "1,", ",1", "0,,1", "0-1-2", "4294967296"] {
        assert!(CpuList::parse(input).is_err(), "{input}");
    }
    for (input, min, max) in [("1", 1, 1), ("1..8", 1, 8), ("8..8", 8, 8)] {
        let range: ThreadRange = input.parse().unwrap();
        assert_eq!((range.min, range.max), (min, max));
    }
    for input in [
        "",
        "0",
        "-1",
        "0..1",
        "8..1",
        "1..",
        "1..2..3",
        "4294967296",
    ] {
        assert!(input.parse::<ThreadRange>().is_err(), "{input}");
    }
}

#[test]
fn waits_use_the_durable_reason_codes() {
    for (reason, code) in [
        (WaitReason::Cpu, "cpu"),
        (WaitReason::Memory, "memory"),
        (WaitReason::Resource("mysql".into()), "resource:mysql"),
        (WaitReason::Profile, "profile"),
        (WaitReason::Hold, "hold"),
        (WaitReason::Held, "held"),
        (WaitReason::GateLimit, "gate_limit"),
        (WaitReason::Pressure, "pressure"),
        (WaitReason::StartBurst, "start_burst"),
        (WaitReason::AgeLimit, "age_limit"),
        (WaitReason::Reconciling, "reconciling"),
        (WaitReason::EngineBusy, "engine_busy"),
        (WaitReason::NotAttached, "not_attached"),
    ] {
        assert_eq!(reason.code(), code);
    }
}

#[test]
fn identifiers_are_deterministic_and_unique_across_concurrent_calls() {
    let ids = Arc::new(CounterIds::default());
    assert_eq!(ids.request_id(RequestKind::Run).as_str(), "r-0001");
    assert_eq!(ids.request_id(RequestKind::Gate).as_str(), "g-0002");
    assert_eq!(ids.job_id(JobKind::Shard).as_str(), "j-0003");
    let mut issued = Vec::new();
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for _ in 0..4 {
            let ids = Arc::clone(&ids);
            workers.push(scope.spawn(move || ids.job_id(JobKind::Run).to_string()));
        }
        issued.extend(workers.into_iter().map(|worker| worker.join().unwrap()));
    });
    issued.sort();
    assert_eq!(issued, ["j-0004", "j-0005", "j-0006", "j-0007"]);
}

#[test]
fn wall_ids_distinguish_rapid_requests_and_jobs_by_kind() {
    let ids = WallIds;
    let mut issued = BTreeSet::new();
    for _ in 0..16 {
        for (id, prefix) in [
            (ids.request_id(RequestKind::Run).to_string(), "r-"),
            (ids.request_id(RequestKind::Gate).to_string(), "g-"),
            (ids.job_id(JobKind::Run).to_string(), "j-"),
            (ids.job_id(JobKind::Shard).to_string(), "j-"),
        ] {
            let value = id.strip_prefix(prefix).unwrap();
            let (_, sequence) = value.rsplit_once('-').unwrap();
            assert!(sequence.parse::<u64>().unwrap() > 0, "{id}");
            assert!(issued.insert(id.clone()), "duplicate ID {id}");
        }
    }
}

#[test]
fn persisted_job_spec_preserves_command_and_shard_context() {
    let document = r#"
id = "j-1"
request = "g-1"
kind = "shard"
argv = ["cargo", "test", ""]
cwd = "/work/airspace"
env = { RUST_LOG = "debug" }
threads = { min = 2, max = 8 }
mem_bytes = 1073741824
preemptible = true
rerunnable = false
label = "test unit"
client = "dp"
repo = "/work/airspace"
repo_name = "airspace"
gate = "ci"
step = "unit"
shard = 2
seed = 98765
"#;
    let job: JobSpec = toml::from_str(document).unwrap();
    assert_eq!(job.kind, JobKind::Shard);
    assert_eq!(job.argv, ["cargo", "test", ""]);
    assert_eq!((job.threads.min, job.threads.max), (2, 8));
    assert_eq!(job.client.as_deref(), Some("dp"));
    assert_eq!(job.repo_name.as_deref(), Some("airspace"));
    assert_eq!(job.seed, 98_765);
    let encoded = toml::to_string(&job).unwrap();
    assert_eq!(
        toml::from_str::<toml::Table>(&encoded).unwrap(),
        toml::from_str::<toml::Table>(document).unwrap()
    );
}

#[test]
fn shard_manifest_preserves_rendered_environment_and_resource_ports() {
    let document = r#"
step = "integration"
shard = 2
of = 6
units = ["./a", "./b"]
env = { APP_PORT = "20008" }
port_blocks = { app = 20008, database = 20016 }
threads = { min = 2, max = 8 }
seed = 98765
"#;
    let shard: ManifestShard = toml::from_str(document).unwrap();
    assert_eq!(shard.env["APP_PORT"], "20008");
    assert_eq!(shard.port_blocks["app"], 20_008);
    assert_eq!(shard.port_blocks["database"], 20_016);
    let encoded = toml::to_string(&shard).unwrap();
    assert_eq!(
        toml::from_str::<toml::Table>(&encoded).unwrap(),
        toml::from_str::<toml::Table>(document).unwrap()
    );
}

#[test]
fn host_snapshot_preserves_cpu_memory_and_optional_pressure_samples() {
    let readings = r#"
sampled_at = "2026-12-11T22:00:00Z"
cpu_busy = { 0 = 0.25, 3 = 0.75 }
mem_total = 64424509440
mem_available = 32212254720
"#;
    let pressure = r"
[psi_memory]
some = { avg10 = 2.5, total_us = 1001 }
full = { avg10 = 0.5, total_us = 501 }

[psi_cpu]
some = { avg10 = 4.25, total_us = 2222 }
full = { avg10 = 1.25, total_us = 1222 }
";
    let document = format!("{readings}{pressure}");
    let snapshot: HostSnapshot = toml::from_str(&document).unwrap();
    assert_eq!(snapshot.cpu_busy, BTreeMap::from([(0, 0.25), (3, 0.75)]));
    assert_eq!(snapshot.mem_total, 64_424_509_440);
    assert_eq!(snapshot.mem_available, 32_212_254_720);
    let line = |avg10, total_us| Some(PressureLine { avg10, total_us });
    assert_eq!(
        snapshot.psi_memory,
        PressureSample {
            some: line(2.5, 1001),
            full: line(0.5, 501)
        }
    );
    assert_eq!(
        snapshot.psi_cpu,
        PressureSample {
            some: line(4.25, 2222),
            full: line(1.25, 1222)
        }
    );
    assert_eq!(
        toml::from_str::<HostSnapshot>(&toml::to_string(&snapshot).unwrap()).unwrap(),
        snapshot
    );

    for (pressure, memory) in [
        ("[psi_memory]\n[psi_cpu]\n", PressureSample::default()),
        (
            "[psi_memory]\nsome = { avg10 = 2.5, total_us = 1001 }\n[psi_cpu]\n",
            PressureSample {
                some: line(2.5, 1001),
                full: None,
            },
        ),
    ] {
        let snapshot: HostSnapshot = toml::from_str(&format!("{readings}{pressure}")).unwrap();
        assert_eq!(snapshot.psi_memory, memory);
        assert_eq!(snapshot.psi_cpu, PressureSample::default());
        assert_eq!(
            toml::from_str::<HostSnapshot>(&toml::to_string(&snapshot).unwrap()).unwrap(),
            snapshot
        );
    }
}

#[test]
fn class_key_uses_executable_basename_and_fingerprint_preserves_argv_boundaries() {
    let argv = ["/bin/cargo".to_owned(), "test".to_owned()];
    let class = class_key_for(&argv, "/work/airspace");
    assert_eq!(class.tool, "cargo");
    assert_eq!(class.repo, "/work/airspace");
    assert_eq!(class_key_for(&[], "/work").tool, "");
    assert_eq!(fingerprint("", &[]), 0xaf63_bd4c_8601_b7df);
    assert_ne!(
        fingerprint("/work", &["ab".into(), "c".into()]),
        fingerprint("/work", &["a".into(), "bc".into()])
    );
    assert_ne!(
        fingerprint("/work", &argv),
        fingerprint("/elsewhere", &argv)
    );
}

proptest! {
    #[test]
    fn size_format_round_trips_every_byte_count(bytes in any::<u64>()) {
        prop_assert_eq!(parse_size(&format_size(bytes)).unwrap(), bytes);
    }

    #[test]
    fn local_until_is_never_before_now(now_minute in 0..1440_u32, target in 0..1440_u32) {
        let now: Zoned = format!("2026-12-11T{:02}:{:02}:00-06:00[America/Chicago]", now_minute / 60, now_minute % 60).parse().unwrap();
        let time = format!("{:02}:{:02}", target / 60, target % 60);
        let result = parse_until(&time, now.clone()).unwrap();
        prop_assert!(result >= now);
    }
}
