mod support;

use std::sync::Arc;

use airspace_proto::{ProfilesDoc, QueueEntry, Request, StatusDoc, ThreadsHold};
use airspace_web::Backend;
use airspace_web::pages::{Ctx, Page, PageRequest, Reach, Snapshot, Tab, now};
use serde_json::{Value, json};
use support::{Reply, ScriptedBackend, get, run, status_fixture};

fn ctx() -> Ctx {
    Ctx {
        now: "2026-12-11T20:52:00Z".parse().unwrap(),
        zone: jiff::tz::TimeZone::get("America/Chicago").unwrap(),
        reach: Reach {
            bound: vec![],
            lan_on: false,
        },
        config_path: "machine.toml".into(),
        host: None,
    }
}

fn page(status: StatusDoc) -> Page {
    page_with(status, support::profiles_fixture())
}

fn page_with(status: StatusDoc, profiles: ProfilesDoc) -> Page {
    let backend: Arc<dyn Backend> = Arc::new(ScriptedBackend::default());
    let snapshot = Snapshot { status, profiles };
    let ctx = ctx();
    now::render(&PageRequest {
        backend: &backend,
        snapshot: &snapshot,
        ctx: &ctx,
        params: vec![],
        query: vec![],
    })
    .unwrap()
}

fn region(page: &Page, id: &str) -> String {
    let matches: Vec<_> = page
        .regions
        .iter()
        .filter(|region| region.id == id)
        .collect();
    assert_eq!(matches.len(), 1, "region {id}");
    let html = matches[0].html.as_str();
    assert!(
        html.contains(&format!(r#"data-region="{id}""#)),
        "region {id} carries its marker"
    );
    html.to_owned()
}

fn rows(html: &str) -> Vec<&str> {
    html.split("<li").skip(1).collect()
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
    let value = &tag[start..start + tag[start..].find('"').unwrap()];
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

struct Control {
    args: Value,
    command: String,
    write: bool,
}

fn controls(html: &str, op: &str) -> Vec<Control> {
    tags(html, &format!(r#"data-op="{op}""#))
        .into_iter()
        .map(|tag| Control {
            args: serde_json::from_str(&attribute(tag, "data-args")).unwrap(),
            command: attribute(tag, "data-cmd"),
            write: tag.contains(" data-write"),
        })
        .collect()
}

fn only_control(html: &str, op: &str) -> Control {
    let mut found = controls(html, op);
    assert_eq!(found.len(), 1, "one {op} control");
    found.remove(0)
}

fn without_aria_labels(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    while let Some(start) = rest.find(r#" aria-label=""#) {
        out.push_str(&rest[..start]);
        let value = &rest[start + 13..];
        rest = &value[value.find('"').unwrap() + 1..];
    }
    out.push_str(rest);
    out
}

fn cells(scope: &str) -> Vec<String> {
    scope
        .split(r#"<path class="t "#)
        .skip(1)
        .map(|piece| piece[..piece.find('"').unwrap()].to_owned())
        .collect()
}

fn count(html: &str, needle: &str) -> usize {
    html.matches(needle).count()
}

fn queued(position: u32, id: &str, step: &str, shard: u32, free: u64) -> QueueEntry {
    let mut entry = status_fixture().queued[0].clone();
    entry.position = position;
    entry.id = id.into();
    entry.step = Some(step.into());
    entry.shard = Some(shard);
    entry.need.free = Some(free);
    entry
}

fn empty_status() -> StatusDoc {
    let mut status = status_fixture();
    status.running.clear();
    status.gates.clear();
    status.queued.clear();
    status
}

#[test]
fn the_page_has_the_now_tab_and_four_regions_in_order() {
    let page = page(status_fixture());
    assert_eq!(page.title, "Now");
    assert_eq!(page.tab, Tab::Now);
    let ids: Vec<_> = page
        .regions
        .iter()
        .map(|region| region.id.as_str())
        .collect();
    assert_eq!(ids, ["running", "waiting", "scope", "lane"]);
}

#[test]
fn a_running_gate_row_shows_the_mock_values() {
    let page = page(status_fixture());
    let running = region(&page, "running");
    assert!(running.contains(r#"<h2>Running <span class="n">3</span></h2>"#));
    let all = rows(&running);
    assert_eq!(
        all.len(),
        3,
        "two gates and one run; shard entries add no rows"
    );

    let first = all[0];
    assert!(first.contains("<b>tools</b>"));
    assert!(first.contains(r#"<span class="what">unit</span>"#));
    assert!(first.contains(r#"<code class="id"><a href="/gates/g-91c0">g-91c0</a></code>"#));
    assert!(first.contains("1.4 GiB · "));
    assert!(
        first.contains(r#"<time datetime="2026-12-11T14:49:29-06:00" data-tick>2m 31s</time>"#)
    );
    assert!(first.contains(r#"<span class="nm">go</span>"#));
    assert!(first.contains(
        r#"<i class="p"></i><i class="p"></i><i class="p"></i><i class="p"></i><i class="r" style="--e:58%"></i><i class="f"></i><i class="q"></i><i class="q"></i><i class="q"></i>"#
    ));
    assert!(first.contains(r#"<span class="say">5/9</span>"#));

    let second = all[1];
    assert!(second.contains("<b>webapp</b>"));
    assert!(second.contains(r#"<span class="what">final</span>"#));
    assert!(second.contains("5.3 GiB · "));
    assert!(second.contains(">2m 14s</time>"));
    assert!(second.contains(
        r#"<i class="p"></i><i class="r" style="--e:70%"></i><i class="q"></i><i class="q"></i>"#
    ));
    assert!(second.contains(r#"<span class="say">1/4</span>"#));
    assert!(second.contains(r#"<i class="r" style="--e:35%"></i><i class="q"></i>"#));
    assert!(second.contains(r#"<span class="say">0/2</span>"#));
    assert!(second.contains(r#"<span class="nm">system</span>"#));
}

#[test]
fn a_gate_row_carries_a_limit_stepper_and_cancel_with_their_commands() {
    let mut status = status_fixture();
    status.gates[0].limit = Some(6);
    let page = page(status);
    let running = region(&page, "running");
    let all = rows(&running);

    let limit = only_control(all[0], "limit");
    assert_eq!(limit.args, json!({"id": "g-91c0", "threads": 6}));
    assert_eq!(limit.command, "aspc limit g-91c0 --threads 6");
    assert!(limit.write);
    assert!(all[0].contains("<span>6 threads</span>"));
    assert!(all[0].contains(r#"data-step="-1" data-min="1" aria-label="Fewer threads""#));
    assert!(all[0].contains(r#"data-step="1" aria-label="More threads""#));

    let cancel = only_control(all[0], "cancel");
    assert_eq!(cancel.args, json!({"id": "g-91c0"}));
    assert_eq!(cancel.command, "aspc cancel g-91c0");
    assert!(cancel.write);

    let unlimited = only_control(all[1], "limit");
    assert_eq!(unlimited.args, json!({"id": "g-7f3a", "threads": 4}));
    assert_eq!(unlimited.command, "aspc limit g-7f3a --threads 4");
    assert_eq!(only_control(all[1], "cancel").command, "aspc cancel g-7f3a");
}

fn element_with<'a>(html: &'a str, needle: &str) -> &'a str {
    let position = html.find(needle).unwrap_or_else(|| panic!("{needle}"));
    let start = html[..position].rfind('<').unwrap();
    let name: String = html[start + 1..]
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect();
    let open = format!("<{name}");
    let close = format!("</{name}>");
    let mut depth = 0;
    let mut at = start;
    loop {
        let next_open = html[at..].find(&open).map(|i| at + i);
        let next_close = at + html[at..].find(&close).unwrap();
        match next_open {
            Some(i) if i < next_close => {
                depth += 1;
                at = i + open.len();
            }
            _ => {
                depth -= 1;
                at = next_close + close.len();
                if depth == 0 {
                    return &html[start..at];
                }
            }
        }
    }
}

fn text_outside_buttons(element: &str) -> String {
    let mut rest = element;
    let mut outside = String::new();
    while let Some(start) = rest.find("<button") {
        outside.push_str(&rest[..start]);
        rest = &rest[start + rest[start..].find("</button>").unwrap() + "</button>".len()..];
    }
    outside.push_str(rest);
    let mut text = String::new();
    let mut in_tag = false;
    for c in outside.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag => text.push(c),
            _ => {}
        }
    }
    text.trim().to_owned()
}

#[test]
fn clicking_the_stepper_label_cannot_post_a_limit_write() {
    let mut status = status_fixture();
    status.gates[0].limit = None;
    let page = page(status);
    let running = region(&page, "running");
    for row in rows(&running).into_iter().take(2) {
        let stepper = element_with(row, r#"data-op="limit""#);
        assert_eq!(
            text_outside_buttons(stepper),
            "",
            "the label sits outside the element that carries the limit write: {stepper}"
        );
        assert_eq!(count(stepper, "<button"), 2, "{stepper}");
        assert!(row.contains(" threads</span>") || row.contains(" thread</span>"));
    }
}

#[test]
fn a_run_row_shows_the_command_on_one_line_with_cancel_only() {
    let page = page(status_fixture());
    let running = region(&page, "running");
    let row = rows(&running)[2];
    assert!(row.contains("<b>api</b>"));
    assert!(row.contains(
        r#"<code class="what cmd" title="vp run check:changed">vp run check:changed</code>"#
    ));
    assert!(row.contains(r#"<code class="id">r-0c22</code>"#));
    assert!(row.contains("2.6 GiB · "));
    assert!(row.contains(">51s</time>"));
    assert!(controls(row, "limit").is_empty());
    let cancel = only_control(row, "cancel");
    assert_eq!(cancel.args, json!({"id": "r-0c22"}));
    assert_eq!(cancel.command, "aspc cancel r-0c22");
    assert!(cancel.write);
}

#[test]
fn a_long_multiline_escaped_command_stays_whole_in_the_title() {
    let long = "x".repeat(300);
    let mut status = status_fixture();
    let entry = status.running.last_mut().unwrap();
    entry.argv = vec!["echo".into(), "a\nb".into(), "<i>&".into(), long.clone()];
    let page = page(status);
    let running = region(&page, "running");
    let row = rows(&running)[2];
    let expected = format!("echo a b &lt;i&gt;&amp; {long}");
    assert!(row.contains(&format!(
        r#"<code class="what cmd" title="{expected}">{expected}</code>"#
    )));
    assert!(!running.contains("<i>&"));
}

#[test]
fn a_run_without_argv_shows_its_label_then_run_with_the_job_id() {
    let mut status = status_fixture();
    let entry = status.running.last_mut().unwrap();
    entry.argv.clear();
    entry.label = Some("check".into());
    let labelled = region(&page(status.clone()), "running");
    assert!(rows(&labelled)[2].contains(r#"<span class="what cmd" title="check">check</span>"#));

    let entry = status.running.last_mut().unwrap();
    entry.label = Some(String::new());
    entry.job = "r-0c22".into();
    let bare = region(&page(status.clone()), "running");
    let row = rows(&bare)[2];
    assert!(row.contains(r#"<span class="what cmd" title="run">run</span>"#));
    assert!(row.contains(r#"<code class="id">r-0c22</code>"#));

    status.running.last_mut().unwrap().label = None;
    let unlabelled = region(&page(status), "running");
    assert!(rows(&unlabelled)[2].contains(">run</span>"));
}

#[test]
fn waiting_rows_merge_consecutive_shards_and_draw_need_and_free_pips() {
    let page = page(status_fixture());
    let waiting = region(&page, "waiting");
    assert!(waiting.contains(r#"<h2>Waiting <span class="n">2</span></h2>"#));
    let all = rows(&waiting);
    assert_eq!(all.len(), 2);

    let threads = all[0];
    assert!(threads.contains("<b>tools</b>"));
    assert!(threads.contains(r#"<span class="what">unit · shards 7–9</span>"#));
    assert!(threads.contains(r#"<span class="t next">next up</span>"#));
    assert!(threads.contains(r#"<span class="res">threads</span>"#));
    assert!(threads.contains(
        r#"<span class="pips" aria-hidden="true"><i class="free"></i><i class="miss"></i></span>"#
    ));
    assert!(threads.contains(r#"<span class="eta">~30 s</span>"#));
    assert!(!threads.contains(r#"class="by""#));
    assert_eq!(
        attribute(tags(threads, r#"class="need""#)[0], "aria-label"),
        "Needs 2 threads, 1 free; about 30 seconds"
    );

    let mysql = all[1];
    assert!(mysql.contains("<b>webapp</b>"));
    assert!(mysql.contains(r#"<span class="what">check</span>"#));
    assert!(mysql.contains(r#"<span class="res">mysql</span>"#));
    assert_eq!(count(mysql, r#"<i class="free">"#), 0);
    assert_eq!(count(mysql, r#"<i class="miss">"#), 1);
    assert!(mysql.contains(r#"<code class="by">g-7f3a</code>"#));
    assert!(mysql.contains(r#"<span class="eta">~2 min</span>"#));
    assert!(mysql.contains(
        r#"<time datetime="2026-12-11T14:50:20-06:00" data-tick data-tick-prefix="waiting ">waiting 1m 40s</time>"#
    ));
    assert!(!mysql.contains("next up"));
    assert_eq!(
        attribute(tags(mysql, r#"class="need""#)[0], "aria-label"),
        "All 4 MySQL instances held; held by g-7f3a; about 2 minutes"
    );
}

#[test]
fn the_wait_sentence_is_only_in_aria_labels() {
    let page = page(status_fixture());
    let waiting = without_aria_labels(&region(&page, "waiting"));
    for sentence in [
        "Needs 2 threads",
        "MySQL instances held",
        "about",
        "held by",
    ] {
        assert!(!waiting.contains(sentence), "{sentence} visible");
    }
}

#[test]
fn only_adjacent_shards_of_one_step_with_one_need_merge() {
    let mut status = status_fixture();
    status.queued = vec![
        queued(5, "g-91c0", "go", 12, 1),
        queued(1, "g-91c0", "go", 3, 1),
        queued(3, "g-91c0", "go", 6, 1),
        queued(2, "g-91c0", "go", 4, 1),
        queued(4, "g-91c0", "go", 7, 0),
        queued(6, "g-91c0", "e2e", 13, 0),
    ];
    status.queued[5].need.free = Some(0);
    let page = page(status);
    let waiting = region(&page, "waiting");
    let whats: Vec<_> = rows(&waiting)
        .iter()
        .map(|row| {
            let start = row.find(r#"<span class="what">"#).unwrap() + 19;
            row[start..start + row[start..].find("</span>").unwrap()].to_owned()
        })
        .collect();
    assert_eq!(whats, ["unit · shards 3–4", "unit", "unit", "unit", "unit"]);
    assert!(waiting.contains(r#"<span class="n">5</span>"#));
}

#[test]
fn pips_are_free_then_missing_and_a_memory_need_draws_none() {
    let mut status = status_fixture();
    let mut three = queued(1, "g-1", "go", 1, 2);
    three.need.need = Some(3);
    let mut roomy = queued(2, "g-2", "go", 1, 5);
    roomy.need.need = Some(2);
    let mut huge = queued(3, "g-3", "go", 1, 0);
    huge.need.need = Some(40);
    let mut memory = queued(4, "g-4", "go", 1, 0);
    memory.need.kind = airspace_proto::NeedKind::Memory;
    memory.need.need = Some(8 * 1024 * 1024 * 1024);
    status.queued = vec![three, roomy, huge, memory];
    let page = page(status);
    let waiting = region(&page, "waiting");
    let all = rows(&waiting);
    assert_eq!(
        (
            count(all[0], r#"<i class="free">"#),
            count(all[0], r#"<i class="miss">"#)
        ),
        (2, 1)
    );
    assert_eq!(
        (
            count(all[1], r#"<i class="free">"#),
            count(all[1], r#"<i class="miss">"#)
        ),
        (2, 0)
    );
    assert_eq!(count(all[2], r#"<i class="miss">"#), 32);
    assert_eq!(count(all[3], "<i class="), 0);
    assert!(all[3].contains(r#"<span class="amt">8 GiB</span>"#));
}

#[test]
fn an_empty_waiting_list_keeps_the_running_rows_and_a_zero_count() {
    let mut status = status_fixture();
    status.queued.clear();
    let page = page(status);
    let waiting = region(&page, "waiting");
    assert!(waiting.contains(r#"<h2>Waiting <span class="n">0</span></h2>"#));
    assert_eq!(rows(&waiting).len(), 0);
    let running = region(&page, "running");
    assert_eq!(rows(&running).len(), 3);
    assert!(!running.contains("Nothing running"));
}

#[test]
fn nothing_running_shows_the_free_thread_count() {
    let mut status = empty_status();
    status.free_threads = 30;
    let page = page(status);
    let running = region(&page, "running");
    assert!(running.contains("<b>Nothing running</b>30/32 free"));
    assert_eq!(rows(&running).len(), 0);
    assert!(!region(&page, "waiting").contains("Waiting"));
    assert!(region(&page, "scope").contains(">30</text>"));
}

#[test]
fn queued_work_alone_is_not_nothing_running() {
    let mut status = empty_status();
    status.queued = vec![queued(1, "g-91c0", "go", 7, 1)];
    let page = page(status);
    assert!(!region(&page, "running").contains("Nothing running"));
    assert!(region(&page, "waiting").contains(r#"<span class="n">1</span>"#));

    let mut status = empty_status();
    status.running = status_fixture().running[3..].to_vec();
    let page = page_from(status);
    assert!(region(&page, "running").contains(r#"<span class="n">1</span>"#));
}

fn page_from(status: StatusDoc) -> Page {
    page(status)
}

#[test]
fn the_ring_has_one_cell_per_thread_with_kept_busy_held_then_free_in_order() {
    let page = page(status_fixture());
    let scope = region(&page, "scope");
    let mut expected = vec!["kept"; 2];
    expected.extend(vec!["busy"; 21]);
    expected.extend(vec!["held"; 8]);
    expected.push("free");
    assert_eq!(cells(&scope), expected);
    assert!(scope.contains(r#"<text class="big" x="100" y="106" text-anchor="middle">1</text>"#));
    assert!(scope.contains(">free</text>"));
}

#[test]
fn kept_cells_sit_at_the_active_profiles_cpu_indices() {
    let mut status = status_fixture();
    status.profile.name = "gaming".into();
    status.host.busy_threads = 4.0;
    status.holds.threads = vec![ThreadsHold {
        purpose: "build".into(),
        threads: 3,
        until: "2026-12-11T15:40:00-06:00".into(),
    }];
    let scope = region(&page(status), "scope");
    let expected: Vec<&str> = (0..32)
        .map(|index| match index {
            0..=7 | 16..=23 | 28..=31 => "kept",
            8..=11 => "busy",
            12..=14 => "held",
            _ => "free",
        })
        .collect();
    assert_eq!(cells(&scope), expected);
    assert!(scope.contains("<strong>20</strong> gaming"));
}

#[test]
fn busy_and_held_cells_never_overwrite_kept_or_exceed_the_ring() {
    let mut status = status_fixture();
    status.profile.name = "gaming".into();
    status.host.busy_threads = 30.0;
    let cells = cells(&region(&page(status), "scope"));
    assert_eq!(cells.len(), 32);
    assert_eq!(cells.iter().filter(|cell| *cell == "kept").count(), 16);
    assert_eq!(cells.iter().filter(|cell| *cell == "busy").count(), 16);
    assert_eq!(cells.iter().filter(|cell| *cell == "held").count(), 0);
    assert_eq!(cells[8], "busy");
    assert_eq!(cells[16], "kept");
}

#[test]
fn an_unknown_active_profile_keeps_the_lowest_kept_threads() {
    let mut status = status_fixture();
    status.profile.name = "removed".into();
    status.kept_threads = 3;
    let cells = cells(&region(&page(status), "scope"));
    assert_eq!(&cells[..4], ["kept", "kept", "kept", "busy"]);
    assert_eq!(cells.iter().filter(|cell| *cell == "kept").count(), 3);
}

#[test]
fn an_away_profile_with_no_kept_cpus_draws_no_kept_cells_or_legend_line() {
    let mut status = status_fixture();
    status.profile.name = "away".into();
    let scope = region(&page(status), "scope");
    assert_eq!(
        cells(&scope).iter().filter(|cell| *cell == "kept").count(),
        0
    );
    assert!(!scope.contains(r#"<i class="k out"></i>"#));
}

#[test]
fn threads_above_the_profile_cap_are_drawn_and_keyed_as_kept() {
    let mut status = status_fixture();
    status.host.busy_threads = 6.0;
    status.free_threads = 16;
    status.holds.threads[0].threads = 8;
    let mut profiles = support::profiles_fixture();
    let desk = &mut profiles.profiles[0];
    desk.keep_cpus = String::new();
    desk.max_threads = 30;
    let scope = region(&page_with(status, profiles), "scope");
    let mut expected = vec!["busy"; 6];
    expected.extend(vec!["held"; 8]);
    expected.extend(vec!["free"; 16]);
    expected.extend(vec!["kept"; 2]);
    assert_eq!(cells(&scope), expected);
    assert!(scope.contains("<strong>16 free</strong>"));
    assert!(scope.contains("<strong>2</strong> desk"));
}

#[test]
fn the_legend_swatches_carry_no_rule_above_them() {
    let css = include_str!("../assets/css/now.css");
    let rule = css
        .lines()
        .find(|line| line.starts_with(".read .kv {"))
        .expect("legend swatch rule");
    assert!(rule.contains("border-top: 0"), "{rule}");
}

#[test]
fn the_legend_keys_busy_free_kept_held_and_memory() {
    let page = page(status_fixture());
    let scope = region(&page, "scope");
    assert!(scope.contains("<strong>21 busy</strong>"));
    assert!(scope.contains("<strong>1 free</strong>"));
    assert!(scope.contains("<strong>2</strong> desk"));
    assert!(scope.contains("<strong>8</strong> build until 15:40"));
    assert!(scope.contains("<strong>34.1 GiB</strong> / 60 GiB"));
    assert!(scope.contains("4.2 GiB margin"));
    assert!(scope.contains(
        r#"aria-label="32 threads: 21 busy, 2 kept by desk, 8 held for build, 1 free. Memory: 34.1 GiB of 60 GiB used.""#
    ));
}

#[test]
fn the_memory_arc_and_margin_tick_come_from_used_total_and_margin() {
    let scope = region(&page(status_fixture()), "scope");
    assert!(scope.contains(r#"stroke-dasharray="221.4 389.6""#));
    assert!(scope.contains(r#"<line class="cush" x1="76.16" y1="49.33" x2="71.05" y2="38.47"/>"#));

    let mut status = status_fixture();
    status.margin_bytes = 0;
    let scope = region(&page(status), "scope");
    assert!(!scope.contains(r#"class="cush""#));

    let mut status = status_fixture();
    status.host.mem_total = 0;
    status.host.threads = 0;
    let scope = region(&page(status), "scope");
    assert!(!scope.contains(r#"class="cush""#));
    assert_eq!(cells(&scope).len(), 0);
}

#[test]
fn release_carries_the_purpose_and_its_command_quoted_for_a_shell() {
    let mut status = status_fixture();
    status.holds.threads.push(ThreadsHold {
        purpose: "my \"big\" build".into(),
        threads: 2,
        until: "2026-12-11T16:05:00-06:00".into(),
    });
    let scope = region(&page(status), "scope");
    let releases = controls(&scope, "release_threads");
    assert_eq!(releases.len(), 2);
    assert_eq!(releases[0].args, json!({"purpose": "build"}));
    assert_eq!(releases[0].command, "aspc release threads build");
    assert_eq!(releases[1].args, json!({"purpose": "my \"big\" build"}));
    assert_eq!(
        releases[1].command,
        r#"aspc release threads 'my "big" build'"#
    );
    assert!(releases.iter().all(|release| release.write));
    assert!(scope.contains("<strong>2</strong> my &quot;big&quot; build until 16:05"));
}

#[test]
fn the_lane_offers_add_and_dismiss_for_a_pending_proposal() {
    let page = page(status_fixture());
    let lane = region(&page, "lane");
    assert!(lane.contains(r#"<span class="n">3</span>"#));
    assert!(lane.contains("<code>./internal/gatesvc</code>"));
    assert!(lane.contains("tools · "));
    assert!(lane.contains(r#"<span class="nw">g-8b12</span> 09:12"#));

    let add = only_control(&lane, "serial_add");
    assert_eq!(
        add.args,
        json!({
            "repo": "/home/sam/dev/tools",
            "step": "go",
            "unit": "./internal/gatesvc",
            "reason": "fails when run beside other shards; passes alone",
            "evidence": "gate g-8b12: failed in parallel, passed alone",
        })
    );
    assert_eq!(
        add.command,
        "aspc serial add --repo /home/sam/dev/tools --step go --unit ./internal/gatesvc --reason 'fails when run beside other shards; passes alone' --evidence 'gate g-8b12: failed in parallel, passed alone'"
    );
    assert!(add.write);
    assert!(lane.contains(">Add to lane</button>"));

    let dismiss = only_control(&lane, "serial_dismiss");
    assert_eq!(
        dismiss.args,
        json!({"repo": "/home/sam/dev/tools", "step": "go", "unit": "./internal/gatesvc"})
    );
    assert_eq!(
        dismiss.command,
        "aspc serial dismiss --repo /home/sam/dev/tools --step go --unit ./internal/gatesvc"
    );
    assert!(dismiss.write);
    assert!(lane.contains(">Dismiss</button>"));
}

#[test]
fn the_lane_lists_each_repos_entry_count_and_quotes_awkward_units() {
    let mut status = status_fixture();
    status.serial[0].proposals[0].unit = "it's a test".into();
    let lane = region(&page(status), "lane");
    assert!(lane.contains(r#"<li><code>webapp</code><span class="sub">2 in lane</span></li>"#));
    assert!(!lane.contains("0 in lane"));
    let add = only_control(&lane, "serial_add");
    assert!(add.command.contains(r#"--unit 'it'"'"'s a test' --reason"#));
    assert_eq!(add.args["unit"], "it's a test");
}

#[test]
fn an_empty_lane_shows_a_zero_count_and_no_list() {
    let mut status = status_fixture();
    for repo in &mut status.serial {
        repo.entries = 0;
        repo.proposals.clear();
    }
    let lane = region(&page(status), "lane");
    assert!(lane.contains(r#"<span class="n">0</span>"#));
    assert!(!lane.contains("<ul>"));
    assert!(controls(&lane, "serial_add").is_empty());
}

#[test]
fn every_write_control_on_the_page_carries_data_write() {
    let page = page(status_fixture());
    let mut ops = 0;
    for region in &page.regions {
        let html = region.html.as_str();
        for tag in tags(html, " data-op=") {
            ops += 1;
            assert!(tag.contains(" data-write"), "{tag}");
            assert!(tag.contains(" data-cmd=\"aspc "), "{tag}");
            assert!(tag.contains(" data-args=\""), "{tag}");
        }
    }
    assert_eq!(
        ops,
        2 + 3 + 1 + 2,
        "limit×2, cancel×3, release, add, dismiss"
    );
}

#[test]
fn dynamic_values_are_escaped() {
    let mut status = status_fixture();
    status.gates[0].repo = "/x/<img src=x onerror=alert(1)>".into();
    status.queued[0].detail = "<script>alert(1)</script>".into();
    status.host.name = "<b>".into();
    status.holds.threads[0].purpose = "<u>".into();
    let page = page(status);
    for region in &page.regions {
        let html = region.html.as_str();
        assert!(!html.contains("<img"), "{}", region.id);
        assert!(!html.contains("<script"), "{}", region.id);
        assert!(!html.contains("<u>"), "{}", region.id);
    }
    assert!(region(&page, "running").contains("&lt;img src=x onerror=alert(1)&gt;"));
}

#[test]
fn the_page_is_served_with_its_four_regions() {
    let backend = ScriptedBackend::reading();
    let response = get(run(&backend), "/");
    assert_eq!(response.status, 200);
    let body = response.text();
    for id in ["running", "waiting", "scope", "lane"] {
        assert_eq!(count(body, &format!(r#"data-region="{id}""#)), 1, "{id}");
    }
    assert!(body.contains(r#"<a href="/" aria-current="page">Now</a>"#));
    assert!(body.contains("<b>tools</b>"));
    backend.assert_calls(&[Request::Status {}, Request::ProfileList {}]);
}

#[test]
fn the_header_and_menu_show_active_limits_and_memory_excess() {
    use airspace_web::pages::shell;

    let profiles = support::limits_profiles_fixture();
    let mut status = support::limits_status_fixture();
    let active = status.facts.profile.as_mut().unwrap();
    active.cpu = 32.0;
    active.memory_bytes = 64 << 30;
    let snapshot = Snapshot { status, profiles };
    let header = shell::header(&snapshot, &ctx()).html.to_string();
    assert_eq!(count(&header, "8 of 32 CPUs · 16 of 64 GiB"), 2);
    assert!(!header.contains("over the limit"));

    let mut snapshot = snapshot;
    let active = snapshot.status.facts.profile.as_mut().unwrap();
    active.memory_bytes = 14 << 30;
    snapshot.status.running[0].mem_current += 107_374_182;
    snapshot.status.facts.notes =
        vec!["limits starts only: delegated CPU controller unavailable".into()];
    let header = shell::header(&snapshot, &ctx()).html.to_string();
    assert!(
        header.contains("over the limit by 2.1 GiB; new work waits"),
        "{header}"
    );
    assert!(
        header.contains("Limits apply to new starts only · delegated CPU controller unavailable"),
        "{header}"
    );
}

#[test]
fn review_the_header_warns_when_running_jobs_exceed_the_cpu_limit() {
    use airspace_web::pages::shell;

    let mut status = support::limits_status_fixture();
    let active = status.facts.profile.as_mut().unwrap();
    active.cpu = 8.0;
    active.memory_bytes = 64 << 30;
    status.facts.notes = vec!["limits starts only".into()];
    for job in &mut status.running {
        job.threads = 6;
    }
    let mut snapshot = Snapshot {
        status,
        profiles: support::limits_profiles_fixture(),
    };
    for measured in [None, Some(24.0)] {
        snapshot.status.facts.cpu_used = measured;
        let header = shell::header(&snapshot, &ctx()).html.to_string();
        assert!(header.contains("24 of 8 CPUs"), "{header}");
        assert!(header.contains("over the CPU limit; new work waits"));
    }

    snapshot.status.facts.cpu_used = Some(8.0);
    let header = shell::header(&snapshot, &ctx()).html.to_string();
    assert!(header.contains("8 of 8 CPUs"));
    assert!(!header.contains("over the CPU limit"));
}

#[test]
fn the_header_and_profile_menu_round_measured_cpu_use() {
    use airspace_web::pages::shell;

    let mut status = support::limits_status_fixture();
    let active = status.facts.profile.as_mut().unwrap();
    active.cpu = 32.0;
    active.memory_bytes = 64 << 30;
    let mut snapshot = Snapshot {
        status,
        profiles: support::limits_profiles_fixture(),
    };

    for (used, expected) in [(7.612_345_678_9, "7.6"), (7.96, "8")] {
        snapshot.status.facts.cpu_used = Some(used);
        let header = shell::header(&snapshot, &ctx()).html.to_string();
        let reading = format!("{expected} of 32 CPUs · 16 of 64 GiB");
        assert!(
            header.contains(&format!(r"<span data-limit-reading>{reading}</span>")),
            "profile menu should show {reading}"
        );
        assert!(
            header.contains(&format!(
                r#"<span title="CPU use and resident memory of running jobs">{reading}</span>"#
            )),
            "header should show {reading}"
        );
    }
}

#[test]
fn a_failed_status_reading_answers_with_the_lost_contact_document() {
    let backend = ScriptedBackend::script([(Request::Status {}, Reply::Fail)]);
    let response = get(run(&backend), "/");
    assert_eq!(response.status, 503);
    assert!(response.text().starts_with("<!doctype html>"));
    assert!(response.text().contains("Offline"));
    assert!(!response.text().contains(r#"data-region="running""#));
    backend.assert_calls(&[Request::Status {}]);
}
