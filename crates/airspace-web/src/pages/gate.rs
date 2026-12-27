use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};

use airspace_proto::{
    GateDetail, GateState, GateSummary, LogChunk, MAX_LOG_BYTES, Message, Outcome, PendingProposal,
    Request, Response, ShardState, ShardTimeline, StepDetail, StepState,
};
use jiff::Timestamp;
use serde_json::json;

use super::{Ctx, Page, PageError, PageRequest, Region, Tab, fmt, now};
use crate::backend::{QueryError, query};
use crate::html::{Html, attr, esc};

const RUN_ICON: &str = r#"<svg class="i st-run" viewBox="0 0 16 16" aria-hidden="true"><circle cx="8" cy="8" r="6" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M8 8 L6.3 3.3 A5 5 0 0 1 12.3 5.5 Z" fill="currentColor" stroke="none"/></svg>"#;
const WAIT_ICON: &str = r#"<svg class="i st-wait" viewBox="0 0 16 16" aria-hidden="true"><circle cx="8" cy="8" r="5.6" stroke-dasharray="2.2 2.6"/><circle cx="8" cy="2.4" r="1.4" fill="currentColor" stroke="none"/></svg>"#;
const PASS_ICON: &str = r#"<svg class="i st-pass" viewBox="0 0 16 16" aria-hidden="true"><path d="m3.4 8 3 3 6.2-6.3"/></svg>"#;
const FAIL_ICON: &str = r#"<svg class="i st-fail" viewBox="0 0 16 16" aria-hidden="true"><path d="m4.4 4.4 7.2 7.2m0-7.2-7.2 7.2"/></svg>"#;
const PRE_ICON: &str = r#"<svg class="i st-pre" viewBox="0 0 16 16" aria-hidden="true"><path d="M3.5 8a4.5 4.5 0 1 0 1.4-3.3M3.5 3v2.4h2.4"/></svg>"#;
const SKIP_ICON: &str =
    r#"<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><path d="M4 8h8"/></svg>"#;
const NEXT_ICON: &str =
    r#"<svg class="i arrow" viewBox="0 0 16 16" aria-hidden="true"><path d="m6 4 4 4-4 4"/></svg>"#;
const BACK_ICON: &str =
    r#"<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><path d="m10 4-4 4 4 4"/></svg>"#;
const COPY_ICON: &str = r#"<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><rect x="5.5" y="5.5" width="8" height="8" rx="1.5"/><path d="M10.5 3.5h-6a1 1 0 0 0-1 1v6"/></svg>"#;
const GUARD_ICON: &str = r#"<svg class="i guard" viewBox="0 0 16 16" aria-hidden="true"><path d="M8 2 13 4v4c0 3-2.2 5-5 6-2.8-1-5-3-5-6V4z"/></svg>"#;
const LANE_ICON: &str = r#"<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><path d="M4 2.5v11M12 2.5v11"/><circle cx="8" cy="5" r="1.4" fill="currentColor" stroke="none"/><circle cx="8" cy="10.5" r="1.4" fill="currentColor" stroke="none" opacity=".5"/></svg>"#;

const TAIL_BYTES: u32 = 262_144;
const TAIL_IDLE_SECONDS: i64 = 10;
const TAIL_ENTRIES: usize = 16;
const EMPTY_LOG: &str = "Log is empty";

pub fn list(request: &PageRequest<'_>) -> Result<Page, PageError> {
    let ctx = request.ctx;
    let gates = &request.snapshot.status.gates;
    let mut rows = String::new();
    let mut count = 0_usize;
    for gate in gates.iter().filter(|gate| gate.state == GateState::Running) {
        rows.push_str(now::running_row(gate, ctx).as_str());
        count += 1;
    }
    for gate in gates.iter().filter(|gate| gate.state == GateState::Queued) {
        rows.push_str(&queued_row(gate, ctx));
        count += 1;
    }
    let html = if count == 0 {
        r#"<section class="gate-list" data-region="gates"><div class="empty"><p><b>No gates running</b><a href="/">Now</a></p></div></section>"#.to_owned()
    } else {
        format!(
            r#"<section class="gate-list" data-region="gates"><h2>Gates <span class="n">{count}</span></h2><ol class="rows">{rows}</ol></section>"#
        )
    };
    Ok(Page {
        title: "Gates".into(),
        tab: Tab::Gates,
        regions: vec![Region {
            id: "gates".into(),
            html: Html::raw(html),
        }],
    })
}

