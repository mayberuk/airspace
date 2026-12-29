use std::fmt::Write as _;

use airspace_proto::{
    DailyWait, HeldWindow, HistoryDoc, HistoryMemory, HourlyUse, MemoryStop, Message, Request,
    Response, SlowUnit,
};
use jiff::{SignedDuration, Timestamp};
use serde_json::json;

use super::{Ctx, Page, PageError, PageRequest, Region, Tab, fmt};
use crate::backend::{QueryError, query};
use crate::html::{Html, attr, esc};

const DAYS: u32 = 7;
const HOUR_MS: u128 = 3_600_000;
const SECONDS_PER_HOUR: f64 = 3_600.0;
const PLOT_WIDTH: f64 = 168.0;
const PLOT_HEIGHT: f64 = 100.0;
const MIN_LABELLED_HOURS: f64 = 8.0;
const BAR_SLOT: f64 = 44.0;
const BAR_WIDTH: f64 = 30.0;
const BAR_BASELINE: f64 = 118.0;
const BAR_TALLEST: f64 = 96.0;
const BAR_FLOOR: f64 = 1.5;
const MAX_DAY_CELLS: u32 = 60;

pub fn render(request: &PageRequest<'_>) -> Result<Page, PageError> {
    let Message::Response(Response::History(doc)) = query(
        request.backend,
        Message::Request(Request::History { days: DAYS }),
    )?
    else {
        return Err(QueryError::Unavailable.into());
    };
    let ctx = request.ctx;
    let host_threads = request.snapshot.status.host.threads;
    Ok(Page {
        title: "History".into(),
        tab: Tab::History,
        regions: vec![
            lede(&doc),
            hourly(&doc, host_threads, ctx),
            waiting(&doc.waiting_per_day, ctx),
            slowest(&doc.slowest_units),
            memory(&doc, ctx),
        ],
    })
}

fn region(id: &str, html: String) -> Region {
    Region {
        id: id.into(),
        html: Html::raw(html),
    }
}

fn lede(doc: &HistoryDoc) -> Region {
    let gates = &doc.gates;
    if doc.is_empty() {
        return region(
            "lede",
            r#"<section class="lede" data-region="lede"><div class="bign">Nothing was recorded yet</div></section>"#.into(),
        );
    }
    if gates.count == 0 {
        return region(
            "lede",
            r#"<section class="lede" data-region="lede"><div class="bign">No gates this week</div></section>"#.into(),
        );
    }
    let noun = if gates.count == 1 { "gate" } else { "gates" };
    let wall = hours(gates.wall_ms);
    let serial = hours(gates.one_at_a_time_ms);
    let longest = gates.wall_ms.max(gates.one_at_a_time_ms);
    let wall_width = percent(gates.wall_ms, longest);
    let serial_width = percent(gates.one_at_a_time_ms, longest);
    region(
        "lede",
        format!(
            r#"<section class="lede" data-region="lede"><div class="bign">{}<span>{noun} this week</span></div><div class="vs" role="img" aria-label="{wall} with airspace; {serial} one at a time"><span>with airspace</span><span class="tr"><i style="width:{wall_width}"></i></span><b>{wall}</b><span>one at a time</span><span class="tr"><i class="ghost" style="width:{serial_width}"></i></span><b>{serial}</b></div></section>"#,
            gates.count,
        ),
    )
}

fn hours(ms: u64) -> String {
    let ms = u128::from(ms);
    if ms < HOUR_MS {
        return format!("{} min", (ms + 30_000) / 60_000);
    }
    let tenths = (ms * 10 + HOUR_MS / 2) / HOUR_MS;
    if tenths < 100 && !tenths.is_multiple_of(10) {
        format!("{}.{} h", tenths / 10, tenths % 10)
    } else {
        format!("{} h", (ms + HOUR_MS / 2) / HOUR_MS)
    }
}

