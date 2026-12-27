use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use airspace_store::token::{mint_token, secret_eq};

use crate::backend::Backend;
use crate::http::{Request, Response};
use crate::pages::shell;

const COOKIE: &str = "airspace_session";
const SESSION_LIMIT: usize = 64;

#[derive(Clone)]
pub(crate) struct Sessions {
    absolute_timeout: Duration,
    idle_timeout: Duration,
    table: Arc<Mutex<SessionTable>>,
}

#[derive(Default)]
struct SessionTable {
    token: Arc<str>,
    sessions: VecDeque<Session>,
}

struct Session {
    id: String,
    created: Instant,
    last_used: Instant,
}

impl SessionTable {
    fn find(&self, id: &str) -> Option<usize> {
        let mut found = None;
        for (index, session) in self.sessions.iter().enumerate() {
            let matches = secret_eq(session.id.as_bytes(), id.as_bytes());
            found = matches.then_some(index).or(found);
        }
        found
    }
}

impl Sessions {
    pub(crate) fn new(absolute_timeout: Duration, idle_timeout: Duration) -> Self {
        Self {
            absolute_timeout,
            idle_timeout,
            table: Arc::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, SessionTable> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn prune(&self, table: &mut SessionTable, now: Instant) {
        table.sessions.retain(|session| {
            now.duration_since(session.created) < self.absolute_timeout
                && now.duration_since(session.last_used) < self.idle_timeout
        });
    }

    fn create(&self, backend: &dyn Backend, token: &str, secure: &str) -> Response<'static> {
        let mut table = loop {
            let previous = Arc::clone(&self.lock().token);
            if !backend.dashboard_token_matches(token) {
                return Response::html(401, shell::login(true));
            }
            let table = self.lock();
            if Arc::ptr_eq(&previous, &table.token) {
                break table;
            }
        };

        if !secret_eq(table.token.as_bytes(), token.as_bytes()) {
            table.sessions.clear();
            table.token = Arc::from(token);
        }
        let now = Instant::now();
        self.prune(&mut table, now);
        let id = loop {
            let Ok(id) = mint_token() else {
                return Response::text(503, "Cannot create a dashboard session");
            };
            if !secret_eq(id.as_bytes(), token.as_bytes()) && table.find(&id).is_none() {
                break id;
            }
        };
        if table.sessions.len() == SESSION_LIMIT {
            table.sessions.pop_front();
        }
        let cookie = format!("{COOKIE}={id}; Path=/; HttpOnly; SameSite=Strict{secure}");
        table.sessions.push_back(Session {
            id,
            created: now,
            last_used: now,
        });
        Response::redirect_with_cookie(cookie)
    }

    pub(crate) fn token(&self, backend: &dyn Backend, id: &str, refresh: bool) -> Option<Arc<str>> {
        let token = {
            let table = self.lock();
            table.find(id)?;
            Arc::clone(&table.token)
        };
        let matches = backend.dashboard_token_matches(&token);

        let mut table = self.lock();
        if !Arc::ptr_eq(&token, &table.token) {
            return None;
        }
        if !matches {
            *table = SessionTable::default();
            return None;
        }
        let now = Instant::now();
        let session = self.live_session(&mut table, id, now)?;
        if refresh {
            session.last_used = now;
        }
        Some(token)
    }

    pub(crate) fn touch(&self, id: &str) {
        let mut table = self.lock();
        let now = Instant::now();
        if let Some(session) = self.live_session(&mut table, id, now) {
            session.last_used = now;
        }
    }

    fn live_session<'a>(
        &self,
        table: &'a mut SessionTable,
        id: &str,
        now: Instant,
    ) -> Option<&'a mut Session> {
        let index = table.find(id)?;
        let session = &table.sessions[index];
        if now.duration_since(session.created) >= self.absolute_timeout
            || now.duration_since(session.last_used) >= self.idle_timeout
        {
            table.sessions.remove(index);
            return None;
        }
        table.sessions.get_mut(index)
    }

    pub(crate) fn logout(&self, request: &Request, host: &str) -> Response<'static> {
        if !same_origin(request, host) {
            return Response::text(403, "The request came from another site");
        }
        if let Some(id) = cookie(request) {
            let mut table = self.lock();
            if let Some(index) = table.find(id) {
                table.sessions.remove(index);
            }
        }
        let secure = secure_attribute(request);
        Response::redirect_with_cookie(format!(
            "{COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0{secure}"
        ))
    }
}

pub(crate) struct Access<'a> {
    backend: &'a dyn Backend,
    sessions: &'a Sessions,
    credential: Credential,
}

enum Credential {
    Bearer(String),
    Session(String),
}

impl<'a> Access<'a> {
    pub(crate) fn new(
        request: &Request,
        backend: &'a dyn Backend,
        sessions: &'a Sessions,
    ) -> Option<Self> {
        let credential = if let Some(token) = bearer(request) {
            Credential::Bearer(token.to_owned())
        } else {
            Credential::Session(cookie(request)?.to_owned())
        };
        let access = Self {
            backend,
            sessions,
            credential,
        };
        access.valid().then_some(access)
    }

