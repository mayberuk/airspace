mod support;

use std::sync::Arc;

use airspace_proto::{GateDetail, GateState, LogChunk, Request, Response};
use airspace_web::Backend;
use airspace_web::QueryError;
use airspace_web::pages::{Ctx, Page, PageError, PageRequest, Reach, Snapshot, Tab, gate};
use serde_json::{Value, json};
use support::{Reply, ScriptedBackend, profiles_fixture, status_fixture};

const FIXTURE: &str = include_str!("fixtures/gate_detail.json");
const NOW: &str = "2026-12-11T20:52:00Z";
const EARLY: &str = "2026-12-11T20:40:00Z";
const TAIL: u32 = 262_144;
const WINDOW: u32 = 524_288;

fn ctx_at(now: &str) -> Ctx {
    Ctx {
        now: now.parse().unwrap(),
        zone: jiff::tz::TimeZone::get("America/Chicago").unwrap(),
        reach: Reach {
            bound: vec![],
            lan_on: false,
        },
        config_path: "machine.toml".into(),
        host: None,
    }
}

fn fixture(id: &str, edit: impl FnOnce(&mut Value)) -> GateDetail {
    let mut value: Value = serde_json::from_str(&FIXTURE.replace("g-91c0", id)).unwrap();
    edit(&mut value);
    serde_json::from_value(value).unwrap()
}

fn set_state(value: &mut Value, shard: usize, state: &str) {
    value["shards"][shard - 1]["state"] = json!(state);
}

fn detail_read(id: &str, detail: &GateDetail) -> (Request, Reply) {
    (
        Request::GateDetail { id: id.into() },
        Response::GateDetail(Box::new(detail.clone())).into(),
    )
}

fn log_request(id: &str, step: &str, shard: u32, offset: u64, max_bytes: u32) -> Request {
    Request::Log {
        id: id.into(),
        step: step.into(),
        shard,
        offset,
        max_bytes,
    }
}

fn chunk(id: &str, shard: u32, offset: u64, data: &str, eof: bool, size_bytes: u64) -> Reply {
    Response::Log(LogChunk {
        id: id.into(),
        step: "go".into(),
        shard,
        path: "/tmp/unused".into(),
        offset,
        data: data.into(),
        eof,
        size_bytes,
    })
    .into()
}

fn probe(id: &str, shard: u32, size: u64) -> (Request, Reply) {
    (
        log_request(id, "go", shard, 0, 1),
        chunk(id, shard, 0, "", false, size),
    )
}

fn tail_read(id: &str, shard: u32, offset: u64, data: &str, size: u64) -> (Request, Reply) {
    (
        log_request(id, "go", shard, offset, TAIL),
        chunk(id, shard, offset, data, true, size),
    )
}

fn try_render(
    backend: &ScriptedBackend,
    ctx: &Ctx,
    id: &str,
    query: &[(&str, &str)],
) -> Result<Page, PageError> {
    let shared: Arc<dyn Backend> = Arc::new(backend.clone());
    let snapshot = Snapshot {
        status: status_fixture(),
        profiles: profiles_fixture(),
    };
    gate::render(&PageRequest {
        backend: &shared,
        snapshot: &snapshot,
        ctx,
        params: vec![id.into()],
        query: query
            .iter()
            .map(|(name, value)| ((*name).into(), (*value).into()))
            .collect(),
    })
}