fn percent(value: u64, maximum: u64) -> String {
    if maximum == 0 {
        return "0.0%".into();
    }
    if value == maximum {
        return "100%".into();
    }
    let rounded = (u128::from(value) * 1000 + u128::from(maximum) / 2) / u128::from(maximum);
    format!("{}.{}%", rounded / 10, rounded % 10)
}

fn number(value: f64) -> String {
    if value.abs() < 0.005 {
        return "0".into();
    }
    let text = format!("{value:.2}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

struct Use {
    busy: f64,
    held: f64,
    threads: f64,
}

fn usage(hour: &HourlyUse) -> Use {
    let threads = f64::from(hour.threads);
    let held = hour.held_avg.clamp(0.0, threads);
    let busy = hour.busy_avg.clamp(0.0, threads - held);
    Use {
        busy,
        held,
        threads,
    }
}

fn hours_since(from: Timestamp, time: Timestamp) -> f64 {
    #[allow(
        clippy::cast_precision_loss,
        reason = "Offsets within a week of seconds fit f64 exactly"
    )]
    let seconds = time.duration_since(from).as_secs() as f64;
    seconds / SECONDS_PER_HOUR
}

fn hourly(doc: &HistoryDoc, host_threads: u32, ctx: &Ctx) -> Region {
    let slots = f64::from(doc.days.max(1)) * 24.0;
    let scale = PLOT_WIDTH / slots;
    let from: Option<Timestamp> = doc.from.parse().ok();
    let to: Option<Timestamp> = doc.to.parse().ok();
    let axis = f64::from(
        doc.hourly
            .iter()
            .map(|hour| hour.threads)
            .max()
            .unwrap_or(0)
            .max(host_threads)
            .max(1),
    );
    let origin = axis_origin(doc, from, to, ctx);

    let mut points = Vec::new();
    let (mut busy_total, mut held_total, mut thread_total) = (0.0, 0.0, 0.0);
    for hour in &doc.hourly {
        let (Some(origin), Ok(time)) = (origin, hour.hour.parse::<Timestamp>()) else {
            continue;
        };
        if hours_since(origin, time) < 0.0 {
            continue;
        }
        let used = usage(hour);
        busy_total += used.busy;
        held_total += used.held;
        thread_total += used.threads;
        let x = ((hours_since(origin, time) + 0.5).clamp(0.0, slots)) * scale;
        let y = PLOT_HEIGHT - PLOT_HEIGHT * used.busy / axis;
        points.push((x, y));
    }

    let mut drawing = String::new();
    for step in 1..=3 {
        let y = PLOT_HEIGHT * f64::from(step) / 4.0;
        let _ = write!(
            drawing,
            r#"<line class="hg" x1="0" x2="{PLOT_WIDTH}" y1="{y}" y2="{y}"/>"#
        );
    }
    let (marks, labels) = day_marks(origin, slots, ctx);
    for x in marks {
        let _ = write!(
            drawing,
            r#"<line class="vg" x1="{0}" x2="{0}" y1="0" y2="{PLOT_HEIGHT}"/>"#,
            number(x * scale)
        );
    }
    if let Some(origin) = origin {
        for window in &doc.held_windows {
            if let Some(band) = held_band(window, origin, to, slots, axis) {
                drawing.push_str(&band);
            }
        }
    }
    if let (Some(first), Some(last)) = (points.first(), points.last()) {
        let coordinates: Vec<String> = points
            .iter()
            .map(|(x, y)| format!("{} {}", number(*x), number(*y)))
            .collect();
        let _ = write!(
            drawing,
            r#"<path class="fill" d="M{x0} {PLOT_HEIGHT} L{} L{x1} {PLOT_HEIGHT} Z"/><path class="line" d="M{}"/>"#,
            coordinates.join(" L"),
            coordinates.join(" L"),
            x0 = number(first.0),
            x1 = number(last.0),
        );
    }
    let _ = write!(
        drawing,
        r#"<line class="base" x1="0" x2="{PLOT_WIDTH}" y1="{PLOT_HEIGHT}" y2="{PLOT_HEIGHT}"/>"#
    );

    let (key, summary) = week_key(busy_total, held_total, thread_total);
    let missed = missed_starts(doc, ctx);

    let mut ylabels = String::new();
    for (top, value) in [(0, axis), (50, axis / 2.0), (100, 0.0)] {
        let _ = write!(
            ylabels,
            r#"<span style="top:{top}%">{}</span>"#,
            number(value)
        );
    }
    let mut xlabels = String::new();
    for (centre, name) in labels {
        let _ = write!(
            xlabels,
            r#"<span style="left:{}%">{}</span>"#,
            number(centre / slots * 100.0),
            esc(&name)
        );
    }
    region(
        "hourly",
        format!(
            r#"<section class="chart hourly" data-region="hourly"><h2>Threads in use, hourly</h2>{key}<div class="plot"><div class="ylab" aria-hidden="true">{ylabels}</div><svg class="area" viewBox="0 0 168 100" preserveAspectRatio="none" role="img" aria-label="{}">{drawing}</svg><div class="xlab" aria-hidden="true">{xlabels}</div></div>{missed}</section>"#,
            attr(&summary),
        ),
    )
}

