use std::time::Duration;

use airspace_memory::{
    DiskGuard, DiskReading,
    DiskState::{Clear, Tripped},
};
use airspace_model::DiskConfig;

#[test]
fn a_custom_trip_line_does_not_raise_the_eight_percent_recovery_limit() {
    let config = DiskConfig {
        blocked: 5,
        full: 0.15,
        heavy_gap: Duration::from_secs(10),
    };
    let mut guard = DiskGuard::default();
    for (now, blocked, full, expected) in [
        (0, 5, 14.0, Clear),
        (250, 5, 14.0, Tripped),
        (500, 2, 8.0, Tripped),
        (2500, 2, 8.0, Tripped),
        (2750, 2, 7.99, Tripped),
        (4750, 2, 7.99, Clear),
    ] {
        assert_eq!(
            guard.update(
                DiskReading {
                    blocked_tasks: Some(blocked),
                    full_pct: Some(full),
                    late_ms: 0,
                    config: &config
                },
                now
            ),
            expected
        );
    }
}

#[test]
fn stalls_require_fresh_readings_and_two_seconds_of_unbroken_recovery() {
    let config = DiskConfig {
        blocked: 8,
        full: 0.10,
        heavy_gap: Duration::from_secs(10),
    };
    let mut guard = DiskGuard::default();
    for (case, now, blocked_tasks, full_pct, late_ms, expected) in [
        ("just below", 0, Some(7), Some(9.99), 1000, Clear),
        ("still below", 100, Some(7), None, 0, Clear),
        ("first high", 200, Some(8), None, 0, Clear),
        ("same sample", 200, Some(8), None, 0, Clear),
        ("missing breaks the streak", 300, None, None, 1001, Clear),
        ("first again", 400, Some(8), None, 0, Clear),
        ("both at line", 500, Some(8), None, 0, Tripped),
        ("calm", 600, Some(3), Some(7.99), 0, Tripped),
        ("half is not calm", 1600, Some(4), Some(7.99), 0, Tripped),
        ("new calm", 2600, Some(3), Some(7.99), 0, Tripped),
        ("eight percent resets", 3600, Some(3), Some(8.0), 0, Tripped),
        ("last calm begins", 4600, Some(3), Some(7.99), 0, Tripped),
        ("one ms left", 6599, Some(3), Some(7.99), 0, Tripped),
        ("clear", 6600, Some(3), Some(7.99), 0, Clear),
        ("full alone", 6700, None, Some(10.0), 0, Tripped),
        ("missing", 6800, None, None, 0, Tripped),
        ("missing cannot hold", 8800, None, None, 1001, Clear),
        ("late alone", 8900, Some(0), Some(0.0), 1001, Tripped),
        ("on time", 9000, None, Some(0.0), 0, Tripped),
        (
            "late interrupts recovery",
            10000,
            None,
            Some(0.0),
            1001,
            Tripped,
        ),
        ("on time again", 11000, None, Some(0.0), 0, Tripped),
        ("no blocked count", 13000, None, Some(0.0), 0, Clear),
    ] {
        let reading = DiskReading {
            blocked_tasks,
            full_pct,
            late_ms,
            config: &config,
        };
        assert_eq!(guard.update(reading, now), expected, "{case}");
    }
}