fn queued_row(gate: &GateSummary, ctx: &Ctx) -> String {
    let waited = ticking(ctx, &gate.submitted_at, "queued ")
        .map(|time| format!(r#"<span class="t">{time}</span>"#))
        .unwrap_or_default();
    format!(
        r#"<li class="queued">{WAIT_ICON}<div><div class="head"><b>{}</b><span class="what">{}</span><code class="id"><a href="/gates/{}">{}</a></code>{waited}</div></div></li>"#,
        Html::text(fmt::repo_name(&gate.repo)),
        Html::text(&gate.gate),
        path_segment(&gate.id),
        Html::text(&gate.id),
    )
}

pub fn latest(request: &PageRequest<'_>) -> Result<String, PageError> {
    let newest = request
        .snapshot
        .status
        .gates
        .iter()
        .filter(|gate| gate.state != GateState::Finished)
        .filter_map(|gate| {
            gate.submitted_at
                .parse::<Timestamp>()
                .ok()
                .map(|time| (time, gate))
        })
        .max_by_key(|(time, _)| *time);

    let Some((_, gate)) = newest else {
        return Ok("/gates".into());
    };
    Ok(format!("/gates/{}", path_segment(&gate.id)))
}

pub(crate) fn shard_number(shard: &str) -> Option<u32> {
    if shard.bytes().all(|byte| byte.is_ascii_digit()) {
        return shard.parse().ok().filter(|&number| number != 0);
    }
    None
}

pub fn render(request: &PageRequest<'_>) -> Result<Page, PageError> {
    let id = request.params.first().ok_or(PageError::NotFound)?;
    let detail = read_detail(request, id)?;
    let selected = select(&detail, &request.query);
    let tail = match selected {
        Some(shard) if shard.log.is_some() => Some(tail_text(request, &detail, shard)?),
        _ => None,
    };
    let ctx = request.ctx;
    let multi = distinct_steps(&detail) > 1;
    let region = |id: &str, html: Html| Region {
        id: id.into(),
        html,
    };
    Ok(Page {
        title: "Gate".into(),
        tab: Tab::Gates,
        regions: vec![
            region("title", title_region(&detail, ctx)),
            region("chain", chain_region(&detail)),
            region("timeline", timeline_region(&detail, selected, multi, ctx)),
            region(
                "log",
                log_region(&detail, selected, tail.as_deref(), multi, ctx),
            ),
            region("plan", plan_region(&detail, selected)),
            region("lint", lint_region(&detail)),
        ],
    })
}

fn read_detail(request: &PageRequest<'_>, id: &str) -> Result<GateDetail, PageError> {
    match query(
        request.backend,
        Message::Request(Request::GateDetail { id: id.into() }),
    ) {
        Ok(Message::Response(Response::GateDetail(detail))) if detail.id == id => Ok(*detail),
        Ok(_) => Err(QueryError::Unavailable.into()),
        Err(QueryError::Refused { code, .. }) if code == "unknown_id" => Err(PageError::NotFound),
        Err(error) => Err(error.into()),
    }
}

fn select<'a>(detail: &'a GateDetail, query: &[(String, String)]) -> Option<&'a ShardTimeline> {
    let value = |key: &str| {
        query
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    };
    if let (Some(step), Some(number)) = (value("step"), value("shard").and_then(shard_number))
        && let Some(shard) = detail
            .shards
            .iter()
            .find(|shard| shard.step == step && shard.shard == number)
    {
        return Some(shard);
    }
    [ShardState::Failed, ShardState::Running]
        .into_iter()
        .find_map(|state| detail.shards.iter().find(|shard| shard.state == state))
}

fn distinct_steps(detail: &GateDetail) -> usize {
    let mut steps: Vec<&str> = detail
        .shards
        .iter()
        .map(|shard| shard.step.as_str())
        .collect();
    steps.sort_unstable();
    steps.dedup();
    steps.len()
}

fn millis(text: &str) -> Option<i64> {
    text.parse::<Timestamp>()
        .ok()
        .map(Timestamp::as_millisecond)
}

fn ticking(ctx: &Ctx, since: &str, prefix: &str) -> Option<String> {
    let start: Timestamp = since.parse().ok()?;
    let elapsed = ctx.now.duration_since(start).as_millis().max(0);
    let shown = fmt::elapsed(u64::try_from(elapsed).unwrap_or(u64::MAX));
    Some(format!(
        r#"<time datetime="{}" data-tick data-tick-prefix="{}">{prefix}{shown}</time>"#,
        attr(since),
        attr(prefix),
    ))
}

