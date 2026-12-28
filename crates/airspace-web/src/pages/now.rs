use std::fmt::Write as _;

use airspace_proto::{
    GateState, GateSummary, JobKind, NeedKind, PendingProposal, QueueEntry, RunningEntry,
    ShardState, StepSummary,
};
use jiff::Timestamp;
use serde_json::json;

use super::svg::Cell;
use super::{Ctx, Page, PageError, PageRequest, Region, Snapshot, Tab, fmt, svg};
use crate::html::{Html, attr};

const RUN_ICON: &str = r#"<svg class="i st-run" viewBox="0 0 16 16" aria-hidden="true"><circle cx="8" cy="8" r="6" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M8 8 L6.3 3.3 A5 5 0 0 1 12.3 5.5 Z" fill="currentColor" stroke="none"/></svg>"#;
const WAIT_ICON: &str = r#"<svg class="i st-wait" viewBox="0 0 16 16" aria-hidden="true"><circle cx="8" cy="8" r="5.6" stroke-dasharray="2.2 2.6"/><circle cx="8" cy="2.4" r="1.4" fill="currentColor" stroke="none"/></svg>"#;
const PASS_ICON: &str =
    r#"<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><path d="m3.4 8 3 3 6.2-6.3"/></svg>"#;
const FAIL_ICON: &str = r#"<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><path d="m4.4 4.4 7.2 7.2m0-7.2-7.2 7.2"/></svg>"#;
const MINUS_ICON: &str =
    r#"<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><path d="M4 8h8"/></svg>"#;
const PLUS_ICON: &str =
    r#"<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><path d="M8 4v8M4 8h8"/></svg>"#;
const LANE_ICON: &str = r#"<svg class="i lane-icon" viewBox="0 0 16 16" aria-hidden="true"><path d="M4 2.5v11M12 2.5v11"/><circle cx="8" cy="5" r="1.4" fill="currentColor" stroke="none"/><circle cx="8" cy="10.5" r="1.4" fill="currentColor" stroke="none" opacity=".5"/></svg>"#;

const RING_OUTER: f64 = 92.0;
const RING_INNER: f64 = 76.0;
const RING_GAP_DEGREES: f64 = 2.2;
const MEMORY_RADIUS: f64 = 62.0;
const MARGIN_TICK_INNER: f64 = 56.0;
const MARGIN_TICK_OUTER: f64 = 68.0;
const MAX_PIPS: u64 = 32;

const SERIAL_REASON: &str = "fails when run beside other shards; passes alone";

pub(super) fn limits_reading(status: &airspace_proto::StatusDoc) -> Option<(String, String)> {
    let profile = status.facts.profile.as_ref().filter(|profile| {
        super::profiles::has_limits(profile) && profile.name == status.profile.name
    })?;
    let cpu = status.facts.cpu_used.map_or_else(
        || {
            status
                .running
                .iter()
                .map(|job| u64::from(job.threads))
                .fold(0, u64::saturating_add)
                .to_string()
        },
        |used| {
            let mut rounded = format!("{used:.1}");
            if rounded.ends_with(".0") {
                rounded.truncate(rounded.len() - 2);
            }
            rounded
        },
    );
    let memory = status.facts.memory_used.unwrap_or_else(|| {
        status
            .running
            .iter()
            .map(|job| job.mem_current)
            .fold(0, u64::saturating_add)
    });
    let (memory_used, memory_limit) = (fmt::size(memory), fmt::size(profile.memory_bytes));
    let memory_used = memory_used
        .rsplit_once(' ')
        .zip(memory_limit.rsplit_once(' '))
        .filter(|((_, used_unit), (_, limit_unit))| used_unit == limit_unit)
        .map_or(memory_used.as_str(), |((amount, _), _)| amount);
    let summary = format!(
        "{cpu} of {} CPUs · {memory_used} of {memory_limit}",
        profile.cpu
    );
    let mut notes = Vec::new();
    if memory > profile.memory_bytes {
        notes.push(format!(
            "over the limit by {}; new work waits",
            fmt::size(memory - profile.memory_bytes)
        ));
    }
    if let Some(note) = status.facts.notes.iter().find(|note| {
        note.as_str() == "limits starts only" || note.starts_with("limits starts only: ")
    }) {
        let reason = note
            .strip_prefix("limits starts only: ")
            .unwrap_or(&status.enforcement.reason);
        notes.push(format!("Limits apply to new starts only · {reason}"));
    }
    Some((summary, notes.join(" · ")))
}