fn week_key(busy: f64, held: f64, threads: f64) -> (String, String) {
    if threads <= 0.0 {
        return (
            String::new(),
            "Threads per hour over the week: no hours recorded".into(),
        );
    }
    let in_use = (100.0 * busy / threads).round();
    let held = (100.0 * held / threads).round();
    let idle = (100.0 - in_use - held).max(0.0);
    (
        format!(
            r#"<div class="key"><span><i class="k-use"></i>in use, {in_use}% of the week</span><span><i class="k-held"></i>held for you, {held}%</span><span><i class="k-idle"></i>idle, {idle}%</span></div>"#
        ),
        format!(
            "Threads per hour over the week: {in_use} percent in use, {held} percent held for you, {idle} percent idle"
        ),
    )
}

fn held_band(
    window: &HeldWindow,
    origin: Timestamp,
    window_end: Option<Timestamp>,
    slots: f64,
    axis: f64,
) -> Option<String> {
    let scale = PLOT_WIDTH / slots;
    let start = hours_since(origin, window.from.parse().ok()?).clamp(0.0, slots);
    let end = match &window.to {
        Some(to) => hours_since(origin, to.parse().ok()?),
        None => window_end.map_or(slots, |end| hours_since(origin, end)),
    }
    .clamp(start, slots);
    let height = (PLOT_HEIGHT * f64::from(window.threads) / axis).min(PLOT_HEIGHT);
    Some(format!(
        r#"<rect class="held" x="{}" y="0" width="{}" height="{}"/>"#,
        number(start * scale),
        number(((end - start) * scale).max(0.2)),
        number(height),
    ))
}

/// The axis starts on a local midnight so its days are the ones the per-day chart names, not a
/// rolling window that opens mid-day.
fn axis_origin(
    doc: &HistoryDoc,
    from: Option<Timestamp>,
    to: Option<Timestamp>,
    ctx: &Ctx,
) -> Option<Timestamp> {
    to.and_then(|end| first_day_start(end, doc.days.max(1), ctx))
        .or(from)
        .or_else(|| {
            doc.hourly
                .iter()
                .find_map(|hour| hour.hour.parse::<Timestamp>().ok())
        })
}

fn first_day_start(to: Timestamp, days: u32, ctx: &Ctx) -> Option<Timestamp> {
    let last = to.checked_sub(SignedDuration::from_nanos(1)).ok()?;
    let mut date = last.to_zoned_datetime(ctx.zone.clone()).date();
    for _ in 1..days {
        date = date.yesterday().ok()?;
    }
    date.to_zoned_datetime(ctx.zone.clone())
        .ok()
        .map(|start| start.timestamp())
}

