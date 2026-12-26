use std::fmt;
use std::io;
use std::net::{Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use rustix::io::Errno;
use rustix::net::sockopt::set_socket_linger;

use crate::auth::Sessions;
use crate::backend::Backend;
use crate::http::{Limits, Response, read_request};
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
    /// Refuses an entry of `hosts` that is not a host name or `host:port`.
    pub fn check_hosts(&self) -> Result<(), WebError> {
        match self.hosts.iter().find(|entry| parse_host(entry).is_none()) {
            Some(entry) => Err(WebError::Host(entry.clone())),
            None => Ok(()),
        }
    }
}

fn parse_host(entry: &str) -> Option<(&str, Option<u16>)> {
    let (name, port) = match entry.rsplit_once(':') {
        Some((name, port)) if !port.ends_with(']') => (name, Some(port)),
        _ => (entry, None),
    };
    let port = match port {
        // `u16` parsing alone would take a leading `+`.
        Some(port) if port.bytes().all(|byte| byte.is_ascii_digit()) => {
            Some(port.parse().ok().filter(|&port| port != 0)?)
        }
        Some(_) => return None,
        None => None,
    };
    let valid = match name
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        Some(address) => address.parse::<Ipv6Addr>().is_ok(),
        None => {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-._".contains(&byte))
        }
    };
    valid.then_some((name, port))
}

/// Whether a Host header is one the `hosts` entry accepts.
pub(crate) fn names_host(entry: &str, host: &str) -> bool {
    let Some((name, port)) = parse_host(entry) else {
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

struct Server {
    backend: Arc<dyn Backend>,
    config: WebConfig,
    reach: Reach,
    authorities: Vec<String>,
    limits: Limits,
    sessions: Sessions,
    connections: AtomicUsize,
}

pub fn serve(config: WebConfig, backend: impl Backend) -> Result<WebRunning, WebError> {
    config.check_hosts()?;
    let mut listeners = Vec::new();
    let mut bound = Vec::new();
    for addr in std::iter::once(config.listen).chain(config.lan) {
        let bind_error = |source| WebError::Bind { addr, source };
        let listener = TcpListener::bind(addr).map_err(bind_error)?;
        bound.push(listener.local_addr().map_err(bind_error)?);
        listeners.push(listener);
    }

    let port = bound[0].port();
    let mut authorities = vec![
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
    ];
    authorities.extend(bound.iter().skip(1).map(ToString::to_string));
    let server = Arc::new(Server {
        authorities,
        backend: Arc::new(backend),
        reach: Reach {
            bound: bound.clone(),
            lan_on: config.lan.is_some(),
        },
        sessions: Sessions::new(config.session_absolute_timeout, config.session_idle_timeout),
        config,
        limits: Limits::default(),
        connections: AtomicUsize::new(0),
    });
    let mut ready = Vec::new();
    let mut accepting = Vec::new();
    for listener in listeners {
        let server = server.clone();
        let (start, started) = mpsc::channel();
        let result = thread::Builder::new()
            .name("airspace-http-accept".into())
            .spawn(move || {
                if started.recv().is_ok() {
                    accept_loop(&listener, &server);
                }
            });
        match result {
            Ok(thread) => {
                ready.push(start);
                accepting.push(thread);
            }
            Err(error) => {
                drop(ready);
                for thread in accepting {
                    let _ = thread.join();
                }
                return Err(WebError::Start(error));
            }
        }
    }
    for start in ready {
        let _ = start.send(());
    }
    Ok(WebRunning { bound })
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
    let response = match read_request(&mut stream, &server.limits) {
        Ok(request) => route(
            request,
            &server.backend,
            &server.config,
            &server.reach,
            &server.authorities,
            &server.sessions,
        ),
        Err(error) => Response::text(error.status(), error.to_string()),
    };
    if response.write_to(&mut stream).is_ok() {
        let _ = stream.shutdown(Shutdown::Write);
    } else {
        // A normal close would mark a truncated log as complete.
        let _ = set_socket_linger(&stream, Some(Duration::ZERO));
    }
}