    pub(crate) fn valid(&self) -> bool {
        self.check(false)
    }

    pub(crate) fn check(&self, refresh: bool) -> bool {
        match &self.credential {
            Credential::Bearer(token) => self.backend.dashboard_token_matches(token),
            Credential::Session(id) => self.sessions.token(self.backend, id, refresh).is_some(),
        }
    }
}

pub(crate) fn bearer(request: &Request) -> Option<&str> {
    let (scheme, token) = request.header("authorization")?.trim().split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

pub(crate) fn cookie(request: &Request) -> Option<&str> {
    request.header("cookie")?.split(';').find_map(|pair| {
        let (name, value) = pair.trim().split_once('=')?;
        (name == COOKIE).then_some(value)
    })
}

/// `trusted_host` is the request's Host. `//host` stands for a listed one, behind a proxy that may
/// end TLS, so only it accepts an `https://` Origin.
pub(crate) fn same_origin(request: &Request, trusted_host: &str) -> bool {
    let Some(origin) = request.header("origin") else {
        return false;
    };
    let listed = trusted_host.strip_prefix("//");
    let host = listed.unwrap_or(trusted_host);
    if let Some(authority) = origin.strip_prefix("http://") {
        return same_authority(authority, host);
    }
    listed.is_some()
        && origin
            .strip_prefix("https://")
            .is_some_and(|authority| same_without_port(authority, host, ":443"))
}

fn secure_attribute(request: &Request) -> &'static str {
    let https = request
        .header("origin")
        .is_some_and(|origin| origin.starts_with("https://"));
    if https { "; Secure" } else { "" }
}

pub(crate) fn same_authority(left: &str, right: &str) -> bool {
    same_without_port(left, right, ":80")
}

fn same_without_port(left: &str, right: &str, default_port: &str) -> bool {
    let strip = |authority| {
        str::strip_suffix(authority, default_port)
            .filter(|host| !host.contains(':') || (host.starts_with('[') && host.ends_with(']')))
            .unwrap_or(authority)
    };
    strip(left).eq_ignore_ascii_case(strip(right))
}

pub(crate) fn login(
    request: &Request,
    backend: &dyn Backend,
    sessions: &Sessions,
    trusted_host: &str,
) -> Response<'static> {
    if !same_origin(request, trusted_host) {
        return Response::text(403, "The request came from another site");
    }
    let form = request.header("content-type").unwrap_or_default();
    if !form.eq_ignore_ascii_case("application/x-www-form-urlencoded") {
        return Response::text(415, "Expected a login form");
    }
    let token = std::str::from_utf8(&request.body)
        .ok()
        .and_then(|body| body.strip_prefix("token="))
        .filter(|token| {
            token.len() == 64
                && token
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        });
    token.map_or_else(
        || Response::html(401, shell::login(true)),
        |token| sessions.create(backend, token, secure_attribute(request)),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, mpsc};

    use airspace_proto::Message;
    use airspace_server::{Caller, ServeError};

    use super::*;
    use crate::http::IncomingRequest;
    use crate::pages::Reach;
    use crate::routes::route;
    use crate::server::WebConfig;

    struct TokenReader;

    impl Backend for TokenReader {
        fn dashboard_token_matches(&self, _: &str) -> bool {
            true
        }

        fn dispatch(&self, _: Caller, _: Message) -> Result<mpsc::Receiver<Message>, ServeError> {
            panic!("a missing route must not query the daemon");
        }
    }

    #[test]
    fn a_missing_route_does_not_extend_session_idle_expiry() {
        let config = WebConfig {
            listen: "127.0.0.1:80".parse().unwrap(),
            lan: None,
            session_absolute_timeout: Duration::from_secs(7200),
            session_idle_timeout: Duration::from_secs(3600),
            config_path: "unused".into(),
            hosts: Vec::new(),
            zone: jiff::tz::TimeZone::UTC,
        };
        let reach = Reach {
            bound: vec![config.listen],
            lan_on: false,
        };
        let backend: Arc<dyn Backend> = Arc::new(TokenReader);
        let sessions = Sessions::new(config.session_absolute_timeout, config.session_idle_timeout);
        sessions.create(backend.as_ref(), "synthetic bearer", "");
        let (cookie, idle_since) = {
            let mut table = sessions.table.lock().unwrap();
            let session = table.sessions.front_mut().unwrap();
            session.last_used -= Duration::from_secs(3500);
            (format!("{COOKIE}={}", session.id), session.last_used)
        };
        let request = Request {
            method: "GET".into(),
            path: "/missing".into(),
            query: vec![],
            headers: vec![
                ("host".into(), b"localhost".to_vec()),
                ("cookie".into(), cookie.into_bytes()),
            ],
            body: vec![],
        };
        let mut wire = Vec::new();
        route(
            IncomingRequest {
                request,
                event_peer: None,
            },
            &backend,
            &config,
            &reach,
            &["localhost".into()],
            &sessions,
        )
        .write_to(&mut wire)
        .unwrap();

        assert!(wire.starts_with(b"HTTP/1.1 404 "));
        let table = sessions.table.lock().unwrap();
        assert_eq!(table.sessions.front().unwrap().last_used, idle_since);
    }
}
