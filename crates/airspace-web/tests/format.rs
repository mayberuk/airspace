use airspace_web::pages::{fmt, svg};
use jiff::{Timestamp, tz::TimeZone};

#[test]
fn sizes_use_binary_units_and_trim_trailing_zeroes() {
    for (bytes, expected) in [
        (0, "0 B"),
        (1023, "1023 B"),
        (1024, "1 KiB"),
        (1536, "1.5 KiB"),
        (536_870_912, "512 MiB"),
        (1_503_238_554, "1.4 GiB"),
        (8_589_934_592, "8 GiB"),
        (u64::MAX, "16 EiB"),
    ] {
        assert_eq!(fmt::size(bytes), expected);
    }
}

#[test]
fn elapsed_truncates_subseconds_and_pads_the_second_unit() {
    for (ms, expected) in [
        (0, "0s"),
        (999, "0s"),
        (1000, "1s"),
        (48_999, "48s"),
        (59_999, "59s"),
        (60_000, "1m 00s"),
        (151_000, "2m 31s"),
        (182_000, "3m 02s"),
        (3_599_999, "59m 59s"),
        (3_600_000, "1h 00m"),
        (3_900_999, "1h 05m"),
        (u64::MAX, "5124095576030h 25m"),
    ] {
        assert_eq!(fmt::elapsed(ms), expected);
    }
}

#[test]
fn eta_switches_to_minutes_at_one_minute() {
    for (ms, expected) in [
        (0, "~0 s"),
        (999, "~0 s"),
        (30_000, "~30 s"),
        (59_999, "~59 s"),
        (60_000, "~1 min"),
        (120_000, "~2 min"),
    ] {
        assert_eq!(fmt::eta(ms), expected);
    }
}

#[test]
fn clocks_and_weekday_use_the_daemon_zone() {
    let zone = TimeZone::get("America/Chicago").unwrap();
    for (stamp, minute, second, day) in [
        ("2026-12-15T20:52:05Z", "14:52", "14:52:05", "Tue"),
        ("2026-12-15T05:59:59Z", "23:59", "23:59:59", "Mon"),
        ("2026-07-15T05:00:00Z", "00:00", "00:00:00", "Wed"),
    ] {
        let timestamp: Timestamp = stamp.parse().unwrap();
        assert_eq!(fmt::clock(timestamp, &zone), minute);
        assert_eq!(fmt::clock_seconds(timestamp, &zone), second);
        assert_eq!(fmt::weekday(timestamp, &zone), day);
    }
    assert_eq!(
        fmt::weekday("2026-12-15T05:59:59Z".parse().unwrap(), &TimeZone::UTC),
        "Tue"
    );
}

#[test]
fn ratios_and_repo_names_keep_the_wire_values() {
    for (used, total, expected) in [
        (5, 9, "5/9"),
        (0, 0, "0/0"),
        (32, 32, "32/32"),
        (33, 32, "33/32"),
    ] {
        assert_eq!(fmt::ratio(used, total), expected);
    }
    for (path, expected) in [
        ("/home/sam/dev/tools", "tools"),
        ("repo/", "repo"),
        ("./repo", "repo"),
        ("a/b/../", ".."),
        ("/", "/"),
        ("", ""),
    ] {
        assert_eq!(fmt::repo_name(path), expected);
    }
}

#[test]
fn ring_matches_mock_geometry_and_keeps_cell_order() {
    use svg::Cell::{Busy, Free, Held, Kept};
    let mut cells = [Free; 32];
    cells[0] = Kept;
    cells[1] = Busy;
    cells[2] = Held;
    cells[31] = Kept;
    let ring = svg::ring(&cells, 92.0, 76.0, 2.2);
    let paths: Vec<_> = ring.as_str().split("<path ").skip(1).collect();
    assert_eq!(paths.len(), 32);
    assert_eq!(
        paths
            .iter()
            .filter(|p| p.starts_with("class=\"t kept\""))
            .count(),
        2
    );
    assert!(paths[0].starts_with(r#"class="t kept" d="M101.77 8.02A92 92 0 0 1 116.21 9.44L113.39 25.19A76 76 0 0 0 101.46 24.01Z""#));
    assert!(paths[1].starts_with(r#"class="t busy" d="M119.68 10.13"#));
    assert!(paths[2].starts_with(r#"class="t held" d="M136.83 15.69"#));
    assert!(paths[3].starts_with(r#"class="t free" d="M152.57 24.50"#));
    assert!(paths[31].starts_with(r#"class="t kept" d="M83.79 9.44"#));
    assert_eq!(svg::ring(&[], 92.0, 76.0, 2.2).as_str(), "");
    assert_eq!(
        svg::ring(&[Free], 10.0, 4.0, 0.0)
            .as_str()
            .matches('A')
            .count(),
        4
    );
}

#[test]
fn arcs_and_profile_bars_use_the_full_track() {
    for (fraction, radius, expected) in [
        (0.0, 62.0, "0.0 389.6"),
        (0.5, 62.0, "194.8 389.6"),
        (1.0, 62.0, "389.6 389.6"),
        (1.1, 62.0, "389.6 389.6"),
        (-0.1, 62.0, "0.0 389.6"),
        (0.5, 0.0, "0.0 0.0"),
    ] {
        assert_eq!(svg::arc(fraction, radius), expected);
    }
    for (used, total, steps, label) in [
        (0, 0, 0, "0/0"),
        (12, 32, 12, "12/32"),
        (30, 32, 30, "30/32"),
        (32, 32, 32, "32/32"),
        (33, 32, 32, "33/32"),
        (8, 16, 16, "8/16"),
    ] {
        assert_eq!(
            svg::bar32(used, total).as_str(),
            format!(
                r#"<span class="m32"><i aria-hidden="true" style="--use:{steps}"></i>{label}</span>"#
            )
        );
    }
}
