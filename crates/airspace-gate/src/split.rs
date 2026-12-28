use std::collections::BTreeSet;
use std::time::Duration;

use crate::UnitTime;

pub(crate) fn take_alone(
    units: &mut Vec<String>,
    lookup: &dyn Fn(&str) -> Option<UnitTime>,
    max: u32,
) -> Vec<Vec<String>> {
    let mut marked: Vec<_> = units
        .iter()
        .filter_map(|unit| {
            let value = lookup(unit)?;
            value.alone.then(|| (value.time, unit.clone()))
        })
        .collect();
    if marked.is_empty() {
        return Vec::new();
    }
    marked.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
    let max = usize::try_from(max).unwrap_or(usize::MAX);
    // Keep a slot for every file that could not get its own.
    if units.len() > max {
        marked.truncate(max - 1);
    }
    let taken: BTreeSet<_> = marked.iter().map(|(_, unit)| unit.as_str()).collect();
    units.retain(|unit| !taken.contains(unit.as_str()));
    marked.into_iter().map(|(_, unit)| vec![unit]).collect()
}

/// A batch is planned shorter than this only when `shard_target` asks for it.
pub const MIN_BATCH: Duration = Duration::from_secs(10);

/// Packs `units` into shards by longest-processing-time-first: the longest unit goes to the
/// least-loaded shard, ties to the shard with fewer units, then the lower index. The count is
/// `ceil(total / target)` clamped to `1..=min(units, max_shards)`, where the target is
/// `total / usable_threads`, at least [`MIN_BATCH`] and at most `shard_target`. Each shard keeps
/// its units in input order.
pub fn split_units(
    units: &[String],
    duration: &dyn Fn(&str) -> Duration,
    shard_target: Duration,
    usable_threads: u32,
    max_shards: u32,
) -> Vec<Vec<String>> {
    split_within(
        units,
        duration,
        shard_target,
        usable_threads,
        1,
        max_shards,
        true,
    )
}

pub(crate) fn split_within(
    units: &[String],
    duration: &dyn Fn(&str) -> Duration,
    shard_target: Duration,
    usable_threads: u32,
    min_shards: u32,
    max_shards: u32,
    longest_first: bool,
) -> Vec<Vec<String>> {
    if units.is_empty() {
        return Vec::new();
    }
    let durations: Vec<u128> = units.iter().map(|unit| duration(unit).as_nanos()).collect();
    let total: u128 = durations.iter().sum();
    // Rounded up, so that the share alone never asks for more shards than there are threads.
    let share = total.div_ceil(u128::from(usable_threads.max(1)));
    let target = share.max(MIN_BATCH.as_nanos()).min(shard_target.as_nanos());
    let wanted = if target == 0 {
        u32::MAX
    } else {
        u32::try_from(total.div_ceil(target)).unwrap_or(u32::MAX)
    };
    let unit_count = u32::try_from(units.len()).unwrap_or(u32::MAX);
    let upper = unit_count.min(max_shards.max(1));
    let count = wanted.clamp(min_shards.clamp(1, upper), upper);

    let mut order: Vec<usize> = (0..units.len()).collect();
    if longest_first {
        order.sort_by(|&a, &b| durations[b].cmp(&durations[a]));
    }

    let bins = usize::try_from(count).unwrap_or(usize::MAX);
    let mut loads = vec![0u128; bins];
    let mut members: Vec<Vec<usize>> = vec![Vec::new(); bins];
    for index in order {
        let bin = (0..bins)
            .min_by_key(|&bin| (loads[bin], members[bin].len(), bin))
            .unwrap_or(0);
        loads[bin] += durations[index];
        members[bin].push(index);
    }
    members
        .into_iter()
        .map(|mut indices| {
            indices.sort_unstable();
            indices
                .into_iter()
                .map(|index| units[index].clone())
                .collect()
        })
        .collect()
}