pub fn render(request: &PageRequest<'_>) -> Result<Page, PageError> {
    let snapshot = request.snapshot;
    let ctx = request.ctx;
    let status = &snapshot.status;
    let gates: Vec<&GateSummary> = status
        .gates
        .iter()
        .filter(|gate| gate.state == GateState::Running)
        .collect();
    let runs: Vec<&RunningEntry> = status
        .running
        .iter()
        .filter(|entry| entry.kind == JobKind::Run)
        .collect();
    let idle = gates.is_empty() && runs.is_empty() && status.queued.is_empty();
    let groups = wait_groups(&status.queued);
    Ok(Page {
        title: "Now".into(),
        tab: Tab::Now,
        regions: vec![
            Region {
                id: "running".into(),
                html: running_region(&gates, &runs, idle, snapshot, ctx),
            },
            Region {
                id: "waiting".into(),
                html: waiting_region(&groups, idle, ctx),
            },
            Region {
                id: "scope".into(),
                html: scope_region(snapshot, ctx),
            },
            Region {
                id: "lane".into(),
                html: lane_region(snapshot, ctx),
            },
        ],
    })
}

fn running_region(
    gates: &[&GateSummary],
    runs: &[&RunningEntry],
    idle: bool,
    snapshot: &Snapshot,
    ctx: &Ctx,
) -> Html {
    if idle {
        let status = &snapshot.status;
        return Html::raw(format!(
            r#"<section class="now-main" data-region="running"><div class="empty"><p><b>Nothing running</b>{}</p></div></section>"#,
            fmt::ratio(status.free_threads, status.host.threads) + " free",
        ));
    }
    let mut rows = String::new();
    for gate in gates {
        rows.push_str(running_row(gate, ctx).as_str());
    }
    for entry in runs {
        rows.push_str(run_row(entry, ctx).as_str());
    }
    Html::raw(format!(
        r#"<section class="now-main" data-region="running"><h2>Running <span class="n">{}</span></h2><ol class="rows">{rows}</ol></section>"#,
        gates.len() + runs.len(),
    ))
}

