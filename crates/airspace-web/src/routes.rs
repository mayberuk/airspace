use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use airspace_proto::{Message, Request as DaemonRequest, Response as DaemonResponse};

use crate::backend::{Backend, QueryError, query};
use crate::http::{IncomingRequest, Request, Response};
use crate::pages::{
    Ctx, Page, PageError, PageRequest, Reach, Snapshot, gate, history, now, profiles, shell, states,
};
use crate::server::{WebConfig, names_host};
use crate::{api, assets, auth, events};

pub(crate) type Render = fn(&PageRequest<'_>) -> Result<Page, PageError>;

enum View {
    Page(Render),
    Latest,
    FullLog,
}

fn view(path: &str) -> Option<(View, Vec<String>)> {
    let (view, params): (_, &[_]) = match path.split('/').collect::<Vec<_>>().as_slice() {
        ["", ""] => (View::Page(now::render), &[]),
        ["", "gates"] => (View::Page(gate::list), &[]),
        ["", "gates", "latest"] => (View::Latest, &[]),
        ["", "gates", id] if !id.is_empty() => (View::Page(gate::render), &[*id]),
        ["", "gates", id, "log", step, shard]
            if !id.is_empty() && !step.is_empty() && gate::shard_number(shard).is_some() =>
        {
            (View::FullLog, &[*id, *step, *shard])
        }
        ["", "profiles"] => (View::Page(profiles::render), &[]),
        ["", "profiles", name] if !name.is_empty() => (View::Page(profiles::render), &[*name]),
        ["", "history"] => (View::Page(history::render), &[]),
        _ => return None,
    };
    Some((view, params.iter().map(|param| (*param).into()).collect()))
}

pub(crate) fn read_snapshot(backend: &Arc<dyn Backend>) -> Result<Snapshot, QueryError> {
    let Message::Response(DaemonResponse::Status(status)) =
        query(backend, Message::Request(DaemonRequest::Status {}))?
    else {
        return Err(QueryError::Unavailable);
    };
    let Message::Response(DaemonResponse::Profiles(profiles)) =
        query(backend, Message::Request(DaemonRequest::ProfileList {}))?
    else {
        return Err(QueryError::Unavailable);
    };
    Ok(Snapshot {
        status: *status,
        profiles,
    })
}

/// The host `auth::same_origin` compares against. A listed host is marked `//host` so that it also
/// takes `https://`; no listed entry holds a `/`, so a client cannot send the mark itself.
fn trusted_host(host: &str, authorities: &[String], listed: &[String]) -> Option<String> {
    if authorities
        .iter()
        .any(|authority| auth::same_authority(host, authority))
    {
        return Some(host.to_owned());
    }
    listed
        .iter()
        .any(|entry| names_host(entry, host))
        .then(|| format!("//{host}"))
}

pub(crate) fn route<'a>(
    incoming: IncomingRequest,
    backend: &'a Arc<dyn Backend>,
    config: &WebConfig,
    reach: &Reach,
    authorities: &[String],
    sessions: &'a auth::Sessions,
) -> Response<'a> {
    let IncomingRequest {
        request,
        event_peer,
    } = incoming;
    let Some((host, trusted)) = request.header("host").and_then(|host| {
        trusted_host(host, authorities, &config.hosts).map(|trusted| (host, trusted))
    }) else {
        return Response::text(421, "Unrecognized dashboard host");
    };
    let not_found = || Response::html(404, states::not_found(&request.path));
    if request.method == "POST" {
        if request.path == "/login" {
            return auth::login(&request, backend.as_ref(), sessions, &trusted);
        }
        if request.path == "/logout" {
            return sessions.logout(&request, &trusted);
        }
        if request.path.starts_with("/api/") {
            return api::handle(&request, backend, sessions, &trusted);
        }
    }
    if request.method != "GET" {
        return not_found();
    }
    if let Some(asset) = assets::get(&request.path) {
        return asset;
    }
    let ctx = Ctx {
        now: backend.dashboard_now(),
        zone: config.zone.clone(),
        reach: reach.clone(),
        config_path: config.config_path.clone(),
        host: Some(host.to_owned()),
    };
    if request.path == "/events" {
        let mut paths = request.query.iter().filter(|(key, _)| key == "view");
        let Some((_, path)) = paths.next().filter(|_| paths.next().is_none()) else {
            return not_found();
        };
        let Some((View::Page(render), params)) = view(path) else {
            return Response::html(404, states::not_found(path));
        };
        let Some(access) = auth::Access::new(&request, backend.as_ref(), sessions) else {
            return Response::text(401, "Dashboard token required");
        };
        let Some(peer) = event_peer else {
            return Response::text(503, "Event stream unavailable");
        };
        let query = request
            .query
            .into_iter()
            .filter(|(key, _)| key != "view")
            .collect();
        return events::response(backend, ctx, render, params, query, (peer, access));
    }
    let Some((view, params)) = view(&request.path) else {
        return not_found();
    };

    let Some(access) = auth::Access::new(&request, backend.as_ref(), sessions) else {
        return match view {
            View::FullLog => Response::text(401, "Dashboard token required"),
            _ => Response::html(401, shell::login(false)),
        };
    };

    let snapshot = if request.path.split('/').nth(1) == Some("profiles") {
        let (send, reading) = mpsc::channel();
        let read_backend = Arc::clone(backend);
        let _ = thread::Builder::new()
            .name("airspace-http-profiles".into())
            .spawn(move || {
                let _ = send.send(read_snapshot(&read_backend));
            });
        // Let quick reads keep their HTTP status and avoid flashing the loading message.
        match reading.recv_timeout(Duration::from_millis(250)) {
            Ok(snapshot) => snapshot,
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(QueryError::Unavailable),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return stream_profiles(request, backend, ctx, params, reading, access);
            }
        }
    } else {
        read_snapshot(backend)
    };
    page_response(request, backend, ctx, &view, params, snapshot, access)
}

