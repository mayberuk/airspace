use std::collections::BTreeMap;
use std::time::Duration;

use airspace_gate::split_units;
use proptest::prelude::*;

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn units_with(durations: &[(&str, Duration)]) -> (Vec<String>, BTreeMap<String, Duration>) {
    let names = durations
        .iter()
        .map(|(name, _)| (*name).to_owned())
        .collect();
    let map = durations
        .iter()
        .map(|(name, duration)| ((*name).to_owned(), *duration))
        .collect();
    (names, map)
}

fn lookup(map: &BTreeMap<String, Duration>) -> impl Fn(&str) -> Duration + '_ {
    |unit| {
        *map.get(unit)
            .unwrap_or_else(|| panic!("no duration for {unit}"))
    }
}

/// Thirty units totalling 600 s: u00-u04 and u10-u14 take 40 s, u05-u09 and u15-u19 take 15 s,
/// u20-u29 take 5 s. Round-robin or contiguous chunks in name order leave the shards unbalanced.
fn thirty_units() -> Vec<(String, Duration)> {
    (0..30)
        .map(|index| {
            let seconds = match index {
                0..=4 | 10..=14 => 40,
                5..=9 | 15..=19 => 15,
                _ => 5,
            };
            (format!("u{index:02}"), secs(seconds))
        })
        .collect()
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|name| (*name).to_owned()).collect()
}

fn load(shard: &[String], map: &BTreeMap<String, Duration>) -> Duration {
    shard.iter().map(|unit| map[unit]).sum()
}

#[test]
fn ten_times_the_target_plans_ten_shards_packed_longest_first() {
    let units = thirty_units();
    let borrowed: Vec<(&str, Duration)> = units.iter().map(|(n, d)| (n.as_str(), *d)).collect();
    let (list, map) = units_with(&borrowed);

    let shards = split_units(&list, &lookup(&map), secs(60), 1, 64);

    // Longest first: the ten 40 s units open shards 1-10 in input order, the ten 15 s units then
    // fill shards 1-10 (all at 40 s), and the ten 5 s units likewise; each shard keeps input order.
    let expected = vec![
        names(&["u00", "u05", "u20"]),
        names(&["u01", "u06", "u21"]),
        names(&["u02", "u07", "u22"]),
        names(&["u03", "u08", "u23"]),
        names(&["u04", "u09", "u24"]),
        names(&["u10", "u15", "u25"]),
        names(&["u11", "u16", "u26"]),
        names(&["u12", "u17", "u27"]),
        names(&["u13", "u18", "u28"]),
        names(&["u14", "u19", "u29"]),
    ];
    assert_eq!(shards, expected);
    for shard in &shards {
        assert_eq!(load(shard, &map), secs(60));
    }
}

#[test]
fn a_millisecond_past_ten_targets_plans_eleven_shards() {
    let mut units = thirty_units();
    units[29].1 += Duration::from_millis(1);
    let borrowed: Vec<(&str, Duration)> = units.iter().map(|(n, d)| (n.as_str(), *d)).collect();
    let (list, map) = units_with(&borrowed);

    assert_eq!(split_units(&list, &lookup(&map), secs(60), 1, 64).len(), 11);
}

#[test]
fn the_shard_count_never_exceeds_the_unit_count() {
    let (list, map) = units_with(&[("a", secs(200)), ("b", secs(200)), ("c", secs(200))]);

    let shards = split_units(&list, &lookup(&map), secs(60), 1, 64);

    assert_eq!(shards, vec![names(&["a"]), names(&["b"]), names(&["c"])]);
}

#[test]
fn the_shard_count_never_exceeds_max_shards_and_stays_balanced() {
    let units = thirty_units();
    let borrowed: Vec<(&str, Duration)> = units.iter().map(|(n, d)| (n.as_str(), *d)).collect();
    let (list, map) = units_with(&borrowed);

    let shards = split_units(&list, &lookup(&map), secs(60), 1, 4);

    // Packing longest first into four shards ends every shard at 600 s / 4.
    assert_eq!(shards.len(), 4);
    for shard in &shards {
        assert_eq!(load(shard, &map), secs(150));
    }
}

#[test]
fn units_shorter_than_one_target_share_one_shard() {
    let (list, map) = units_with(&[("a", secs(10)), ("b", secs(20)), ("c", secs(29))]);

    let shards = split_units(&list, &lookup(&map), secs(60), 1, 64);

    assert_eq!(shards, vec![names(&["a", "b", "c"])]);
}