pub(crate) fn running_row(gate: &GateSummary, ctx: &Ctx) -> Html {
    let started = gate.started_at.as_deref().unwrap_or(&gate.submitted_at);
    let mut steps = String::new();
    for step in &gate.steps {
        steps.push_str(&step_line(step));
    }
    if !steps.is_empty() {
        steps = format!(r#"<div class="steps">{steps}</div>"#);
    }
    let limit = gate.limit.unwrap_or(gate.threads).max(1);
    let id_word = shell_word(&gate.id);
    let args = attr(&json!({ "id": gate.id, "threads": limit }).to_string());
    let command = attr(&format!("aspc limit {id_word} --threads {limit}"));
    let noun = if limit == 1 { "thread" } else { "threads" };
    let stepper = format!(
        r#"<span class="stepper"><span class="ctl" data-op="limit" data-args="{args}" data-cmd="{command}" data-write><button type="button" data-step="-1" data-min="1" aria-label="Fewer threads">{MINUS_ICON}</button><button type="button" data-step="1" aria-label="More threads">{PLUS_ICON}</button></span><span>{limit} {noun}</span></span>"#
    );
    Html::raw(format!(
        r#"<li>{RUN_ICON}<div><div class="head"><b>{}</b><span class="what">{}</span><code class="id"><a href="/gates/{}">{}</a></code>{}</div>{steps}<div class="foot run">{stepper}{}</div></div></li>"#,
        Html::text(fmt::repo_name(&gate.repo)),
        Html::text(&gate.gate),
        path_segment(&gate.id),
        Html::text(&gate.id),
        usage(gate.mem_current, started, ctx),
        cancel_button(&gate.id),
    ))
}

fn run_row(entry: &RunningEntry, ctx: &Ctx) -> Html {
    let command = entry.argv.join(" ").replace(['\n', '\r'], " ");
    let (shown, tag) = if !command.trim().is_empty() {
        (command, "code")
    } else if let Some(label) = entry.label.as_deref().filter(|label| !label.is_empty()) {
        (label.to_owned(), "span")
    } else {
        ("run".to_owned(), "span")
    };
    let repo = entry
        .repo
        .as_deref()
        .map(|repo| format!("<b>{}</b>", Html::text(fmt::repo_name(repo))))
        .unwrap_or_default();
    let title = Html::text(&shown);
    Html::raw(format!(
        r#"<li>{RUN_ICON}<div><div class="head">{repo}<{tag} class="what cmd" title="{title}">{title}</{tag}><code class="id">{}</code>{}</div><div class="foot run">{}</div></div></li>"#,
        Html::text(&entry.job),
        usage(entry.mem_current, &entry.started_at, ctx),
        cancel_button(&entry.id),
    ))
}

fn usage(mem: u64, started: &str, ctx: &Ctx) -> String {
    let size = fmt::size(mem);
    match ticking(ctx, started, "") {
        Some(time) => format!(r#"<span class="t">{size} · {time}</span>"#),
        None => format!(r#"<span class="t">{size}</span>"#),
    }
}

fn cancel_button(id: &str) -> String {
    let args = attr(&json!({ "id": id }).to_string());
    let command = attr(&format!("aspc cancel {}", shell_word(id)));
    format!(
        r#"<button type="button" class="quiet" data-op="cancel" data-args="{args}" data-cmd="{command}" data-write>Cancel</button>"#
    )
}

fn step_line(step: &StepSummary) -> String {
    let mut cells = String::new();
    let [mut passed, mut running, mut failed, mut queued] = [0_u32; 4];
    for shard in &step.shards {
        match shard.state {
            ShardState::Passed => {
                passed += 1;
                cells.push_str(r#"<i class="p"></i>"#);
            }
            ShardState::Running => {
                running += 1;
                let fraction = shard
                    .progress
                    .filter(|progress| progress.is_finite())
                    .unwrap_or(0.0)
                    .clamp(0.0, 1.0);
                let _ = write!(
                    cells,
                    r#"<i class="r" style="--e:{:.0}%"></i>"#,
                    fraction * 100.0
                );
            }
            ShardState::Failed | ShardState::Interrupted => {
                failed += 1;
                cells.push_str(r#"<i class="f"></i>"#);
            }
            ShardState::Queued
            | ShardState::Provisioning
            | ShardState::Retrying
            | ShardState::Guard => {
                queued += 1;
                cells.push_str(r#"<i class="q"></i>"#);
            }
        }
    }
    let label = [
        (passed, "passed"),
        (running, "running"),
        (failed, "failed"),
        (queued, "queued"),
    ]
    .iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, name)| format!("{count} {name}"))
    .collect::<Vec<_>>()
    .join(", ");
    format!(
        r#"<div class="step"><span class="nm">{}</span><span class="strip" role="img" aria-label="{}">{cells}</span><span class="say">{}</span></div>"#,
        Html::text(&step.step),
        attr(&label),
        fmt::ratio(
            passed + failed,
            u32::try_from(step.shards.len()).unwrap_or(u32::MAX)
        ),
    )
}

struct WaitGroup<'a> {
    first: &'a QueueEntry,
    last_shard: Option<u32>,
    count: u32,
}

fn wait_groups(queued: &[QueueEntry]) -> Vec<WaitGroup<'_>> {
    let mut ordered: Vec<&QueueEntry> = queued.iter().collect();
    ordered.sort_by_key(|entry| entry.position);
    let mut groups: Vec<WaitGroup<'_>> = Vec::new();
    for entry in ordered {
        if let Some(group) = groups.last_mut()
            && continues(group, entry)
        {
            group.last_shard = entry.shard;
            group.count += 1;
            continue;
        }
        groups.push(WaitGroup {
            first: entry,
            last_shard: entry.shard,
            count: 1,
        });
    }
    groups
}

fn continues(group: &WaitGroup<'_>, entry: &QueueEntry) -> bool {
    let first = group.first;
    first.kind == JobKind::Shard
        && entry.kind == JobKind::Shard
        && first.id == entry.id
        && first.step.is_some()
        && first.step == entry.step
        && first.reason == entry.reason
        && first.need == entry.need
        && group
            .last_shard
            .zip(entry.shard)
            .is_some_and(|(last, next)| last.checked_add(1) == Some(next))
}

fn waiting_region(groups: &[WaitGroup<'_>], idle: bool, ctx: &Ctx) -> Html {
    if idle {
        return Html::raw(r#"<section class="now-main" data-region="waiting"></section>"#);
    }
    let mut rows = String::new();
    for group in groups {
        rows.push_str(&waiting_row(group, ctx));
    }
    Html::raw(format!(
        r#"<section class="now-main" data-region="waiting"><h2>Waiting <span class="n">{}</span></h2><ol class="rows">{rows}</ol></section>"#,
        groups.len(),
    ))
}

fn waiting_row(group: &WaitGroup<'_>, ctx: &Ctx) -> String {
    let entry = group.first;
    let gate = entry.gate.as_deref().unwrap_or("run");
    let what = match (entry.shard, group.last_shard) {
        (Some(first), Some(last)) if group.count > 1 => {
            format!("{gate} · shards {first}–{last}")
        }
        _ => gate.to_owned(),
    };
    let repo = entry
        .repo
        .as_deref()
        .map(|repo| format!("<b>{}</b>", Html::text(fmt::repo_name(repo))))
        .unwrap_or_default();
    let id = if entry.gate.is_some() {
        format!(
            r#"<a href="/gates/{}">{}</a>"#,
            path_segment(&entry.id),
            Html::text(&entry.id)
        )
    } else {
        Html::text(&entry.id).to_string()
    };
    let since = if entry.position == 1 {
        r#"<span class="t next">next up</span>"#.to_owned()
    } else {
        ticking(ctx, &entry.since, "waiting ")
            .map(|time| format!(r#"<span class="t">{time}</span>"#))
            .unwrap_or_default()
    };
    format!(
        r#"<li>{WAIT_ICON}<div><div class="head">{repo}<span class="what">{}</span><code class="id">{id}</code>{since}</div>{}</div></li>"#,
        Html::text(&what),
        need_line(entry),
    )
}

fn need_line(entry: &QueueEntry) -> String {
    let need = &entry.need;
    let name = need.name.as_deref().unwrap_or(&entry.reason);
    let wanted = need.need.unwrap_or(0);
    let mut measure = String::new();
    if need.kind == NeedKind::Memory {
        let _ = write!(measure, r#"<span class="amt">{}</span>"#, fmt::size(wanted));
    } else {
        let wanted = wanted.min(MAX_PIPS);
        let free = need.free.unwrap_or(0).min(wanted);
        measure.push_str(r#"<span class="pips" aria-hidden="true">"#);
        for _ in 0..free {
            measure.push_str(r#"<i class="free"></i>"#);
        }
        for _ in free..wanted {
            measure.push_str(r#"<i class="miss"></i>"#);
        }
        measure.push_str("</span>");
    }
    let mut sentence = entry.detail.clone();
    let mut tail = String::new();
    if let Some(holder) = &need.holder {
        let _ = write!(sentence, "; held by {holder}");
        let _ = write!(tail, r#"<code class="by">{}</code>"#, Html::text(holder));
    }
    if let Some(eta) = need.eta_ms {
        let _ = write!(sentence, "; about {}", spoken(eta));
        let _ = write!(tail, r#"<span class="eta">{}</span>"#, fmt::eta(eta));
    }
    format!(
        r#"<div class="need" role="group" aria-label="{}"><span class="res">{}</span>{measure}{tail}</div>"#,
        attr(&sentence),
        Html::text(name),
    )
}

fn spoken(ms: u64) -> String {
    let seconds = ms / 1_000;
    let (count, unit) = if seconds < 60 {
        (seconds, "second")
    } else {
        (seconds / 60, "minute")
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural}")
}

#[allow(
    clippy::cast_precision_loss,
    reason = "A byte ratio drawn on a 200-unit ring needs no more than f64 precision"
)]
fn fraction(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        (part as f64 / whole as f64).clamp(0.0, 1.0)
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "The value is clamped to 0..=u32::MAX before the cast"
)]
fn whole_threads(value: f64) -> usize {
    if value.is_finite() {
        value.round().clamp(0.0, f64::from(u32::MAX)) as usize
    } else {
        0
    }
}

fn cpu_list(spec: &str, threads: usize) -> Vec<usize> {
    let mut indices = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        let (low, high) = part.split_once('-').unwrap_or((part, part));
        let (Ok(low), Ok(high)) = (low.trim().parse::<usize>(), high.trim().parse::<usize>())
        else {
            continue;
        };
        if low < threads {
            indices.extend(low..=high.min(threads - 1));
        }
    }
    indices
}

struct Ring {
    cells: Vec<Cell>,
    kept: usize,
    busy: usize,
}

fn ring_cells(snapshot: &Snapshot) -> Ring {
    let status = &snapshot.status;
    let threads = usize::try_from(status.host.threads).unwrap_or(usize::MAX);
    let mut cells = vec![Cell::Free; threads];
    let profile = snapshot
        .profiles
        .profiles
        .iter()
        .find(|profile| profile.name == status.profile.name);
    let kept: Vec<usize> = match profile {
        Some(profile) => cpu_list(&profile.keep_cpus, threads),
        None => (0..usize::try_from(status.kept_threads)
            .unwrap_or(0)
            .min(threads))
            .collect(),
    };
    for index in kept {
        cells[index] = Cell::Kept;
    }
    let kept_cpus = cells.iter().filter(|cell| **cell == Cell::Kept).count();
    let busy = whole_threads(status.host.busy_threads);
    let held: usize = status
        .holds
        .threads
        .iter()
        .map(|hold| usize::try_from(hold.threads).unwrap_or(usize::MAX))
        .fold(0, usize::saturating_add);
    let mut free_slots = cells
        .iter_mut()
        .filter(|cell| **cell == Cell::Free)
        .collect::<Vec<_>>()
        .into_iter();
    for cell in free_slots.by_ref().take(busy) {
        *cell = Cell::Busy;
    }
    for cell in free_slots.by_ref().take(held) {
        *cell = Cell::Held;
    }
    // Threads above the profile's max_threads stay idle but are never offered, so the ring
    // draws them kept; otherwise its free cells would outnumber the free count in the centre.
    let capped = profile.map_or(0, |profile| {
        threads
            .saturating_sub(usize::try_from(profile.max_threads).unwrap_or(usize::MAX))
            .saturating_sub(kept_cpus)
    });
    for cell in free_slots.rev().take(capped) {
        *cell = Cell::Kept;
    }
    let kept = cells.iter().filter(|cell| **cell == Cell::Kept).count();
    Ring { cells, kept, busy }
}

fn scope_region(snapshot: &Snapshot, ctx: &Ctx) -> Html {
    let status = &snapshot.status;
    let host = &status.host;
    let ring = ring_cells(snapshot);
    let cells = svg::ring(&ring.cells, RING_OUTER, RING_INNER, RING_GAP_DEGREES);
    let profile = Html::text(&status.profile.name);
    let used = fmt::size(host.mem_used);
    let total = fmt::size(host.mem_total);
    let margin = fmt::size(status.margin_bytes);
    let arc = svg::arc(fraction(host.mem_used, host.mem_total), MEMORY_RADIUS);

    let mut spoken_holds = String::new();
    let mut holds = String::new();
    for hold in &status.holds.threads {
        let _ = write!(
            spoken_holds,
            ", {} held for {}",
            hold.threads,
            attr(&hold.purpose)
        );
        let until = hold
            .until
            .parse::<Timestamp>()
            .map(|time| format!(" until {}", fmt::clock(time, &ctx.zone)))
            .unwrap_or_default();
        let args = attr(&json!({ "purpose": hold.purpose }).to_string());
        let command = attr(&format!(
            "aspc release threads {}",
            shell_word(&hold.purpose)
        ));
        let _ = write!(
            holds,
            r#"<div><span class="kv"><i class="k out held"></i><span><strong>{}</strong> {}{until}</span></span><button type="button" class="link" data-op="release_threads" data-args="{args}" data-cmd="{command}" data-write>Release</button></div>"#,
            hold.threads,
            Html::text(&hold.purpose),
        );
    }
    let kept = if ring.kept > 0 {
        format!(
            r#"<div><span class="kv"><i class="k out"></i><span><strong>{}</strong> {profile}</span></span></div>"#,
            ring.kept,
        )
    } else {
        String::new()
    };
    let margin_fraction = fraction(status.margin_bytes, host.mem_total);
    let tick = if margin_fraction > 0.0 {
        let angle = 360.0 * (1.0 - margin_fraction);
        let (inner_x, inner_y) = point(MARGIN_TICK_INNER, angle);
        let (outer_x, outer_y) = point(MARGIN_TICK_OUTER, angle);
        format!(
            r#"<line class="cush" x1="{inner_x:.2}" y1="{inner_y:.2}" x2="{outer_x:.2}" y2="{outer_y:.2}"/>"#
        )
    } else {
        String::new()
    };
    let label = attr(&format!(
        "{} threads: {} busy, {} kept by {}{spoken_holds}, {} free. Memory: {used} of {total} used.",
        host.threads, ring.busy, ring.kept, status.profile.name, status.free_threads,
    ));
    Html::raw(format!(
        r##"<section class="panel scope now-side" data-region="scope" aria-label="Threads and memory"><svg class="ring" viewBox="0 0 200 200" role="img" aria-label="{label}"><defs><linearGradient id="sweepfade" gradientUnits="userSpaceOnUse" x1="100" y1="8" x2="52" y2="22"><stop offset="0" stop-color="#A8D5A2" stop-opacity=".32"/><stop offset="1" stop-color="#A8D5A2" stop-opacity="0"/></linearGradient></defs><g>{cells}</g><circle class="track" cx="100" cy="100" r="62"/><circle class="mem" cx="100" cy="100" r="62" stroke-dasharray="{arc}" transform="rotate(-90 100 100)"/>{tick}<g class="sweep"><path d="M100 100 L40.86 29.52 A92 92 0 0 1 100 8 Z"/><line x1="100" y1="100" x2="100" y2="8"/></g><text class="big" x="100" y="106" text-anchor="middle">{}</text><text class="small" x="100" y="124" text-anchor="middle">free</text></svg><div class="read"><div><span class="kv"><i class="k" style="background:var(--run)"></i><strong>{} busy</strong></span><span class="kv"><i class="k" style="background:var(--idle)"></i><strong>{} free</strong></span></div>{kept}{holds}<div><span class="kv"><i class="k" style="background:var(--cush)"></i><span><strong>{used}</strong> / {total}</span></span><span class="kv"><i class="k tick"></i><span>{margin} margin</span></span></div></div></section>"##,
        status.free_threads, ring.busy, status.free_threads,
    ))
}

fn point(radius: f64, degrees: f64) -> (f64, f64) {
    let (sin, cos) = degrees.to_radians().sin_cos();
    (100.0 + radius * sin, 100.0 - radius * cos)
}

fn lane_region(snapshot: &Snapshot, ctx: &Ctx) -> Html {
    let mut total = 0_u64;
    let mut proposals = String::new();
    let mut entries = String::new();
    for repo in &snapshot.status.serial {
        let name = Html::text(fmt::repo_name(&repo.repo));
        total += u64::from(repo.entries);
        for proposal in &repo.proposals {
            total += 1;
            proposals.push_str(&proposal_row(&repo.repo, proposal, ctx));
        }
        if repo.entries > 0 {
            let _ = write!(
                entries,
                r#"<li><code>{name}</code><span class="sub">{} in lane</span></li>"#,
                repo.entries,
            );
        }
    }
    let list = if total == 0 {
        String::new()
    } else {
        format!("<ul>{proposals}{entries}</ul>")
    };
    Html::raw(format!(
        r#"<section class="lane now-side" data-region="lane"><h2>{LANE_ICON}Serial lane <span class="n">{total}</span></h2>{list}</section>"#,
    ))
}

fn proposal_row(repo: &str, proposal: &PendingProposal, ctx: &Ctx) -> String {
    let evidence = format!("gate {}: failed in parallel, passed alone", proposal.gate);
    let identity = |extra: &[(&str, &str)]| {
        let mut object = json!({ "repo": repo, "step": proposal.step, "unit": proposal.unit });
        for (key, value) in extra {
            object[*key] = json!(value);
        }
        attr(&object.to_string())
    };
    let target = format!(
        "--repo {} --step {} --unit {}",
        shell_word(repo),
        shell_word(&proposal.step),
        shell_word(&proposal.unit),
    );
    let add_args = identity(&[("reason", SERIAL_REASON), ("evidence", &evidence)]);
    let add_command = attr(&format!(
        "aspc serial add {target} --reason {} --evidence {}",
        shell_word(SERIAL_REASON),
        shell_word(&evidence),
    ));
    let dismiss_args = identity(&[]);
    let dismiss_command = attr(&format!("aspc serial dismiss {target}"));
    let mut pair = String::new();
    if proposal.failed_in_parallel {
        let _ = write!(pair, r#"<span class="st-fail">{FAIL_ICON}shared</span>"#);
    }
    if proposal.passed_alone {
        let _ = write!(pair, r#"<span class="st-pass">{PASS_ICON}alone</span>"#);
    }
    let observed = proposal
        .observed_at
        .parse::<Timestamp>()
        .map(|time| format!(" {}", fmt::clock(time, &ctx.zone)))
        .unwrap_or_default();
    format!(
        r#"<li class="new"><code>{}</code><span class="sub">{} · <span class="pair">{pair}</span> · <span class="nw">{}</span>{observed}</span><span class="row"><button type="button" data-op="serial_add" data-args="{add_args}" data-cmd="{add_command}" data-write>Add to lane</button><button type="button" class="quiet" data-op="serial_dismiss" data-args="{dismiss_args}" data-cmd="{dismiss_command}" data-write>Dismiss</button></span></li>"#,
        Html::text(&proposal.unit),
        Html::text(fmt::repo_name(repo)),
        Html::text(&proposal.gate),
    )
}

fn ticking(ctx: &Ctx, since: &str, prefix: &str) -> Option<String> {
    let start: Timestamp = since.parse().ok()?;
    let millis = ctx.now.duration_since(start).as_millis().max(0);
    let shown = fmt::elapsed(u64::try_from(millis).unwrap_or(u64::MAX));
    let tick_prefix = if prefix.is_empty() {
        String::new()
    } else {
        format!(r#" data-tick-prefix="{}""#, attr(prefix))
    };
    Some(format!(
        r#"<time datetime="{}" data-tick{tick_prefix}>{prefix}{shown}</time>"#,
        attr(since),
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

#[cfg(test)]
mod tests {
    use airspace_proto::StatusDoc;

    use super::limits_reading;

    #[test]
    fn measured_usage_drives_the_profile_reading_and_memory_warning() {
        let mut status: StatusDoc =
            serde_json::from_str(include_str!("../../tests/fixtures/status.json")).unwrap();
        status.facts.cpu_used = Some(0.75);
        status.facts.memory_used = Some(56 << 30);

        let (summary, note) = limits_reading(&status).unwrap();
        assert_eq!(summary, "0.8 of 30 CPUs · 56 of 55 GiB");
        assert_eq!(note, "over the limit by 1 GiB; new work waits");

        status.facts.cpu_used = Some(0.0);
        status.facts.memory_used = Some(0);

        let (summary, note) = limits_reading(&status).unwrap();
        assert_eq!(summary, "0 of 30 CPUs · 0 B of 55 GiB");
        assert_eq!(note, "");
    }
}
