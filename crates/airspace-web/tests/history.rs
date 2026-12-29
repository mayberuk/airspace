mod support;

use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use airspace_proto::{HistoryDoc, MemoryMode, Message, Request, Response};
use airspace_web::pages::{Ctx, Page, PageError, PageRequest, Reach, Snapshot, Tab, history};
use airspace_web::{Backend, QueryError};
use jiff::tz::{self, TimeZone};
use serde_json::{Value, json};
use support::{Reply, ScriptedBackend, connect, get, profiles_fixture, run, status_fixture};

const HISTORY: Request = Request::History { days: 7 };
const READS: [Request; 3] = [Request::Status {}, Request::ProfileList {}, HISTORY];
const DAY_NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

fn doc() -> HistoryDoc {
    serde_json::from_str(include_str!("fixtures/history.json")).unwrap()
}

fn edited(change: impl FnOnce(&mut HistoryDoc)) -> HistoryDoc {
    let mut doc = doc();
    change(&mut doc);
    doc
}

fn reply(doc: HistoryDoc) -> Reply {
    Response::History(Box::new(doc)).into()
}

fn ctx(zone: TimeZone) -> Ctx {
    Ctx {
        now: "2026-12-07T00:00:00Z".parse().unwrap(),
        zone,
        reach: Reach {
            bound: vec!["127.0.0.1:7878".parse().unwrap()],
            lan_on: false,
        },
        config_path: "machine.toml".into(),
        host: None,
    }
}

fn try_render(reply: Reply, zone: TimeZone) -> Result<Page, PageError> {
    let backend = ScriptedBackend::script([(HISTORY, reply)]);
    let shared: Arc<dyn Backend> = Arc::new(backend.clone());
    let snapshot = Snapshot {
        status: status_fixture(),
        profiles: profiles_fixture(),
    };
    let page = history::render(&PageRequest {
        backend: &shared,
        snapshot: &snapshot,
        ctx: &ctx(zone),
        params: vec![],
        query: vec![],
    });
    backend.assert_calls(&[HISTORY]);
    page
}

fn render_in(doc: HistoryDoc, zone: TimeZone) -> Page {
    try_render(reply(doc), zone).unwrap()
}