#[test]
fn zero_durations_still_make_one_shard() {
    let (list, map) = units_with(&[("a", secs(0)), ("b", secs(0))]);

    assert_eq!(
        split_units(&list, &lookup(&map), secs(60), 1, 64),
        vec![names(&["a", "b"])]
    );
}

#[test]
fn a_zero_target_spreads_equal_units_one_per_shard() {
    let (list, map) = units_with(&[("a", secs(0)), ("b", secs(0)), ("c", secs(0))]);

    // Equal loads go to the shard holding fewer units, so no shard is left empty.
    let shards = split_units(&list, &lookup(&map), secs(0), 1, 64);

    assert_eq!(shards, vec![names(&["a"]), names(&["b"]), names(&["c"])]);
}

#[test]
fn the_longest_unit_goes_first_whatever_its_name() {
    let (list, map) = units_with(&[
        ("a", secs(10)),
        ("b", secs(10)),
        ("c", secs(10)),
        ("d", secs(90)),
    ]);

    // 120 s is two targets: d opens shard 1, then a, b and c each go to the lighter shard 2.
    let shards = split_units(&list, &lookup(&map), secs(60), 1, 64);

    assert_eq!(shards, vec![names(&["d"]), names(&["a", "b", "c"])]);
}

#[test]
fn no_units_make_no_shards() {
    let map = BTreeMap::new();
    assert_eq!(split_units(&[], &lookup(&map), secs(60), 1, 64).len(), 0);
}

/// Thirty files of 5 s, 150 s in all.
fn short_files() -> (Vec<String>, BTreeMap<String, Duration>) {
    let units: Vec<(String, Duration)> = (0..30)
        .map(|index| (format!("u{index:02}"), secs(5)))
        .collect();
    let borrowed: Vec<(&str, Duration)> = units.iter().map(|(n, d)| (n.as_str(), *d)).collect();
    units_with(&borrowed)
}

#[test]
fn the_shard_count_follows_the_usable_threads_between_the_floor_and_the_target() {
    let (list, map) = short_files();

    for (target, usable, batches) in [
        // 150 s over 30 threads is 5 s, raised to the 10 s floor.
        (secs(60), 30, 15),
        // 75 s is lowered to the 60 s target.
        (secs(60), 2, 3),
        // 37.5 s lies between them.
        (secs(60), 4, 4),
        // A target under the floor is used as it is.
        (secs(5), 30, 30),
        (secs(5), 2, 30),
        // No usable thread plans like one.
        (secs(60), 0, 3),
    ] {
        let shards = split_units(&list, &lookup(&map), target, usable, 64);
        assert_eq!(shards.len(), batches, "{target:?} {usable}");
    }
}

#[test]
fn a_total_that_does_not_divide_evenly_plans_no_more_shards_than_threads() {
    let units: Vec<String> = (0..100).map(|index| format!("u{index}")).collect();

    let shards = split_units(&units, &|_| secs(1), secs(60), 3, 64);

    assert_eq!(shards.len(), 3);
}

proptest! {
    #[test]
    fn every_unit_lands_in_exactly_one_shard_within_the_bounds(
        millis in proptest::collection::vec(0u64..120_000, 0..40),
        target_ms in 1u64..120_000,
        usable in 0u32..200,
        max_shards in 1u32..20,
    ) {
        let list: Vec<String> = (0..millis.len()).map(|index| format!("u{index}")).collect();
        let map: BTreeMap<String, Duration> = list
            .iter()
            .cloned()
            .zip(millis.iter().map(|ms| Duration::from_millis(*ms)))
            .collect();

        let shards = split_units(
            &list,
            &lookup(&map),
            Duration::from_millis(target_ms),
            usable,
            max_shards,
        );

        let mut seen: Vec<String> = shards.iter().flatten().cloned().collect();
        seen.sort();
        let mut expected = list.clone();
        expected.sort();
        prop_assert_eq!(seen, expected);
        prop_assert!(shards.len() <= list.len());
        prop_assert!(shards.len() <= max_shards as usize);
        prop_assert!(shards.iter().all(|shard| !shard.is_empty()));
        if !list.is_empty() {
            let total: u64 = millis.iter().sum();
            let upper = list.len().min(max_shards as usize) as u64;
            // The target never passes `shard_target` and never drops under the smaller of it and
            // 10 s, and only `shard_target` can ask for more batches than there are threads.
            let at_target = total.div_ceil(target_ms);
            let count = shards.len() as u64;
            prop_assert!(count >= at_target.clamp(1, upper));
            prop_assert!(count <= total.div_ceil(target_ms.min(10_000)).clamp(1, upper));
            prop_assert!(count <= at_target.max(u64::from(usable)).max(1));
        }
    }
}