fn path_segment(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn shell_word(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_./:=@+,".contains(&byte))
    {
        value.into()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

fn outcome_word(outcome: Option<Outcome>) -> (&'static str, &'static str, &'static str) {
    match outcome {
        Some(Outcome::Passed) => ("st-pass", PASS_ICON, "passed"),
        Some(Outcome::Failed) => ("st-fail", FAIL_ICON, "failed"),
        Some(Outcome::Cancelled) => ("st-fail", FAIL_ICON, "cancelled"),
        Some(Outcome::Deadline) => ("st-fail", FAIL_ICON, "deadline"),
        Some(Outcome::Error) => ("st-fail", FAIL_ICON, "error"),
        Some(Outcome::Skipped) => ("st-fail", FAIL_ICON, "skipped"),
        Some(Outcome::Preempted) => ("st-pre", PRE_ICON, "preempted"),
        Some(Outcome::ResourceInterrupted) => ("st-pre", PRE_ICON, "interrupted"),
        Some(Outcome::Queued) | None => ("st-wait", WAIT_ICON, "finished"),
    }
}

fn title_region(detail: &GateDetail, ctx: &Ctx) -> Html {
    let (class, icon, text) = match detail.state {
        GateState::Queued => (
            "st-wait",
            WAIT_ICON,
            ticking(ctx, &detail.submitted_at, "queued · ").unwrap_or_else(|| "queued".into()),
        ),
        GateState::Running => (
            "st-run",
            RUN_ICON,
            ticking(
                ctx,
                detail.started_at.as_deref().unwrap_or(&detail.submitted_at),
                "running · ",
            )
            .unwrap_or_else(|| "running".into()),
        ),
        GateState::Finished => {
            let outcome = detail
                .result
                .as_ref()
                .map(|result| result.outcome)
                .or(detail.outcome);
            let (class, icon, word) = outcome_word(outcome);
            let wall = detail
                .result
                .as_ref()
                .map(|result| result.wall_ms)
                .or_else(|| {
                    let start = millis(detail.started_at.as_deref()?)?;
                    let end = millis(detail.finished_at.as_deref()?)?;
                    u64::try_from(end.saturating_sub(start)).ok()
                });
            let text = match wall {
                Some(wall) => format!("{word} · {}", fmt::elapsed(wall)),
                None => word.to_owned(),
            };
            (class, icon, text)
        }
    };
    let cancel = if detail.state == GateState::Finished {
        String::new()
    } else {
        let args = attr(&json!({ "id": detail.id }).to_string());
        let command = attr(&format!("aspc cancel {}", shell_word(&detail.id)));
        format!(
            r#"<button type="button" class="quiet" data-op="cancel" data-args="{args}" data-cmd="{command}" data-write>Cancel gate</button>"#
        )
    };
    Html::raw(format!(
        r#"<section class="gate-head" data-region="title"><a class="crumb" href="/">{BACK_ICON}Now</a><div class="title"><h1>{} · {}</h1><code class="id">{}</code><span class="state {class}">{icon}{text}</span><span class="end">{cancel}</span></div></section>"#,
        Html::text(fmt::repo_name(&detail.repo)),
        Html::text(&detail.gate),
        Html::text(&detail.id),
    ))
}

fn chain_region(detail: &GateDetail) -> Html {
    if detail.steps.is_empty() {
        return Html::raw(r#"<div class="chain" data-region="chain" hidden></div>"#);
    }
    let mut items = String::new();
    for (index, step) in detail.steps.iter().enumerate() {
        if index > 0 {
            items.push_str(NEXT_ICON);
        }
        items.push_str(&step_item(step));
    }
    Html::raw(format!(
        r#"<div class="chain" data-region="chain" role="group" aria-label="Steps">{items}</div>"#
    ))
}

fn step_item(step: &StepDetail) -> String {
    let (icon, state) = match step.state {
        StepState::Waiting => (WAIT_ICON, "waiting"),
        StepState::Running => (RUN_ICON, "running"),
        StepState::Passed => (PASS_ICON, "passed"),
        StepState::Failed => (FAIL_ICON, "failed"),
        StepState::Skipped => (SKIP_ICON, "skipped"),
    };
    let finished = matches!(
        step.state,
        StepState::Passed | StepState::Failed | StepState::Skipped
    );
    let shards = if step.shards_total == 1 {
        "shard"
    } else {
        "shards"
    };
    let threads = if step.threads_max == 1 {
        "thread"
    } else {
        "threads"
    };
    let (shown, spoken) = if finished {
        (
            format!("{} {}", Html::text(&step.step), fmt::elapsed(step.wall_ms)),
            format!("{} {state} in {}", step.step, fmt::elapsed(step.wall_ms)),
        )
    } else if step.shards_total > 0 {
        (
            format!(
                "{} · {} {shards} · ≤{} {threads}",
                Html::text(&step.step),
                step.shards_total,
                step.threads_max,
            ),
            format!(
                "{} {state}, {} of {} {shards} done, up to {} {threads}",
                step.step, step.shards_done, step.shards_total, step.threads_max,
            ),
        )
    } else {
        (
            Html::text(&step.step).to_string(),
            format!("{} {state}", step.step),
        )
    };
    format!(
        r#"<span aria-label="{}">{icon}{shown}</span>"#,
        attr(&spoken)
    )
}

fn state_word(state: ShardState) -> &'static str {
    match state {
        ShardState::Queued => "queued",
        ShardState::Provisioning => "provisioning",
        ShardState::Running => "running",
        ShardState::Passed => "passed",
        ShardState::Failed => "failed",
        ShardState::Interrupted => "interrupted",
        ShardState::Retrying => "retrying",
        ShardState::Guard => "guard",
    }
}

fn percent(value: i64, length: i64) -> String {
    let value = i128::from(value.clamp(0, length));
    let length = i128::from(length.max(1));
    let tenths = (value * 1000 + length / 2) / length;
    format!("{}.{}%", tenths / 10, tenths % 10)
}

const AXIS_STEPS_MS: [i64; 13] = [
    1_000, 2_000, 5_000, 10_000, 15_000, 30_000, 60_000, 120_000, 300_000, 600_000, 900_000,
    1_800_000, 3_600_000,
];

fn axis_step(length: i64) -> i64 {
    AXIS_STEPS_MS
        .into_iter()
        .find(|step| length / step <= 4)
        .unwrap_or_else(|| (length / 4 / 3_600_000 + 1) * 3_600_000)
}

fn axis_label(ms: i64) -> String {
    let seconds = u64::try_from(ms / 1_000).unwrap_or(0);
    match seconds {
        0 => "0".into(),
        1..=59 => format!("{seconds}s"),
        60..=3599 if seconds % 60 == 0 => format!("{}m", seconds / 60),
        _ => fmt::elapsed(seconds * 1_000),
    }
}

#[derive(Clone, Copy)]
struct Span {
    origin: i64,
    end: i64,
    edge: i64,
    live: bool,
    now: i64,
}

impl Span {
    fn length(self) -> i64 {
        self.end.saturating_sub(self.origin).max(1)
    }

    fn bar(self, class: &str, from: i64, to: i64) -> String {
        let from = from.clamp(self.origin, self.end);
        let to = to.clamp(from, self.end);
        format!(
            r#"<i class="b {class}" style="left:{};width:{}"></i>"#,
            percent(from - self.origin, self.length()),
            percent(to - from, self.length()),
        )
    }
}

fn estimate_end(shard: &ShardTimeline, started: i64) -> Option<i64> {
    let estimate = shard.estimate_ms?;
    Some(started.saturating_add(i64::try_from(estimate).unwrap_or(i64::MAX)))
}

fn gate_span(detail: &GateDetail, ctx: &Ctx) -> Span {
    let live = detail.state != GateState::Finished;
    let now = ctx.now.as_millisecond();
    let mut points: Vec<i64> = Vec::new();
    points.extend(millis(
        detail.started_at.as_deref().unwrap_or(&detail.submitted_at),
    ));
    points.extend(detail.finished_at.as_deref().and_then(millis));
    if live {
        points.push(now);
    }
    for shard in &detail.shards {
        for time in [&shard.queued_at, &shard.started_at, &shard.finished_at]
            .into_iter()
            .flatten()
        {
            points.extend(millis(time));
        }
        if shard.state == ShardState::Running
            && let Some(started) = shard.started_at.as_deref().and_then(millis)
        {
            points.extend(estimate_end(shard, started));
        }
    }
    let origin = points.iter().copied().min().unwrap_or(now);
    let end = points.iter().copied().max().unwrap_or(origin);
    Span {
        origin,
        end,
        edge: if live { now } else { end },
        live,
        now,
    }
}

fn shard_bars(shard: &ShardTimeline, span: Span) -> String {
    let queued = shard.queued_at.as_deref().and_then(millis);
    let started = shard.started_at.as_deref().and_then(millis);
    let finished = shard.finished_at.as_deref().and_then(millis);
    let mut bars = String::new();
    let Some(started) = started else {
        if let Some(queued) = queued {
            let class = match shard.state {
                ShardState::Provisioning | ShardState::Guard => "w",
                ShardState::Retrying | ShardState::Interrupted => "q pre",
                _ => "q",
            };
            bars.push_str(&span.bar(class, queued, span.edge));
        }
        return bars;
    };
    if let Some(queued) = queued.filter(|queued| *queued < started) {
        bars.push_str(&span.bar("q", queued, started));
    }
    let class = match shard.state {
        ShardState::Passed => "p",
        ShardState::Failed => "f",
        ShardState::Interrupted | ShardState::Retrying => "pre",
        ShardState::Provisioning | ShardState::Guard => "w",
        ShardState::Running | ShardState::Queued => "r",
    };
    let stop = finished.unwrap_or(span.edge).max(started);
    bars.push_str(&span.bar(class, started, stop));
    if shard.state == ShardState::Running
        && let Some(until) = estimate_end(shard, started).filter(|until| *until > stop)
    {
        bars.push_str(&span.bar("est", stop, until));
    }
    bars
}

fn shard_row(
    detail: &GateDetail,
    shard: &ShardTimeline,
    chosen: bool,
    multi: bool,
    span: Span,
) -> String {
    let wash = match (chosen, shard.state) {
        (false, _) => "",
        (true, ShardState::Failed) => r#"<span class="sel-row bad"></span>"#,
        (true, _) => r#"<span class="sel-row"></span>"#,
    };
    let name = if multi {
        format!("{} {}", shard.step, shard.shard)
    } else {
        format!("shard {}", shard.shard)
    };
    let mark = if shard.guard { GUARD_ICON } else { "" };
    let class = if chosen { "lb sel" } else { "lb" };
    let href = format!(
        "/gates/{}?step={}&amp;shard={}",
        path_segment(&detail.id),
        path_segment(&shard.step),
        shard.shard,
    );
    let hint = attr(&format!("{name} · {}", state_word(shard.state)));
    format!(
        r#"<a class="{class}" href="{href}">{}{mark}</a><div class="tr" title="{hint}">{wash}{}</div>"#,
        Html::text(&name),
        shard_bars(shard, span),
    )
}

fn timeline_region(
    detail: &GateDetail,
    selected: Option<&ShardTimeline>,
    multi: bool,
    ctx: &Ctx,
) -> Html {
    if detail.shards.is_empty() {
        return Html::raw(r#"<div class="tl" data-region="timeline" hidden></div>"#);
    }
    let span = gate_span(detail, ctx);
    let length = span.length();
    let rows: String = detail
        .shards
        .iter()
        .map(|shard| {
            let chosen = selected.is_some_and(|chosen| std::ptr::eq(chosen, shard));
            shard_row(detail, shard, chosen, multi, span)
        })
        .collect();
    let step = axis_step(length);
    let mut axis = String::new();
    for tick in (0..=length).step_by(usize::try_from(step).unwrap_or(1)) {
        let _ = write!(
            axis,
            r#"<span style="left:{}">{}</span>"#,
            percent(tick, length),
            axis_label(tick),
        );
    }
    let nowline = if span.live && (span.origin..=span.end).contains(&span.now) {
        let thousandths = (i128::from(span.now - span.origin) * 1000 + i128::from(length) / 2)
            / i128::from(length);
        format!(
            r#"<span class="nowline" style="--now:{}.{:03}"><span>now</span></span>"#,
            thousandths / 1000,
            thousandths % 1000,
        )
    } else {
        String::new()
    };
    Html::raw(format!(
        r#"<div class="tl" data-region="timeline" role="group" aria-label="Shard timeline" style="--grid:{}">{rows}<div class="axis">{axis}</div>{nowline}</div>"#,
        percent(step, length),
    ))
}

fn shard_status(shard: &ShardTimeline, ctx: &Ctx) -> String {
    let duration = shard
        .started_at
        .as_deref()
        .and_then(millis)
        .and_then(|start| {
            let end = match shard.finished_at.as_deref().and_then(millis) {
                Some(end) => end,
                None if shard.state == ShardState::Running => ctx.now.as_millisecond(),
                None => return None,
            };
            u64::try_from(end.saturating_sub(start)).ok()
        })
        .map(fmt::elapsed);
    let after = |lead: &str| match &duration {
        Some(duration) => format!("{lead} {duration}"),
        None => lead.split(' ').next().unwrap_or(lead).to_owned(),
    };
    let mut text = match shard.state {
        ShardState::Passed => after("passed in"),
        ShardState::Failed => after("failed after"),
        ShardState::Interrupted => after("interrupted after"),
        ShardState::Running => after("running ·"),
        ShardState::Queued => "queued".into(),
        ShardState::Provisioning => "provisioning".into(),
        ShardState::Retrying => format!("retrying · attempt {}", shard.attempts),
        ShardState::Guard => "guard · waiting".into(),
    };
    match shard.units.len() {
        0 => {}
        1 => text.push_str(" · 1 unit"),
        count => {
            let _ = write!(text, " · {count} units");
        }
    }
    text
}

fn log_region(
    detail: &GateDetail,
    selected: Option<&ShardTimeline>,
    tail: Option<&str>,
    multi: bool,
    ctx: &Ctx,
) -> Html {
    let Some(shard) = selected else {
        return Html::raw(
            r#"<section class="gate-log" data-region="log"><p class="fine">No shard selected</p></section>"#,
        );
    };
    let heading = if multi {
        format!("{} · shard {}", shard.step, shard.shard)
    } else {
        format!("Shard {}", shard.shard)
    };
    let command = attr(&format!(
        "aspc repro {} --shard {}",
        shell_word(&detail.id),
        shard.shard,
    ));
    let full = if shard.log.is_some() {
        format!(
            r#"<a class="btn quiet" href="/gates/{}/log/{}/{}">Full log</a>"#,
            path_segment(&detail.id),
            path_segment(&shard.step),
            shard.shard,
        )
    } else {
        String::new()
    };
    let body = match tail.filter(|text| !text.is_empty()) {
        Some(text) => log_lines(text),
        None => format!(r#"<span class="dim">{EMPTY_LOG}</span>"#),
    };
    Html::raw(format!(
        r#"<section class="gate-log" data-region="log"><h2>{} <span class="n">{}</span></h2><div class="acts"><button type="button" data-copy="{command}" data-cmd="{command}">{COPY_ICON}Copy repro command</button>{full}</div><div class="log" tabindex="0" role="region" aria-label="{}">{body}</div></section>"#,
        Html::text(&heading),
        Html::text(&shard_status(shard, ctx)),
        attr(&format!("{heading} log")),
    ))
}

fn log_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let text = text.strip_suffix('\n').unwrap_or(text);
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let trimmed = line.trim_end_matches('\r');
        let class = if trimmed.starts_with("--- FAIL")
            || trimmed == "FAIL"
            || trimmed.starts_with("FAIL ")
            || trimmed.starts_with("FAIL\t")
            || trimmed.starts_with("panic:")
        {
            "bad"
        } else if trimmed.starts_with("=== ")
            || trimmed.starts_with("--- PASS")
            || trimmed.starts_with("ok ")
            || trimmed.starts_with("ok\t")
        {
            "dim"
        } else {
            ""
        };
        if class.is_empty() {
            out.push_str(&esc(trimmed));
        } else {
            let _ = write!(out, r#"<span class="{class}">{}</span>"#, esc(trimmed));
        }
    }
    out
}

struct Chip {
    class: &'static str,
    icon: &'static str,
    label: &'static str,
    spoken: &'static str,
}

fn plan_region(detail: &GateDetail, selected: Option<&ShardTimeline>) -> Html {
    let mut rows = String::new();
    if let Some(shard) = selected {
        let proposals: Vec<&PendingProposal> = detail
            .proposals
            .iter()
            .filter(|proposal| proposal.step == shard.step && shard.units.contains(&proposal.unit))
            .collect();
        if proposals.is_empty() {
            if shard.serial || shard.guard {
                rows.push_str(&plan_row(None, shard));
            }
        } else {
            for proposal in proposals {
                rows.push_str(&plan_row(Some(proposal), shard));
            }
        }
    }
    Html::raw(format!(
        r#"<section class="gate-plan" data-region="plan">{rows}</section>"#
    ))
}

fn plan_row(proposal: Option<&PendingProposal>, shard: &ShardTimeline) -> String {
    let mut chips = Vec::new();
    if let Some(proposal) = proposal {
        chips.push(if proposal.failed_in_parallel {
            Chip {
                class: "x",
                icon: FAIL_ICON,
                label: "shared",
                spoken: "Failed beside other shards",
            }
        } else {
            Chip {
                class: "",
                icon: PASS_ICON,
                label: "shared",
                spoken: "Passed beside other shards",
            }
        });
    }
    let alone = if shard.guard || shard.serial {
        Some(match shard.state {
            ShardState::Passed => ("", PASS_ICON, "Passed alone"),
            ShardState::Failed => ("x", FAIL_ICON, "Failed alone"),
            ShardState::Running => ("", RUN_ICON, "Running alone"),
            _ if shard.guard => ("q", GUARD_ICON, "Waits to run alone"),
            _ => ("q", WAIT_ICON, "Waits to run alone"),
        })
    } else {
        proposal.map(|proposal| {
            if proposal.passed_alone {
                ("", PASS_ICON, "Passed alone")
            } else {
                ("q", WAIT_ICON, "Reruns alone")
            }
        })
    };
    if let Some((class, icon, spoken)) = alone {
        chips.push(Chip {
            class,
            icon,
            label: "alone",
            spoken,
        });
    }
    if shard.serial {
        chips.push(Chip {
            class: "",
            icon: LANE_ICON,
            label: "serial lane",
            spoken: "In the serial lane",
        });
    } else if proposal.is_some() {
        chips.push(Chip {
            class: "q",
            icon: LANE_ICON,
            label: "serial lane",
            spoken: "Joins the serial lane if it passes",
        });
    }
    let spoken = chips
        .iter()
        .map(|chip| chip.spoken)
        .collect::<Vec<_>>()
        .join("; ");
    let mut list = String::new();
    for (index, chip) in chips.iter().enumerate() {
        if index > 0 {
            let _ = write!(list, r#"<li class="sep">{NEXT_ICON}</li>"#);
        }
        let class = if chip.class.is_empty() {
            String::new()
        } else {
            format!(r#" class="{}""#, chip.class)
        };
        let _ = write!(list, "<li{class}>{}{}</li>", chip.icon, chip.label);
    }
    let unit = proposal
        .map(|proposal| {
            format!(
                r#"<span class="unit">{}</span>"#,
                Html::text(&proposal.unit)
            )
        })
        .unwrap_or_default();
    format!(
        r#"<div>{unit}<ol class="plan" aria-label="{}">{list}</ol></div>"#,
        attr(&spoken),
    )
}

fn lint_region(detail: &GateDetail) -> Html {
    let mut rows = String::new();
    for finding in &detail.lint {
        let _ = write!(
            rows,
            r#"<p class="lint" title="{}">{WAIT_ICON}<span>{}</span><code>{}:{}</code></p>"#,
            attr(&finding.message),
            Html::text(&finding.rule),
            Html::text(&finding.path),
            finding.line,
        );
    }
    Html::raw(format!(
        r#"<section class="gate-lint" data-region="lint">{rows}</section>"#
    ))
}

struct Tail {
    end: u64,
    text: String,
}

type TailCell = Arc<Mutex<Option<Tail>>>;
type TailKey = (String, String, u32);

static TAILS: Mutex<BTreeMap<TailKey, (Timestamp, TailCell)>> = Mutex::new(BTreeMap::new());

fn tail_cell(key: TailKey, now: Timestamp) -> TailCell {
    let mut cells = TAILS.lock().unwrap_or_else(PoisonError::into_inner);
    cells.retain(|_, (used, _)| now.duration_since(*used).as_secs() <= TAIL_IDLE_SECONDS);
    if !cells.contains_key(&key)
        && cells.len() >= TAIL_ENTRIES
        && let Some(oldest) = cells
            .iter()
            .min_by_key(|(_, (used, _))| *used)
            .map(|(key, _)| key.clone())
    {
        cells.remove(&oldest);
    }
    let entry = cells.entry(key).or_insert_with(|| (now, Arc::default()));
    entry.0 = now;
    Arc::clone(&entry.1)
}

fn forget_tail(key: &TailKey) {
    TAILS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(key);
}

fn drop_first_line(text: &mut String) {
    if let Some(newline) = text.find('\n') {
        text.drain(..=newline);
    }
}

fn cap_text(text: &mut String) {
    let limit = TAIL_BYTES as usize;
    if text.len() > limit {
        let mut cut = text.len() - limit;
        while !text.is_char_boundary(cut) {
            cut += 1;
        }
        text.drain(..cut);
        drop_first_line(text);
    }
}

fn read_chunk(
    request: &PageRequest<'_>,
    shard: &ShardTimeline,
    id: &str,
    offset: u64,
    max_bytes: u32,
) -> Result<LogChunk, QueryError> {
    let reply = query(
        request.backend,
        Message::Request(Request::Log {
            id: id.into(),
            step: shard.step.clone(),
            shard: shard.shard,
            offset,
            max_bytes,
        }),
    )?;
    match reply {
        Message::Response(Response::Log(chunk))
            if chunk.id == id
                && chunk.step == shard.step
                && chunk.shard == shard.shard
                && chunk.offset == offset =>
        {
            Ok(chunk)
        }
        _ => Err(QueryError::Unavailable),
    }
}

/// The daemon decodes lossily, so `data.len()` can exceed the bytes read.
fn next_offset(chunk: &LogChunk, offset: u64, max_bytes: u32) -> u64 {
    if chunk.eof {
        offset
            .saturating_add(chunk.data.len() as u64)
            .min(chunk.size_bytes)
    } else {
        offset.saturating_add(u64::from(max_bytes))
    }
}

fn fresh_tail(
    request: &PageRequest<'_>,
    shard: &ShardTimeline,
    id: &str,
) -> Result<Tail, QueryError> {
    let size = read_chunk(request, shard, id, 0, 1)?.size_bytes;
    if size == 0 {
        return Ok(Tail {
            end: 0,
            text: String::new(),
        });
    }
    let offset = size.saturating_sub(u64::from(TAIL_BYTES));
    let chunk = read_chunk(request, shard, id, offset, TAIL_BYTES)?;
    let end = next_offset(&chunk, offset, TAIL_BYTES);
    let mut text = chunk.data;
    if offset > 0 {
        drop_first_line(&mut text);
    }
    Ok(Tail { end, text })
}

fn tail_text(
    request: &PageRequest<'_>,
    detail: &GateDetail,
    shard: &ShardTimeline,
) -> Result<String, QueryError> {
    let key = (detail.id.clone(), shard.step.clone(), shard.shard);
    if shard.state != ShardState::Running {
        forget_tail(&key);
        return Ok(fresh_tail(request, shard, &detail.id)?.text);
    }
    let cell = tail_cell(key, request.ctx.now);
    let mut slot = cell.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(tail) = slot.as_mut() {
        let chunk = read_chunk(request, shard, &detail.id, tail.end, MAX_LOG_BYTES)?;
        if chunk.size_bytes >= tail.end {
            tail.end = next_offset(&chunk, tail.end, MAX_LOG_BYTES);
            tail.text.push_str(&chunk.data);
            cap_text(&mut tail.text);
            return Ok(tail.text.clone());
        }
    }
    let tail = fresh_tail(request, shard, &detail.id)?;
    let text = tail.text.clone();
    *slot = Some(tail);
    Ok(text)
}

pub fn full_log(request: &PageRequest<'_>, writer: &mut dyn Write) -> Result<(), PageError> {
    stream_log(request, writer, |_| true)
}

pub(crate) fn stream_log(
    request: &PageRequest<'_>,
    writer: &mut dyn Write,
    authorized: impl Fn(bool) -> bool,
) -> Result<(), PageError> {
    let [id, step, shard] = request.params.as_slice() else {
        return Err(PageError::NotFound);
    };
    let shard = shard_number(shard).ok_or(PageError::NotFound)?;
    let mut offset = 0;
    loop {
        if !authorized(false) {
            return Err(PageError::Unauthorized);
        }
        let reply = query(
            request.backend,
            Message::Request(Request::Log {
                id: id.clone(),
                step: step.clone(),
                shard,
                offset,
                max_bytes: MAX_LOG_BYTES,
            }),
        );
        let chunk = match reply {
            Ok(Message::Response(Response::Log(chunk)))
                if chunk.id == *id
                    && chunk.step == *step
                    && chunk.shard == shard
                    && chunk.offset == offset
                    && (chunk.eof || !chunk.data.is_empty()) =>
            {
                Ok(chunk)
            }
            Err(QueryError::Refused { code, .. })
                if matches!(code.as_str(), "unknown_id" | "unknown_shard") =>
            {
                Err(PageError::NotFound)
            }
            Err(error) => Err(error.into()),
            Ok(_) => Err(QueryError::Unavailable.into()),
        };
        if !authorized(offset == 0 && chunk.is_ok()) {
            return Err(PageError::Unauthorized);
        }
        let chunk = chunk?;
        writer
            .write_all(chunk.data.as_bytes())
            .map_err(|_| QueryError::Unavailable)?;
        if chunk.eof {
            return Ok(());
        }
        // The daemon reads a full window before EOF. Its lossy UTF-8 conversion can change the length.
        offset = offset
            .checked_add(u64::from(MAX_LOG_BYTES))
            .ok_or(QueryError::Unavailable)?;
    }
}