fn stream_profiles<'a>(
    request: Request,
    backend: &'a Arc<dyn Backend>,
    ctx: Ctx,
    params: Vec<String>,
    reading: mpsc::Receiver<Result<Snapshot, QueryError>>,
    access: auth::Access<'a>,
) -> Response<'a> {
    if !access.valid() {
        return Response::html(401, shell::login(false));
    }
    Response::stream("text/html; charset=utf-8", move |writer| {
        writeln!(writer, "{}", shell::profiles_loading())?;
        writer.flush()?;

        let path = request.path;
        let body = reading
            .recv()
            .ok()
            .and_then(Result::ok)
            .and_then(|snapshot| {
                let page = profiles::render(&PageRequest {
                    backend,
                    snapshot: &snapshot,
                    ctx: &ctx,
                    params,
                    query: request.query,
                });
                match page {
                    Ok(page) => Some((shell::page_body(&page, &snapshot, &ctx), true)),
                    Err(PageError::NotFound) => Some((shell::not_found_body(&path), false)),
                    Err(_) => None,
                }
            });

        let refresh = body.as_ref().is_some_and(|(_, refresh)| *refresh);
        let body = if access.check(refresh) {
            body.map_or_else(|| shell::offline_body(&ctx), |(body, _)| body)
        } else {
            shell::login_body(false)
        };
        write!(writer, "{body}</body></html>")
    })
}

