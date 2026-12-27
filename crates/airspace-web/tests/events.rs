mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use airspace_proto::{ProfilesDoc, Request, Response, StatusDoc};
use serde_json::{Value, json};
use support::{
    Reply, ScriptedBackend, connect, get, history_fixture, profiles_fixture, run, status_fixture,
};

const HISTORY_REGIONS: [&str; 6] = ["header", "lede", "hourly", "waiting", "slowest", "memory"];

const SAMPLE: &str = "2026-12-11T14:52:00-06:00";
const NEXT: &str = "2026-12-11T14:52:01-06:00";
const LATER: &str = "2026-12-11T14:52:02-06:00";

type Step = (Request, Reply);

fn reading(status: StatusDoc) -> [Step; 2] {
    reading_with_profiles(status, profiles_fixture())
}

fn reading_with_profiles(status: StatusDoc, profiles: ProfilesDoc) -> [Step; 2] {
    [
        (
            Request::Status {},
            Response::Status(Box::new(status)).into(),
        ),
        (Request::ProfileList {}, Response::Profiles(profiles).into()),
    ]
}

fn history_reading(status: StatusDoc) -> Vec<Step> {
    let [status, profiles] = reading(status);
    vec![
        status,
        profiles,
        (
            Request::History { days: 7 },
            Response::History(Box::new(history_fixture())).into(),
        ),
    ]
}

fn finished(id: &str, outcome: &str, wall: u64, shards: &[&[u64]]) -> Step {
    let steps: Vec<_> = shards
        .iter()
        .map(|step| {
            let shards: Vec<_> = step.iter().map(|duration| json!({
            "shard": 1, "of": 1, "serial": false, "units": [], "threads": 1, "attempts": 1,
            "outcome": outcome, "exit_code": 0, "duration_ms": duration, "log": "",
            "peak_bytes": 0, "waits": []
        })).collect();
            json!({"step":"go","outcome":outcome,"needs":[],"wall_ms":1,"shards":shards,"guard":[]})
        })
        .collect();
    let detail = serde_json::from_value(json!({
        "id": id, "repo": "/repo", "gate": "unit", "state": "finished", "outcome": outcome,
        "submitted_at": SAMPLE, "started_at": SAMPLE, "finished_at": NEXT, "seed": 1,
        "steps": [], "shards": [], "lint": [], "proposals": [],
        "result": {
            "proto": 1, "id": id, "repo": "/repo", "gate": "unit", "outcome": outcome,
            "exit_code": 0, "submitted_at": SAMPLE, "finished_at": NEXT, "wall_ms": wall,
            "waited_ms": 0, "steps": steps, "serial_proposals": [], "serial_written": false,
            "lint": [], "resource_interruptions": []
        }
    }))
    .unwrap();
    (
        Request::GateDetail { id: id.into() },
        Response::GateDetail(Box::new(detail)).into(),
    )
}

struct Stream(BufReader<TcpStream>);

impl Stream {
    fn request(addr: SocketAddr, view: &str) -> Self {
        Self::request_with(addr, view, support::TEST_AUTH)
    }

    fn request_with(addr: SocketAddr, view: &str, auth: &str) -> Self {
        let mut socket = connect(addr);
        write!(
            socket,
            "GET /events?view={view} HTTP/1.1\r\nHost: {addr}\r\n{auth}\r\n\r\n"
        )
        .unwrap();
        Self(BufReader::new(socket))
    }

    fn open(addr: SocketAddr, view: &str) -> Self {
        Self::open_with(addr, view, support::TEST_AUTH)
    }

    fn open_with(addr: SocketAddr, view: &str, auth: &str) -> Self {
        let mut stream = Self::request_with(addr, view, auth);
        assert_eq!(stream.line(), "HTTP/1.1 200 OK");
        let mut headers = Vec::new();
        loop {
            let line = stream.line();
            if line.is_empty() {
                break;
            }
            headers.push(line);
        }
        assert!(headers.contains(&"Content-Type: text/event-stream".into()));
        assert!(headers.contains(&"Cache-Control: no-store".into()));
        assert!(headers.contains(&"X-Content-Type-Options: nosniff".into()));
        assert_eq!(stream.line(), "retry: 2000");
        assert_eq!(stream.line(), "");
        stream
    }