fn render(doc: HistoryDoc) -> Page {
    render_in(doc, TimeZone::UTC)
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

fn text(html: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for character in html.chars() {
        match character {
            '<' => {
                inside = true;
                out.push(' ');
            }
            '>' => inside = false,
            _ if !inside => out.push(character),
            _ => {}
        }
    }
    unescape(&out)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn line_points(html: &str) -> Vec<String> {
    let tag = tags(html, r#"class="line""#)[0];
    attribute(tag, "d")
        .strip_prefix('M')
        .unwrap()
        .split(" L")
        .map(str::to_owned)
        .collect()
}

fn x_labels(html: &str) -> Vec<(String, String)> {
    let start = html.find(r#"class="xlab""#).unwrap();
    let block = &html[start..start + html[start..].find("</div>").unwrap()];
    block
        .split("<span style=\"left:")
        .skip(1)
        .map(|span| {
            let (left, rest) = span.split_once("%\">").unwrap();
            (
                left.to_owned(),
                rest.split_once("</span>").unwrap().0.to_owned(),
            )
        })
        .collect()
}

fn bars(html: &str) -> Vec<(String, String, String, String)> {
    tags(html, r#"class="bar""#)
        .into_iter()
        .map(|tag| {
            (
                attribute(tag, "x"),
                attribute(tag, "y"),
                attribute(tag, "height"),
                attribute(tag, "fill-opacity"),
            )
        })
        .collect()
}

fn args(tag: &str) -> Value {
    serde_json::from_str(&attribute(tag, "data-args")).unwrap()
}

#[test]
fn the_page_is_the_history_tab_with_its_five_regions_in_order() {
    let page = render(doc());
    assert_eq!(page.title, "History");
    assert_eq!(page.tab, Tab::History);
    let ids: Vec<_> = page.regions.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["lede", "hourly", "waiting", "slowest", "memory"]);
}

#[test]
fn the_lede_reads_the_gate_count_and_both_bars_carry_hour_labels() {
    let html = region(&render(doc()), "lede");
    assert_eq!(
        text(&html),
        "212 gates this week with airspace 19 h one at a time 61 h"
    );
    let fills = tags(&html, "<i ");
    assert_eq!(fills.len(), 2);
    assert_eq!(attribute(fills[0], "style"), "width:31.1%");
    assert!(!fills[0].contains("ghost"));
    assert_eq!(attribute(fills[1], "style"), "width:100%");
    assert!(fills[1].contains("ghost"));
    assert_eq!(
        attribute(tags(&html, r#"role="img""#)[0], "aria-label"),
        "19 h with airspace; 61 h one at a time"
    );
}

#[test]
fn hour_labels_round_to_tenths_below_ten_hours_and_fall_back_to_minutes() {
    let cases = [
        (0, 3_600_000, "0 min", "1 h"),
        (1_800_000, 16_200_000, "30 min", "4.5 h"),
        (3_599_000, 35_900_000, "60 min", "10 h"),
        (4_500_000, 17_900_000, "1.3 h", "5 h"),
    ];
    for (wall, serial, wall_label, serial_label) in cases {
        let html = region(
            &render(edited(|doc| {
                doc.gates.wall_ms = wall;
                doc.gates.one_at_a_time_ms = serial;
            })),
            "lede",
        );
        let labels: Vec<_> = html
            .split("<b>")
            .skip(1)
            .map(|b| b.split_once("</b>").unwrap().0)
            .collect();
        assert_eq!(labels, [wall_label, serial_label], "{wall} {serial}");
    }
}

#[test]
fn bar_widths_scale_to_the_longer_side_and_survive_zero() {
    let widths = |wall, serial| {
        let html = region(
            &render(edited(|doc| {
                doc.gates.wall_ms = wall;
                doc.gates.one_at_a_time_ms = serial;
            })),
            "lede",
        );
        tags(&html, "<i ")
            .iter()
            .map(|tag| attribute(tag, "style"))
            .collect::<Vec<_>>()
    };
    assert_eq!(widths(90, 30), ["width:100%", "width:33.3%"]);
    assert_eq!(widths(30, 90), ["width:33.3%", "width:100%"]);
    assert_eq!(widths(50, 50), ["width:100%", "width:100%"]);
    assert_eq!(widths(0, 0), ["width:0.0%", "width:0.0%"]);
}

#[test]
fn one_gate_is_singular() {
    let html = region(&render(edited(|doc| doc.gates.count = 1)), "lede");
    assert!(text(&html).starts_with("1 gate this week "));
}

#[test]
fn hourly_line_has_one_point_per_hour_at_the_height_of_its_busy_threads() {
    let html = region(&render(doc()), "hourly");
    let points = line_points(&html);
    assert_eq!(points.len(), 168);
    assert_eq!(points[0], "0.5 93.75");
    assert_eq!(points[9], "9.5 75");
    assert_eq!(points[10], "10.5 50");
    assert_eq!(points[12], "12.5 25");
    assert_eq!(points[85], "85.5 50");
    assert_eq!(points[167], "167.5 93.75");
    let area = attribute(tags(&html, r#"class="fill""#)[0], "d");
    assert!(area.starts_with("M0.5 100 L0.5 93.75 L1.5 93.75"));
    assert!(area.ends_with("L167.5 93.75 L167.5 100 Z"));
    assert_eq!(area.matches(" L").count(), 168 + 1);
    let svg = tags(&html, "<svg")[0];
    assert_eq!(attribute(svg, "viewBox"), "0 0 168 100");
    assert_eq!(attribute(svg, "preserveAspectRatio"), "none");
}

#[test]
fn busy_threads_never_stack_above_the_axis_with_held_threads() {
    let html = region(
        &render(edited(|doc| {
            doc.hourly[0].busy_avg = 40.0;
            doc.hourly[1].busy_avg = 30.0;
            doc.hourly[1].held_avg = 8.0;
            doc.hourly[2].busy_avg = -3.0;
        })),
        "hourly",
    );
    let points = line_points(&html);
    assert_eq!(points[0], "0.5 0");
    assert_eq!(points[1], "1.5 25");
    assert_eq!(points[2], "2.5 100");
}

#[test]
fn each_held_window_is_one_band_hanging_from_the_top_edge() {
    let html = region(&render(doc()), "hourly");
    let bands: Vec<_> = tags(&html, r#"class="held""#)
        .iter()
        .map(|tag| {
            (
                attribute(tag, "x"),
                attribute(tag, "y"),
                attribute(tag, "width"),
                attribute(tag, "height"),
            )
        })
        .collect();
    let expected = [
        ("85", "0", "3", "25"),
        ("115", "0", "4", "50"),
        ("139", "0", "4", "50"),
    ];
    assert_eq!(bands.len(), 3);
    for (band, (x, y, width, height)) in bands.iter().zip(expected) {
        assert_eq!(band, &(x.into(), y.into(), width.into(), height.into()));
    }
}

#[test]
fn an_open_held_window_runs_to_the_end_of_the_week() {
    let html = region(
        &render(edited(|doc| doc.held_windows[2].to = None)),
        "hourly",
    );
    let band = tags(&html, r#"class="held""#)[2];
    assert_eq!(attribute(band, "x"), "139");
    assert_eq!(attribute(band, "width"), "29");
}

#[test]
fn no_held_window_means_no_band() {
    let html = region(&render(edited(|doc| doc.held_windows.clear())), "hourly");
    assert_eq!(tags(&html, r#"class="held""#).len(), 0);
}

#[test]
fn gridlines_sit_at_quarter_heights_and_day_boundaries_with_axis_labels() {
    let html = region(&render(doc()), "hourly");
    let horizontal: Vec<_> = tags(&html, r#"class="hg""#)
        .iter()
        .map(|tag| attribute(tag, "y1"))
        .collect();
    assert_eq!(horizontal, ["25", "50", "75"]);
    let vertical: Vec<_> = tags(&html, r#"class="vg""#)
        .iter()
        .map(|tag| attribute(tag, "x1"))
        .collect();
    assert_eq!(vertical, ["24", "48", "72", "96", "120", "144"]);
    let ylab = &html[html.find(r#"class="ylab""#).unwrap()..];
    let ylab = &ylab[..ylab.find("</div>").unwrap()];
    assert_eq!(
        ylab.split("<span ").skip(1).collect::<Vec<_>>(),
        [
            "style=\"top:0%\">32</span>",
            "style=\"top:50%\">16</span>",
            "style=\"top:100%\">0</span>"
        ]
    );
    let labels = x_labels(&html);
    assert_eq!(
        labels
            .iter()
            .map(|(_, name)| name.as_str())
            .collect::<Vec<_>>(),
        DAY_NAMES
    );
    let lefts: Vec<_> = labels.iter().map(|(left, _)| left.as_str()).collect();
    assert_eq!(
        lefts,
        ["7.14", "21.43", "35.71", "50", "64.29", "78.57", "92.86"]
    );
}

#[test]
fn local_midnights_move_the_day_lines_and_labels() {
    let html = region(&render_in(doc(), TimeZone::fixed(tz::offset(14))), "hourly");
    let vertical: Vec<_> = tags(&html, r#"class="vg""#)
        .iter()
        .map(|tag| attribute(tag, "x1"))
        .collect();
    assert_eq!(vertical, ["24", "48", "72", "96", "120", "144"]);
    let labels = x_labels(&html);
    let names: Vec<_> = labels.iter().map(|(_, name)| name.as_str()).collect();
    assert_eq!(names, ["Tue", "Wed", "Thu", "Fri", "Sat", "Sun", "Mon"]);
    assert_eq!(labels[0].0, "7.14");
    assert_eq!(labels[6].0, "92.86");
}

#[test]
fn the_hourly_axis_names_the_same_days_in_the_same_order_as_waiting_added_per_day() {
    for offset in [0, 14, 20, -11] {
        let page = render_in(doc(), TimeZone::fixed(tz::offset(offset)));
        let hourly: Vec<_> = x_labels(&region(&page, "hourly"))
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        let waiting = region(&page, "waiting");
        let bars: Vec<_> = waiting
            .split("<text ")
            .skip(1)
            .map(|label| {
                label
                    .split_once('>')
                    .unwrap()
                    .1
                    .split_once("</text>")
                    .unwrap()
                    .0
            })
            .filter(|label| label.chars().next().unwrap().is_alphabetic())
            .map(str::to_owned)
            .collect();
        assert_eq!(hourly, bars, "offset {offset}");
        assert_eq!(hourly.len(), 7, "offset {offset}");
    }
}

#[test]
fn the_key_gives_each_share_of_the_week() {
    let html = region(&render(doc()), "hourly");
    let start = html.find(r#"<div class="key""#).unwrap();
    let key = &html[start..start + html[start..].find(r#"<div class="plot""#).unwrap()];
    assert_eq!(
        text(key),
        "in use, 18% of the week held for you, 4% idle, 78%"
    );
    assert_eq!(
        attribute(tags(&html, "<svg")[0], "aria-label"),
        "Threads per hour over the week: 18 percent in use, 4 percent held for you, 78 percent idle"
    );
}

#[test]
fn an_unrecorded_week_has_an_explicit_empty_state() {
    let page = render(edited(|doc| {
        doc.gates.count = 0;
        doc.hourly.clear();
        doc.held_windows.clear();
        doc.waiting_per_day.clear();
        doc.slowest_units.clear();
        doc.memory.days_recorded = 0;
    }));
    assert_eq!(text(&region(&page, "lede")), "Nothing was recorded yet");
}

#[test]
fn no_gates_renders_the_message_with_empty_charts_and_their_axes() {
    let page = render(edited(|doc| {
        doc.gates.count = 0;
        doc.hourly.clear();
        doc.held_windows.clear();
        doc.waiting_per_day.clear();
        doc.slowest_units.clear();
    }));
    let lede = region(&page, "lede");
    assert_eq!(text(&lede), "No gates this week");
    assert!(!lede.contains(r#"class="vs""#));

    let hourly = region(&page, "hourly");
    assert!(hourly.contains("<svg"));
    assert!(!hourly.contains("<path"));
    assert!(!hourly.contains(r#"class="key""#));
    assert_eq!(tags(&hourly, r#"class="hg""#).len(), 3);
    assert_eq!(tags(&hourly, r#"class="vg""#).len(), 6);
    let start = hourly.find(r#"<div class="ylab""#).unwrap();
    let ylab = &hourly[start..start + hourly[start..].find("</div>").unwrap()];
    assert_eq!(text(ylab), "32 16 0");
    let names: Vec<_> = x_labels(&hourly)
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    assert_eq!(names, DAY_NAMES);

    let waiting = region(&page, "waiting");
    assert!(waiting.contains("<svg"));
    assert_eq!(bars(&waiting).len(), 0);
    assert_eq!(tags(&waiting, r#"class="base""#).len(), 1);

    assert!(!region(&page, "slowest").contains("<table"));
}

#[test]
fn the_waiting_chart_has_a_bar_per_day_and_only_the_peak_at_full_opacity() {
    let html = region(&render(doc()), "waiting");
    let found = bars(&html);
    let expected = [
        ("8", "91.82", "26.18", "0.55"),
        ("52", "50.36", "67.64", "0.55"),
        ("96", "100.55", "17.45", "0.55"),
        ("140", "22", "96", "1"),
        ("184", "76.55", "41.45", "0.55"),
        ("228", "116.5", "1.5", "0.55"),
        ("272", "111.45", "6.55", "0.55"),
    ];
    assert_eq!(found.len(), 7);
    for (bar, (x, y, height, opacity)) in found.iter().zip(expected) {
        assert_eq!(bar, &(x.into(), y.into(), height.into(), opacity.into()));
    }
    let labels: Vec<_> = html
        .split("<text ")
        .skip(1)
        .map(|label| {
            label
                .split_once('>')
                .unwrap()
                .1
                .split_once("</text>")
                .unwrap()
                .0
        })
        .collect();
    assert_eq!(
        labels,
        [
            "12m", "Mon", "31m", "Tue", "8m", "Wed", "44m", "Thu", "19m", "Fri", "0m", "Sat", "3m",
            "Sun"
        ]
    );
}

#[test]
fn day_names_follow_the_zone() {
    let html = region(
        &render_in(doc(), TimeZone::fixed(tz::offset(14))),
        "waiting",
    );
    let names: Vec<_> = html
        .split("<text ")
        .skip(1)
        .map(|label| {
            label
                .split_once('>')
                .unwrap()
                .1
                .split_once("</text>")
                .unwrap()
                .0
        })
        .filter(|label| label.chars().next().unwrap().is_alphabetic())
        .collect();
    assert_eq!(names, ["Tue", "Wed", "Thu", "Fri", "Sat", "Sun", "Mon"]);
}

#[test]
fn tied_peaks_share_full_opacity_and_an_all_zero_week_has_none() {
    let tied = region(
        &render(edited(|doc| {
            doc.waiting_per_day.truncate(3);
            doc.waiting_per_day[0].waited_ms = 1_800_000;
            doc.waiting_per_day[1].waited_ms = 1_800_000;
            doc.waiting_per_day[2].waited_ms = 600_000;
        })),
        "waiting",
    );
    let opacities: Vec<_> = bars(&tied).into_iter().map(|bar| bar.3).collect();
    assert_eq!(opacities, ["1", "1", "0.55"]);

    let quiet = region(
        &render(edited(|doc| {
            doc.waiting_per_day.truncate(2);
            doc.waiting_per_day[0].waited_ms = 0;
            doc.waiting_per_day[1].waited_ms = 0;
        })),
        "waiting",
    );
    let found = bars(&quiet);
    assert_eq!(found.len(), 2);
    assert!(found.iter().all(|bar| bar.3 == "0.55" && bar.2 == "1.5"));
}

#[test]
fn waiting_values_read_in_minutes_then_hours() {
    let html = region(
        &render(edited(|doc| {
            doc.waiting_per_day.truncate(4);
            for (day, ms) in doc
                .waiting_per_day
                .iter_mut()
                .zip([20_000, 29_000, 3_570_000, 3_900_000])
            {
                day.waited_ms = ms;
            }
        })),
        "waiting",
    );
    let values: Vec<_> = html
        .split("<text ")
        .skip(1)
        .step_by(2)
        .map(|label| {
            label
                .split_once('>')
                .unwrap()
                .1
                .split_once("</text>")
                .unwrap()
                .0
        })
        .collect();
    assert_eq!(values, ["<1m", "<1m", "1h 00m", "1h 05m"]);
}

#[test]
fn the_slowest_table_lists_the_units_in_order() {
    let html = region(&render(doc()), "slowest");
    let rows: Vec<_> = html
        .split("<tr>")
        .skip(1)
        .map(|row| {
            row.split("<td")
                .skip(1)
                .map(|cell| text(&format!("<td{cell}")))
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(
        rows,
        [
            ["tools", "go", "./cmd/dp", "11m 40s", "×38"],
            ["webapp", "e2e", "e2e/checkout.spec.ts", "4m 05s", "×21"],
            ["api", "unit", "apps/desktop", "3m 12s", "×54"],
            ["tools", "go", "./internal/wave", "2m 51s", "×38"],
        ]
    );
    assert!(text(&html).starts_with("Slowest units median"));
}

#[test]
fn memory_below_the_required_days_keeps_enforce_disabled_with_the_reason() {
    for recorded in [0, 3, 6] {
        let html = region(
            &render(edited(|doc| doc.memory.days_recorded = recorded)),
            "memory",
        );
        assert!(text(&html).starts_with(&format!(
            "Memory limits shadow · {recorded}/7 days Needs 7 days of records; {recorded} so far Enforce"
        )));
        let button = &html[html.find("<button").unwrap()..];
        let button = &button[..button.find('>').unwrap()];
        assert!(button.contains(" disabled"));
        assert!(!button.contains("data-op"));
        assert_eq!(html.matches("<button").count(), 1);
    }
}

#[test]
fn memory_days_strip_marks_the_recorded_days() {
    let html = region(&render(doc()), "memory");
    let start = html.find(r#"class="days""#).unwrap();
    let strip = &html[start..start + html[start..].find("</div>").unwrap()];
    assert_eq!(strip.matches("<i").count(), 7);
    assert_eq!(strip.matches(r#"<i class="on"></i>"#).count(), 3);
    assert!(strip.contains(r#"aria-label="3 of 7 days recorded""#));
    assert!(strip.contains(
        r#"<i class="on"></i><i class="on"></i><i class="on"></i><i></i><i></i><i></i><i></i>"#
    ));
}

#[test]
fn enforce_becomes_a_config_write_once_the_days_are_recorded() {
    for recorded in [7, 8] {
        let html = region(
            &render(edited(|doc| doc.memory.days_recorded = recorded)),
            "memory",
        );
        assert_eq!(html.matches("<button").count(), 1);
        let button = tags(&html, r#"data-op="config_set""#)[0];
        assert!(button.starts_with("<button"));
        assert!(!button.contains("disabled"));
        assert!(button.contains(" data-write"));
        assert_eq!(
            args(button),
            json!({"key": "memory.mode", "value": "enforce"})
        );
        assert_eq!(
            attribute(button, "data-cmd"),
            "aspc config set memory.mode enforce"
        );
        assert!(!text(&html).contains("Needs"));
    }
}

#[test]
fn an_enforcing_reading_renders_no_enforce_control() {
    let html = region(
        &render(edited(|doc| {
            doc.memory.mode = MemoryMode::Enforce;
            doc.memory.days_recorded = 7;
        })),
        "memory",
    );
    assert!(text(&html).starts_with("Memory limits enforce · 7/7 days"));
    assert!(!html.contains("<button"));
    assert!(!html.contains("data-op"));
    assert!(!text(&html).contains("would have"));
}

fn memory_rows(html: &str) -> Vec<String> {
    html.split("<li>")
        .skip(1)
        .map(|item| text(item.split_once("</li>").unwrap().0))
        .collect()
}

#[test]
fn memory_lists_paused_and_waited_starts_and_each_stop_in_the_zone() {
    let html = region(&render(doc()), "memory");
    assert_eq!(
        memory_rows(&html),
        [
            "3 paused starts",
            "5 waited starts",
            "1 stopped api e2e · 6.1 GiB · Tue 14:02"
        ]
    );
    assert!(!text(&html).contains("would have"));

    let shifted = region(&render_in(doc(), TimeZone::fixed(tz::offset(14))), "memory");
    assert!(text(&shifted).contains("stopped api e2e · 6.1 GiB · Wed 04:02"));
}

#[test]
fn shadow_decisions_read_as_what_would_have_happened() {
    for (paused, waited, stopped, rows) in [
        (
            2,
            3,
            3,
            &[
                "would have paused starts 2 times (shadow)",
                "would have made 3 jobs wait (shadow)",
                "would have stopped 3 jobs (shadow)",
            ][..],
        ),
        (
            1,
            1,
            1,
            &[
                "would have paused starts 1 time (shadow)",
                "would have made 1 job wait (shadow)",
                "would have stopped 1 job (shadow)",
            ],
        ),
        (0, 0, 0, &[]),
    ] {
        let html = region(
            &render(edited(|doc| {
                doc.memory.paused_starts = 0;
                doc.memory.waited_starts = 0;
                doc.memory.stops.clear();
                doc.memory.shadow_paused_starts = Some(paused);
                doc.memory.shadow_waited_starts = Some(waited);
                doc.memory.shadow_stops = Some(stopped);
            })),
            "memory",
        );
        let mut expected = vec!["0 paused starts", "0 waited starts"];
        expected.extend_from_slice(rows);
        assert_eq!(memory_rows(&html), expected);
    }
}

#[test]
fn a_stop_without_repo_or_step_names_its_job() {
    let html = region(
        &render(edited(|doc| {
            doc.memory.stops[0].repo = None;
            doc.memory.stops[0].step = None;
            doc.memory.stops.push(doc.memory.stops[0].clone());
        })),
        "memory",
    );
    assert_eq!(text(&html).matches("stopped r-0c22 · 6.1 GiB").count(), 2);
}

#[test]
fn every_repository_unit_and_step_is_escaped() {
    let page = render(edited(|doc| {
        doc.slowest_units[0].repo = "/r/<script>one".into();
        doc.slowest_units[0].step = "<script>two</script>".into();
        doc.slowest_units[0].unit = "<script>three</script>&".into();
        doc.memory.stops[0].repo = Some("/r/<script>four".into());
    }));
    for page_region in &page.regions {
        assert!(
            !page_region.html.as_str().contains("<script"),
            "{}",
            page_region.id
        );
    }
    assert!(region(&page, "slowest").contains("&lt;script&gt;three&lt;/script&gt;&amp;"));
    assert!(region(&page, "slowest").contains("&lt;script&gt;two&lt;/script&gt;"));
    assert!(region(&page, "slowest").contains("&lt;script&gt;one"));
    assert!(region(&page, "memory").contains("stopped &lt;script&gt;four "));
}

#[test]
fn history_displays_the_same_missed_starts_refusals_and_suggestions_as_the_report() {
    let mut value = serde_json::to_value(doc()).unwrap();
    value["memory_rule"] = json!("hold");
    value["hourly"][0]["missed_starts"] = json!({"cpu":1000,"memory":22_000});
    value["hourly"][0]["corrected"] = json!({
        "idle_waiting_ms":500,"idle_waiting_thread_ms":500,
        "missed_starts":{"cpu":1000,"memory":16_000}
    });
    value["refused_calls"] = json!([{
        "op":"limit","target":"g-1","client":"aspc","result":"limit is in force","count":5819,
        "first":"2026-12-10T12:00:00Z","last":"2026-12-10T13:00:00Z"
    }]);
    value["suggested_values"] = json!([
        {"repo":"/repo","step":"unit","runs":10,
            "lines":["request.memory = \"1GiB\"","limit.memory = \"2GiB\""]},
        {"repo":"/repo","step":"lint","runs":8,"missing":2}
    ]);
    let page = render(serde_json::from_value(value).unwrap());
    let page_text = page
        .regions
        .iter()
        .map(|r| text(r.html.as_str()))
        .collect::<Vec<_>>()
        .join(" ");
    for expected in [
        "23s",
        "17s",
        "memory",
        "5819",
        "limit is in force",
        "g-1",
        "aspc",
        "request.memory = \"1GiB\"",
        "limit.memory = \"2GiB\"",
        "Needs 2 more runs",
        "hold",
    ] {
        assert!(page_text.contains(expected), "{expected:?} in {page_text}");
    }
}

#[test]
fn a_history_read_that_fails_or_answers_wrongly_is_a_backend_error() {
    assert_eq!(
        try_render(Reply::Fail, TimeZone::UTC).err(),
        Some(PageError::Backend(QueryError::Unavailable))
    );
    assert_eq!(
        try_render(Reply::Closed, TimeZone::UTC).err(),
        Some(PageError::Backend(QueryError::Unavailable))
    );
    assert_eq!(
        try_render(
            Response::Status(Box::new(status_fixture())).into(),
            TimeZone::UTC
        )
        .err(),
        Some(PageError::Backend(QueryError::Unavailable))
    );
    assert_eq!(
        try_render(
            Response::Error {
                code: "internal".into(),
                message: "ledger unreadable".into()
            }
            .into(),
            TimeZone::UTC
        )
        .err(),
        Some(PageError::Backend(QueryError::Refused {
            code: "internal".into(),
            message: "ledger unreadable".into()
        }))
    );
}

fn reading(history: Reply) -> ScriptedBackend {
    ScriptedBackend::script([
        (
            Request::Status {},
            Response::Status(Box::new(status_fixture())).into(),
        ),
        (
            Request::ProfileList {},
            Response::Profiles(profiles_fixture()).into(),
        ),
        (HISTORY, history),
    ])
}

#[test]
fn the_history_route_serves_the_document_after_one_history_reading() {
    let backend = reading(reply(doc()));
    let response = get(run(&backend), "/history");
    assert_eq!(response.status, 200);
    let body = response.text();
    for id in ["header", "lede", "hourly", "waiting", "slowest", "memory"] {
        assert_eq!(
            body.matches(&format!(r#"data-region="{id}""#)).count(),
            1,
            "{id}"
        );
    }
    assert!(body.contains(r#"<a href="/history" aria-current="page">History</a>"#));
    backend.assert_calls(&READS);
}

#[test]
fn a_failing_history_read_answers_the_lost_contact_document() {
    for failure in [Reply::Fail, Reply::Closed] {
        let backend = reading(failure);
        let response = get(run(&backend), "/history");
        assert_eq!(response.status, 503);
        assert!(response.text().contains("Offline"));
        assert!(response.text().contains("data-reload-on-contact"));
        assert!(!response.text().contains(r#"data-region="lede""#));
        backend.assert_calls(&READS);
    }
}

#[test]
fn the_page_answers_only_after_its_history_reading_with_every_chart_drawn() {
    let (send, receive) = mpsc::channel();
    let backend = reading(Reply::Wait(receive));
    let addr = run(&backend);
    let (done, answered) = mpsc::channel();
    thread::spawn(move || done.send(get(addr, "/history")).unwrap());
    backend.wait_for_calls(3);
    assert!(answered.recv_timeout(Duration::from_millis(300)).is_err());

    send.send(Message::Response(Response::History(Box::new(doc()))))
        .unwrap();
    let response = answered.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(response.status, 200);
    let body = response.text();
    assert_eq!(body.matches(r#"<path class="line""#).count(), 1);
    assert_eq!(body.matches(r#"<path class="fill""#).count(), 1);
    assert_eq!(body.matches(r#"<rect class="held""#).count(), 3);
    assert_eq!(body.matches(r#"<rect class="bar""#).count(), 7);
    assert_eq!(body.matches("<tr>").count(), 4);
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
fn a_lost_history_reading_sends_nothing_and_the_next_reading_sends_every_region() {
    let mut next = status_fixture();
    next.sampled_at = "2026-12-11T14:52:02-06:00".into();
    let backend = ScriptedBackend::script([
        (
            Request::Status {},
            Response::Status(Box::new(status_fixture())).into(),
        ),
        (
            Request::ProfileList {},
            Response::Profiles(profiles_fixture()).into(),
        ),
        (HISTORY, Reply::Fail),
        (Request::Status {}, Response::Status(Box::new(next)).into()),
        (
            Request::ProfileList {},
            Response::Profiles(profiles_fixture()).into(),
        ),
        (HISTORY, reply(doc())),
    ]);
    let mut stream = Events::open(run(&backend), "%2Fhistory");

    let (name, frame) = stream.event();
    assert_eq!(name, "regions");
    assert_eq!(frame["sampled_at"], "2026-12-11T14:52:02-06:00");
    assert_eq!(
        region_ids(&frame),
        ["header", "lede", "hourly", "waiting", "slowest", "memory"]
    );
    assert!(
        frame["regions"][1]["html"]
            .as_str()
            .unwrap()
            .contains("212")
    );
    backend.assert_calls(&[
        Request::Status {},
        Request::ProfileList {},
        HISTORY,
        Request::Status {},
        Request::ProfileList {},
        HISTORY,
    ]);
}