fn day_marks(origin: Option<Timestamp>, slots: f64, ctx: &Ctx) -> (Vec<f64>, Vec<(f64, String)>) {
    let (mut marks, mut labels) = (Vec::new(), Vec::new());
    let Some(origin) = origin else {
        return (marks, labels);
    };
    let mut date = origin.to_zoned_datetime(ctx.zone.clone()).date();
    for _ in 0..MAX_DAY_CELLS {
        let (Ok(start), Ok(next)) = (
            date.to_zoned_datetime(ctx.zone.clone()),
            date.tomorrow()
                .and_then(|next| next.to_zoned_datetime(ctx.zone.clone())),
        ) else {
            break;
        };
        let start_hour = hours_since(origin, start.timestamp());
        if start_hour >= slots {
            break;
        }
        if start_hour > 0.0 {
            marks.push(start_hour);
        }
        let shown = (
            start_hour.max(0.0),
            hours_since(origin, next.timestamp()).min(slots),
        );
        if shown.1 - shown.0 >= MIN_LABELLED_HOURS {
            labels.push((
                f64::midpoint(shown.0, shown.1),
                fmt::weekday(start.timestamp(), &ctx.zone),
            ));
        }
        date = next.date();
    }
    (marks, labels)
}

fn waiting(days: &[DailyWait], ctx: &Ctx) -> Region {
    let peak = days.iter().map(|day| day.waited_ms).max().unwrap_or(0);
    let cells = f64::from(u32::try_from(days.len()).unwrap_or(u32::MAX));
    let width = (8.0 + BAR_SLOT * cells).max(316.0);
    let mut bars = String::new();
    let mut spoken = Vec::new();
    for (index, day) in days.iter().enumerate() {
        #[allow(
            clippy::cast_precision_loss,
            reason = "Bar positions are small pixel offsets"
        )]
        let x = 8.0 + BAR_SLOT * index as f64;
        #[allow(
            clippy::cast_precision_loss,
            reason = "Durations within a day of milliseconds fit f64 exactly"
        )]
        let share = if peak == 0 {
            0.0
        } else {
            day.waited_ms as f64 / peak as f64
        };
        let height = (BAR_TALLEST * share).max(BAR_FLOOR);
        let top = BAR_BASELINE - height;
        let opacity = if peak > 0 && day.waited_ms == peak {
            "1"
        } else {
            "0.55"
        };
        let name = day_name(&day.day, ctx);
        let value = minutes(day.waited_ms);
        let centre = x + BAR_WIDTH / 2.0;
        let _ = write!(
            bars,
            r##"<rect class="bar" x="{}" y="{}" width="{BAR_WIDTH}" height="{}" rx="3" fill="#E9CF8A" fill-opacity="{opacity}"/><text class="ax val" x="{}" y="{}" text-anchor="middle">{value}</text><text class="ax" x="{}" y="134" text-anchor="middle">{}</text>"##,
            number(x),
            number(top),
            number(height),
            number(centre),
            number(top - 6.0),
            number(centre),
            esc(&name),
        );
        spoken.push(format!("{name} {value}"));
    }
    let summary = if spoken.is_empty() {
        "Waiting added per day: none recorded".to_owned()
    } else {
        format!("Waiting added per day: {}", spoken.join(", "))
    };
    region(
        "waiting",
        format!(
            r#"<section class="waiting" data-region="waiting"><h2>Waiting added per day</h2><div class="chart bars"><svg viewBox="0 0 {} 140" role="img" aria-label="{}">{bars}<line class="base" x1="0" x2="{}" y1="{BAR_BASELINE}" y2="{BAR_BASELINE}"/></svg></div></section>"#,
            number(width),
            attr(&summary),
            number(width),
        ),
    )
}

