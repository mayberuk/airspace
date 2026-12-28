use std::fmt;
use std::io;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::Duration;

use airspace_model::parse_dashboard_host;
use rustix::io::Errno;
use rustix::net::sockopt::set_socket_linger;

use crate::auth::Sessions;
use crate::backend::Backend;
use crate::http::{Limits, Response, read_request};
use crate::http_message::drain_rejected_request;
use crate::pages::Reach;
use crate::routes::route;

pub struct WebConfig {
    pub listen: SocketAddr,
    pub lan: Option<SocketAddr>,
    pub config_path: PathBuf,
    pub zone: jiff::tz::TimeZone,
    pub session_absolute_timeout: Duration,
    pub session_idle_timeout: Duration,
    /// `name` or `name:port` values accepted as Host and Origin besides loopback and the listen
    /// addresses.
    pub hosts: Vec<String>,
}

impl WebConfig {
    /// How long the daemon waits before it tries a missing LAN address again.
    pub const LAN_RETRY: Duration = Duration::from_secs(30);

    /// Refuses an entry of `hosts` that is not a host name or `host:port`.
    pub fn check_hosts(&self) -> Result<(), WebError> {
        let mut hosts = self.hosts.iter();
        match hosts.find(|entry| parse_dashboard_host(entry).is_none()) {
            Some(entry) => Err(WebError::Host(entry.clone())),
            None => Ok(()),
        }
    }

    /// Like [`serve`], but tells `report` about a LAN address that could not be bound at the
    /// start: why, again whenever the cause changes, and the address once it is bound. It is
    /// tried again after each `retry_every`.
    pub fn serve_reporting(
        self,
        backend: impl Backend,
        retry_every: Duration,
        mut report: impl FnMut(Result<SocketAddr, WebError>) + Send + 'static,
    ) -> Result<WebRunning, WebError> {
        self.check_hosts()?;
        let (local_listener, local) = bind(self.listen)?;
        let mut lan_listener = None;
        let mut missing = None;
        let mut bound = vec![local];
        if let Some(addr) = self.lan {
            match bind(addr) {
                Ok((listener, lan)) => {
                    bound.push(lan);
                    lan_listener = Some(listener);
                }
                Err(error) => {
                    missing = Some((addr, error.to_string()));
                    report(Err(error));
                }
            }
        }

        let server = Arc::new(Server {
            backend: Arc::new(backend),
            local: Exposure::new(local, None),
            with_lan: bound
                .get(1)
                .map(|&lan| Exposure::new(local, Some(lan)))
                .map_or_else(OnceLock::new, OnceLock::from),
            sessions: Sessions::new(self.session_absolute_timeout, self.session_idle_timeout),
            config: self,
            limits: Limits::default(),
            connections: AtomicUsize::new(0),
        });
        let mut jobs: Vec<Box<dyn FnOnce() + Send>> = Vec::new();
        for listener in std::iter::once(local_listener).chain(lan_listener) {
            let server = server.clone();
            jobs.push(Box::new(move || accept_loop(&listener, &server)));
        }
        if let Some((addr, cause)) = missing {
            jobs.push(Box::new(move || {
                accept_late(addr, cause, retry_every, &server, report);
            }));
        }
        start(jobs)?;
        Ok(WebRunning { bound })
    }
}

/// Whether a Host header is one the `hosts` entry accepts.
pub(crate) fn names_host(entry: &str, host: &str) -> bool {
    let Some((name, port)) = parse_dashboard_host(entry) else {
        return false;
    };
    host.split_at_checked(name.len())
        .is_some_and(|(head, rest)| {
            head.eq_ignore_ascii_case(name)
                && match port {
                    Some(port) => rest.strip_prefix(':') == Some(port.to_string().as_str()),
                    None => matches!(rest, "" | ":80" | ":443"),
                }
        })
}

#[derive(Debug)]
pub struct WebRunning {
    pub bound: Vec<SocketAddr>,
}

#[derive(Debug)]
pub enum WebError {
    Bind { addr: SocketAddr, source: io::Error },
    Start(io::Error),
    Host(String),
}

impl fmt::Display for WebError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Start(source) => write!(formatter, "start dashboard listener: {source}"),
            Self::Bind { addr, source } => write!(formatter, "bind dashboard on {addr}: {source}"),
            Self::Host(entry) => write!(
                formatter,
                "dashboard.hosts: {entry:?} must be a host name or host:port"
            ),
        }
    }
}

impl std::error::Error for WebError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Bind { source, .. } | Self::Start(source) => Some(source),
            Self::Host(_) => None,
        }
    }
}

/// What pages report as reachable and which Host values name the listeners themselves.
struct Exposure {
    reach: Reach,
    authorities: Vec<String>,
}

impl Exposure {
    fn new(local: SocketAddr, lan: Option<SocketAddr>) -> Self {
        let port = local.port();
        let mut authorities = vec![
            format!("127.0.0.1:{port}"),
            format!("localhost:{port}"),
            format!("[::1]:{port}"),
        ];
        authorities.extend(lan.iter().map(ToString::to_string));
        Self {
            reach: Reach {
                bound: std::iter::once(local).chain(lan).collect(),
                lan_on: lan.is_some(),
            },
            authorities,
        }
    }
}