    fn line(&mut self) -> String {
        let mut line = String::new();
        assert_ne!(self.0.read_line(&mut line).unwrap(), 0);
        line.trim_end_matches(['\r', '\n']).into()
    }

    fn event(&mut self, name: &str) -> Value {
        let (received, data) = self.next_event();
        assert_eq!(received, name);
        data
    }

    fn next_event(&mut self) -> (String, Value) {
        let event = self.line();
        let name = event.strip_prefix("event: ").unwrap();
        let data = serde_json::from_str(self.line().strip_prefix("data: ").unwrap()).unwrap();
        assert_eq!(self.line(), "");
        (name.into(), data)
    }

    fn silent(&mut self, timeout: Duration) {
        self.0.get_ref().set_read_timeout(Some(timeout)).unwrap();
        let error = self.0.read(&mut [0]).unwrap_err();
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ));
        self.0
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
    }
}

fn ids(frame: &Value) -> Vec<&str> {
    frame["regions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|region| {
            let id = region["id"].as_str().unwrap();
            assert!(
                region["html"]
                    .as_str()
                    .unwrap()
                    .contains(&format!(r#"data-region="{id}""#))
            );
            id
        })
        .collect()
}

#[test]
fn first_reading_is_full_then_only_changed_regions_are_sent() {
    // Running and waiting rows render elapsed time from the wall clock, so a minute rollover
    // between readings would change those regions; this test needs regions that depend only on
    // the reading.
    let mut first = status_fixture();
    first.running.clear();
    first.queued.clear();
    first.gates.clear();
    let mut unchanged = first.clone();
    unchanged.sampled_at = NEXT.into();
    let mut changed = unchanged.clone();
    changed.sampled_at = LATER.into();
    changed.host.name = "new-host".into();
    let script: Vec<_> = reading(first)
        .into_iter()
        .chain(reading(unchanged))
        .chain(reading(changed))
        .collect();
    let expected: Vec<_> = script.iter().map(|(request, _)| request.clone()).collect();
    let backend = ScriptedBackend::script(script);
    let addr = run(&backend);
    let start = Instant::now();
    let mut stream = Stream::open(addr, "%2F");
    let first = stream.event("regions");
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(first["sampled_at"], SAMPLE);
    assert_eq!(
        ids(&first),
        ["header", "running", "waiting", "scope", "lane"]
    );
    assert!(
        first["regions"][0]["html"]
            .as_str()
            .unwrap()
            .contains(">workstation<")
    );
    backend.wait_for_calls(4);
    stream.silent(Duration::from_millis(180));
    let next = stream.event("regions");
    assert!(start.elapsed() >= Duration::from_secs(2));
    assert_eq!(next["sampled_at"], LATER);
    assert_eq!(ids(&next), ["header"]);
    assert!(
        next["regions"][0]["html"]
            .as_str()
            .unwrap()
            .contains(">new-host<")
    );
    backend.assert_calls(&expected);
}

#[test]
fn idle_reading_keeps_the_header_and_exact_empty_regions() {
    let mut idle = status_fixture();
    idle.running.clear();
    idle.queued.clear();
    idle.gates.clear();
    let backend = ScriptedBackend::script(reading(idle));
    let mut stream = Stream::open(run(&backend), "%2F");
    let reading = stream.event("regions");
    assert_eq!(
        ids(&reading),
        ["header", "running", "waiting", "scope", "lane"]
    );
    assert!(
        reading["regions"][0]["html"]
            .as_str()
            .unwrap()
            .contains(">workstation<")
    );
    assert!(
        reading["regions"][0]["html"]
            .as_str()
            .unwrap()
            .contains("Hold new starts")
    );
    assert_eq!(
        reading["regions"][1]["html"],
        r#"<section class="now-main" data-region="running"><div class="empty"><p><b>Nothing running</b>1/32 free</p></div></section>"#
    );
    assert_eq!(
        reading["regions"][2]["html"],
        r#"<section class="now-main" data-region="waiting"></section>"#
    );
    backend.assert_calls(&[Request::Status {}, Request::ProfileList {}]);
}

#[test]
fn disappearing_gates_query_each_id_once_and_report_the_result() {
    let mut gone = status_fixture();
    gone.sampled_at = NEXT.into();
    gone.gates.retain(|gate| gate.id == "g-91c0");
    gone.gates[0].started_at = Some("2026-12-11T14:51:30-06:00".into());
    let mut next = gone.clone();
    next.sampled_at = LATER.into();
    next.host.name = "new-host".into();
    let script: Vec<_> = reading(status_fixture())
        .into_iter()
        .chain(reading(gone))
        .chain([
            finished("g-7f3a", "failed", 182_000, &[]),
            finished(
                "g-a210",
                "passed",
                182_000,
                &[&[100_000, 50_000], &[205_000]],
            ),
        ])
        .chain(reading(next))
        .collect();
    let expected: Vec<_> = script.iter().map(|(request, _)| request.clone()).collect();
    let backend = ScriptedBackend::script(script).with_time(SAMPLE.parse().unwrap());
    let mut stream = Stream::open(run(&backend), "%2Fgates");
    assert_eq!(ids(&stream.event("regions")), ["header", "gates"]);
    let shrunk = stream.event("regions");
    assert_eq!(shrunk["sampled_at"], NEXT);
    assert_eq!(ids(&shrunk), ["gates"]);
    assert!(
        shrunk["regions"][0]["html"]
            .as_str()
            .unwrap()
            .contains(">30s</time>")
    );
    let failed = stream.event("toast");
    let html = failed["html"].as_str().unwrap();
    assert!(html.contains("g-7f3a</code> failed · 3m 02s"));
    assert_eq!(html.matches("width:").count(), 0);
    let passed = stream.event("toast");
    let html = passed["html"].as_str().unwrap();
    assert!(html.contains("g-a210</code> passed · 3m 02s"));
    assert_eq!(html.matches("width:").count(), 2);
    assert!(html.contains(r#"with airspace</span><span class="tr"><i style="width:51.3%""#));
    assert!(
        html.contains(
            r#"one at a time</span><span class="tr"><i class="ghost" style="width:100%""#
        )
    );
    assert!(html.contains(">5m 55s</b>"));
    let following = stream.event("regions");
    assert_eq!(following["sampled_at"], LATER);
    assert_eq!(ids(&following), ["header"]);
    backend.assert_calls(&expected);
}

#[test]
fn logout_during_gate_detail_closes_events_without_a_toast() {
    let mut before = status_fixture();
    before.gates.retain(|gate| gate.id == "g-a210");
    let mut after = before.clone();
    after.gates.clear();
    after.sampled_at = NEXT.into();
    let (request, Reply::Document(detail)) = finished("g-a210", "passed", 182_000, &[]) else {
        panic!("expected gate detail")
    };
    let (release, pending) = mpsc::channel();
    let backend = ScriptedBackend::script(
        reading(before)
            .into_iter()
            .chain(reading(after))
            .chain([(request, Reply::Wait(pending))]),
    );
    let addr = run(&backend);
    let cookie = support::session(addr, support::LOGIN_TOKEN);
    let mut stream = Stream::open_with(addr, "%2Fgates", &format!("Cookie: {cookie}"));
    stream.event("regions");
    stream.event("regions");
    backend.wait_for_calls(5);
    assert_eq!(support::logout(addr, &cookie), 303);
    release
        .send(airspace_proto::Message::Response(detail))
        .unwrap();

    let mut remaining = Vec::new();
    stream.0.read_to_end(&mut remaining).unwrap();
    assert!(
        remaining.is_empty(),
        "the stream emitted a frame after logout"
    );
}

#[test]
fn only_matching_finished_gate_details_produce_toasts() {
    let mut after = status_fixture();
    after.sampled_at = NEXT.into();
    after.gates.clear();
    let following = after.clone();
    let (_, Reply::Document(Response::GateDetail(mut running))) =
        finished("g-7f3a", "passed", 182_000, &[])
    else {
        panic!("expected gate detail")
    };
    running.state = airspace_proto::GateState::Running;
    running.result = None;
    let (_, wrong_id) = finished("different", "passed", 182_000, &[]);
    let script: Vec<_> = reading(status_fixture())
        .into_iter()
        .chain(reading(after))
        .chain([
            (
                Request::GateDetail {
                    id: "g-7f3a".into(),
                },
                Response::GateDetail(running).into(),
            ),
            (
                Request::GateDetail {
                    id: "g-91c0".into(),
                },
                Reply::Fail,
            ),
            (
                Request::GateDetail {
                    id: "g-a210".into(),
                },
                wrong_id,
            ),
        ])
        .chain(reading(following))
        .collect();
    let expected: Vec<_> = script.iter().map(|(request, _)| request.clone()).collect();
    let backend = ScriptedBackend::script(script);
    let mut stream = Stream::open(run(&backend), "%2Fprofiles%2Fgaming");
    let first = stream.event("regions");
    assert_eq!(ids(&first), ["header", "list", "editor", "machine"]);
    assert!(
        first["regions"][2]["html"]
            .as_str()
            .unwrap()
            .contains("<h2>gaming</h2>")
    );
    backend.wait_for_calls(expected.len());
    stream.silent(Duration::from_millis(180));
    backend.assert_calls(&expected);
}

#[test]
fn the_toast_leads_with_the_project_and_gate_before_the_id() {
    let (_, Reply::Document(Response::GateDetail(detail))) =
        finished("g-a210", "passed", 182_000, &[])
    else {
        panic!("expected gate detail")
    };
    let ctx = airspace_web::pages::Ctx {
        now: SAMPLE.parse().unwrap(),
        zone: jiff::tz::TimeZone::UTC,
        reach: airspace_web::pages::Reach {
            bound: vec![],
            lan_on: false,
        },
        config_path: "unused".into(),
        host: None,
    };
    let html = airspace_web::pages::states::gate_finished(&detail, &ctx);
    assert!(
        html.as_str()
            .contains("<p><strong>repo unit <code>g-a210</code> passed · 3m 02s</strong></p>")
    );
}

#[test]
fn passing_comparison_scales_when_wall_wins_and_when_both_are_zero() {
    for (wall, shards, widths, times) in [
        (
            120_000,
            &[&[30_000][..]][..],
            ["100%", "25.0%"],
            ["2m 00s", "30s"],
        ),
        (0, &[][..], ["0.0%", "0.0%"], ["0s", "0s"]),
        (
            u64::MAX,
            &[&[u64::MAX, u64::MAX][..]][..],
            ["50.0%", "100%"],
            ["5124095576030h 25m", "10248191152060h 51m"],
        ),
    ] {
        let (_, Reply::Document(Response::GateDetail(detail))) =
            finished("g-a210", "passed", wall, shards)
        else {
            panic!("expected gate detail")
        };
        let ctx = airspace_web::pages::Ctx {
            now: SAMPLE.parse().unwrap(),
            zone: jiff::tz::TimeZone::UTC,
            reach: airspace_web::pages::Reach {
                bound: vec![],
                lan_on: false,
            },
            config_path: "unused".into(),
            host: None,
        };
        let toast = airspace_web::pages::states::gate_finished(&detail, &ctx);
        let html = toast.as_str();
        let measured: Vec<_> = html
            .split("width:")
            .skip(1)
            .map(|part| part.split('"').next().unwrap())
            .collect();
        assert_eq!(measured, widths);
        let durations: Vec<_> = html
            .split("<b>")
            .skip(1)
            .map(|part| part.split("</b>").next().unwrap())
            .collect();
        assert_eq!(durations, times);
    }
}

#[test]
fn contact_loss_reports_last_good_sample_once_then_recovers_all_regions() {
    let mut unseen = status_fixture();
    unseen.sampled_at = NEXT.into();
    let mut good = status_fixture();
    good.sampled_at = LATER.into();
    let script: Vec<_> = history_reading(status_fixture())
        .into_iter()
        .chain(history_reading(unseen))
        .chain([
            (Request::Status {}, Reply::Fail),
            (Request::Status {}, Reply::Closed),
        ])
        .chain(history_reading(good))
        .collect();
    let expected: Vec<_> = script.iter().map(|(request, _)| request.clone()).collect();
    let backend = ScriptedBackend::script(script);
    let mut stream = Stream::open(run(&backend), "%2Fhistory");
    assert_eq!(ids(&stream.event("regions")), HISTORY_REGIONS);
    assert_eq!(
        stream.event("contact"),
        json!({"state":"lost","since":NEXT})
    );
    backend.wait_for_calls(8);
    stream.silent(Duration::from_millis(180));
    assert_eq!(stream.event("contact"), json!({"state":"ok","since":LATER}));
    let recovered = stream.event("regions");
    assert_eq!(recovered["sampled_at"], LATER);
    assert_eq!(ids(&recovered), HISTORY_REGIONS);
    backend.assert_calls(&expected);
}

#[test]
fn a_missing_profile_does_not_report_lost_contact() {
    let mut missing = status_fixture();
    missing.sampled_at = NEXT.into();
    let mut without_gaming = profiles_fixture();
    without_gaming
        .profiles
        .retain(|profile| profile.name != "gaming");
    let mut restored = status_fixture();
    restored.sampled_at = LATER.into();
    restored.host.name = "new-host".into();
    let backend = ScriptedBackend::script(
        reading(status_fixture())
            .into_iter()
            .chain(reading_with_profiles(missing, without_gaming))
            .chain(reading(restored)),
    );
    let mut stream = Stream::open(run(&backend), "%2Fprofiles%2Fgaming");
    let first = stream.event("regions");
    assert_eq!(first["sampled_at"], SAMPLE);
    assert_eq!(ids(&first), ["header", "list", "editor", "machine"]);

    loop {
        let (name, data) = stream.next_event();
        assert!(
            name != "contact" || data["state"] != "lost",
            "the daemon answered every read, but the stream reported {data}"
        );
        if name == "regions" && data["sampled_at"] == LATER {
            assert!(ids(&data).contains(&"header"));
            break;
        }
    }
}

#[test]
fn missing_or_non_page_views_are_rejected_without_dispatch() {
    let backend = ScriptedBackend::default();
    let addr = run(&backend);
    for path in [
        "/events",
        "/events?view=",
        "/events?view=%2Funknown",
        "/events?view=%2Fgates%2Flatest",
        "/events?view=%2Fgates%2Fg-91c0%2Flog%2Fgo%2F1",
        "/events?view=%2Fevents",
        "/events?view=%2F&view=%2Fhistory",
    ] {
        let response = get(addr, path);
        assert_eq!(response.status, 404, "{path}");
        assert!(response.text().contains("<strong>Not found</strong>"));
    }
    backend.assert_calls(&[]);
}

#[test]
fn seventeenth_stream_is_refused_and_dead_streams_release_their_slots() {
    use rustix::net::sockopt::set_socket_linger;

    let (addr, mut streams) = saturated_event_streams();
    let stream = streams.pop().unwrap();
    set_socket_linger(stream.0.get_ref(), Some(Duration::ZERO)).unwrap();
    drop(stream);
    wait_for_event_slot(addr, Duration::from_secs(18));

    streams[0]
        .0
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    assert_eq!(streams[0].line(), ": keep-alive");
    assert_eq!(streams[0].line(), "");
}

#[test]
fn normally_closed_event_stream_releases_its_slot_before_keep_alive() {
    let (addr, mut streams) = saturated_event_streams();
    drop(streams.pop().unwrap());
    wait_for_event_slot(addr, Duration::from_secs(3));
}

fn saturated_event_streams() -> (SocketAddr, Vec<Stream>) {
    struct Offline;
    impl airspace_web::Backend for Offline {
        fn dashboard_token_matches(&self, token: &str) -> bool {
            token == support::TEST_TOKEN
        }

        fn dispatch(
            &self,
            caller: airspace_server::Caller,
            request: airspace_proto::Message,
        ) -> Result<std::sync::mpsc::Receiver<airspace_proto::Message>, airspace_server::ServeError>
        {
            assert!(caller == airspace_server::Caller::Remote { token: None });
            assert_eq!(
                request,
                airspace_proto::Message::Request(Request::Status {})
            );
            Err(airspace_server::ServeError::EngineStopped)
        }
    }
    let addr = airspace_web::serve(support::config(), Offline)
        .unwrap()
        .bound[0];
    let mut streams: Vec<_> = (0..16).map(|_| Stream::open(addr, "%2F")).collect();
    for stream in &mut streams {
        assert_eq!(stream.event("contact")["state"], "lost");
    }
    let response = get(addr, "/events?view=%2F");
    assert_eq!(response.status, 503);
    assert_eq!(response.text(), "Too many open event streams");
    (addr, streams)
}

fn wait_for_event_slot(addr: SocketAddr, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let status = Stream::request(addr, "%2F").line();
        if status == "HTTP/1.1 200 OK" {
            break;
        }
        assert_eq!(status, "HTTP/1.1 503 Service Unavailable");
        assert!(
            Instant::now() < deadline,
            "event slot was not released within {timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}
