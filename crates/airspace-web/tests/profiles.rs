mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::SocketAddr;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use airspace_proto::{
    Message, NewWork, Priority, ProfileDoc, ProfilesDoc, Request, Response, StatusDoc,
};
use airspace_server::{Caller, ServeError};
use airspace_web::pages::{Ctx, Page, PageError, PageRequest, Reach, Snapshot, Tab, profiles};
use airspace_web::{Backend, serve};
use serde_json::{Value, json};
use support::{Reply, ScriptedBackend, config, connect, exchange, get, post, run};

const READS: [Request; 2] = [Request::Status {}, Request::ProfileList {}];
const TOKEN: &str = "tok-5b0e9d27c4a1f8e3";

fn ctx(host: Option<&str>) -> Ctx {
    Ctx {
        now: "2026-12-11T20:52:00Z".parse().unwrap(),
        zone: jiff::tz::TimeZone::UTC,
        reach: Reach {
            bound: vec!["127.0.0.1:7878".parse().unwrap()],
            lan_on: false,
        },
        config_path: "machine.toml".into(),
        host: host.map(str::to_owned),
    }
}

fn render_with(
    status: StatusDoc,
    profiles: ProfilesDoc,
    name: Option<&str>,
    ctx: &Ctx,
) -> Result<Page, PageError> {
    let backend: Arc<dyn Backend> = Arc::new(ScriptedBackend::default());
    let snapshot = Snapshot { status, profiles };
    profiles::render(&PageRequest {
        backend: &backend,
        snapshot: &snapshot,
        ctx,
        params: name.map(str::to_owned).into_iter().collect(),
        query: vec![],
    })
}

fn render(name: Option<&str>) -> Page {
    render_with(
        support::status_fixture(),
        support::profiles_fixture(),
        name,
        &ctx(None),
    )
    .unwrap()
}

fn edited(change: impl FnOnce(&mut ProfileDoc), name: &str) -> Page {
    let mut docs = support::profiles_fixture();
    change(docs.profiles.iter_mut().find(|p| p.name == name).unwrap());
    render_with(support::status_fixture(), docs, Some(name), &ctx(None)).unwrap()
}