struct Server {
    backend: Arc<dyn Backend>,
    config: WebConfig,
    local: Exposure,
    /// Set once the LAN listener is bound, and takes the place of `local` from then on.
    with_lan: OnceLock<Exposure>,
    limits: Limits,
    sessions: Sessions,
    connections: AtomicUsize,
}

pub fn serve(config: WebConfig, backend: impl Backend) -> Result<WebRunning, WebError> {
    config.serve_reporting(backend, WebConfig::LAN_RETRY, |_| {})
}

fn bind(addr: SocketAddr) -> Result<(TcpListener, SocketAddr), WebError> {
    let bind_error = |source| WebError::Bind { addr, source };
    let listener = TcpListener::bind(addr).map_err(bind_error)?;
    let bound = listener.local_addr().map_err(bind_error)?;
    Ok((listener, bound))
}

/// Runs each job on a thread of its own, or none of them if a thread cannot be started.
fn start(jobs: Vec<Box<dyn FnOnce() + Send>>) -> Result<(), WebError> {
    let mut ready = Vec::new();
    let mut waiting = Vec::new();
    for job in jobs {
        let (start, started) = mpsc::channel();
        let result = thread::Builder::new()
            .name("airspace-http-accept".into())
            .spawn(move || {
                if started.recv().is_ok() {
                    job();
                }
            });
        match result {
            Ok(thread) => {
                ready.push(start);
                waiting.push(thread);
            }
            Err(error) => {
                drop(ready);
                for thread in waiting {
                    let _ = thread.join();
                }
                return Err(WebError::Start(error));
            }
        }
    }
    for start in ready {
        let _ = start.send(());
    }
    Ok(())
}

/// Binds the LAN address once it can be and then serves it.
fn accept_late(
    addr: SocketAddr,
    mut cause: String,
    retry_every: Duration,
    server: &Arc<Server>,
    mut report: impl FnMut(Result<SocketAddr, WebError>),
) {
    loop {
        thread::sleep(retry_every);
        match bind(addr) {
            Ok((listener, lan)) => {
                let local = server.local.reach.bound[0];
                let _ = server.with_lan.set(Exposure::new(local, Some(lan)));
                report(Ok(lan));
                return accept_loop(&listener, server);
            }
            Err(error) => {
                let now = error.to_string();
                if now != cause {
                    cause = now;
                    report(Err(error));
                }
            }
        }
    }
}

struct Connection(Arc<Server>);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::Relaxed);
    }
}

fn accept_loop(listener: &TcpListener, server: &Arc<Server>) {
    for result in listener.incoming() {
        let mut stream = match result {
            Ok(stream) => stream,
            Err(error)
                if matches!(
                    Errno::from_io_error(&error),
                    Some(
                        Errno::INTR
                            | Errno::CONNABORTED
                            | Errno::AGAIN
                            | Errno::MFILE
                            | Errno::NFILE
                            | Errno::NOBUFS
                            | Errno::NOMEM
                            | Errno::NETDOWN
                            | Errno::PROTO
                            | Errno::NOPROTOOPT
                            | Errno::HOSTDOWN
                            | Errno::NONET
                            | Errno::HOSTUNREACH
                            | Errno::OPNOTSUPP
                            | Errno::NETUNREACH
                    )
                ) =>
            {
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(_) => break,
        };
        if stream
            .set_write_timeout(Some(server.limits.write_timeout))
            .is_err()
        {
            continue;
        }

        #[allow(
            deprecated,
            reason = "try_update requires newer Rust than the workspace minimum"
        )]
        let admission =
            server
                .connections
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                    (count < server.limits.connections).then_some(count + 1)
                });
        if admission.is_err() {
            let _ = Response::text(503, "Too many open connections").write_to(&mut stream);
            let _ = stream.shutdown(Shutdown::Write);
            continue;
        }

        let connection = Connection(server.clone());
        let _ = thread::Builder::new()
            .name("airspace-http".into())
            .spawn(move || {
                let server = &connection.0;
                handle(stream, server);
            });
    }
}

fn handle(mut stream: TcpStream, server: &Server) {
    let request = read_request(&mut stream, &server.limits);
    let rejected = request.is_err();
    let exposure = server.with_lan.get().unwrap_or(&server.local);
    let response = match request {
        Ok(request) => route(
            request,
            &server.backend,
            &server.config,
            &exposure.reach,
            &exposure.authorities,
            &server.sessions,
        ),
        Err(error) => Response::text(error.status(), error.to_string()),
    };
    if response.write_to(&mut stream).is_ok() {
        if stream.shutdown(Shutdown::Write).is_ok() && rejected {
            // Closing with unread bytes can reset the connection before the response arrives.
            drain_rejected_request(&mut stream);
        }
    } else {
        // A normal close would mark a truncated log as complete.
        let _ = set_socket_linger(&stream, Some(Duration::ZERO));
    }
}