fn render_at(
    now: &str,
    id: &str,
    detail: &GateDetail,
    reads: impl IntoIterator<Item = (Request, Reply)>,
    query: &[(&str, &str)],
) -> (Page, ScriptedBackend) {
    let backend = ScriptedBackend::script([detail_read(id, detail)].into_iter().chain(reads));
    let page = try_render(&backend, &ctx_at(now), id, query).unwrap();
    (page, backend)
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

fn text(html: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for character in html.chars() {
        match character {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(character),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn timeline_row(html: &str, shard: u32) -> String {
    let marker = format!("shard={shard}\"");
    let start = html.find(&marker).unwrap_or_else(|| panic!("row {shard}"));
    let rest = &html[start..];
    let end = rest[1..]
        .find(r#"<a class="lb"#)
        .map_or(rest.len(), |at| at + 1);
    let end = rest[..end].find(r#"<div class="axis""#).unwrap_or(end);
    rest[..end].to_owned()
}

fn attribute(tag: &str, name: &str) -> String {
    let marker = format!(r#" {name}=""#);
    let start = tag.find(&marker).unwrap() + marker.len();
    tag[start..start + tag[start..].find('"').unwrap()]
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

fn log_body(html: &str) -> &str {
    let start = html.find(r#"<div class="log""#).unwrap();
    let from = start + html[start..].find('>').unwrap() + 1;
    &html[from..from + html[from..].find("</div>").unwrap()]
}

#[test]
fn title_chain_and_shard_header_read_like_the_mock() {
    let id = "g-t1";
    let detail = fixture(id, |_| {});
    let (page, backend) = render_at(
        NOW,
        id,
        &detail,
        [probe(id, 6, 100), tail_read(id, 6, 0, "x\n", 100)],
        &[],
    );

    assert_eq!(
        text(&region(&page, "title")),
        "Nowtools · unitg-t1running · 2m 31sCancel gate"
    );
    assert_eq!(
        text(&region(&page, "chain")),
        "install 48sgo · 9 shards · ≤18 threads"
    );
    let log = region(&page, "log");
    assert!(
        log.contains(r#"<h2>Shard 6 <span class="n">failed after 1m 12s · 4 units</span></h2>"#)
    );
    assert_eq!(page.title, "Gate");
    assert_eq!(page.tab, Tab::Gates);
    let ids: Vec<&str> = page
        .regions
        .iter()
        .map(|region| region.id.as_str())
        .collect();
    assert_eq!(ids, ["title", "chain", "timeline", "log", "plan", "lint"]);
    backend.assert_calls(&[
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 6, 0, 1),
        log_request(id, "go", 6, 0, TAIL),
    ]);
}

#[test]
fn title_counts_up_from_the_gate_start() {
    let id = "g-t2";
    let detail = fixture(id, |_| {});
    let (page, _) = render_at(NOW, id, &detail, [probe(id, 6, 0)], &[]);
    let title = region(&page, "title");
    assert!(title.contains(r#"<time datetime="2026-12-11T20:49:29Z" data-tick data-tick-prefix="running · ">running · 2m 31s</time>"#));
}

#[test]
fn timeline_bars_sit_at_hand_computed_percentages() {
    let id = "g-t3";
    let detail = fixture(id, |_| {});
    let (page, _) = render_at(NOW, id, &detail, [probe(id, 6, 0)], &[]);
    let timeline = region(&page, "timeline");

    assert!(timeline_row(&timeline, 6).contains(r#"<i class="b q" style="left:0.0%;width:15.0%"></i><i class="b f" style="left:15.0%;width:36.0%"></i>"#));
    assert!(timeline_row(&timeline, 1).contains(r#"<div class="tr" title="shard 1 · passed"><i class="b p" style="left:0.0%;width:20.5%"></i></div>"#));
    assert!(timeline_row(&timeline, 4).contains(r#"<i class="b q" style="left:0.0%;width:5.0%"></i><i class="b p" style="left:5.0%;width:37.5%"></i>"#));
    assert!(timeline_row(&timeline, 5).contains(r#"<i class="b r" style="left:45.0%;width:30.5%"></i><i class="b est" style="left:75.5%;width:24.5%"></i>"#));
    assert!(
        timeline_row(&timeline, 7).contains(r#"<i class="b q" style="left:0.0%;width:75.5%"></i>"#)
    );
    assert!(timeline.contains(r#"<span class="nowline" style="--now:0.755">"#));
    assert!(timeline_row(&timeline, 6).contains(r#"<span class="sel-row bad"></span>"#));
    assert!(
        timeline
            .contains(r#"<a class="lb sel" href="/gates/g-t3?step=go&amp;shard=6">shard 6</a>"#)
    );
    assert_eq!(timeline.matches("sel-row").count(), 1);
}

#[test]
fn axis_ticks_fall_on_whole_minutes_at_their_own_positions() {
    let id = "g-t3";
    let detail = fixture(id, |_| {});
    let (page, _) = render_at(NOW, id, &detail, [probe(id, 6, 0)], &[]);
    let timeline = region(&page, "timeline");

    assert!(timeline.contains(r#"style="--grid:30.0%""#));
    assert!(timeline.contains(
        r#"<div class="axis"><span style="left:0.0%">0</span><span style="left:30.0%">1m</span><span style="left:60.0%">2m</span><span style="left:90.0%">3m</span></div>"#
    ));
}

#[test]
fn finished_gate_bars_end_at_the_last_event_and_have_no_now_line() {
    let id = "g-t4";
    let detail = fixture(id, |value| {
        value["state"] = json!("finished");
        value["outcome"] = json!("failed");
        value["finished_at"] = json!("2026-12-11T20:52:49Z");
        set_state(value, 5, "passed");
        value["shards"][4]["finished_at"] = json!("2026-12-11T20:52:49Z");
        for shard in 7..=9 {
            set_state(value, shard, "passed");
            value["shards"][shard - 1]["started_at"] = json!("2026-12-11T20:52:00Z");
            value["shards"][shard - 1]["finished_at"] = json!("2026-12-11T20:52:49Z");
        }
    });
    let (page, _) = render_at(NOW, id, &detail, [probe(id, 6, 0)], &[]);
    let timeline = region(&page, "timeline");

    assert!(
        timeline_row(&timeline, 5)
            .contains(r#"<i class="b p" style="left:45.0%;width:55.0%"></i>"#)
    );
    assert!(!timeline.contains("nowline"));
    assert!(!timeline.contains(r#"b est""#));
}

#[test]
fn shard_states_pick_their_bar_colour_and_guard_gets_a_mark() {
    let id = "g-t5";
    let detail = fixture(id, |value| {
        set_state(value, 7, "provisioning");
        set_state(value, 8, "interrupted");
        set_state(value, 9, "guard");
        value["shards"][8]["guard"] = json!(true);
        set_state(value, 4, "retrying");
        set_state(value, 3, "interrupted");
    });
    let (page, _) = render_at(NOW, id, &detail, [probe(id, 6, 0)], &[]);
    let timeline = region(&page, "timeline");

    assert!(
        timeline_row(&timeline, 7).contains(r#"<i class="b w" style="left:0.0%;width:75.5%"></i>"#)
    );
    assert!(
        timeline_row(&timeline, 8)
            .contains(r#"<i class="b q pre" style="left:0.0%;width:75.5%"></i>"#)
    );
    assert!(
        timeline_row(&timeline, 9).contains(r#"<i class="b w" style="left:0.0%;width:75.5%"></i>"#)
    );
    assert!(
        timeline_row(&timeline, 4)
            .contains(r#"<i class="b pre" style="left:5.0%;width:37.5%"></i>"#)
    );
    assert!(timeline_row(&timeline, 3).contains(r#"<i class="b pre" "#));
    assert_eq!(timeline.matches(r#"class="i guard""#).count(), 1);
    assert!(!timeline_row(&timeline, 7).contains("guard"));
    let guarded = &timeline[timeline.find("shard=9").unwrap()..];
    assert!(guarded[..guarded.find("</a>").unwrap()].contains(r#"class="i guard""#));
}

#[test]
fn the_log_escapes_markup_and_marks_failure_lines() {
    let id = "g-t6";
    let detail = fixture(id, |_| {});
    let data = "=== RUN   TestX\n--- FAIL: TestX (1s)\n<script>alert(1)</script> & done\nFAIL\nok    pkg   1s\n";
    let (page, _) = render_at(
        NOW,
        id,
        &detail,
        [probe(id, 6, 100), tail_read(id, 6, 0, data, 100)],
        &[],
    );
    let log = region(&page, "log");

    assert!(!log.contains("<script>"));
    assert_eq!(
        log_body(&log),
        concat!(
            "<span class=\"dim\">=== RUN   TestX</span>\n",
            "<span class=\"bad\">--- FAIL: TestX (1s)</span>\n",
            "&lt;script&gt;alert(1)&lt;/script&gt; &amp; done\n",
            "<span class=\"bad\">FAIL</span>\n",
            "<span class=\"dim\">ok    pkg   1s</span>",
        )
    );
}

#[test]
fn query_step_and_shard_choose_the_log_request() {
    let id = "g-t7";
    let detail = fixture(id, |_| {});
    let (page, backend) = render_at(
        NOW,
        id,
        &detail,
        [probe(id, 4, 100), tail_read(id, 4, 0, "four\n", 100)],
        &[("step", "go"), ("shard", "4")],
    );
    backend.assert_calls(&[
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 4, 0, 1),
        log_request(id, "go", 4, 0, TAIL),
    ]);
    let log = region(&page, "log");
    assert!(log.contains(r#"<h2>Shard 4 <span class="n">passed in 1m 15s · 1 unit</span></h2>"#));
    assert_eq!(log_body(&log), "four");
    let timeline = region(&page, "timeline");
    assert!(timeline.contains(r#"<a class="lb sel" href="/gates/g-t7?step=go&amp;shard=4">"#));
    assert_eq!(timeline.matches("lb sel").count(), 1);
    assert!(!timeline.contains("sel-row bad"));
}

#[test]
fn an_unmatched_query_falls_back_to_the_failed_shard() {
    for query in [
        vec![("step", "go"), ("shard", "99")],
        vec![("step", "nope"), ("shard", "4")],
        vec![("step", "go"), ("shard", "x")],
        vec![("step", "go"), ("shard", "0")],
        vec![("shard", "4")],
        vec![("step", "go")],
    ] {
        let id = "g-t8";
        let detail = fixture(id, |_| {});
        let (_, backend) = render_at(NOW, id, &detail, [probe(id, 6, 0)], &query);
        backend.assert_calls(&[
            Request::GateDetail { id: id.into() },
            log_request(id, "go", 6, 0, 1),
        ]);
    }
}

#[test]
fn without_a_failed_shard_the_first_running_one_is_selected() {
    let id = "g-t9";
    let detail = fixture(id, |value| set_state(value, 6, "passed"));
    let (page, backend) = render_at(
        NOW,
        id,
        &detail,
        [probe(id, 5, 100), tail_read(id, 5, 0, "five\n", 100)],
        &[],
    );
    backend.assert_calls(&[
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 5, 0, 1),
        log_request(id, "go", 5, 0, TAIL),
    ]);
    assert!(
        region(&page, "log")
            .contains(r#"<h2>Shard 5 <span class="n">running · 1m 01s · 1 unit</span></h2>"#)
    );
}

#[test]
fn with_nothing_failed_or_running_no_log_is_read() {
    let id = "g-t10";
    let detail = fixture(id, |value| {
        set_state(value, 5, "passed");
        set_state(value, 6, "passed");
    });
    let (page, backend) = render_at(NOW, id, &detail, [], &[]);
    backend.assert_calls(&[Request::GateDetail { id: id.into() }]);
    assert_eq!(text(&region(&page, "log")), "No shard selected");
    assert_eq!(text(&region(&page, "plan")), "");
}

#[test]
fn a_shard_without_a_log_path_reads_nothing_and_offers_no_full_log() {
    let id = "g-t11";
    let detail = fixture(id, |value| value["shards"][5]["log"] = Value::Null);
    let (page, backend) = render_at(NOW, id, &detail, [], &[]);
    backend.assert_calls(&[Request::GateDetail { id: id.into() }]);
    let log = region(&page, "log");
    assert!(!log.contains("Full log"));
    assert_eq!(text(log_body(&log)), "Log is empty");
}

#[test]
fn only_an_unfinished_gate_offers_cancel() {
    let id = "g-t12";
    let running = fixture(id, |_| {});
    let (page, _) = render_at(NOW, id, &running, [probe(id, 6, 0)], &[]);
    let title = region(&page, "title");
    let button = tags(&title, r#"data-op="cancel""#);
    assert_eq!(button.len(), 1);
    assert_eq!(attribute(button[0], "data-args"), r#"{"id":"g-t12"}"#);
    assert_eq!(attribute(button[0], "data-cmd"), "aspc cancel g-t12");
    assert!(button[0].contains(" data-write"));
    assert!(title.contains(">Cancel gate</button>"));

    let queued = fixture(id, |value| {
        value["state"] = json!("queued");
        value["started_at"] = Value::Null;
    });
    let (page, _) = render_at(NOW, id, &queued, [probe(id, 6, 0)], &[]);
    assert!(region(&page, "title").contains("Cancel gate"));
}

#[test]
fn a_finished_gate_has_no_cancel_and_names_its_outcome_and_wall_time() {
    for (outcome, class, word) in [
        ("passed", "st-pass", "passed"),
        ("failed", "st-fail", "failed"),
        ("preempted", "st-pre", "preempted"),
        ("resource_interrupted", "st-pre", "interrupted"),
    ] {
        let id = "g-t13";
        let detail = fixture(id, |value| {
            value["state"] = json!("finished");
            value["outcome"] = json!(outcome);
            value["finished_at"] = json!("2026-12-11T20:52:49Z");
            set_state(value, 5, "passed");
        });
        let (page, _) = render_at(NOW, id, &detail, [probe(id, 6, 0)], &[]);
        let title = region(&page, "title");
        assert!(!title.contains("Cancel gate"), "{outcome}");
        assert!(!title.contains("data-op"), "{outcome}");
        assert!(
            title.contains(&format!(r#"<span class="state {class}">"#)),
            "{outcome}"
        );
        assert!(
            text(&title).ends_with(&format!("{word} · 3m 20s")),
            "{outcome}: {}",
            text(&title)
        );
    }
}

#[test]
fn copy_repro_is_a_plain_copy_control_and_full_log_links_to_the_stream() {
    let id = "g-91c0";
    let detail = fixture(id, |_| {});
    let (page, _) = render_at(NOW, id, &detail, [probe(id, 6, 0)], &[]);
    let log = region(&page, "log");
    let copy = tags(&log, "data-copy=");
    assert_eq!(copy.len(), 1);
    assert_eq!(
        attribute(copy[0], "data-copy"),
        "aspc repro g-91c0 --shard 6"
    );
    assert!(!copy[0].contains("data-op"));
    assert!(!copy[0].contains("data-write"));
    assert!(log.contains(r#"<a class="btn quiet" href="/gates/g-91c0/log/go/6">Full log</a>"#));
    assert!(text(&log).contains("Copy repro command"));
}

#[test]
fn plan_chips_and_lint_findings_follow_the_shard() {
    let id = "g-t14";
    let detail = fixture(id, |_| {});
    let (page, _) = render_at(NOW, id, &detail, [probe(id, 6, 0)], &[]);
    let plan = region(&page, "plan");
    assert!(plan.contains(r#"<span class="unit">./internal/wave</span>"#));
    assert!(plan.contains(r#"aria-label="Failed beside other shards; Reruns alone; Joins the serial lane if it passes""#));
    assert_eq!(text(&plan), "./internal/wavesharedaloneserial lane");
    assert!(plan.contains(r#"<li class="x">"#));
    assert_eq!(plan.matches(r#"<li class="q">"#).count(), 2);
    assert_eq!(plan.matches(r#"<li class="sep">"#).count(), 2);

    let lint = region(&page, "lint");
    assert_eq!(text(&lint), "fixed portwave_test.go:212");
    assert!(lint.contains(r#"title="Listens on a fixed port""#));
}

#[test]
fn serial_and_guard_shards_show_the_serial_lane_chip() {
    let id = "g-t15";
    let detail = fixture(id, |value| {
        value["shards"][5]["serial"] = json!(true);
        value["proposals"] = json!([]);
    });
    let (page, _) = render_at(NOW, id, &detail, [probe(id, 6, 0)], &[]);
    let plan = region(&page, "plan");
    assert_eq!(text(&plan), "aloneserial lane");
    assert!(plan.contains(r#"<li class="x">"#));
    assert!(plan.contains("Failed alone"));
    assert!(plan.contains("In the serial lane"));

    let without_proposals = fixture(id, |value| value["proposals"] = json!([]));
    let (page, _) = render_at(NOW, id, &without_proposals, [probe(id, 6, 0)], &[]);
    assert_eq!(text(&region(&page, "plan")), "");
}

#[test]
fn an_unknown_id_is_not_found() {
    let backend = ScriptedBackend::script([(
        Request::GateDetail {
            id: "g-nope".into(),
        },
        Response::Error {
            code: "unknown_id".into(),
            message: "no such gate".into(),
        }
        .into(),
    )]);
    let result = try_render(&backend, &ctx_at(NOW), "g-nope", &[]);
    assert_eq!(result.err(), Some(PageError::NotFound));
    backend.assert_calls(&[Request::GateDetail {
        id: "g-nope".into(),
    }]);
}

#[test]
fn other_refusals_and_failures_are_backend_errors() {
    let refused = ScriptedBackend::script([(
        Request::GateDetail { id: "g-x".into() },
        Response::Error {
            code: "busy".into(),
            message: "later".into(),
        }
        .into(),
    )]);
    assert_eq!(
        try_render(&refused, &ctx_at(NOW), "g-x", &[]).err(),
        Some(PageError::Backend(QueryError::Refused {
            code: "busy".into(),
            message: "later".into()
        }))
    );

    let failed = ScriptedBackend::script([(Request::GateDetail { id: "g-x".into() }, Reply::Fail)]);
    assert_eq!(
        try_render(&failed, &ctx_at(NOW), "g-x", &[]).err(),
        Some(PageError::Backend(QueryError::Unavailable))
    );

    let other = fixture("g-other", |_| {});
    let wrong = ScriptedBackend::script([(
        Request::GateDetail { id: "g-x".into() },
        Response::GateDetail(Box::new(other)).into(),
    )]);
    assert_eq!(
        try_render(&wrong, &ctx_at(NOW), "g-x", &[]).err(),
        Some(PageError::Backend(QueryError::Unavailable))
    );

    let empty = ScriptedBackend::default();
    let shared: Arc<dyn Backend> = Arc::new(empty.clone());
    let snapshot = Snapshot {
        status: status_fixture(),
        profiles: profiles_fixture(),
    };
    let ctx = ctx_at(NOW);
    let result = gate::render(&PageRequest {
        backend: &shared,
        snapshot: &snapshot,
        ctx: &ctx,
        params: vec![],
        query: vec![],
    });
    assert_eq!(result.err(), Some(PageError::NotFound));
    empty.assert_calls(&[]);
}

#[test]
fn a_log_read_that_fails_or_answers_for_another_shard_is_a_backend_error() {
    let id = "g-t16";
    let detail = fixture(id, |_| {});

    let failing = ScriptedBackend::script([
        detail_read(id, &detail),
        (log_request(id, "go", 6, 0, 1), Reply::Fail),
    ]);
    assert_eq!(
        try_render(&failing, &ctx_at(NOW), id, &[]).err(),
        Some(PageError::Backend(QueryError::Unavailable))
    );

    let wrong_shard = ScriptedBackend::script([
        detail_read(id, &detail),
        (
            log_request(id, "go", 6, 0, 1),
            chunk(id, 5, 0, "", false, 10),
        ),
    ]);
    assert_eq!(
        try_render(&wrong_shard, &ctx_at(NOW), id, &[]).err(),
        Some(PageError::Backend(QueryError::Unavailable))
    );

    let wrong_offset = ScriptedBackend::script([
        detail_read(id, &detail),
        probe(id, 6, 1_000_000),
        (
            log_request(id, "go", 6, 737_856, TAIL),
            chunk(id, 6, 0, "", true, 1_000_000),
        ),
    ]);
    assert_eq!(
        try_render(&wrong_offset, &ctx_at(NOW), id, &[]).err(),
        Some(PageError::Backend(QueryError::Unavailable))
    );

    let refused = ScriptedBackend::script([
        detail_read(id, &detail),
        (
            log_request(id, "go", 6, 0, 1),
            Response::Error {
                code: "unknown_id".into(),
                message: "gone".into(),
            }
            .into(),
        ),
    ]);
    assert_eq!(
        try_render(&refused, &ctx_at(NOW), id, &[]).err(),
        Some(PageError::Backend(QueryError::Refused {
            code: "unknown_id".into(),
            message: "gone".into()
        }))
    );
}

#[test]
fn a_large_log_is_read_from_the_last_262144_bytes_and_drops_the_cut_line() {
    let id = "g-t17";
    let detail = fixture(id, |_| {});
    let (page, backend) = render_at(
        NOW,
        id,
        &detail,
        [
            probe(id, 6, 1_000_000),
            tail_read(id, 6, 737_856, "cut mid-li\nfirst whole\nlast\n", 1_000_000),
        ],
        &[],
    );
    backend.assert_calls(&[
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 6, 0, 1),
        log_request(id, "go", 6, 737_856, 262_144),
    ]);
    assert_eq!(log_body(&region(&page, "log")), "first whole\nlast");
}

#[test]
fn a_small_log_is_read_from_offset_zero_and_keeps_its_first_line() {
    let id = "g-t18";
    let detail = fixture(id, |_| {});
    let (page, backend) = render_at(
        NOW,
        id,
        &detail,
        [
            probe(id, 6, 100),
            tail_read(id, 6, 0, "first\nsecond\n", 100),
        ],
        &[],
    );
    backend.assert_calls(&[
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 6, 0, 1),
        log_request(id, "go", 6, 0, 262_144),
    ]);
    assert_eq!(log_body(&region(&page, "log")), "first\nsecond");
}

#[test]
fn an_empty_log_reads_only_the_probe() {
    let id = "g-t19";
    let detail = fixture(id, |_| {});
    let (page, backend) = render_at(NOW, id, &detail, [probe(id, 6, 0)], &[]);
    backend.assert_calls(&[
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 6, 0, 1),
    ]);
    assert_eq!(text(log_body(&region(&page, "log"))), "Log is empty");
}

#[test]
fn a_finished_shard_is_re_read_in_full_each_time() {
    let id = "g-t20";
    let detail = fixture(id, |_| {});
    let backend = ScriptedBackend::script([
        detail_read(id, &detail),
        probe(id, 6, 100),
        tail_read(id, 6, 0, "one\n", 100),
        detail_read(id, &detail),
        probe(id, 6, 100),
        tail_read(id, 6, 0, "one\n", 100),
    ]);
    for _ in 0..2 {
        let page = try_render(&backend, &ctx_at(NOW), id, &[]).unwrap();
        assert_eq!(log_body(&region(&page, "log")), "one");
    }
    backend.assert_calls(&[
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 6, 0, 1),
        log_request(id, "go", 6, 0, TAIL),
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 6, 0, 1),
        log_request(id, "go", 6, 0, TAIL),
    ]);
}

#[test]
fn a_running_shard_continues_from_the_previous_end_offset() {
    let id = "g-t21";
    let detail = fixture(id, |_| {});
    let query = [("step", "go"), ("shard", "5")];
    let backend = ScriptedBackend::script([
        detail_read(id, &detail),
        probe(id, 5, 1_000_000),
        tail_read(id, 5, 737_856, "skip\nalpha\nbeta\n", 1_000_000),
        detail_read(id, &detail),
        (
            log_request(id, "go", 5, 737_872, WINDOW),
            chunk(id, 5, 737_872, "gamma\n", true, 737_878),
        ),
        detail_read(id, &detail),
        (
            log_request(id, "go", 5, 737_878, WINDOW),
            chunk(id, 5, 737_878, "", true, 737_878),
        ),
    ]);
    let ctx = ctx_at(NOW);
    let first = try_render(&backend, &ctx, id, &query).unwrap();
    assert_eq!(log_body(&region(&first, "log")), "alpha\nbeta");
    let second = try_render(&backend, &ctx, id, &query).unwrap();
    assert_eq!(log_body(&region(&second, "log")), "alpha\nbeta\ngamma");
    let third = try_render(&backend, &ctx, id, &query).unwrap();
    assert_eq!(log_body(&region(&third, "log")), "alpha\nbeta\ngamma");
    backend.assert_calls(&[
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 5, 0, 1),
        log_request(id, "go", 5, 737_856, TAIL),
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 5, 737_872, WINDOW),
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 5, 737_878, WINDOW),
    ]);
}

#[test]
fn a_running_shard_whose_log_shrank_starts_over() {
    let id = "g-t22";
    let detail = fixture(id, |_| {});
    let query = [("step", "go"), ("shard", "5")];
    let backend = ScriptedBackend::script([
        detail_read(id, &detail),
        probe(id, 5, 100),
        tail_read(id, 5, 0, "old line\n", 100),
        detail_read(id, &detail),
        (
            log_request(id, "go", 5, 9, WINDOW),
            chunk(id, 5, 9, "", true, 4),
        ),
        probe(id, 5, 30),
        tail_read(id, 5, 0, "new line\n", 30),
    ]);
    let ctx = ctx_at(NOW);
    try_render(&backend, &ctx, id, &query).unwrap();
    let again = try_render(&backend, &ctx, id, &query).unwrap();
    assert_eq!(log_body(&region(&again, "log")), "new line");
    backend.assert_calls(&[
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 5, 0, 1),
        log_request(id, "go", 5, 0, TAIL),
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 5, 9, WINDOW),
        log_request(id, "go", 5, 0, 1),
        log_request(id, "go", 5, 0, TAIL),
    ]);
}

#[test]
fn a_running_shard_idle_for_over_ten_seconds_is_read_again_from_the_tail() {
    let id = "g-t23";
    let detail = fixture(id, |_| {});
    let query = [("step", "go"), ("shard", "5")];
    let backend = ScriptedBackend::script([
        detail_read(id, &detail),
        probe(id, 5, 100),
        tail_read(id, 5, 0, "early\n", 100),
        detail_read(id, &detail),
        probe(id, 5, 200),
        tail_read(id, 5, 0, "later\n", 200),
    ]);
    try_render(&backend, &ctx_at(EARLY), id, &query).unwrap();
    let late = try_render(&backend, &ctx_at("2026-12-11T20:40:11Z"), id, &query).unwrap();
    assert_eq!(log_body(&region(&late, "log")), "later");
    backend.assert_calls(&[
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 5, 0, 1),
        log_request(id, "go", 5, 0, TAIL),
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 5, 0, 1),
        log_request(id, "go", 5, 0, TAIL),
    ]);
}

#[test]
fn a_running_shard_that_finishes_forgets_its_incremental_state() {
    let id = "g-t24";
    let running = fixture(id, |_| {});
    let finished = fixture(id, |value| set_state(value, 5, "passed"));
    let query = [("step", "go"), ("shard", "5")];
    let backend = ScriptedBackend::script([
        detail_read(id, &running),
        probe(id, 5, 100),
        tail_read(id, 5, 0, "a\n", 100),
        detail_read(id, &finished),
        probe(id, 5, 120),
        tail_read(id, 5, 0, "a\nb\n", 120),
        detail_read(id, &running),
        probe(id, 5, 120),
        tail_read(id, 5, 0, "a\nb\n", 120),
    ]);
    let ctx = ctx_at(NOW);
    for _ in 0..3 {
        try_render(&backend, &ctx, id, &query).unwrap();
    }
    backend.assert_calls(&[
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 5, 0, 1),
        log_request(id, "go", 5, 0, TAIL),
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 5, 0, 1),
        log_request(id, "go", 5, 0, TAIL),
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 5, 0, 1),
        log_request(id, "go", 5, 0, TAIL),
    ]);
}

#[test]
fn a_growing_tail_is_capped_at_262144_bytes_on_a_line_boundary() {
    let id = "g-t25";
    let detail = fixture(id, |_| {});
    let query = [("step", "go"), ("shard", "5")];
    let big = "0123456789\n".repeat(30_000);
    let backend = ScriptedBackend::script([
        detail_read(id, &detail),
        probe(id, 5, 6),
        tail_read(id, 5, 0, "first\n", 6),
        detail_read(id, &detail),
        (
            log_request(id, "go", 5, 6, WINDOW),
            chunk(id, 5, 6, &big, true, 330_006),
        ),
    ]);
    let ctx = ctx_at(NOW);
    try_render(&backend, &ctx, id, &query).unwrap();
    let page = try_render(&backend, &ctx, id, &query).unwrap();
    let log = region(&page, "log");
    let body = log_body(&log);
    assert!(body.len() <= 262_144, "{}", body.len());
    assert!(body.len() > 262_144 - 11);
    assert!(body.starts_with("0123456789\n"));
    assert!(body.ends_with("0123456789"));
    assert!(!body.contains("first"));
}

fn lossy_window(bytes_read: u32) -> String {
    format!("\u{FFFD}{}", "x".repeat(bytes_read as usize - 1))
}

#[test]
fn a_continued_read_advances_by_the_bytes_asked_for_not_the_decoded_length() {
    let id = "g-t26";
    let detail = fixture(id, |_| {});
    let query = [("step", "go"), ("shard", "5")];
    let backend = ScriptedBackend::script([
        detail_read(id, &detail),
        probe(id, 5, 6),
        tail_read(id, 5, 0, "first\n", 6),
        detail_read(id, &detail),
        (
            log_request(id, "go", 5, 6, WINDOW),
            chunk(id, 5, 6, &lossy_window(WINDOW), false, 2_000_000),
        ),
        detail_read(id, &detail),
        (
            log_request(id, "go", 5, 6 + u64::from(WINDOW), WINDOW),
            chunk(
                id,
                5,
                6 + u64::from(WINDOW),
                "tail\n",
                true,
                6 + u64::from(WINDOW) + 5,
            ),
        ),
    ]);
    let ctx = ctx_at(NOW);
    for _ in 0..3 {
        try_render(&backend, &ctx, id, &query).unwrap();
    }
    backend.assert_calls(&[
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 5, 0, 1),
        log_request(id, "go", 5, 0, TAIL),
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 5, 6, WINDOW),
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 5, 6 + u64::from(WINDOW), WINDOW),
    ]);
}

#[test]
fn a_fresh_read_that_stops_short_of_eof_continues_after_the_bytes_asked_for() {
    let id = "g-t27";
    let detail = fixture(id, |_| {});
    let query = [("step", "go"), ("shard", "5")];
    let backend = ScriptedBackend::script([
        detail_read(id, &detail),
        probe(id, 5, 100),
        (
            log_request(id, "go", 5, 0, TAIL),
            chunk(id, 5, 0, &lossy_window(TAIL), false, 1_000_000),
        ),
        detail_read(id, &detail),
        (
            log_request(id, "go", 5, u64::from(TAIL), WINDOW),
            chunk(id, 5, u64::from(TAIL), "tail\n", true, u64::from(TAIL) + 5),
        ),
    ]);
    let ctx = ctx_at(NOW);
    for _ in 0..2 {
        try_render(&backend, &ctx, id, &query).unwrap();
    }
    backend.assert_calls(&[
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 5, 0, 1),
        log_request(id, "go", 5, 0, TAIL),
        Request::GateDetail { id: id.into() },
        log_request(id, "go", 5, u64::from(TAIL), WINDOW),
    ]);
}

fn list_page(status: airspace_proto::StatusDoc) -> Page {
    let backend: Arc<dyn Backend> = Arc::new(ScriptedBackend::default());
    let snapshot = Snapshot {
        status,
        profiles: profiles_fixture(),
    };
    let ctx = ctx_at(NOW);
    gate::list(&PageRequest {
        backend: &backend,
        snapshot: &snapshot,
        ctx: &ctx,
        params: vec![],
        query: vec![],
    })
    .unwrap()
}

#[test]
fn the_list_shows_running_gates_before_queued_ones() {
    let mut status = status_fixture();
    status.gates.reverse();
    let page = list_page(status);
    assert_eq!(page.tab, Tab::Gates);
    assert_eq!(page.title, "Gates");
    let html = region(&page, "gates");

    let first = html.find(r#"href="/gates/g-7f3a""#).unwrap();
    let second = html.find(r#"href="/gates/g-91c0""#).unwrap();
    let queued = html.find(r#"href="/gates/g-a210""#).unwrap();
    assert!(
        first < second && second < queued,
        "{first} {second} {queued}"
    );
    assert_eq!(html.matches("<li").count(), 3);
    let row = &html[html[..queued].rfind("<li").unwrap()..];
    assert!(row.starts_with(r#"<li class="queued">"#));
    assert!(text(&html[html.find("<h2>").unwrap()..]).starts_with("Gates 3"));
    assert!(row.contains(r#"<time datetime="2026-12-11T14:50:20-06:00" data-tick data-tick-prefix="queued ">queued 1m 40s</time>"#));
    assert!(!html.contains("No gates running"));
}

#[test]
fn the_list_without_gates_says_so_and_links_to_now() {
    let mut status = status_fixture();
    status.gates.clear();
    let html = region(&list_page(status), "gates");
    assert_eq!(text(&html), "No gates runningNow");
    assert!(html.contains(r#"<a href="/">Now</a>"#));
    assert!(!html.contains("<li"));
}

#[test]
fn a_finished_gate_is_not_listed() {
    let mut status = status_fixture();
    status.gates.truncate(1);
    status.gates[0].state = GateState::Finished;
    let html = region(&list_page(status), "gates");
    assert!(html.contains("No gates running"));
}

fn latest_for(status: airspace_proto::StatusDoc) -> String {
    let backend: Arc<dyn Backend> = Arc::new(ScriptedBackend::default());
    let snapshot = Snapshot {
        status,
        profiles: profiles_fixture(),
    };
    let ctx = ctx_at(NOW);
    gate::latest(&PageRequest {
        backend: &backend,
        snapshot: &snapshot,
        ctx: &ctx,
        params: vec![],
        query: vec![],
    })
    .unwrap()
}

#[test]
fn latest_points_at_the_newest_submitted_live_gate() {
    assert_eq!(latest_for(status_fixture()), "/gates/g-a210");

    let mut reversed = status_fixture();
    reversed.gates.reverse();
    assert_eq!(latest_for(reversed), "/gates/g-a210");

    let mut finished = status_fixture();
    finished.gates[2].state = GateState::Finished;
    assert_eq!(latest_for(finished), "/gates/g-7f3a");

    let mut odd = status_fixture();
    odd.gates[2].id = "g a/1".into();
    assert_eq!(latest_for(odd), "/gates/g%20a%2F1");
}

#[test]
fn latest_without_live_gates_is_the_gates_list() {
    let mut status = status_fixture();
    status.gates.clear();
    assert_eq!(latest_for(status), "/gates");
}

fn full_log_run(backend: &ScriptedBackend, params: &[&str]) -> (Result<(), PageError>, Vec<u8>) {
    let shared: Arc<dyn Backend> = Arc::new(backend.clone());
    let snapshot = Snapshot {
        status: status_fixture(),
        profiles: profiles_fixture(),
    };
    let ctx = ctx_at(NOW);
    let mut out = Vec::new();
    let result = gate::full_log(
        &PageRequest {
            backend: &shared,
            snapshot: &snapshot,
            ctx: &ctx,
            params: params.iter().map(|part| (*part).into()).collect(),
            query: vec![],
        },
        &mut out,
    );
    (result, out)
}

#[test]
fn the_full_log_concatenates_chunks_until_eof() {
    let id = "g-91c0";
    let backend = ScriptedBackend::script([
        (
            log_request(id, "go", 6, 0, WINDOW),
            chunk(id, 6, 0, "first chunk|", false, 600_000),
        ),
        (
            log_request(id, "go", 6, 524_288, WINDOW),
            chunk(id, 6, 524_288, "second chunk", true, 600_000),
        ),
    ]);
    let (result, out) = full_log_run(&backend, &[id, "go", "6"]);
    assert_eq!(result, Ok(()));
    assert_eq!(out, b"first chunk|second chunk");
    backend.assert_calls(&[
        log_request(id, "go", 6, 0, WINDOW),
        log_request(id, "go", 6, 524_288, WINDOW),
    ]);
}

#[test]
fn the_full_log_refuses_bad_paths_without_reading() {
    for params in [
        vec!["g-91c0", "go", "0"],
        vec!["g-91c0", "go", "x"],
        vec!["g-91c0", "go", "-1"],
        vec!["g-91c0", "go"],
        vec!["g-91c0", "go", "6", "extra"],
    ] {
        let backend = ScriptedBackend::default();
        let (result, out) = full_log_run(&backend, &params);
        assert_eq!(result, Err(PageError::NotFound), "{params:?}");
        assert_eq!(out, Vec::<u8>::new());
        backend.assert_calls(&[]);
    }
}

#[test]
fn the_full_log_maps_unknown_ids_and_broken_streams() {
    let id = "g-91c0";
    let unknown = ScriptedBackend::script([(
        log_request(id, "go", 6, 0, WINDOW),
        Response::Error {
            code: "unknown_id".into(),
            message: "gone".into(),
        }
        .into(),
    )]);
    assert_eq!(
        full_log_run(&unknown, &[id, "go", "6"]).0,
        Err(PageError::NotFound)
    );

    let stalled = ScriptedBackend::script([(
        log_request(id, "go", 6, 0, WINDOW),
        chunk(id, 6, 0, "", false, 10),
    )]);
    assert_eq!(
        full_log_run(&stalled, &[id, "go", "6"]).0,
        Err(PageError::Backend(QueryError::Unavailable))
    );

    let mismatched = ScriptedBackend::script([(
        log_request(id, "go", 6, 0, WINDOW),
        chunk(id, 5, 0, "x", true, 1),
    )]);
    let (result, out) = full_log_run(&mismatched, &[id, "go", "6"]);
    assert_eq!(result, Err(PageError::Backend(QueryError::Unavailable)));
    assert_eq!(out, Vec::<u8>::new());

    let failed = ScriptedBackend::script([(log_request(id, "go", 6, 0, WINDOW), Reply::Fail)]);
    assert_eq!(
        full_log_run(&failed, &[id, "go", "6"]).0,
        Err(PageError::Backend(QueryError::Unavailable))
    );
}

#[test]
fn the_stylesheet_keeps_the_mocks_760px_container_rule() {
    let css = include_str!("../assets/css/gate.css");
    assert!(css.contains("@container (min-width: 760px)"));
    assert!(!css.contains("@media"));
}
