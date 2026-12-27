use std::collections::BTreeMap;

use airspace_proto::{HistoryDoc, HistoryMemory, HourlyUse, MemoryMode};

use crate::{Date, Level, Line, Role, duration, paint, repo_name, short_size, timestamp_ms};

pub fn render_report(history: &HistoryDoc, level: Level) -> String {
    let gates = &history.gates;
    let mut rows = vec![labelled(
        level,
        "gates",
        &format!(
            "{} · {} with airspace · {} one at a time",
            gates.count,
            duration(gates.wall_ms),
            duration(gates.one_at_a_time_ms)
        ),
    )];
    rows.push(paint("hourly use (UTC)", Role::Label, level));
    rows.extend(hourly_rows(history, level));
    rows.extend(idle_waiting_rows(history, level));
    rows.push(labelled(
        level,
        "held windows",
        &history.held_windows.len().to_string(),
    ));
    for hold in &history.held_windows {
        // A hold on every start reserves no threads, and "0 thr" would read as holding nothing.
        let held = if hold.threads == 0 {
            "new starts paused".to_owned()
        } else {
            format!("{}  {} thr", hold.purpose, hold.threads)
        };
        rows.push(text_row(
            level,
            &format!(
                "  {held}  {} → {}",
                hold.from,
                hold.to.as_deref().unwrap_or("ongoing")
            ),
        ));
    }
    rows.push(paint("waiting per day (UTC)", Role::Label, level));
    for wait in &history.waiting_per_day {
        let mut line = Line::new(level, usize::MAX);
        line.plain(&format!("  {}  ", wait.day));
        line.styled(&duration(wait.waited_ms), Role::Waiting);
        for (reason, ms) in &wait.by_reason {
            line.plain(" · ");
            line.plain(&format!("{reason} {}", duration(*ms)));
        }
        rows.push(line.finish());
    }
    rows.push(paint("slowest units", Role::Label, level));
    for unit in &history.slowest_units {
        rows.push(text_row(
            level,
            &format!(
                "  {}  {}  {}  {} median · {} runs",
                repo_name(&unit.repo),
                unit.step,
                unit.unit,
                duration(unit.median_ms),
                unit.runs
            ),
        ));
    }
    let memory = &history.memory;
    let mode = match memory.mode {
        MemoryMode::Shadow => "shadow",
        MemoryMode::Enforce => "enforce",
    };
    rows.push(labelled(
        level,
        "memory model",
        &format!(
            "{mode} · {} recorded ({} needed) · {} paused · {} waited · {} stopped",
            counted(u64::from(memory.days_recorded), "day"),
            memory.days_required,
            memory.paused_starts,
            memory.waited_starts,
            memory.stops.len(),
        ),
    ));
    for stop in &memory.stops {
        let context = [stop.repo.as_deref().map(repo_name), stop.step.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("  ");
        let mut line = Line::new(level, usize::MAX);
        line.plain(&format!("  {}  {}  ", stop.ts, stop.job));
        if !context.is_empty() {
            line.plain(&format!("{context}  "));
        }
        line.styled(&short_size(stop.bytes), Role::Preempted);
        rows.push(line.finish());
    }
    rows.extend(shadow_decisions(memory).map(|line| text_row(level, &format!("  {line}"))));
    rows.join("\n")
}

fn shadow_decisions(memory: &HistoryMemory) -> impl Iterator<Item = String> {
    let some = |count: Option<u64>| count.filter(|&count| count > 0);
    [
        some(memory.shadow_paused_starts)
            .map(|n| format!("would have paused starts {} (shadow)", counted(n, "time"))),
        some(memory.shadow_waited_starts)
            .map(|n| format!("would have made {} wait (shadow)", counted(n, "job"))),
        some(memory.shadow_stops)
            .map(|n| format!("would have stopped {} (shadow)", counted(n, "job"))),
    ]
    .into_iter()
    .flatten()
}

fn counted(count: u64, noun: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {noun}{plural}")
}

fn idle_waiting_rows(history: &HistoryDoc, level: Level) -> Vec<String> {
    let sampled: Vec<(&str, u64, u64)> = history
        .hourly
        .iter()
        .filter_map(|hour| {
            Some((
                hour.hour.as_str(),
                hour.idle_waiting_ms?,
                hour.idle_waiting_thread_ms?,
            ))
        })
        .collect();
    if sampled.is_empty() {
        return vec![labelled(level, "idle while waiting", "no samples")];
    }
    let (ms, thread_ms) = sampled.iter().fold((0_u64, 0_u64), |total, hour| {
        (
            total.0.saturating_add(hour.1),
            total.1.saturating_add(hour.2),
        )
    });
    let mut rows = vec![labelled(
        level,
        "idle while waiting",
        &format!(
            "{} · data for {} of {}",
            idle_amounts(ms, thread_ms),
            counted(sampled.len() as u64, "hour"),
            counted(history.days.into(), "day"),
        ),
    )];
    rows.extend(
        sampled
            .iter()
            .filter(|(_, ms, _)| *ms > 0)
            .map(|&(hour, ms, thread_ms)| {
                text_row(level, &format!("  {hour}  {}", idle_amounts(ms, thread_ms)))
            }),
    );
    rows
}

fn idle_amounts(ms: u64, thread_ms: u64) -> String {
    format!("{} h · {} thread-hours", hours(ms), hours(thread_ms))
}

/// Hours to two places, without showing a measured nonzero time as zero.
fn hours(ms: u64) -> String {
    const MS_PER_HUNDREDTH: u64 = 36_000;
    let hundredths = ms.saturating_add(MS_PER_HUNDREDTH / 2) / MS_PER_HUNDREDTH;
    if hundredths == 0 && ms > 0 {
        return "<0.01".into();
    }
    format!("{}.{:02}", hundredths / 100, hundredths % 100)
}

fn labelled(level: Level, label: &str, value: &str) -> String {
    let mut line = Line::new(level, usize::MAX);
    line.styled(label, Role::Label);
    line.plain("  ");
    line.plain(value);
    line.finish()
}

fn text_row(level: Level, text: &str) -> String {
    let mut line = Line::new(level, usize::MAX);
    line.plain(text);
    line.finish()
}

fn hourly_rows(history: &HistoryDoc, level: Level) -> impl Iterator<Item = String> {
    const IDLE_DAY: [char; 24] = ['·'; 24];
    const MS_PER_HOUR: i64 = 3_600_000;
    const MS_PER_DAY: i64 = 24 * MS_PER_HOUR;

    let mut days = BTreeMap::new();
    if let Some((mut day, end)) = Date::parse(&history.from).zip(Date::parse(&history.to)) {
        for _ in 0..=history.days {
            let end_at_midnight =
                timestamp_ms(&history.to).is_some_and(|ms| ms.rem_euclid(MS_PER_DAY) == 0);
            if day > end || (day == end && end_at_midnight) {
                break;
            }
            days.insert(day, IDLE_DAY);
            day = day.next();
        }
    }
    for sample in &history.hourly {
        if let Some((day, ms)) = Date::parse(&sample.hour).zip(timestamp_ms(&sample.hour)) {
            let hour = usize::try_from(ms.rem_euclid(MS_PER_DAY) / MS_PER_HOUR).unwrap();
            days.entry(day).or_insert(IDLE_DAY)[hour] = hourly_cell(sample);
        }
    }
    days.into_iter().map(move |(day, cells)| {
        let mut line = Line::new(level, usize::MAX);
        line.plain("  ");
        line.styled(&day.to_string(), Role::Label);
        line.plain("  ");
        for run in cells.chunk_by(|a, b| a == b) {
            let role = if run[0] == '·' {
                Role::Idle
            } else {
                Role::Running
            };
            line.cells(run[0], run.len(), Some(role));
        }
        line.finish()
    })
}

fn hourly_cell(sample: &HourlyUse) -> char {
    const BARS: [char; 9] = ['·', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if sample.threads == 0 || !sample.busy_avg.is_finite() {
        return '·';
    }
    let fraction = (sample.busy_avg / f64::from(sample.threads)).clamp(0.0, 1.0);
    // Round up so that a measured nonzero load always has a visible mark.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let index = (fraction * 8.0).ceil() as usize;
    BARS[index]
}
