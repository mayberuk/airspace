use std::fmt::Write as _;

use airspace_proto::{NewWork, ProfileSource, ProfileStatus};
use serde_json::json;

use super::{Ctx, Page, Region, Snapshot, Tab, fmt, now, profiles, states, svg};
use crate::html::{Html, attr};

const MARK: &str = r##"<svg class="mark" viewBox="0 0 16 16" aria-hidden="true"><circle cx="8" cy="8" r="6.75" fill="none" stroke="#A8D5A2" stroke-width="1.5"/><path d="M8 8 L5.95 2.36 A6 6 0 0 1 13.20 5 Z" fill="#DDF0D8" opacity=".85"/><circle cx="8" cy="8" r="1.2" fill="#DDF0D8"/></svg>"##;
const CHEVRON: &str =
    r#"<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><path d="m4 6 4 4 4-4"/></svg>"#;
const KEY: &str = r#"<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><circle cx="5.5" cy="6" r="2.8"/><path d="m7.5 8 5 5m-2-2 2-2"/></svg>"#;
const HOLD: &str =
    r#"<svg class="i" viewBox="0 0 16 16" aria-hidden="true"><path d="M6 4v8m4-8v8"/></svg>"#;

pub fn document(page: &Page, snapshot: &Snapshot, ctx: &Ctx) -> Html {
    wrap(&page.title, &page_body(page, snapshot, ctx))
}

pub(crate) fn page_body(page: &Page, snapshot: &Snapshot, ctx: &Ctx) -> Html {
    let reading = header(snapshot, ctx);
    let tabs = tabs(page.tab);
    let offline = states::offline_banner(ctx, snapshot.status.sampled_at.parse().ok(), true);
    let mut body = format!(
        r#"<header class="bar">{}{tabs}</header>{offline}
        <main class="body" data-live>"#,
        reading.html,
    );
    for region in &page.regions {
        body.push_str(region.html.as_str());
    }
    let command = default_command(page.tab);
    let _ = write!(
        body,
        r#"</main><footer class="echo"><code data-echo data-default="{command}">{command}</code><span class="hint"><kbd>c</kbd>copy</span></footer><div class="toasts" data-toasts role="status"></div>"#,
    );
    Html::raw(body)
}

pub(crate) fn profiles_loading() -> Html {
    let head = head("Profiles");
    Html::raw(format!(
        r#"{head}<style>[data-profiles-loading]:has(~ main) {{ display: none }}</style></head>
        <body><div class="body" role="status" data-profiles-loading><strong>Loading profiles…</strong></div>"#
    ))
}

pub(crate) fn not_found_body(path: &str) -> Html {
    Html::raw(format!(
        r#"<main class="body"><strong>Not found</strong> · {} <a href="/">Now</a></main>"#,
        Html::text(path),
    ))
}

pub(crate) fn offline_body(ctx: &Ctx) -> Html {
    let offline = states::offline_banner(ctx, None, false);
    Html::raw(format!(
        r#"<main class="body" data-live data-reload-on-contact>{offline}</main>"#
    ))
}

pub fn login(refused: bool) -> Html {
    wrap("Sign in", &login_body(refused))
}

pub(crate) fn login_body(refused: bool) -> Html {
    let label = if refused {
        "Token refused"
    } else {
        "Dashboard token"
    };
    Html::raw(format!(
        r#"<main class="access">{KEY}<div><strong>{label}</strong>
            <form class="tok" method="post" action="/login"><input type="password" name="token" aria-label="Token" placeholder="aspc dashboard token" required pattern="[a-f0-9]{{64}}" autocomplete="off" spellcheck="false"><button type="submit">Unlock</button></form></div></main>"#,
    ))
}

fn default_command(tab: Tab) -> &'static str {
    match tab {
        Tab::Now | Tab::Gates => "aspc status",
        Tab::Profiles => "aspc profile list",
        Tab::History => "aspc report --days 7",
    }
}