fn day_name(day: &str, ctx: &Ctx) -> String {
    format!("{day}T12:00:00Z")
        .parse::<Timestamp>()
        .map_or_else(|_| day.to_owned(), |noon| fmt::weekday(noon, &ctx.zone))
}

fn minutes(ms: u64) -> String {
    let rounded = (u128::from(ms) + 30_000) / 60_000;
    match rounded {
        0 if ms > 0 => "<1m".into(),
        0..=59 => format!("{rounded}m"),
        _ => format!("{}h {:02}m", rounded / 60, rounded % 60),
    }
}

fn slowest(units: &[SlowUnit]) -> Region {
    let mut rows = String::new();
    for unit in units {
        let _ = write!(
            rows,
            r#"<tr><td class="repo">{}</td><td class="step">{}</td><td><code>{}</code></td><td class="median">{}</td><td class="runs">×{}</td></tr>"#,
            Html::text(fmt::repo_name(&unit.repo)),
            Html::text(&unit.step),
            Html::text(&unit.unit),
            fmt::elapsed(unit.median_ms),
            unit.runs,
        );
    }
    let table = if rows.is_empty() {
        String::new()
    } else {
        format!(r#"<table class="slow">{rows}</table>"#)
    };
    region(
        "slowest",
        format!(
            r#"<section class="slowest" data-region="slowest"><h2>Slowest units <span class="n">median</span></h2>{table}</section>"#
        ),
    )
}

fn missed_starts(doc: &HistoryDoc, ctx: &Ctx) -> String {
    let mut rows = String::new();
    for hour in &doc.hourly {
        let Some((ms, reason)) = hour.missed_start_totals() else {
            continue;
        };
        let when = local_time(&hour.hour, ctx);
        let corrected = hour
            .corrected
            .as_ref()
            .map_or_else(|| "—".to_owned(), |count| fmt::elapsed(count.missed_ms()));
        let _ = write!(
            rows,
            "<tr><th scope=\"row\">{}</th><td>{}</td><td>{corrected}</td><td>{}</td></tr>",
            Html::text(&when),
            fmt::elapsed(ms),
            Html::text(reason.unwrap_or("—"))
        );
    }
    if rows.is_empty() {
        return rows;
    }
    format!(
        r#"<div class="history-records"><h3>Missed starts</h3><table class="slow"><thead><tr><th>Hour</th><th>Time</th><th>Corrected</th><th>Top reason</th></tr></thead><tbody>{rows}</tbody></table></div>"#
    )
}

fn local_time(raw: &str, ctx: &Ctx) -> String {
    raw.parse::<Timestamp>().map_or_else(
        |_| raw.to_owned(),
        |time| {
            time.to_zoned_datetime(ctx.zone.clone())
                .strftime("%Y-%m-%d %H:%M:%S %:z")
                .to_string()
        },
    )
}

fn report_rows(doc: &HistoryDoc, ctx: &Ctx) -> String {
    let mut sections = String::new();
    if !doc.refused_calls.is_empty() {
        sections
            .push_str("<div class=\"history-records\"><h2>Refused calls</h2><ul class=\"mlist\">");
        for call in &doc.refused_calls {
            let _ = write!(
                sections,
                "<li><b>{}</b><div>{} · {} · {}<br>{}<br>First {}<br>Last {}</div></li>",
                call.count,
                Html::text(&call.op),
                Html::text(call.target.as_deref().unwrap_or("—")),
                Html::text(&call.client),
                Html::text(&call.result),
                Html::text(&local_time(&call.first, ctx)),
                Html::text(&local_time(&call.last, ctx))
            );
        }
        sections.push_str("</ul></div>");
    }
    if !doc.suggested_values.is_empty() {
        sections.push_str(
            "<div class=\"history-records\"><h2>Suggested values</h2><ul class=\"mlist\">",
        );
        for values in &doc.suggested_values {
            let _ = write!(
                sections,
                "<li><div>{} · {}<br>",
                Html::text(&values.repo),
                Html::text(&values.step)
            );
            if let Some(missing) = values.missing {
                let noun = if missing == 1 { "run" } else { "runs" };
                let _ = write!(sections, "Needs {missing} more {noun}");
            } else {
                for line in &values.lines {
                    let _ = write!(sections, "<code>{}</code><br>", Html::text(line));
                }
            }
            sections.push_str("</div></li>");
        }
        sections.push_str("</ul></div>");
    }
    sections
}

fn memory(doc: &HistoryDoc, ctx: &Ctx) -> Region {
    let memory = &doc.memory;
    let enforcing = doc.memory_rule() == "enforce";
    let mode = Html::text(doc.memory_rule());
    let report_rows = report_rows(doc, ctx);
    let ratio = fmt::ratio(memory.days_recorded, memory.days_required);
    let control = if enforcing {
        String::new()
    } else if memory.days_recorded >= memory.days_required {
        let args = attr(&json!({ "key": "memory.mode", "value": "enforce" }).to_string());
        format!(
            r#"<button type="button" data-op="config_set" data-args="{args}" data-cmd="aspc config set memory.mode enforce" data-write>Enforce</button>"#
        )
    } else {
        format!(
            r#"<span class="fine">Needs {} days of records; {} so far</span><button type="button" disabled data-write>Enforce</button>"#,
            memory.days_required, memory.days_recorded,
        )
    };
    let mut cells = String::new();
    for day in 0..memory.days_required.min(MAX_DAY_CELLS) {
        let on = if day < memory.days_recorded {
            r#" class="on""#
        } else {
            ""
        };
        let _ = write!(cells, "<i{on}></i>");
    }
    let mut list = format!(
        "<li><b>{}</b>paused starts</li><li><b>{}</b>waited starts</li>",
        memory.paused_starts, memory.waited_starts,
    );
    for stop in &memory.stops {
        let _ = write!(list, "<li><b>1</b>{}</li>", stop_line(stop, ctx));
    }
    for line in shadow_decisions(memory) {
        let _ = write!(list, "<li>{line}</li>");
    }
    region(
        "memory",
        format!(
            r#"<section class="mem" data-region="memory"><div class="mem-head"><h2>Memory limits <span class="n">{mode} · {ratio} days</span></h2><span class="enf">{control}</span></div><div class="days" role="img" aria-label="{} of {} days recorded">{cells}</div><ul class="mlist">{list}</ul>{report_rows}</section>"#,
            memory.days_recorded, memory.days_required,
        ),
    )
}

fn shadow_decisions(memory: &HistoryMemory) -> impl Iterator<Item = String> {
    let line = |count: Option<u64>, what: &str, noun: &str, tail: &str| {
        let count = count.filter(|&count| count > 0)?;
        let plural = if count == 1 { "" } else { "s" };
        Some(format!(
            "would have {what} {count} {noun}{plural}{tail} (shadow)"
        ))
    };
    [
        line(memory.shadow_paused_starts, "paused starts", "time", ""),
        line(memory.shadow_waited_starts, "made", "job", " wait"),
        line(memory.shadow_stops, "stopped", "job", ""),
    ]
    .into_iter()
    .flatten()
}

fn stop_line(stop: &MemoryStop, ctx: &Ctx) -> Html {
    let mut what = Vec::new();
    if let Some(repo) = &stop.repo {
        what.push(fmt::repo_name(repo));
    }
    if let Some(step) = &stop.step {
        what.push(step);
    }
    if what.is_empty() {
        what.push(&stop.job);
    }
    let when = stop.ts.parse::<Timestamp>().map_or_else(
        |_| stop.ts.clone(),
        |time| {
            format!(
                "{} {}",
                fmt::weekday(time, &ctx.zone),
                fmt::clock(time, &ctx.zone)
            )
        },
    );
    Html::text(&format!(
        "stopped {} · {} · {when}",
        what.join(" "),
        fmt::size(stop.bytes),
    ))
}
