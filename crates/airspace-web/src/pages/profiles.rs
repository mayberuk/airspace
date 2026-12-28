use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

use airspace_model::format_size;
use airspace_proto::{NewWork, Priority, ProfileDoc, ProfilesDoc};
use serde_json::json;

use super::now::cpu_count;
use super::{Ctx, Page, PageError, PageRequest, Reach, Region, Tab, fmt, shell, svg};
use crate::html::{Html, attr, esc};

const HALF_GIB: u64 = 1 << 29;
const HOLD_ICON: &str =
    r#"<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><path d="M6 4v8m4-8v8"/></svg>"#;
const NEXT_ICON: &str =
    r#"<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><path d="m6 4 4 4-4 4"/></svg>"#;
const MINUS_ICON: &str =
    r#"<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><path d="M3.5 8h9"/></svg>"#;
const PLUS_ICON: &str =
    r#"<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><path d="M8 3.5v9M3.5 8h9"/></svg>"#;
const DURATION_ID: &str = "use-duration";

pub fn render(request: &PageRequest<'_>) -> Result<Page, PageError> {
    let doc = &request.snapshot.profiles;
    let selected = match request.params.first() {
        Some(name) => Some(
            doc.profiles
                .iter()
                .find(|profile| profile.name == *name)
                .ok_or(PageError::NotFound)?,
        ),
        None => doc
            .profiles
            .iter()
            .find(|profile| profile.name == doc.active.name),
    };
    let host = &request.snapshot.status.host;
    Ok(Page {
        title: "Profiles".into(),
        tab: Tab::Profiles,
        regions: vec![
            list(doc, selected, host.threads, request.ctx),
            editor(
                selected,
                doc,
                host.threads,
                host.mem_total,
                &request.ctx.config_path,
            ),
            machine(request.ctx),
        ],
    })
}