fn tabs(current: Tab) -> Html {
    let mut nav = String::from(r#"<nav class="tabs" aria-label="Sections">"#);
    for (tab, name, path) in [
        (Tab::Now, "Now", "/"),
        (Tab::Gates, "Gates", "/gates"),
        (Tab::Profiles, "Profiles", "/profiles"),
        (Tab::History, "History", "/history"),
    ] {
        let selected = if tab == current {
            r#" aria-current="page""#
        } else {
            ""
        };
        let _ = write!(nav, r#"<a href="{path}"{selected}>{name}</a>"#);
    }
    nav.push_str("</nav>");
    Html::raw(nav)
}

pub fn header(snapshot: &Snapshot, ctx: &Ctx) -> Region {
    let status = &snapshot.status;
    let active = &status.profile;
    let note = profile_note(active, ctx);
    let until = profile_until(active, ctx);
    let reading = now::limits_reading(status);
    let summary = reading.as_ref().map(|(summary, _)| summary.as_str());
    let menu = profile_menu(snapshot, &note, summary);
    let limits = reading.as_ref().map_or_else(String::new, |(summary, note)| {
        let cpu = if status.facts.cpu_used.is_some() {
            "CPU use"
        } else {
            "CPU grants"
        };
        format!(
            r#"<div class="fine" style="order:4;flex-basis:100%" data-limit-reading><span title="{cpu} and resident memory of running jobs">{}</span>{}</div>"#,
            Html::text(summary),
            if note.is_empty() {
                String::new()
            } else {
                format!(r#"<p style="color:var(--wait)">{}</p>"#, Html::text(note))
            }
        )
    });
    let held = status.holds.starts.is_some();
    let (op, command) = if held {
        ("release_starts", "aspc release starts")
    } else {
        ("hold_starts", "aspc hold starts")
    };
    Region {
        id: "header".into(),
        html: Html::raw(format!(
            r#"<div class="header-reading" data-region="header"><div class="brand">{MARK}<b>airspace</b><span class="host">{}</span></div>
            <div class="bar-end"><div class="profile-control" data-menu-root>
            <button class="profile" type="button" data-menu-toggle aria-expanded="false" aria-controls="profile-menu"><span class="dot"></span><span class="profile-name">{}</span>{until}{CHEVRON}</button>{menu}</div>
            <button class="switch" type="button" role="switch" aria-checked="{held}" aria-label="Hold new starts" data-op="{op}" data-args="{{}}" data-cmd="{command}" data-write>
            <i aria-hidden="true"></i><span class="lbl">Hold new starts</span><span class="lbl-s" aria-hidden="true">Hold</span></button></div>{limits}</div>"#,
            Html::text(&status.host.name),
            Html::text(&active.name),
        )),
    }
}

fn profile_until(profile: &ProfileStatus, ctx: &Ctx) -> String {
    profile
        .until
        .as_ref()
        .and_then(|time| time.parse().ok())
        .map(|time| {
            format!(
                r#"<span class="profile-note">until {}</span>"#,
                fmt::clock(time, &ctx.zone)
            )
        })
        .unwrap_or_default()
}

fn profile_note(profile: &ProfileStatus, ctx: &Ctx) -> String {
    if let Some(time) = profile.until.as_ref().and_then(|time| time.parse().ok()) {
        format!("in use · until {}", fmt::clock(time, &ctx.zone))
    } else if profile.source == ProfileSource::Default {
        "in use · default".into()
    } else {
        "in use".into()
    }
}

fn profile_menu(snapshot: &Snapshot, note: &str, limits: Option<&str>) -> Html {
    let mut menu = String::from(
        r#"<div id="profile-menu" class="menu" aria-label="Profiles and thread holds" data-menu hidden>"#,
    );
    let total = snapshot.status.host.threads;
    for profile in &snapshot.profiles.profiles {
        let name = Html::text(&profile.name);
        let current = profile.name == snapshot.status.profile.name;
        let (class, note) = if current {
            ("opt cur", format!("<em>{note}</em>"))
        } else {
            ("opt", String::new())
        };
        let cap = if let Some(limits) = limits.filter(|_| current) {
            format!("<span data-limit-reading>{}</span>", Html::text(limits))
        } else if profiles::has_limits(profile) {
            format!("{} CPUs · {}", profile.cpu, fmt::size(profile.memory_bytes))
        } else {
            let busy = svg::bar32(profile.max_threads, total);
            format!("{busy} · {}", fmt::size(profile.margin_bytes))
        };
        let hold_mark = match profile.new_work {
            NewWork::HoldHeavy => format!(r#"<span class="hold-mark">{HOLD}heavy</span>"#),
            NewWork::HoldAll => format!(r#"<span class="hold-mark">{HOLD}all</span>"#),
            NewWork::Start => String::new(),
        };
        if profiles::temporary_profile(&snapshot.profiles, profile) {
            let _ = write!(
                menu,
                r#"<div class="opt cur"><b>{name}{note}</b><p class="profile-cap">{cap}{hold_mark}</p></div>"#,
            );
        } else {
            let args = attr(&json!({ "name": profile.name }).to_string());
            let cmd = attr(&format!("aspc profile use {}", shell_word(&profile.name)));
            let key = attr(&profile.name);
            let message = profiles::WRITE_MESSAGE;
            let _ = write!(
                menu,
                r#"<form data-write-feedback="menu-profile-{key}" data-op="profile_use" data-args="{args}" data-cmd="{cmd}" data-write data-duration-source="profile-duration"><button type="submit" class="{class}"><span class="dot"></span><b>{name}{note}</b><span class="profile-cap">{cap}{hold_mark}</span></button>{message}</form>"#,
            );
        }
    }
    menu.push_str(r#"<div id="profile-duration" class="for" data-duration-group data-write>"#);
    menu.push_str(duration_options(true));
    menu.push_str("</div>");
    let hold_duration = duration_options(false);
    let _ = write!(
        menu,
        r#"<div class="mfoot"><a href="/profiles">Edit profiles</a>
        <details data-write><summary>Hold threads…</summary>
        <form class="hold-form" data-op="hold_threads" data-args="{{}}" data-cmd="aspc hold threads 1 --purpose &#39;&#39; --for 1h" data-write>
        <label>Purpose <input type="text" name="purpose" required></label>
        <label>Threads <input type="number" name="threads" min="1" max="{total}" value="1" required></label>
        <div class="for" data-duration-group>{hold_duration}</div>
        <button type="submit">Hold threads</button></form></details></div></div>"#,
    );
    Html::raw(menu)
}

pub(super) fn duration_options(indefinite: bool) -> &'static str {
    if indefinite {
        r#"<span class="seg" role="group" aria-label="For"><button type="button" data-duration="" aria-pressed="true" aria-label="Until I switch back">∞</button><button type="button" data-duration="3600000" aria-pressed="false">1 h</button><button type="button" data-duration="7200000" aria-pressed="false">2 h</button><button type="button" data-duration="until" aria-pressed="false">Until…</button></span><input type="hidden" name="for_ms" value=""><input type="time" name="until" aria-label="Until" disabled hidden>"#
    } else {
        r#"<span class="seg" role="group" aria-label="For"><button type="button" data-duration="3600000" aria-pressed="true">1 h</button><button type="button" data-duration="7200000" aria-pressed="false">2 h</button><button type="button" data-duration="until" aria-pressed="false">Until…</button></span><input type="hidden" name="for_ms" value="3600000"><input type="time" name="until" aria-label="Until" disabled hidden>"#
    }
}

fn shell_word(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    {
        value.into()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

pub(super) fn wrap(title: &str, body: &Html) -> Html {
    let head = head(title);
    Html::raw(format!("{head}</head><body>{body}</body></html>"))
}

fn head(title: &str) -> Html {
    Html::raw(format!(
        r#"<!doctype html><html lang="en" class="as"><head><meta charset="utf-8">
         <meta name="viewport" content="width=device-width, initial-scale=1">
         <title>{}</title><link rel="stylesheet" href="/assets/app.css">
         <link rel="icon" href="/favicon.svg"><link rel="apple-touch-icon" href="/apple-touch-icon.png">
         <script src="/assets/app.js" defer></script>"#,
        Html::text(title),
    ))
}