fn page_response<'a>(
    request: Request,
    backend: &'a Arc<dyn Backend>,
    ctx: Ctx,
    view: &View,
    params: Vec<String>,
    snapshot: Result<Snapshot, QueryError>,
    access: auth::Access<'a>,
) -> Response<'a> {
    let path = request.path;
    let snapshot = match snapshot {
        Ok(snapshot) => snapshot,
        Err(error) => {
            return page_error(&error.into(), &ctx, &path)
                .before_write(move || (!access.valid()).then(session_expired));
        }
    };

    let query = request.query;
    if let View::FullLog = view {
        return Response::try_stream("text/plain; charset=utf-8", move |writer| {
            let page_request = PageRequest {
                backend,
                snapshot: &snapshot,
                ctx: &ctx,
                params,
                query,
            };
            gate::stream_log(&page_request, writer, |refresh| access.check(refresh))
                .map_err(|error| page_error(&error, &ctx, &path))
        });
    }

    let page_request = PageRequest {
        backend,
        snapshot: &snapshot,
        ctx: &ctx,
        params,
        query,
    };
    let response = match view {
        View::Page(render) => render(&page_request)
            .map(|page| Response::html(200, shell::document(&page, &snapshot, &ctx))),
        View::Latest => gate::latest(&page_request).map(Response::redirect),
        View::FullLog => unreachable!(),
    };
    let refresh = response.is_ok();
    response
        .unwrap_or_else(|error| page_error(&error, &ctx, &path))
        .before_write(move || (!access.check(refresh)).then(session_expired))
}

fn session_expired() -> Response<'static> {
    Response::text(401, "Dashboard session expired or revoked")
}

fn page_error(error: &PageError, ctx: &Ctx, path: &str) -> Response<'static> {
    match error {
        PageError::Unauthorized => session_expired(),
        PageError::NotFound => Response::html(404, states::not_found(path)),
        PageError::Backend(QueryError::Refused { code, message })
            if code == "engine_busy" && path == "/history" =>
        {
            Response::text(503, message.as_bytes().to_vec())
        }
        PageError::Backend(_) => Response::html(503, states::lost_contact(ctx, None)),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    struct Unavailable;

    impl Backend for Unavailable {
        fn dispatch(
            &self,
            _: airspace_server::Caller,
            _: Message,
        ) -> Result<std::sync::mpsc::Receiver<Message>, airspace_server::ServeError> {
            Err(airspace_server::ServeError::EngineStopped)
        }
    }

    #[test]
    fn omitted_http_port_matches_port_eighty_in_host_and_origin() {
        let config = WebConfig {
            listen: "127.0.0.1:80".parse().unwrap(),
            lan: None,
            session_absolute_timeout: Duration::from_secs(12 * 3600),
            session_idle_timeout: Duration::from_secs(3600),
            config_path: "unused".into(),
            hosts: vec!["localhost:80".into()],
            zone: jiff::tz::TimeZone::UTC,
        };
        let reach = Reach {
            bound: vec![config.listen],
            lan_on: false,
        };
        let backend: Arc<dyn Backend> = Arc::new(Unavailable);
        let sessions =
            auth::Sessions::new(config.session_absolute_timeout, config.session_idle_timeout);
        for (host, origin, port, expected) in [
            ("localhost", "http://localhost:80", 80, 415),
            ("localhost:80", "http://localhost", 80, 415),
            ("localhost", "http://localhost", 7461, 421),
            ("localhost:7461:80", "http://localhost:7461", 7461, 421),
            ("localhost:7461", "http://localhost:7461:80", 7461, 403),
            // Loopback keeps its own rule even when it is also listed.
            ("localhost:80", "https://localhost:80", 80, 403),
        ] {
            let incoming = IncomingRequest {
                request: Request {
                    method: "POST".into(),
                    path: "/login".into(),
                    query: vec![],
                    headers: vec![
                        ("host".into(), host.as_bytes().to_vec()),
                        ("origin".into(), origin.as_bytes().to_vec()),
                    ],
                    body: vec![],
                },
                event_peer: None,
            };
            let response = route(
                incoming,
                &backend,
                &config,
                &reach,
                &[format!("localhost:{port}")],
                &sessions,
            );
            let mut wire = Vec::new();
            response.write_to(&mut wire).unwrap();
            let status: u16 = std::str::from_utf8(&wire)
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            assert_eq!(status, expected);
        }
    }
}