fn list(doc: &ProfilesDoc, selected: Option<&ProfileDoc>, threads: u32, ctx: &Ctx) -> Region {
    let mut rows = String::new();
    let default_first = doc
        .profiles
        .iter()
        .filter(|profile| profile.name == doc.default)
        .chain(
            doc.profiles
                .iter()
                .filter(|profile| profile.name != doc.default),
        );
    for profile in default_first {
        let name = esc(&profile.name);
        let current = selected.is_some_and(|chosen| chosen.name == profile.name);
        let (class, aria) = if current {
            (r#" class="sel""#, r#" aria-current="page""#)
        } else {
            ("", "")
        };
        let is_active = profile.name == doc.active.name;
        let is_default = profile.name == doc.default;
        let until = is_active
            .then_some(doc.active.until.as_deref())
            .flatten()
            .and_then(|until| until.parse().ok());
        let marks = if let Some(until) = until {
            format!("<em>in use · until {}</em>", fmt::clock(until, &ctx.zone))
        } else {
            match (is_active, is_default) {
                (true, true) => "<em>in use · default</em>",
                (true, false) => "<em>in use</em>",
                (false, true) => "<em>default</em>",
                (false, false) => "",
            }
            .into()
        };
        let href = if temporary_profile(doc, profile) {
            "/profiles".into()
        } else {
            format!("/profiles/{}", percent_encode(&profile.name))
        };
        let built_in = if profile.built_in {
            r#"<span class="fine">Built in</span>"#
        } else {
            ""
        };
        if has_limits(profile) {
            let policy = match profile.new_work {
                NewWork::Start => "Starts",
                NewWork::HoldHeavy => "Hold heavy",
                NewWork::HoldAll => "Hold all",
            };
            let margin = fmt::size(profile.margin_bytes);
            let memory = fmt::size(profile.memory_bytes);
            // Exact values, so the script can tell whether limits it sent are the ones in force.
            let in_force = if is_active {
                format!(
                    r#" data-cpu-in-force="{}" data-memory-in-force="{}""#,
                    profile.cpu, profile.memory_bytes,
                )
            } else {
                String::new()
            };
            let _ = write!(
                rows,
                r#"<li{class}><a class="nm" href="{href}" data-profile="{name}"{aria}>{name}{marks}</a><p class="pc"{in_force}>{} CPUs · {memory}</p><p class="pc">{} CPUs · {margin} kept free</p><p class="pc">{policy}{built_in_sep}{built_in}</p></li>"#,
                cpu_count(profile.cpu),
                profile.keep_free_cpu,
                built_in_sep = if profile.built_in { " · " } else { "" },
            );
            continue;
        }
        let (hold, held_label) = match profile.new_work {
            NewWork::Start => (String::new(), ""),
            NewWork::HoldHeavy => (
                format!(r#"<span class="hold-mark">{HOLD_ICON}heavy</span>"#),
                "; heavy starts held",
            ),
            NewWork::HoldAll => (
                format!(r#"<span class="hold-mark">{HOLD_ICON}all</span>"#),
                "; all starts held",
            ),
        };
        let margin = fmt::size(profile.margin_bytes);
        let label = format!(
            "airspace may use {} of {threads} threads; {margin} margin{held_label}",
            profile.max_threads,
        );
        let _ = write!(
            rows,
            r#"<li{class}><a class="nm" href="{href}" data-profile="{name}"{aria}>{name}{marks}</a><p class="pc" aria-label="{}">{} · {margin}{hold}</p></li>"#,
            attr(&label),
            svg::bar32(profile.max_threads, threads),
        );
    }
    let args = attr(&json!({ "key": "profiles.{name}.new_work", "value": "start" }).to_string());
    Region {
        id: "list".into(),
        html: Html::raw(format!(
            r#"<section class="p-list" data-region="list"><ul class="plist">{rows}<li class="add" data-write-feedback="new-profile"><form class="new-profile" data-op="config_set" data-args="{args}" data-cmd="aspc config set profiles.{{name}}.new_work start" data-write>{PLUS_ICON}<input type="text" aria-label="New profile name" placeholder="New profile" required pattern="[A-Za-z0-9_\-]+" autocomplete="off" spellcheck="false"><button type="submit">Add</button></form>{WRITE_MESSAGE}</li></ul></section>"#,
        )),
    }
}

pub(super) fn has_limits(profile: &ProfileDoc) -> bool {
    profile.cpu > 0.0 || profile.memory_bytes > 0 || profile.keep_free_cpu > 0 || profile.built_in
}

pub(super) fn temporary_profile(doc: &ProfilesDoc, profile: &ProfileDoc) -> bool {
    // ProfileList sorts configured names (including desk) and appends temporary limits.
    profile.name == "custom"
        && doc.active.name == profile.name
        && doc.active.source == airspace_proto::ProfileSource::Set
        && doc
            .profiles
            .last()
            .is_some_and(|last| last.name == profile.name)
        && has_limits(profile)
}

pub(super) const WRITE_MESSAGE: &str = r#"<small data-write-message role="status"></small>"#;

fn editor(
    profile: Option<&ProfileDoc>,
    doc: &ProfilesDoc,
    threads: u32,
    mem_total: u64,
    config_path: &Path,
) -> Region {
    let Some(profile) = profile else {
        return Region {
            id: "editor".into(),
            html: Html::raw(r#"<section class="p-editor" data-region="editor"></section>"#),
        };
    };
    let name = &profile.name;
    let temporary = temporary_profile(doc, profile);
    let modern = has_limits(profile);
    let (use_profile, dials, config) = if temporary {
        (String::new(), String::new(), String::new())
    } else {
        let use_args = attr(&json!({ "name": name }).to_string());
        let use_cmd = attr(&format!("aspc profile use {}", shell_word(name)));
        let use_profile = format!(
            r#"<div data-write-feedback="use-{name_attr}"><form data-op="profile_use" data-args="{use_args}" data-cmd="{use_cmd}" data-write data-duration-source="{DURATION_ID}"><button type="submit">Use {}…</button></form>{WRITE_MESSAGE}</div>"#,
            Html::text(name),
            name_attr = attr(name),
        );
        (
            use_profile,
            profile_dials(profile, threads, mem_total),
            toml_block(profile, config_path),
        )
    };
    let custom = if temporary {
        let matching = doc.profiles.iter().find(|base| {
            base.name != profile.name
                && base.new_work == profile.new_work
                && base.keep_free_cpu == profile.keep_free_cpu
                && base.margin_bytes == profile.margin_bytes
                && base.keep_cpus == profile.keep_cpus
                && base.priority == profile.priority
        });
        let base = matching.map_or(doc.default.as_str(), |base| base.name.as_str());
        let policy = if matching.is_some() {
            format!("Keeps the scheduling rules from {}.", Html::text(base))
        } else {
            format!(
                "Uses the start policy, reserves, kept CPUs and priorities from {}.",
                Html::text(base)
            )
        };
        other_limits(profile, base, &policy)
    } else if modern {
        other_limits(profile, name, "")
    } else {
        String::new()
    };
    let duration = shell::duration_options(true);
    Region {
        id: "editor".into(),
        html: Html::raw(format!(
            r#"<section class="p-editor" data-region="editor"><div class="ed-head"><h2>{}</h2>{use_profile}</div>
<div id="{DURATION_ID}" class="for" data-duration-group data-write>{duration}</div>
{custom}<div class="dials">{dials}</div>{config}</section>"#,
            Html::text(name),
        )),
    }
}

fn other_limits(profile: &ProfileDoc, base: &str, policy: &str) -> String {
    let args = attr(&json!({ "name": base }).to_string());
    let command = attr(&format!("aspc profile use {}", shell_word(base)));
    let cpu = if profile.cpu > 0.0 {
        denoised(profile.cpu)
    } else {
        String::new()
    };
    let memory = if profile.memory_bytes > 0 {
        gib(profile.memory_bytes)
    } else {
        String::new()
    };
    let policy = if policy.is_empty() {
        String::new()
    } else {
        format!(r#"<p class="fine">{policy}</p>"#)
    };
    format!(
        r#"<div class="dials" data-write-feedback="other-limits"><h3>Use other limits now</h3>{policy}
<form class="hold-form" data-profile-limits data-op="profile_use" data-args="{args}" data-cmd="{command}" data-write data-duration-source="{DURATION_ID}">
<div class="for" style="display:flex;align-items:center;flex-wrap:wrap;gap:8px"><label>CPU <input type="text" name="cpu" value="{cpu}" size="6" inputmode="decimal" required></label>
<label>Memory <input type="text" name="memory" value="{memory}" size="9" required></label>
<button type="submit">Apply limits</button></div><small><code data-inline-command style="overflow-wrap:anywhere"></code></small></form>{WRITE_MESSAGE}</div>"#,
    )
}

// For values a person can submit or run again: drops float noise and keeps finer limits.
fn denoised(cpus: f64) -> String {
    ((cpus * 1000.0).round() / 1000.0).to_string()
}

fn profile_dials(profile: &ProfileDoc, threads: u32, mem_total: u64) -> String {
    let name = &profile.name;
    let mut dials = String::new();
    let mut add = |label: &str, control: &str| {
        let id = attr(&format!("{name}-{label}"));
        let _ = write!(
            dials,
            r#"<div class="dial"><span class="l">{}</span><span class="c" data-write-feedback="{id}">{control}{WRITE_MESSAGE}</span></div>"#,
            Html::text(label),
        );
    };
    if has_limits(profile) {
        let current = profile.cpu;
        let below = ((current * 2.0).ceil() - 1.0) / 2.0;
        let above = (current * 2.0).floor().midpoint(1.0);
        add(
            "CPU limit",
            &stepper(
                name,
                "cpu",
                &denoised(current),
                (below > 0.0).then(|| below.to_string()),
                (above <= f64::from(threads)).then(|| above.to_string()),
                &format!("{} CPUs", cpu_count(current)),
                ("Lower CPU limit", "Raise CPU limit"),
            ),
        );
        add(
            "Memory limit",
            &memory_stepper(
                name,
                "memory",
                profile.memory_bytes,
                mem_total,
                HALF_GIB,
                ("Lower memory limit", "Raise memory limit"),
            ),
        );
        let kept = profile.keep_free_cpu;
        add(
            "CPUs kept free",
            &stepper(
                name,
                "keep_free.cpu",
                &kept.to_string(),
                kept.checked_sub(1).map(|value| value.to_string()),
                (kept < threads).then(|| (kept + 1).to_string()),
                &kept.to_string(),
                ("Keep fewer CPUs free", "Keep more CPUs free"),
            ),
        );
        add(
            "Memory kept free",
            &memory_stepper(
                name,
                "keep_free.memory",
                profile.margin_bytes,
                mem_total,
                0,
                ("Keep less memory free", "Keep more memory free"),
            ),
        );
        if !profile.keep_cpus.is_empty() {
            add("Specific CPUs kept free", &cpu_picker(profile, threads));
        }
    } else {
        add("Keep these CPUs free", &cpu_picker(profile, threads));
        add("Thread cap", &thread_stepper(profile, threads));
        add(
            "Memory margin",
            &memory_stepper(
                name,
                "margin",
                profile.margin_bytes,
                mem_total,
                0,
                ("Smaller margin", "Larger margin"),
            ),
        );
    }
    add("New work", &new_work(profile));
    for (client, priority) in &profile.priority {
        add(
            &format!("{client} priority"),
            &priority_control(profile, client, *priority),
        );
    }
    dials
}

fn config_control(profile: &str, dial: &str, value: &str) -> (String, String) {
    let key = format!("profiles.{profile}.{dial}");
    let args = attr(&json!({ "key": key, "value": value }).to_string());
    let command = attr(&format!(
        "aspc config set {} {}",
        shell_word(&key),
        shell_word(value)
    ));
    (args, command)
}

fn cpu_picker(profile: &ProfileDoc, threads: u32) -> String {
    let selected = parse_cpus(&profile.keep_cpus, threads);
    let value = cpu_list(&selected);
    let (args, command) = config_control(&profile.name, "keep_cpus", &value);
    let cells: Vec<svg::Cell> = (0..threads)
        .map(|cpu| {
            if selected.contains(&cpu) {
                svg::Cell::Kept
            } else {
                svg::Cell::Free
            }
        })
        .collect();
    let ring = svg::ring(&cells, 92.0, 76.0, 2.2);
    let mut paths = String::new();
    for (cpu, piece) in (0_u32..).zip(ring.as_str().split("<path ").skip(1)) {
        let checked = selected.contains(&cpu);
        let tab = if cpu == 0 { 0 } else { -1 };
        let _ = write!(
            paths,
            r#"<path data-cpu="{cpu}" role="checkbox" aria-checked="{checked}" aria-label="CPU {cpu}" tabindex="{tab}" {piece}"#,
        );
    }
    let mut labels = String::new();
    for cpu in (0..threads).step_by(8) {
        let angle = (f64::from(cpu) + 0.5) * 360.0 / f64::from(threads);
        let (sin, cos) = angle.to_radians().sin_cos();
        let _ = write!(
            labels,
            r#"<text class="ix" x="{:.2}" y="{:.2}" text-anchor="middle" dominant-baseline="central">{cpu}</text>"#,
            100.0 + 57.0 * sin,
            100.0 - 57.0 * cos,
        );
    }
    let shown = if value.is_empty() { "none" } else { &value };
    format!(
        r#"<span class="cpupick" data-op="config_set" data-args="{args}" data-cmd="{command}" data-write><svg class="ring" viewBox="0 0 200 200" role="group" aria-label="CPUs kept free"><g>{paths}</g>{labels}</svg><code class="cpu-list">{}</code></span>"#,
        Html::text(shown),
    )
}

fn thread_stepper(profile: &ProfileDoc, threads: u32) -> String {
    let current = profile.max_threads;
    let down = (current > 1).then(|| current - 1);
    let up = (current < threads).then(|| current + 1);
    stepper(
        &profile.name,
        "max_threads",
        &current.to_string(),
        down.map(|value| value.to_string()),
        up.map(|value| value.to_string()),
        &format!(r#"{current} <span class="of">/ {threads}</span>"#),
        ("Fewer threads", "More threads"),
    )
}

fn memory_stepper(
    name: &str,
    key: &str,
    current: u64,
    mem_total: u64,
    minimum: u64,
    labels: (&str, &str),
) -> String {
    let down = match current % HALF_GIB {
        0 => current.checked_sub(HALF_GIB),
        remainder => Some(current - remainder),
    };
    let up = (current / HALF_GIB + 1).checked_mul(HALF_GIB);
    stepper(
        name,
        key,
        &gib(current),
        down.filter(|&value| value >= minimum).map(gib),
        up.filter(|&value| value <= mem_total).map(gib),
        &Html::text(&fmt::size(current)).to_string(),
        labels,
    )
}

fn stepper(
    profile: &str,
    dial: &str,
    current: &str,
    down: Option<String>,
    up: Option<String>,
    shown: &str,
    labels: (&str, &str),
) -> String {
    let (_, command) = config_control(profile, dial, current);
    let button = |value: Option<String>, icon: &str, label: &str| match value {
        Some(value) => {
            let (args, command) = config_control(profile, dial, &value);
            format!(
                r#"<button type="button" data-op="config_set" data-args="{args}" data-cmd="{command}" data-write aria-label="{label}">{icon}</button>"#
            )
        }
        None => format!(
            r#"<button type="button" disabled aria-label="{label}" data-write>{icon}</button>"#
        ),
    };
    let echo = if matches!(
        dial,
        "cpu" | "memory" | "keep_free.cpu" | "keep_free.memory"
    ) {
        inline_command(&command)
    } else {
        String::new()
    };
    format!(
        r#"<span class="stepper" data-cmd="{command}">{}<span class="val">{shown}</span>{}</span>{echo}"#,
        button(down, MINUS_ICON, labels.0),
        button(up, PLUS_ICON, labels.1),
    )
}

fn new_work(profile: &ProfileDoc) -> String {
    let options = [
        (NewWork::Start, "Starts"),
        (NewWork::HoldHeavy, "Hold heavy"),
        (NewWork::HoldAll, "Hold all"),
    ];
    let mut out = String::from(r#"<span class="seg" role="group" aria-label="New work">"#);
    for (option, label) in options {
        let (args, command) = config_control(&profile.name, "new_work", new_work_value(option));
        let _ = write!(
            out,
            r#"<button type="button" aria-pressed="{}" data-op="config_set" data-args="{args}" data-cmd="{command}" data-write>{label}</button>"#,
            profile.new_work == option,
        );
    }
    out.push_str("</span>");
    if has_limits(profile) {
        let (_, command) =
            config_control(&profile.name, "new_work", new_work_value(profile.new_work));
        out.push_str(&inline_command(&command));
    }
    out
}

fn inline_command(command: &str) -> String {
    format!(
        r#"<small style="display:block;max-inline-size:24ch;overflow-wrap:anywhere"><code>{command}</code></small>"#
    )
}

fn priority_control(profile: &ProfileDoc, client: &str, current: Priority) -> String {
    let options = [
        (Priority::Low, "Low"),
        (Priority::Normal, "Normal"),
        (Priority::High, "High"),
    ];
    let mut out = format!(
        r#"<span class="seg" role="group" aria-label="{} priority">"#,
        attr(client),
    );
    for (option, label) in options {
        let pressed = current == option;
        if is_bare_key(client) {
            let (args, command) = config_control(
                &profile.name,
                &format!("priority.{client}"),
                priority_value(option),
            );
            let _ = write!(
                out,
                r#"<button type="button" aria-pressed="{pressed}" data-op="config_set" data-args="{args}" data-cmd="{command}" data-write>{label}</button>"#,
            );
        } else {
            let _ = write!(
                out,
                r#"<button type="button" aria-pressed="{pressed}" disabled>{label}</button>"#,
            );
        }
    }
    out.push_str("</span>");
    out
}

fn toml_block(profile: &ProfileDoc, config_path: &Path) -> String {
    let mut text = format!(
        r#"<span class="h">[profiles.{}]</span>"#,
        esc(&toml_key(&profile.name)),
    );
    let mut line = |key: &str, value: String| {
        let _ = write!(text, "\n<span class=\"k\">{key:<11}</span> = {value}");
    };
    let string = |value: &str| format!(r#"<span class="s">{}</span>"#, esc(&toml_string(value)));
    line("keep_cpus", string(&profile.keep_cpus));
    if has_limits(profile) {
        line("cpu", denoised(profile.cpu));
        line("memory", string(&gib(profile.memory_bytes)));
        line("keep_free.cpu", profile.keep_free_cpu.to_string());
        line("keep_free.memory", string(&gib(profile.margin_bytes)));
    } else {
        line("max_threads", profile.max_threads.to_string());
        line("margin", string(&gib(profile.margin_bytes)));
    }
    line("new_work", string(new_work_value(profile.new_work)));
    if !profile.priority.is_empty() {
        let entries: Vec<String> = profile
            .priority
            .iter()
            .map(|(client, priority)| {
                format!(
                    "{} = {}",
                    esc(&toml_key(client)),
                    string(priority_value(*priority))
                )
            })
            .collect();
        line("priority", format!("{{ {} }}", entries.join(", ")));
    }
    format!(
        r#"<details class="file"><summary>{NEXT_ICON}<code>{}</code></summary><div class="toml">{text}</div></details>"#,
        Html::text(&config_path.display().to_string()),
    )
}

fn machine(ctx: &Ctx) -> Region {
    let Reach { bound, lan_on } = &ctx.reach;
    let mut chips = String::new();
    for addr in bound {
        let _ = write!(chips, r#"<span class="on">{addr}</span>"#);
    }
    chips.push_str(&chip("LAN", *lan_on));
    chips.push_str(&chip("tailscale", is_tailnet(ctx.host.as_deref())));
    Region {
        id: "machine".into(),
        html: Html::raw(format!(
            r#"<section class="p-machine" data-region="machine"><h2>This machine</h2><ul class="kv"><li><span>Dashboard reach</span><span class="v reach">{chips}</span></li></ul></section>"#,
        )),
    }
}

fn chip(name: &str, active: bool) -> String {
    let (class, state) = if active {
        ("on", "active")
    } else {
        ("off", "off")
    };
    format!(r#"<span class="{class}" aria-label="{name} {state}">{name}</span>"#)
}

fn is_tailnet(host: Option<&str>) -> bool {
    let Some(host) = host else { return false };
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => name,
        _ => host,
    };
    name.trim_end_matches('.')
        .to_ascii_lowercase()
        .ends_with(".ts.net")
}

fn gib(bytes: u64) -> String {
    if bytes.is_multiple_of(HALF_GIB) {
        let halves = bytes / HALF_GIB;
        let tenth = if halves.is_multiple_of(2) { "" } else { ".5" };
        format!("{}{tenth}GiB", halves / 2)
    } else {
        format_size(bytes)
    }
}

fn new_work_value(work: NewWork) -> &'static str {
    match work {
        NewWork::Start => "start",
        NewWork::HoldHeavy => "hold-heavy",
        NewWork::HoldAll => "hold-all",
    }
}

fn priority_value(priority: Priority) -> &'static str {
    match priority {
        Priority::Low => "low",
        Priority::Normal => "normal",
        Priority::High => "high",
    }
}

fn parse_cpus(list: &str, threads: u32) -> BTreeSet<u32> {
    let mut cpus = BTreeSet::new();
    let Some(highest) = threads.checked_sub(1) else {
        return cpus;
    };
    for part in list.split(',') {
        let (start, end) = if let Some((start, end)) = part.split_once('-') {
            (start.trim().parse().ok(), end.trim().parse().ok())
        } else {
            let single: Option<u32> = part.trim().parse().ok();
            (single, single)
        };
        if let (Some(start), Some(end)) = (start, end) {
            cpus.extend(start..=end.min(highest));
        }
    }
    cpus
}

fn cpu_list(cpus: &BTreeSet<u32>) -> String {
    let mut out = String::new();
    let mut iter = cpus.iter().copied().peekable();
    while let Some(start) = iter.next() {
        let mut end = start;
        while iter.next_if_eq(&(end + 1)).is_some() {
            end += 1;
        }
        if !out.is_empty() {
            out.push(',');
        }
        let _ = if end == start {
            write!(out, "{start}")
        } else {
            write!(out, "{start}-{end}")
        };
    }
    out
}

fn is_bare_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
}

fn toml_key(key: &str) -> String {
    if is_bare_key(key) {
        key.into()
    } else {
        toml_string(key)
    }
}

fn toml_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn shell_word(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.,".contains(&byte))
    {
        value.into()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}