fn region(page: &Page, id: &str) -> String {
    let matches: Vec<_> = page.regions.iter().filter(|r| r.id == id).collect();
    assert_eq!(matches.len(), 1, "region {id}");
    let html = matches[0].html.as_str();
    assert!(html.contains(&format!(r#"data-region="{id}""#)));
    html.to_owned()
}

fn unescape(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn tags<'a>(html: &'a str, needle: &str) -> Vec<&'a str> {
    html.match_indices(needle)
        .map(|(position, _)| {
            let start = html[..position].rfind('<').unwrap();
            let end = position + html[position..].find('>').unwrap() + 1;
            &html[start..end]
        })
        .collect()
}

fn attribute(tag: &str, name: &str) -> String {
    let marker = format!(r#" {name}=""#);
    let start = tag
        .find(&marker)
        .unwrap_or_else(|| panic!("{name} in {tag}"))
        + marker.len();
    unescape(&tag[start..start + tag[start..].find('"').unwrap()])
}

fn args(tag: &str) -> Value {
    serde_json::from_str(&attribute(tag, "data-args")).unwrap()
}

fn text(html: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for character in html.chars() {
        match character {
            '<' => inside = true,
            '>' => inside = false,
            _ if !inside => out.push(character),
            _ => {}
        }
    }
    unescape(&out)
}

fn words(html: &str) -> String {
    text(html).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn writes_to<'a>(html: &'a str, key: &str) -> Vec<&'a str> {
    tags(html, r#"data-op="config_set""#)
        .into_iter()
        .filter(|tag| args(tag)["key"] == key)
        .collect()
}

fn values(html: &str, key: &str) -> Vec<String> {
    writes_to(html, key)
        .iter()
        .map(|tag| args(tag)["value"].as_str().unwrap().to_owned())
        .collect()
}

fn list_row(html: &str, name: &str) -> String {
    let marker = format!(r#"data-profile="{name}""#);
    let at = html.find(&marker).unwrap();
    let start = html[..at].rfind("<li").unwrap();
    let end = at + html[at..].find("</li>").unwrap();
    html[start..end].to_owned()
}

fn cells(html: &str) -> Vec<(u32, bool)> {
    tags(html, "data-cpu=")
        .iter()
        .map(|tag| {
            let checked = attribute(tag, "aria-checked") == "true";
            assert_eq!(tag.contains("t kept"), checked, "{tag}");
            assert_eq!(tag.contains("t free"), !checked, "{tag}");
            (attribute(tag, "data-cpu").parse().unwrap(), checked)
        })
        .collect()
}

fn selected(html: &str) -> Vec<u32> {
    cells(html)
        .into_iter()
        .filter_map(|(cpu, checked)| checked.then_some(cpu))
        .collect()
}

fn picker(html: &str) -> &str {
    tags(html, r#"class="cpupick""#)[0]
}

#[test]
fn the_list_shows_every_profile_with_its_thread_bar_margin_and_marks() {
    let page = render(None);
    let html = region(&page, "list");
    assert_eq!(page.tab, Tab::Profiles);
    assert_eq!(tags(&html, "data-profile=").len(), 3);

    let desk = list_row(&html, "desk");
    assert!(desk.contains("--use:30"), "{desk}");
    assert!(desk.contains("<em>in use · default</em>"), "{desk}");
    assert!(words(&desk).contains("30/32 · 4.2 GiB"), "{desk}");
    assert!(!desk.contains("hold-mark"));

    let gaming = list_row(&html, "gaming");
    assert!(gaming.contains("--use:12"), "{gaming}");
    assert!(words(&gaming).contains("12/32 · 8 GiB"), "{gaming}");
    assert!(gaming.contains("heavy</span>"), "{gaming}");
    assert!(gaming.contains(r#"class="hold-mark""#));
    assert!(!gaming.contains("<em>"));
    assert!(gaming.contains(
        r#"aria-label="airspace may use 12 of 32 threads; 8 GiB margin; heavy starts held""#
    ));

    let away = list_row(&html, "away");
    assert!(away.contains("--use:32"), "{away}");
    assert!(words(&away).contains("32/32 · 2 GiB"), "{away}");
    assert!(!away.contains("<em>") && !away.contains("hold-mark"));
    assert!(away.contains(r#"aria-label="airspace may use 32 of 32 threads; 2 GiB margin""#));
}

#[test]
fn the_three_built_ins_show_limits_reserves_and_start_policy() {
    let page = render_with(
        support::status_fixture(),
        support::limits_profiles_fixture(),
        None,
        &ctx(None),
    )
    .unwrap();
    let html = region(&page, "list");
    assert_eq!(tags(&html, "data-profile=").len(), 3);
    for (name, limits, reserves, policy, mark) in [
        (
            "desk",
            "30 CPUs · 55 GiB",
            "2 CPUs · 4.2 GiB kept free",
            "Starts",
            "<em>in use · default</em>",
        ),
        (
            "gaming",
            "8 CPUs · 15 GiB",
            "2 CPUs · 8 GiB kept free",
            "Hold heavy",
            "",
        ),
        (
            "server",
            "32 CPUs · 57.5 GiB",
            "0 CPUs · 2 GiB kept free",
            "Starts",
            "",
        ),
    ] {
        let row = list_row(&html, name);
        assert!(words(&row).contains(limits), "{row}");
        assert!(words(&row).contains(reserves), "{row}");
        assert!(words(&row).contains(policy), "{row}");
        assert!(words(&row).contains("Built in"), "{row}");
        assert_eq!(row.contains("<em>"), !mark.is_empty(), "{row}");
        assert!(row.contains(mark), "{row}");
    }
}

#[test]
fn a_temporary_profile_shows_its_limits_and_expiry_without_editing_it() {
    let mut profiles = support::limits_profiles_fixture();
    let mut temporary = profiles.profiles[0].clone();
    temporary.name = "custom".into();
    temporary.builtin = false;
    temporary.built_in = false;
    temporary.cpu = 2.5;
    temporary.memory_bytes = 16 << 30;
    profiles.active.name = temporary.name.clone();
    profiles.active.source = airspace_proto::ProfileSource::Set;
    profiles.active.until = Some("2026-12-11T22:15:00Z".into());
    profiles.profiles.push(temporary);
    let page = render_with(support::status_fixture(), profiles, None, &ctx(None)).unwrap();
    let custom = list_row(&region(&page, "list"), "custom");
    assert!(custom.contains("<em>in use · until 22:15</em>"), "{custom}");
    assert!(words(&custom).contains("2.5 CPUs · 16 GiB"), "{custom}");
    assert!(!custom.contains("Built in"), "{custom}");
    let editor = region(&page, "editor");
    let writes = tags(&editor, r#"data-op="profile_use""#);
    assert_eq!(writes.len(), 1);
    assert_eq!(args(writes[0]), json!({"name":"desk"}));
    assert_eq!(attribute(writes[0], "data-duration-source"), "use-duration");
    assert!(writes[0].contains("data-profile-limits"));
    assert!(!editor.contains("profiles.custom."));
}

#[test]
fn review_the_configured_custom_profile_stays_editable_when_active() {
    let daemon = support::ProfileDaemon::start(
        "[profiles.custom]\ncpu = 6\nmemory = '12GiB'\nnew_work = 'hold-heavy'\n",
    );
    let response = daemon.query(Request::ProfileUse {
        name: "custom".into(),
        for_ms: Some(3_600_000),
        until: None,
    });
    assert!(matches!(response, Response::Applied { .. }), "{response:?}");

    let page = daemon.page();
    assert_eq!(page.status, 200);
    let html = page.text();
    let row = list_row(html, "custom");
    assert!(row.contains("in use · until 01:00"), "{row}");
    assert!(row.contains(r#"href="/profiles/custom""#), "{row}");
    assert!(html.contains("Use custom…"));
    assert_ne!(writes_to(html, "profiles.custom.cpu"), Vec::<&str>::new());
    assert_ne!(
        writes_to(html, "profiles.custom.new_work"),
        Vec::<&str>::new()
    );
    assert!(html.contains("[profiles.custom]"));
    assert!(html.contains(r#"data-write-feedback="menu-profile-custom""#));

    let applied = daemon.write_limits(
        Some(&daemon.token),
        r#"{"name":"custom","for_ms":3600000,"limits":{"cpu":6,"memory":"12GiB"}}"#,
    );
    assert_eq!(applied.status, 200, "{}", applied.text());
    let page = daemon.page();
    let html = page.text();
    let row = list_row(html, "custom");
    assert!(row.contains(r#"href="/profiles""#), "{row}");
    assert!(row.contains("in use · until 01:00"), "{row}");
    assert_eq!(writes_to(html, "profiles.custom.cpu"), Vec::<&str>::new());
    assert!(!html.contains(r#"data-write-feedback="menu-profile-custom""#));
}

#[test]
fn review_reapplying_temporary_limits_keeps_the_gaming_base() {
    let daemon = support::ProfileDaemon::start("");
    let response = daemon.write_limits(
        Some(&daemon.token),
        r#"{"name":"gaming","for_ms":3600000,"limits":{"cpu":6,"memory":"12GiB"}}"#,
    );
    assert_eq!(response.status, 200, "{}", response.text());

    let page = daemon.page();
    assert_eq!(page.status, 200);
    let forms = tags(page.text(), "data-profile-limits");
    assert_eq!(forms.len(), 1);
    let mut request = args(forms[0]);
    assert_eq!(request["name"], "gaming");
    request["limits"] = json!({"cpu":6,"memory":"14GiB"});
    let response = daemon.write_limits(Some(&daemon.token), &request.to_string());
    assert_eq!(response.status, 200, "{}", response.text());

    let Response::Profiles(doc) = daemon.query(Request::ProfileList {}) else {
        panic!("expected profiles");
    };
    let active = doc
        .profiles
        .iter()
        .find(|p| p.name == doc.active.name)
        .unwrap();
    let gaming = doc.profiles.iter().find(|p| p.name == "gaming").unwrap();
    assert_eq!(active.new_work, NewWork::HoldHeavy);
    assert_eq!(active.memory_bytes, 14 << 30);
    assert_eq!(active.margin_bytes, gaming.margin_bytes);
    assert_eq!(active.keep_free_cpu, gaming.keep_free_cpu);
    assert_eq!(active.keep_cpus, gaming.keep_cpus);
    assert_eq!(active.priority, gaming.priority);

    let changed = daemon.query(Request::ConfigSet {
        key: "profiles.gaming.new_work".into(),
        value: "start".into(),
    });
    assert!(matches!(changed, Response::Applied { .. }), "{changed:?}");
    let page = daemon.page();
    let forms = tags(page.text(), "data-profile-limits");
    assert_eq!(args(forms[0])["name"], "desk");
    assert!(
        page.text()
            .contains("Uses the start policy, reserves, kept CPUs and priorities from desk.")
    );
}

#[test]
fn the_limit_steppers_use_the_new_config_keys_with_matching_commands() {
    let page = render_with(
        support::status_fixture(),
        support::limits_profiles_fixture(),
        Some("gaming"),
        &ctx(None),
    )
    .unwrap();
    let html = region(&page, "editor");
    for (key, expected) in [
        ("profiles.gaming.cpu", ["7.5", "8.5"]),
        ("profiles.gaming.memory", ["14.5GiB", "15.5GiB"]),
        ("profiles.gaming.keep_free.cpu", ["1", "3"]),
        ("profiles.gaming.keep_free.memory", ["7.5GiB", "8.5GiB"]),
    ] {
        assert_eq!(values(&html, key), expected);
        for (tag, value) in writes_to(&html, key).into_iter().zip(expected) {
            assert_eq!(
                attribute(tag, "data-cmd"),
                format!("aspc config set {key} {value}")
            );
        }
    }
}

#[test]
fn in_use_and_default_marks_follow_the_reading_independently() {
    let mut docs = support::profiles_fixture();
    docs.active.name = "gaming".into();
    docs.default = "desk".into();
    docs.profiles[2].new_work = NewWork::HoldAll;
    let page = render_with(support::status_fixture(), docs, None, &ctx(None)).unwrap();
    let html = region(&page, "list");
    assert!(list_row(&html, "gaming").contains("<em>in use</em>"));
    assert!(list_row(&html, "desk").contains("<em>default</em>"));
    assert!(!list_row(&html, "away").contains("<em>"));
    assert!(list_row(&html, "away").contains("all</span>"));
    assert!(list_row(&html, "away").contains("; all starts held"));
    assert_eq!(html.matches("<em>").count(), 2);
}

#[test]
fn the_default_profile_leads_the_list() {
    let mut docs = support::profiles_fixture();
    docs.default = "away".into();
    let page = render_with(support::status_fixture(), docs, None, &ctx(None)).unwrap();
    let links: Vec<_> = tags(&region(&page, "list"), "data-profile=")
        .iter()
        .map(|tag| attribute(tag, "href"))
        .collect();
    assert_eq!(
        links,
        ["/profiles/away", "/profiles/desk", "/profiles/gaming"]
    );
}

#[test]
fn the_active_profile_is_selected_by_default_and_the_named_one_otherwise() {
    for (name, current) in [
        (None, "desk"),
        (Some("gaming"), "gaming"),
        (Some("away"), "away"),
    ] {
        let page = render(name);
        let list = region(&page, "list");
        assert_eq!(list.matches("aria-current").count(), 1);
        assert!(list_row(&list, current).contains(r#"aria-current="page""#));
        assert!(list_row(&list, current).starts_with(r#"<li class="sel""#));
        assert!(region(&page, "editor").contains(&format!("<h2>{current}</h2>")));
    }
    let links: Vec<_> = tags(&region(&render(None), "list"), "data-profile=")
        .iter()
        .map(|tag| attribute(tag, "href"))
        .collect();
    assert_eq!(
        links,
        ["/profiles/desk", "/profiles/gaming", "/profiles/away"]
    );
}

#[test]
fn a_profile_name_is_percent_encoded_in_its_link_and_escaped_in_its_text() {
    let mut docs = support::profiles_fixture();
    docs.profiles[2].name = "a b<&>".into();
    let page = render_with(support::status_fixture(), docs, None, &ctx(None)).unwrap();
    let html = region(&page, "list");
    assert!(
        html.contains(r#"href="/profiles/a%20b%3C%26%3E""#),
        "{html}"
    );
    assert!(html.contains("a b&lt;&amp;&gt;"));
    assert!(!html.contains("a b<&>"));
}

#[test]
fn new_profile_is_a_name_field_that_writes_new_work_start() {
    let html = region(&render(None), "list");
    let form = tags(&html, r#"class="new-profile""#)[0];
    assert_eq!(attribute(form, "data-op"), "config_set");
    assert_eq!(
        args(form),
        json!({"key": "profiles.{name}.new_work", "value": "start"})
    );
    assert_eq!(
        attribute(form, "data-cmd"),
        "aspc config set profiles.{name}.new_work start"
    );
    assert!(form.contains("data-write"));
    let input = tags(&html, r#"aria-label="New profile name""#)[0];
    assert!(input.contains("required"));
    assert_eq!(attribute(input, "pattern"), r"[A-Za-z0-9_\-]+");
    assert!(
        !input.contains(" name="),
        "an input name would join the body"
    );
}

#[test]
fn the_thread_stepper_shows_its_value_and_steps_by_one() {
    let html = region(&render(Some("gaming")), "editor");
    let stepper = tags(
        &html,
        r#"class="stepper" data-cmd="aspc config set profiles.gaming.max_threads"#,
    );
    assert_eq!(stepper.len(), 1);
    assert_eq!(
        attribute(stepper[0], "data-cmd"),
        "aspc config set profiles.gaming.max_threads 12"
    );
    assert_eq!(values(&html, "profiles.gaming.max_threads"), ["11", "13"]);
    let buttons = writes_to(&html, "profiles.gaming.max_threads");
    assert_eq!(
        attribute(buttons[0], "data-cmd"),
        "aspc config set profiles.gaming.max_threads 11"
    );
    assert_eq!(
        attribute(buttons[1], "data-cmd"),
        "aspc config set profiles.gaming.max_threads 13"
    );
    assert!(buttons.iter().all(|tag| tag.contains("data-write")));
    assert!(words(&html).contains("12 / 32"));
}

#[test]
fn the_thread_stepper_stops_at_one_thread_and_at_every_host_thread() {
    let low = region(&edited(|p| p.max_threads = 1, "gaming"), "editor");
    assert_eq!(values(&low, "profiles.gaming.max_threads"), ["2"]);
    let button = tags(&low, r#"aria-label="Fewer threads""#)[0];
    assert!(button.contains(" disabled") && !button.contains("data-op"));

    let high = region(&edited(|p| p.max_threads = 32, "gaming"), "editor");
    assert_eq!(values(&high, "profiles.gaming.max_threads"), ["31"]);
    let button = tags(&high, r#"aria-label="More threads""#)[0];
    assert!(button.contains(" disabled") && !button.contains("data-op"));

    let middle = region(&edited(|p| p.max_threads = 31, "gaming"), "editor");
    assert_eq!(values(&middle, "profiles.gaming.max_threads"), ["30", "32"]);
}

#[test]
fn the_margin_stepper_moves_in_half_gib_steps_sent_as_sizes() {
    let html = region(&render(Some("gaming")), "editor");
    assert_eq!(
        values(&html, "profiles.gaming.margin"),
        ["7.5GiB", "8.5GiB"]
    );
    let stepper = tags(
        &html,
        r#"class="stepper" data-cmd="aspc config set profiles.gaming.margin"#,
    );
    assert_eq!(
        attribute(stepper[0], "data-cmd"),
        "aspc config set profiles.gaming.margin 8GiB"
    );
    assert_eq!(
        attribute(writes_to(&html, "profiles.gaming.margin")[1], "data-cmd"),
        "aspc config set profiles.gaming.margin 8.5GiB"
    );
    assert!(words(&html).contains("8 GiB"));

    let whole = region(&edited(|p| p.margin_bytes = 5 << 30, "gaming"), "editor");
    assert_eq!(
        values(&whole, "profiles.gaming.margin"),
        ["4.5GiB", "5.5GiB"]
    );
}

#[test]
fn a_margin_off_the_half_gib_grid_snaps_to_the_grid_in_both_directions() {
    let html = region(&render(Some("desk")), "editor");
    assert_eq!(values(&html, "profiles.desk.margin"), ["4GiB", "4.5GiB"]);
    let stepper = tags(
        &html,
        r#"class="stepper" data-cmd="aspc config set profiles.desk.margin"#,
    );
    assert_eq!(
        attribute(stepper[0], "data-cmd"),
        "aspc config set profiles.desk.margin 4509715661"
    );
    assert!(words(&html).contains("4.2 GiB"));
}

#[test]
fn the_margin_stepper_stops_at_zero_and_at_installed_memory() {
    let zero = region(&edited(|p| p.margin_bytes = 0, "gaming"), "editor");
    assert_eq!(values(&zero, "profiles.gaming.margin"), ["0.5GiB"]);
    let button = tags(&zero, r#"aria-label="Smaller margin""#)[0];
    assert!(button.contains(" disabled") && !button.contains("data-op"));

    let half = region(&edited(|p| p.margin_bytes = 1 << 29, "gaming"), "editor");
    assert_eq!(values(&half, "profiles.gaming.margin"), ["0GiB", "1GiB"]);

    let almost = region(
        &edited(|p| p.margin_bytes = 59 * (1 << 30) + (1 << 29), "gaming"),
        "editor",
    );
    assert_eq!(
        values(&almost, "profiles.gaming.margin"),
        ["59GiB", "60GiB"]
    );

    let full = region(&edited(|p| p.margin_bytes = 60 << 30, "gaming"), "editor");
    assert_eq!(values(&full, "profiles.gaming.margin"), ["59.5GiB"]);
    let button = tags(&full, r#"aria-label="Larger margin""#)[0];
    assert!(button.contains(" disabled") && !button.contains("data-op"));
}

#[test]
fn the_ring_picker_preselects_the_kept_cpus_and_posts_the_list() {
    let html = region(&render(Some("gaming")), "editor");
    let cells = cells(&html);
    assert_eq!(cells.len(), 32);
    assert_eq!(
        cells.iter().map(|(cpu, _)| *cpu).collect::<Vec<_>>(),
        (0..32).collect::<Vec<_>>()
    );
    let expected: Vec<u32> = (0..8).chain(16..24).collect();
    assert_eq!(selected(&html), expected);

    let pick = picker(&html);
    assert_eq!(attribute(pick, "data-op"), "config_set");
    assert_eq!(
        args(pick),
        json!({"key": "profiles.gaming.keep_cpus", "value": "0-7,16-23"})
    );
    assert_eq!(
        attribute(pick, "data-cmd"),
        "aspc config set profiles.gaming.keep_cpus 0-7,16-23"
    );
    assert!(pick.contains("data-write"));
    assert!(html.contains(r#"<code class="cpu-list">0-7,16-23</code>"#));
}

#[test]
fn ring_picker_cells_can_be_reached_by_keyboard_and_name_their_cpu() {
    let html = region(&render(Some("gaming")), "editor");
    let tags = tags(&html, "data-cpu=");
    let stops: Vec<_> = tags
        .iter()
        .filter(|tag| tag.contains(r#"tabindex="0""#))
        .collect();
    assert_eq!(stops.len(), 1);
    assert_eq!(attribute(stops[0], "data-cpu"), "0");
    assert!(tags.iter().all(|tag| tag.contains(r#"role="checkbox""#)));
    assert_eq!(attribute(tags[17], "aria-label"), "CPU 17");
}

#[test]
fn the_ring_picker_shows_none_for_an_empty_list_and_quotes_it_in_the_command() {
    let html = region(&render(Some("away")), "editor");
    assert_eq!(selected(&html), Vec::<u32>::new());
    let pick = picker(&html);
    assert_eq!(args(pick)["value"], "");
    assert_eq!(
        attribute(pick, "data-cmd"),
        "aspc config set profiles.away.keep_cpus ''"
    );
    assert!(html.contains(r#"<code class="cpu-list">none</code>"#));
}

#[test]
fn the_ring_picker_normalises_ranges_singles_and_junk() {
    for (list, kept, value) in [
        ("0-1", vec![0, 1], "0-1"),
        ("3,5-6,9", vec![3, 5, 6, 9], "3,5-6,9"),
        ("1,2,3", vec![1, 2, 3], "1-3"),
        ("0,2", vec![0, 2], "0,2"),
        ("9,3-4,4-6", vec![3, 4, 5, 6, 9], "3-6,9"),
        ("30-40", vec![30, 31], "30-31"),
        ("31", vec![31], "31"),
        ("32", vec![], ""),
        ("7-0,x,,-,4-", vec![], ""),
        (" 2 - 3 ", vec![2, 3], "2-3"),
    ] {
        let html = region(&edited(|p| p.keep_cpus = list.into(), "gaming"), "editor");
        assert_eq!(selected(&html), kept, "{list}");
        assert_eq!(args(picker(&html))["value"], value, "{list}");
    }
}

#[test]
fn the_ring_has_one_cell_per_host_thread() {
    let mut status = support::status_fixture();
    status.host.threads = 8;
    let page = render_with(
        status,
        support::profiles_fixture(),
        Some("gaming"),
        &ctx(None),
    )
    .unwrap();
    let html = region(&page, "editor");
    assert_eq!(cells(&html).len(), 8);
    assert_eq!(selected(&html), (0..8).collect::<Vec<_>>());
    assert_eq!(args(picker(&html))["value"], "0-7");
    assert_eq!(values(&html, "profiles.gaming.max_threads"), ["11"]);

    let mut none = support::status_fixture();
    none.host.threads = 0;
    let page = render_with(
        none,
        support::profiles_fixture(),
        Some("gaming"),
        &ctx(None),
    )
    .unwrap();
    let html = region(&page, "editor");
    assert_eq!(cells(&html), []);
    assert_eq!(args(picker(&html))["value"], "");
}

#[test]
fn new_work_is_a_three_way_control_with_the_current_choice_pressed() {
    let html = region(&render(Some("gaming")), "editor");
    let options = writes_to(&html, "profiles.gaming.new_work");
    assert_eq!(options.len(), 3);
    let expected = [
        ("Starts", "start", "false"),
        ("Hold heavy", "hold-heavy", "true"),
        ("Hold all", "hold-all", "false"),
    ];
    for (tag, (label, value, pressed)) in options.iter().zip(expected) {
        assert_eq!(args(tag)["value"], value);
        assert_eq!(attribute(tag, "aria-pressed"), pressed);
        assert_eq!(
            attribute(tag, "data-cmd"),
            format!("aspc config set profiles.gaming.new_work {value}")
        );
        let at = html.find(*tag).unwrap() + tag.len();
        assert!(
            html[at..].starts_with(&format!("{label}</button>")),
            "{label}"
        );
    }
    for (work, pressed) in [
        (NewWork::Start, 0),
        (NewWork::HoldHeavy, 1),
        (NewWork::HoldAll, 2),
    ] {
        let html = region(&edited(|p| p.new_work = work, "gaming"), "editor");
        let states: Vec<_> = writes_to(&html, "profiles.gaming.new_work")
            .iter()
            .map(|tag| attribute(tag, "aria-pressed") == "true")
            .collect();
        assert_eq!(states.iter().filter(|on| **on).count(), 1);
        assert!(states[pressed]);
    }
}

#[test]
fn each_client_in_priority_gets_a_low_normal_high_control() {
    let html = region(&render(Some("gaming")), "editor");
    assert_eq!(
        values(&html, "profiles.gaming.priority.api"),
        ["low", "normal", "high"]
    );
    let states: Vec<_> = writes_to(&html, "profiles.gaming.priority.api")
        .iter()
        .map(|tag| attribute(tag, "aria-pressed"))
        .collect();
    assert_eq!(states, ["true", "false", "false"]);
    assert!(words(&html).contains("api priority"));
    assert_eq!(
        attribute(
            writes_to(&html, "profiles.gaming.priority.api")[2],
            "data-cmd"
        ),
        "aspc config set profiles.gaming.priority.api high"
    );

    let two = region(
        &edited(
            |p| {
                p.priority.insert("cargo".into(), Priority::High);
            },
            "gaming",
        ),
        "editor",
    );
    assert_eq!(values(&two, "profiles.gaming.priority.cargo").len(), 3);
    assert_eq!(values(&two, "profiles.gaming.priority.api").len(), 3);
    let cargo: Vec<_> = writes_to(&two, "profiles.gaming.priority.cargo")
        .iter()
        .map(|tag| attribute(tag, "aria-pressed"))
        .collect();
    assert_eq!(cargo, ["false", "false", "true"]);
}

#[test]
fn an_empty_priority_map_renders_no_priority_controls() {
    for name in ["desk", "away"] {
        let html = region(&render(Some(name)), "editor");
        assert!(!html.contains(".priority."), "{html}");
        assert!(!html.contains("priority"), "{html}");
        assert_eq!(html.matches(r#"<div class="dial">"#).count(), 4);
    }
    let html = region(&edited(|p| p.priority.clear(), "gaming"), "editor");
    assert!(!html.contains("priority"));
}

#[test]
fn a_client_name_that_is_not_a_bare_key_shows_its_choice_without_controls() {
    let html = region(
        &edited(
            |p| {
                p.priority.clear();
                p.priority.insert("a.b".into(), Priority::Normal);
            },
            "gaming",
        ),
        "editor",
    );
    assert_eq!(
        writes_to(&html, "profiles.gaming.priority.a.b"),
        Vec::<&str>::new()
    );
    assert!(!html.contains("priority.a.b"));
    let pressed = tags(&html, r#"aria-pressed="true" disabled"#);
    assert_eq!(pressed.len(), 1);
    assert!(words(&html).contains("a.b priority"));
}

#[test]
fn use_posts_profile_use_with_the_for_row_of_the_header_menu() {
    let page = render(Some("gaming"));
    let html = region(&page, "editor");
    let form = tags(&html, r#"data-op="profile_use""#);
    assert_eq!(form.len(), 1);
    assert!(form[0].starts_with("<form "));
    assert_eq!(args(form[0]), json!({"name": "gaming"}));
    assert_eq!(attribute(form[0], "data-cmd"), "aspc profile use gaming");
    assert!(form[0].contains("data-write"));
    let source = attribute(form[0], "data-duration-source");
    assert_eq!(source, "use-duration");
    assert!(words(&html).contains("Use gaming…"));

    let group = &html[html.find(&format!(r#"id="{source}""#)).unwrap()..];
    let group = &group[..group.find("</div>").unwrap()];
    assert!(group.starts_with(&format!(
        r#"id="{source}" class="for" data-duration-group data-write"#
    )));
    assert!(group.contains(r#"<input type="hidden" name="for_ms" value="">"#));
    assert!(group.contains(r#"<input type="time" name="until""#));
    for duration in ["", "3600000", "7200000", "until"] {
        assert!(
            group.contains(&format!(r#"data-duration="{duration}""#)),
            "{duration}"
        );
    }
    assert_eq!(group.matches(r#"aria-pressed="true""#).count(), 1);
    assert_ne!(source, "profile-duration");
}

#[test]
fn use_quotes_a_profile_name_the_shell_would_split() {
    let mut docs = support::profiles_fixture();
    docs.profiles[1].name = "it's mine".into();
    let page = render_with(
        support::status_fixture(),
        docs,
        Some("it's mine"),
        &ctx(None),
    )
    .unwrap();
    let html = region(&page, "editor");
    let form = tags(&html, r#"data-op="profile_use""#)[0];
    assert_eq!(args(form), json!({"name": "it's mine"}));
    assert_eq!(
        attribute(form, "data-cmd"),
        r#"aspc profile use 'it'"'"'s mine'"#
    );
    assert_eq!(
        values(&html, "profiles.it's mine.max_threads"),
        ["11", "13"]
    );
    assert_eq!(
        attribute(
            writes_to(&html, "profiles.it's mine.max_threads")[0],
            "data-cmd"
        ),
        r#"aspc config set 'profiles.it'"'"'s mine.max_threads' 11"#
    );
}

#[test]
fn the_toml_block_shows_the_resolved_dials_under_the_config_path() {
    let html = region(&render(Some("gaming")), "editor");
    let details = &html[html.find("<details").unwrap()..];
    assert!(details.starts_with(r#"<details class="file"><summary>"#));
    assert!(!details.split('>').next().unwrap().contains("open"));
    assert!(details.contains("<code>machine.toml</code></summary>"));
    let block = &details[details.find(r#"<div class="toml">"#).unwrap()..];
    let toml = text(&block[..block.find("</div>").unwrap()]);
    let lines: Vec<String> = toml
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    assert_eq!(
        lines,
        [
            "[profiles.gaming]",
            r#"keep_cpus = "0-7,16-23""#,
            "max_threads = 12",
            r#"margin = "8GiB""#,
            r#"new_work = "hold-heavy""#,
            r#"priority = { api = "low" }"#,
        ]
    );
}

#[test]
fn the_toml_block_omits_priority_when_empty_and_escapes_what_it_shows() {
    let html = region(&render(Some("desk")), "editor");
    let toml = text(&html[html.find(r#"<div class="toml">"#).unwrap()..]);
    assert!(toml.contains("[profiles.desk]"));
    assert!(toml.contains(r#"keep_cpus   = "0-1""#), "{toml}");
    assert!(toml.contains("max_threads = 30"));
    assert!(toml.contains(r#"margin      = "4509715661""#));
    assert!(toml.contains(r#"new_work    = "start""#));
    assert!(!toml.contains("priority"));

    let mut docs = support::profiles_fixture();
    docs.profiles[1].name = "a b".into();
    docs.profiles[1].priority.clear();
    docs.profiles[1]
        .priority
        .insert("x\"<y>".into(), Priority::High);
    let mut context = ctx(None);
    context.config_path = "/home/<me>/machine.toml".into();
    let page = render_with(support::status_fixture(), docs, Some("a b"), &context).unwrap();
    let html = region(&page, "editor");
    assert!(html.contains("<code>/home/&lt;me&gt;/machine.toml</code>"));
    assert!(!html.contains("<me>") && !html.contains("<y>"));
    let toml = text(&html[html.find(r#"<div class="toml">"#).unwrap()..]);
    assert!(toml.contains(r#"[profiles."a b"]"#), "{toml}");
    assert!(toml.contains(r#"{ "x\"<y>" = "high" }"#), "{toml}");
}

#[test]
fn an_unknown_profile_is_not_found_and_an_unmatched_active_one_leaves_the_editor_empty() {
    let result = render_with(
        support::status_fixture(),
        support::profiles_fixture(),
        Some("missing"),
        &ctx(None),
    );
    assert_eq!(result.err(), Some(PageError::NotFound));
    let result = render_with(
        support::status_fixture(),
        support::profiles_fixture(),
        Some("Gaming"),
        &ctx(None),
    );
    assert_eq!(result.err(), Some(PageError::NotFound));

    let mut docs = support::profiles_fixture();
    docs.active.name = "gone".into();
    let page = render_with(support::status_fixture(), docs, None, &ctx(None)).unwrap();
    assert_eq!(
        region(&page, "editor"),
        r#"<section class="p-editor" data-region="editor"></section>"#
    );
    assert_eq!(region(&page, "list").matches("aria-current").count(), 0);
}

fn chips(html: &str) -> Vec<(String, String)> {
    let reach = &html[html.find(r#"class="v reach""#).unwrap()..];
    let reach = &reach[..reach.find("</span></li>").unwrap()];
    reach
        .split("<span class=\"")
        .skip(1)
        .map(|chip| {
            let (class, rest) = chip.split_once('"').unwrap();
            let (_, label) = rest.split_once('>').unwrap();
            (class.to_owned(), text(label))
        })
        .collect()
}

#[test]
fn reach_chips_show_each_bound_address_and_whether_lan_is_on() {
    let mut context = ctx(None);
    context.reach = Reach {
        bound: vec![
            "127.0.0.1:7878".parse().unwrap(),
            "[::1]:7878".parse().unwrap(),
            "192.168.1.5:7878".parse().unwrap(),
        ],
        lan_on: true,
    };
    let page = render_with(
        support::status_fixture(),
        support::profiles_fixture(),
        None,
        &context,
    )
    .unwrap();
    let html = region(&page, "machine");
    assert!(html.contains("<h2>This machine</h2>"));
    assert_eq!(
        chips(&html),
        [
            ("on".to_owned(), "127.0.0.1:7878".to_owned()),
            ("on".to_owned(), "[::1]:7878".to_owned()),
            ("on".to_owned(), "192.168.1.5:7878".to_owned()),
            ("on".to_owned(), "LAN".to_owned()),
            ("off".to_owned(), "tailscale".to_owned()),
        ]
    );

    let html = region(&render(None), "machine");
    assert_eq!(
        chips(&html),
        [
            ("on".to_owned(), "127.0.0.1:7878".to_owned()),
            ("off".to_owned(), "LAN".to_owned()),
            ("off".to_owned(), "tailscale".to_owned()),
        ]
    );
    assert!(!words(&html).contains("Others yield after"));
}

#[test]
fn the_tailscale_chip_is_active_only_for_a_ts_net_host() {
    for (host, active) in [
        (Some("workstation.example.ts.net"), true),
        (Some("workstation.example.ts.net:443"), true),
        (Some("WorkStation.Example.TS.NET"), true),
        (Some("workstation.example.ts.net."), true),
        (Some("localhost"), false),
        (Some("localhost:7878"), false),
        (Some("127.0.0.1:7878"), false),
        (Some("[::1]:7878"), false),
        (Some("ts.net"), false),
        (Some("notts.net"), false),
        (Some("workstation.ts.net.example.com"), false),
        (Some("workstation.ts.net:evil"), false),
        (Some(""), false),
        (None, false),
    ] {
        let page = render_with(
            support::status_fixture(),
            support::profiles_fixture(),
            None,
            &ctx(host),
        )
        .unwrap();
        let tailscale = chips(&region(&page, "machine")).pop().unwrap();
        assert_eq!(tailscale.1, "tailscale");
        assert_eq!(tailscale.0 == "on", active, "{host:?}");
    }
}

#[test]
fn the_page_answers_after_one_read_of_each_document_with_every_region() {
    let backend = ScriptedBackend::reading();
    let response = get(run(&backend), "/profiles");
    assert_eq!(response.status, 200);
    assert_eq!(response.header("content-type"), "text/html; charset=utf-8");
    backend.assert_calls(&READS);
    let html = response.text();
    for id in ["header", "list", "editor", "machine"] {
        assert_eq!(
            html.matches(&format!(r#"data-region="{id}""#)).count(),
            1,
            "{id}"
        );
    }
    assert!(html.contains(r#"<a href="/profiles" aria-current="page">Profiles</a>"#));
    assert!(html.contains("<h2>desk</h2>"));
    assert!(html.contains(r#"data-profile="gaming""#));
    assert!(html.contains("Use desk…"));
    let order: Vec<_> = ["list", "editor", "machine"]
        .iter()
        .map(|id| html.find(&format!(r#"data-region="{id}""#)).unwrap())
        .collect();
    assert!(order.is_sorted());
}

#[test]
fn a_named_profile_page_selects_that_profile() {
    let backend = ScriptedBackend::reading();
    let response = get(run(&backend), "/profiles/gaming");
    assert_eq!(response.status, 200);
    backend.assert_calls(&READS);
    let html = response.text();
    assert!(html.contains("<h2>gaming</h2>"));
    assert!(html.contains("Use gaming…"));
    assert!(html.contains(r#"data-cmd="aspc config set profiles.gaming.max_threads 11""#));
    assert!(html.contains(r#"data-cmd="aspc config set profiles.gaming.max_threads 12""#));
}

#[test]
fn an_encoded_profile_name_in_the_path_finds_its_profile() {
    let mut docs = support::profiles_fixture();
    docs.profiles[2].name = "my away".into();
    let backend = ScriptedBackend::script([
        (
            Request::Status {},
            Response::Status(Box::new(support::status_fixture())).into(),
        ),
        (Request::ProfileList {}, Response::Profiles(docs).into()),
    ]);
    let response = get(run(&backend), "/profiles/my%20away");
    assert_eq!(response.status, 200);
    assert!(response.text().contains("<h2>my away</h2>"));
}

#[test]
fn an_unknown_profile_answers_404_with_a_link_back_to_now() {
    let backend = ScriptedBackend::reading();
    let response = get(run(&backend), "/profiles/missing");
    assert_eq!(response.status, 404);
    assert_eq!(response.header("content-type"), "text/html; charset=utf-8");
    assert!(response.text().contains("Not found"));
    assert!(response.text().contains(r#"<a href="/">Now</a>"#));
    assert!(!response.text().contains("data-region"));
    backend.assert_calls(&READS);
}

#[test]
fn only_configured_authorities_reach_the_profiles_page() {
    let backend = ScriptedBackend::reading();
    let addr = run(&backend);
    let read = |host: &str| {
        let request = format!(
            "GET /profiles HTTP/1.1\r\nHost: {host}:{}\r\n{}\r\n\r\n",
            addr.port(),
            support::TEST_AUTH,
        );
        exchange(addr, request.as_bytes())
    };
    assert_eq!(read("workstation.example.ts.net").status, 421);
    let response = read("localhost");
    assert_eq!(response.status, 200);
    let html = region_of(response.text(), "machine");
    assert_eq!(
        chips(&html).pop().unwrap(),
        ("off".into(), "tailscale".into())
    );
    backend.assert_calls(&READS);
}

fn region_of(document: &str, id: &str) -> String {
    let start = document.find(&format!(r#"data-region="{id}""#)).unwrap();
    let start = document[..start].rfind("<section").unwrap();
    let end = start + document[start..].find("</section>").unwrap() + "</section>".len();
    document[start..end].to_owned()
}

#[test]
fn profiles_require_sign_in_before_reading_the_daemon() {
    let backend = ScriptedBackend::default();
    let addr = run(&backend);
    let response = exchange(
        addr,
        format!("GET /profiles HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes(),
    );
    assert_eq!(response.status, 401);
    assert!(response.text().contains("Dashboard token"));
    assert!(response.text().contains(r#"action="/login""#));
    assert!(!response.text().contains(r#"data-region="list""#));
    backend.assert_calls(&[]);
}

#[test]
fn profiles_show_loading_while_the_first_reading_is_held() {
    for online in [true, false] {
        let (reply, held) = mpsc::channel();
        let mut script = vec![(Request::Status {}, Reply::Wait(held))];
        if online {
            script.push((
                Request::ProfileList {},
                Response::Profiles(support::profiles_fixture()).into(),
            ));
        }
        let backend = ScriptedBackend::script(script);
        let addr = run(&backend);
        let mut socket = connect(addr);
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        write!(
            socket,
            "GET /profiles HTTP/1.1\r\nHost: {addr}\r\n{}\r\n\r\n",
            support::TEST_AUTH
        )
        .unwrap();
        backend.wait_for_calls(1);

        let mut response = BufReader::new(socket);
        let mut received = String::new();
        while !received.contains("Loading profiles") {
            assert_ne!(
                response
                    .read_line(&mut received)
                    .expect("profiles should show loading before the first daemon reply"),
                0
            );
        }
        assert!(received.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(!received.contains(r#"data-profile="gaming""#));

        if online {
            reply
                .send(Message::Response(Response::Status(Box::new(
                    support::status_fixture(),
                ))))
                .unwrap();
        } else {
            drop(reply);
        }
        let mut settled = String::new();
        response.read_to_string(&mut settled).unwrap();
        if online {
            assert!(settled.contains(r#"data-profile="gaming""#));
            assert!(settled.contains(r#"data-profile="desk""#));
            backend.assert_calls(&READS);
        } else {
            assert!(settled.contains("Offline"));
            assert!(settled.contains("data-reload-on-contact"));
            backend.assert_calls(&[Request::Status {}]);
        }
    }
}

#[test]
fn a_failed_profile_list_read_answers_the_lost_contact_document() {
    for reply in [Reply::Fail, Reply::Closed] {
        let backend = ScriptedBackend::script([
            (
                Request::Status {},
                Response::Status(Box::new(support::status_fixture())).into(),
            ),
            (Request::ProfileList {}, reply),
        ]);
        let response = get(run(&backend), "/profiles");
        assert_eq!(response.status, 503);
        assert!(response.text().contains("Offline"));
        assert!(response.text().contains("data-reload-on-contact"));
        assert!(!response.text().contains("data-region=\"list\""));
        backend.assert_calls(&READS);
    }
}

struct Events(BufReader<std::net::TcpStream>);

impl Events {
    fn open(addr: SocketAddr, view: &str) -> Self {
        let mut socket = connect(addr);
        write!(
            socket,
            "GET /events?view={view} HTTP/1.1\r\nHost: {addr}\r\n{}\r\n\r\n",
            support::TEST_AUTH
        )
        .unwrap();
        let mut stream = Self(BufReader::new(socket));
        assert_eq!(stream.line(), "HTTP/1.1 200 OK");
        while !stream.line().is_empty() {}
        assert_eq!(stream.line(), "retry: 2000");
        assert_eq!(stream.line(), "");
        stream
    }

    fn line(&mut self) -> String {
        let mut line = String::new();
        assert_ne!(self.0.read_line(&mut line).unwrap(), 0);
        line.trim_end_matches(['\r', '\n']).into()
    }

    fn event(&mut self) -> (String, Value) {
        let name = self.line().strip_prefix("event: ").unwrap().to_owned();
        let data = serde_json::from_str(self.line().strip_prefix("data: ").unwrap()).unwrap();
        assert_eq!(self.line(), "");
        (name, data)
    }
}

fn region_ids(frame: &Value) -> Vec<&str> {
    frame["regions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|region| region["id"].as_str().unwrap())
        .collect()
}

#[test]
fn a_lost_profile_list_reading_recovers_on_the_next_reading_of_the_stream() {
    let mut recovered = support::status_fixture();
    recovered.sampled_at = "2026-12-11T14:52:02-06:00".into();
    let ok = |status: StatusDoc| {
        [
            (
                Request::Status {},
                Response::Status(Box::new(status)).into(),
            ),
            (
                Request::ProfileList {},
                Response::Profiles(support::profiles_fixture()).into(),
            ),
        ]
    };
    let script: Vec<(Request, Reply)> = ok(support::status_fixture())
        .into_iter()
        .chain([
            (
                Request::Status {},
                Response::Status(Box::new(support::status_fixture())).into(),
            ),
            (Request::ProfileList {}, Reply::Fail),
        ])
        .chain(ok(recovered))
        .collect();
    let backend = ScriptedBackend::script(script);
    let mut stream = Events::open(run(&backend), "%2Fprofiles%2Fgaming");

    let (name, first) = stream.event();
    assert_eq!(name, "regions");
    assert_eq!(region_ids(&first), ["header", "list", "editor", "machine"]);
    let editor = first["regions"][2]["html"].as_str().unwrap();
    assert!(editor.contains("<h2>gaming</h2>"));

    let (name, lost) = stream.event();
    assert_eq!(name, "contact");
    assert_eq!(lost["state"], "lost");

    let (name, ok) = stream.event();
    assert_eq!(name, "contact");
    assert_eq!(ok["state"], "ok");
    let (name, again) = stream.event();
    assert_eq!(name, "regions");
    assert_eq!(again["sampled_at"], "2026-12-11T14:52:02-06:00");
    assert_eq!(region_ids(&again), ["header", "list", "editor", "machine"]);
    backend.assert_calls(&[
        Request::Status {},
        Request::ProfileList {},
        Request::Status {},
        Request::ProfileList {},
        Request::Status {},
        Request::ProfileList {},
    ]);
}

#[test]
fn refusals_keep_entered_limits_and_unknown_outcomes_reload_the_values() {
    let scratch = tempfile::tempdir().unwrap();
    let context = ctx(None);
    let snapshot = Snapshot {
        status: support::limits_status_fixture(),
        profiles: support::limits_profiles_fixture(),
    };
    let page = render_with(
        snapshot.status.clone(),
        snapshot.profiles.clone(),
        None,
        &context,
    )
    .unwrap();
    let document = airspace_web::pages::shell::document(&page, &snapshot, &context).to_string();
    let mut changed = snapshot.profiles;
    let mut custom = changed.profiles[0].clone();
    custom.name = "custom".into();
    custom.builtin = false;
    custom.built_in = false;
    custom.cpu = 2.5;
    custom.memory_bytes = 16 << 30;
    changed.active.name = "custom".into();
    changed.active.source = airspace_proto::ProfileSource::Set;
    changed.active.until = Some("2026-12-11T21:52:00Z".into());
    changed.profiles.push(custom);
    let new_page = render_with(snapshot.status, changed, None, &context).unwrap();
    let next = json!(["list", "editor"].map(|id| json!({"id": id, "html": region(&new_page, id)})));
    assert_browser_cases(scratch.path(), &document, &next, PROFILE_BROWSER_CASES);
}

fn assert_browser_cases(scratch: &std::path::Path, document: &str, next: &Value, cases: &str) {
    use std::process::Command;

    let html = document
        .replace(r#"<script src="/assets/app.js" defer></script>"#, "")
        .replace("</body>", &format!(
            "<script>{PROFILE_BROWSER_SETUP} const next = {next};</script><script>{}</script><script>{cases}</script></body>",
            include_str!("../assets/js/base.js"),
        ));
    let file = scratch.join("profiles.html");
    std::fs::write(&file, html).unwrap();
    let browser =
        std::env::var_os("AIRSPACE_TEST_CHROME").unwrap_or_else(|| "google-chrome".into());
    let output = Command::new(browser)
        .args([
            "--headless",
            "--no-sandbox",
            "--disable-dev-shm-usage",
            "--disable-background-networking",
            "--no-first-run",
            "--dump-dom",
            "--virtual-time-budget=1000",
        ])
        .arg(format!(
            "--user-data-dir={}",
            scratch.join("chrome").display()
        ))
        .arg(format!("file://{}", file.display()))
        .env("AIRSPACE_STATE_DIR", scratch.join("state"))
        .env("AIRSPACE_SOCKET", scratch.join("socket"))
        .env("AIRSPACE_CONFIG", scratch.join("config"))
        .output();
    let output = match output {
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && std::env::var_os("AIRSPACE_TEST_CHROME").is_none() =>
        {
            eprintln!("browser assertions require Google Chrome or AIRSPACE_TEST_CHROME");
            return;
        }
        output => output.unwrap(),
    };
    let dom = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        dom.contains(r#"data-profile-browser="pass""#),
        "{}",
        dom.lines()
            .find(|line| line.contains("data-profile-browser="))
            .unwrap_or(&dom)
    );
}

const PROFILE_BROWSER_SETUP: &str = r"
const sent = [], timers = [];
let feed, reply;
class TestFeed extends EventTarget {
  constructor(url) { super(); this.url = url; feed = this; }
  close() { this.closed = true; }
  regions(regions) {
    this.dispatchEvent(new MessageEvent('regions', {data: JSON.stringify({sampled_at: '2026-12-11T20:52:00Z', regions})}));
  }
}
window.EventSource = TestFeed;
window.setInterval = () => {};
window.setTimeout = (run, delay) => { timers.push({run, delay}); };
window.fetch = async (path, options) => {
  sent.push([path, options.method, JSON.parse(options.body)]);
  return reply;
};
";

const PROFILE_BROWSER_CASES: &str = r"
(async () => {
  const find = selector => document.querySelector(selector);
  const check = (value, expected, label) => {
    if (JSON.stringify(value) !== JSON.stringify(expected)) throw Error(label + ': ' + JSON.stringify(value));
  };
  const form = () => find('form[data-profile-limits]');
  const cpu = () => form().elements.cpu;
  const memory = () => form().elements.memory;
  const feedback = () => form().closest('[data-write-feedback]').querySelector('[data-write-message]');
  const submit = () => form().requestSubmit();
  const flush = async () => { for (let turn = 0; turn < 8; turn++) await Promise.resolve(); };
  cpu().value = '2.5';
  memory().value = '16GiB';
  find('#use-duration button[data-duration=\'3600000\']').click();
  cpu().focus();
  check(find('[data-echo]').textContent, 'aspc profile use desk --cpu 2.5 --memory 16GiB --for 1h', 'command echo');
  reply = {status: 400, ok: false, json: async () => ({code: 'bad_request', message: 'CPU controller unavailable'})};
  submit();
  const posted = ['/api/profile_use', 'POST', {name: 'desk', for_ms: 3600000, limits: {cpu: 2.5, memory: '16GiB'}}];
  const [path, method, args] = sent.at(-1);
  check([path, method, args.name, args.for_ms, args.limits], [posted[0], posted[1], 'desk', 3600000, posted[2].limits], 'sent limits and duration');
  await flush();
  check(feedback().textContent, 'CPU controller unavailable', 'daemon refusal');
  check(find('[data-toasts]').textContent, '', 'no edge toast');
  const editor = () => find('[data-region=editor]');
  feed.regions([{id: 'editor', html: editor().outerHTML.replace('<h2>desk</h2>', '<h2>Desk</h2>')}]);
  check([cpu().value, memory().value], ['2.5', '16GiB'], 'entered limits after a reading');
  check(feedback().textContent, 'CPU controller unavailable', 'refusal after a reading');

  reply = {status: 504, ok: false};
  submit();
  await flush();
  check(feedback().textContent, 'The outcome is unknown. Reading profiles again…', 'unknown outcome');
  const previousFeed = feed;
  timers.find(timer => timer.delay === 2500).run();
  check(previousFeed.closed, true, 'reload profile readings');
  check(feed.url, '/events?view=' + encodeURIComponent(location.pathname), 'reload this view');
  feed.regions(next);
  check(find('[data-profile=custom] em').textContent, 'in use · until 21:52', 'display the active profile and expiry');
  check(find('[data-profile=custom]').closest('li').querySelector('.pc').textContent, '2.5 CPUs · 16 GiB', 'display the limits that hold');
  check(feedback().textContent, 'The outcome was unknown. The displayed values are current.', 'reconciled outcome');
  check(sent.length, 2, 'refresh never resubmits a write');
  document.documentElement.dataset.profileBrowser = 'pass';
})().catch(error => { document.documentElement.dataset.profileBrowser = error.message; });
";

fn assert_limits_cases(cases: &str) {
    let scratch = tempfile::tempdir().unwrap();
    let context = ctx(None);
    let snapshot = Snapshot {
        status: support::limits_status_fixture(),
        profiles: support::limits_profiles_fixture(),
    };
    let page = render_with(
        snapshot.status.clone(),
        snapshot.profiles.clone(),
        None,
        &context,
    )
    .unwrap();
    let document = airspace_web::pages::shell::document(&page, &snapshot, &context).to_string();
    let next = json!(["list", "editor"].map(|id| json!({"id": id, "html": region(&page, id)})));
    assert_browser_cases(scratch.path(), &document, &next, cases);
}

#[test]
fn a_pending_use_write_leaves_the_limits_form_working() {
    assert_limits_cases(PENDING_USE_BROWSER_CASES);
}

const PENDING_USE_BROWSER_CASES: &str = r"
(async () => {
  const find = selector => document.querySelector(selector);
  const check = (value, expected, label) => {
    if (JSON.stringify(value) !== JSON.stringify(expected)) throw Error(label + ': ' + JSON.stringify(value));
  };
  const errors = [];
  window.addEventListener('error', event => errors.push(event.message));
  const form = () => find('form[data-profile-limits]');
  reply = new Promise(() => {});
  find('[data-region=editor] .ed-head form').requestSubmit();
  form().elements.cpu.value = '2.5';
  form().elements.memory.value = '16GiB';
  form().elements.cpu.dispatchEvent(new Event('input', {bubbles: true}));
  check(errors, [], 'command echo while Use is pending');
  check(form().querySelector('[data-inline-command]').textContent,
    'aspc profile use desk --cpu 2.5 --memory 16GiB', 'limits command');
  form().requestSubmit();
  check(sent.map(write => write[2].limits), [undefined, {cpu: 2.5, memory: '16GiB'}], 'both writes sent');
  document.documentElement.dataset.profileBrowser = 'pass';
})().catch(error => { document.documentElement.dataset.profileBrowser = error.message; });
";

#[test]
fn an_unknown_outcome_that_did_not_apply_is_not_called_current() {
    assert_limits_cases(UNAPPLIED_BROWSER_CASES);
}

const UNAPPLIED_BROWSER_CASES: &str = r"
(async () => {
  const find = selector => document.querySelector(selector);
  const check = (value, expected, label) => {
    if (JSON.stringify(value) !== JSON.stringify(expected)) throw Error(label + ': ' + JSON.stringify(value));
  };
  const flush = async () => { for (let turn = 0; turn < 8; turn++) await Promise.resolve(); };
  const form = () => find('form[data-profile-limits]');
  const feedback = () => form().closest('[data-write-feedback]').querySelector('[data-write-message]');
  form().elements.cpu.value = '2.5';
  form().elements.memory.value = '16GiB';
  reply = {status: 504, ok: false};
  form().requestSubmit();
  await flush();
  feed.regions(next);
  check(feedback().textContent,
    'The outcome was unknown. The requested limits are not confirmed; the profile list shows the limits in force.',
    'unconfirmed outcome');
  document.documentElement.dataset.profileBrowser = 'pass';
})().catch(error => { document.documentElement.dataset.profileBrowser = error.message; });
";

#[derive(Default)]
struct Silence {
    calls: Mutex<Vec<(Caller, Message)>>,
    held: Mutex<Vec<Sender<Message>>>,
}

#[derive(Clone, Default)]
struct SilentBackend(Arc<Silence>);

impl Backend for SilentBackend {
    fn dispatch(&self, caller: Caller, request: Message) -> Result<Receiver<Message>, ServeError> {
        self.0.calls.lock().unwrap().push((caller, request));
        let (send, receive) = mpsc::channel();
        self.0.held.lock().unwrap().push(send);
        Ok(receive)
    }
}

#[test]
fn a_config_set_or_profile_use_that_never_answers_ends_as_no_answer() {
    let backend = SilentBackend::default();
    let addr = serve(config(), backend.clone()).unwrap().bound[0];
    let writes = [
        (
            "config_set",
            r#"{"key":"profiles.gaming.max_threads","value":"13"}"#,
        ),
        ("profile_use", r#"{"name":"gaming","for_ms":3600000}"#),
    ];
    let waits: Vec<_> = writes
        .into_iter()
        .map(|(op, body)| {
            thread::spawn(move || {
                let started = Instant::now();
                let response = post(
                    addr,
                    &format!("/api/{op}"),
                    &[
                        ("Content-Type", "application/json"),
                        ("Authorization", &format!("Bearer {TOKEN}")),
                    ],
                    body.as_bytes(),
                );
                (started.elapsed(), response)
            })
        })
        .collect();
    for wait in waits {
        let (elapsed, response) = wait.join().unwrap();
        assert_eq!(response.status, 504);
        let body: Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(body["code"], "no_answer");
        assert!(elapsed >= Duration::from_millis(9_500) && elapsed < Duration::from_secs(12));
    }
    let mut calls: Vec<_> = backend
        .0
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(caller, message)| {
            assert!(
                *caller
                    == Caller::Remote {
                        token: Some(TOKEN.into())
                    }
            );
            message.clone()
        })
        .collect();
    calls.sort_by_key(|message| format!("{message:?}"));
    assert_eq!(
        calls,
        [
            Message::Request(Request::ConfigSet {
                key: "profiles.gaming.max_threads".into(),
                value: "13".into(),
            }),
            Message::Request(Request::ProfileUse {
                name: "gaming".into(),
                for_ms: Some(3_600_000),
                until: None,
            }),
        ]
    );
}

#[test]
fn a_typed_value_is_kept_only_when_the_change_is_refused() {
    let scratch = tempfile::tempdir().unwrap();
    let context = ctx(None);
    let snapshot = Snapshot {
        status: support::limits_status_fixture(),
        profiles: support::limits_profiles_fixture(),
    };
    let page = render_with(
        snapshot.status.clone(),
        snapshot.profiles.clone(),
        None,
        &context,
    )
    .unwrap();
    let document = airspace_web::pages::shell::document(&page, &snapshot, &context).to_string();
    let next = json!(region(&page, "list"));
    assert_browser_cases(scratch.path(), &document, &next, ENTRY_BROWSER_CASES);
}

const ENTRY_BROWSER_CASES: &str = r"
(async () => {
  const find = selector => document.querySelector(selector);
  const check = (value, expected, label) => {
    if (JSON.stringify(value) !== JSON.stringify(expected)) throw Error(label + ': ' + JSON.stringify(value));
  };
  const flush = async () => { for (let turn = 0; turn < 8; turn++) await Promise.resolve(); };
  const name = () => find('form.new-profile input');
  const enter = value => {
    name().value = value;
    name().dispatchEvent(new Event('input', {bubbles: true}));
  };
  const add = () => find('form.new-profile').requestSubmit();
  let readings = 0;
  const reading = () => feed.regions([{id: 'list',
    html: next.replace('</ul>', '<li>' + ++readings + '</li></ul>')}]);
  const refusal = {status: 400, ok: false, json: async () => ({code: 'bad_request', message: 'Refused'})};
  const success = {status: 200, ok: true};

  enter('travel');
  reply = refusal;
  add();
  await flush();
  reading();
  check(name().value, 'travel', 'a refused name is kept');

  reply = success;
  add();
  await flush();
  check(name().value, '', 'an added name is cleared');
  reading();
  check(name().value, '', 'an added name stays cleared');

  let answer;
  reply = new Promise(resolve => { answer = resolve; });
  enter('studio');
  add();
  reading();
  answer(success);
  await flush();
  check(name().value, '', 'a name added after a newer reading is cleared');
  reading();

  enter('draft');
  reading();
  check(name().value, 'draft', 'a name not yet sent survives a reading');

  const form = () => find('form[data-profile-limits]');
  const held = form().elements.cpu.defaultValue;
  form().elements.cpu.value = '2.5';
  form().requestSubmit();
  await flush();
  check(form().elements.cpu.value, held, 'applied limits give way to the values that hold');
  check(name().value, 'draft', 'another write leaves the name alone');
  document.documentElement.dataset.profileBrowser = 'pass';
})().catch(error => { document.documentElement.dataset.profileBrowser = error.message; });
";

#[test]
fn a_named_profile_shows_loading_while_the_first_reading_is_held() {
    for (name, expected) in [("gaming", "<h2>gaming</h2>"), ("missing", "Not found")] {
        let (reply, held) = mpsc::channel();
        let backend = ScriptedBackend::script([
            (Request::Status {}, Reply::Wait(held)),
            (
                Request::ProfileList {},
                Response::Profiles(support::profiles_fixture()).into(),
            ),
        ]);
        let addr = run(&backend);
        let mut socket = connect(addr);
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        write!(
            socket,
            "GET /profiles/{name} HTTP/1.1\r\nHost: {addr}\r\n{}\r\n\r\n",
            support::TEST_AUTH
        )
        .unwrap();
        backend.wait_for_calls(1);

        let mut response = BufReader::new(socket);
        let mut received = String::new();
        while !received.contains("Loading profiles") {
            assert_ne!(
                response
                    .read_line(&mut received)
                    .expect("a named profile should show loading before the first daemon reply"),
                0
            );
        }
        assert!(!received.contains(expected));

        reply
            .send(Message::Response(Response::Status(Box::new(
                support::status_fixture(),
            ))))
            .unwrap();
        let mut settled = String::new();
        response.read_to_string(&mut settled).unwrap();
        assert!(settled.contains(expected), "{name}: {settled}");
        backend.assert_calls(&READS);
    }
}

#[test]
fn a_fractional_cpu_limit_is_rounded_wherever_it_is_shown() {
    let context = ctx(None);
    let cpu = 12.0 * 0.35;
    let mut snapshot = Snapshot {
        status: support::limits_status_fixture(),
        profiles: support::limits_profiles_fixture(),
    };
    let active = snapshot.status.profile.name.clone();
    snapshot.status.facts.profile.as_mut().unwrap().cpu = cpu;
    snapshot
        .profiles
        .profiles
        .iter_mut()
        .find(|profile| profile.name == active)
        .unwrap()
        .cpu = cpu;
    let page = render_with(
        snapshot.status.clone(),
        snapshot.profiles.clone(),
        None,
        &context,
    )
    .unwrap();
    let document = airspace_web::pages::shell::document(&page, &snapshot, &context).to_string();

    assert!(document.contains("of 4.2 CPUs"), "{document}");
    assert!(list_row(&region(&page, "list"), &active).contains("4.2 CPUs"));
    assert!(!words(&document).contains("4.19999"), "{document}");
    assert!(document.contains(r#"name="cpu" value="4.2""#), "{document}");
}
