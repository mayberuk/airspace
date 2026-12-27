use std::borrow::Cow;
use std::fmt::{self, Write as _};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use crate::html::Html;

const SECURITY_HEADERS: &str = concat!(
    "Content-Security-Policy: default-src 'none'; script-src 'self'; ",
    "style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; ",
    "connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'\r\n",
    "X-Content-Type-Options: nosniff\r\n",
    "Referrer-Policy: same-origin\r\n",
    "X-Frame-Options: DENY\r\n",
);
const MAX_HEADER_FIELDS: usize = 64;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub header_bytes: usize,
    pub header_fields: usize,
    pub body_bytes: usize,
    pub read_timeout: Duration,
    pub write_timeout: Duration,
    pub connections: usize,
    pub event_streams: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            header_bytes: 16 * 1024,
            header_fields: MAX_HEADER_FIELDS,
            body_bytes: 64 * 1024,
            read_timeout: Duration::from_secs(10),
            write_timeout: Duration::from_secs(10),
            connections: 64,
            event_streams: 16,
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, Vec<u8>)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(field, _)| field.eq_ignore_ascii_case(name))
            .and_then(|(_, value)| std::str::from_utf8(value).ok())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HttpError {
    BadRequest,
    RequestTimeout,
    LengthRequired,
    BodyTooLarge,
    HeadersTooLarge,
}

impl HttpError {
    pub fn status(self) -> u16 {
        match self {
            Self::BadRequest => 400,
            Self::RequestTimeout => 408,
            Self::LengthRequired => 411,
            Self::BodyTooLarge => 413,
            Self::HeadersTooLarge => 431,
        }
    }
}

pub fn read_request(stream: &mut TcpStream, limits: &Limits) -> Result<Request, HttpError> {
    let deadline = Instant::now() + limits.read_timeout;
    let mut buffer = Vec::new();
    let (head, body_len, mut request) = loop {
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADER_FIELDS];
        let mut parsed =
            httparse::Request::new(&mut headers[..limits.header_fields.min(MAX_HEADER_FIELDS)]);
        match parsed.parse(&buffer) {
            Ok(httparse::Status::Complete(head)) => {
                let request = request_head(&parsed)?;
                let body_len = content_length(parsed.headers, limits.body_bytes)?;
                break (head, body_len, request);
            }
            Ok(httparse::Status::Partial) => {}
            Err(httparse::Error::TooManyHeaders) => return Err(HttpError::HeadersTooLarge),
            Err(_) => return Err(HttpError::BadRequest),
        }

        let remaining = limits.header_bytes - buffer.len();
        if remaining == 0 {
            return Err(HttpError::HeadersTooLarge);
        }
        let mut chunk = [0; 4096];
        let read_len = remaining.min(chunk.len());
        let read = read_from(stream, &mut chunk[..read_len], deadline)?;
        buffer.extend_from_slice(&chunk[..read]);
    };

    let buffered = (buffer.len() - head).min(body_len);
    request.body = vec![0; body_len];
    request.body[..buffered].copy_from_slice(&buffer[head..head + buffered]);
    let mut received = buffered;
    while received < body_len {
        received += read_from(stream, &mut request.body[received..], deadline)?;
    }
    Ok(request)
}

fn read_from(
    stream: &mut TcpStream,
    buffer: &mut [u8],
    deadline: Instant,
) -> Result<usize, HttpError> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(HttpError::RequestTimeout);
        }
        stream
            .set_read_timeout(Some(left))
            .map_err(|_| HttpError::BadRequest)?;
        match stream.read(buffer) {
            Ok(0) => return Err(HttpError::BadRequest),
            Ok(read) => return Ok(read),
            Err(error) => match error.kind() {
                io::ErrorKind::Interrupted => {}
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                    return Err(HttpError::RequestTimeout);
                }
                _ => return Err(HttpError::BadRequest),
            },
        }
    }
}

pub(crate) fn drain_rejected_request(stream: &mut TcpStream) {
    let deadline = Instant::now() + Duration::from_millis(100);
    let mut remaining = 128 * 1024;
    let mut buffer = [0; 4096];
    while remaining > 0 {
        let limit = remaining.min(buffer.len());
        let Ok(read) = read_from(stream, &mut buffer[..limit], deadline) else {
            break;
        };
        remaining -= read;
    }
}

fn content_length(headers: &[httparse::Header<'_>], maximum: usize) -> Result<usize, HttpError> {
    if headers
        .iter()
        .any(|field| field.name.eq_ignore_ascii_case("transfer-encoding"))
    {
        return Err(HttpError::LengthRequired);
    }
    let Some(length) = single_header(headers, "content-length")? else {
        return Ok(0);
    };
    if length.is_empty() || !length.iter().all(u8::is_ascii_digit) {
        return Err(HttpError::BadRequest);
    }
    let length = std::str::from_utf8(length).map_err(|_| HttpError::BadRequest)?;
    match length.parse::<usize>() {
        Ok(length) if length <= maximum => Ok(length),
        _ => Err(HttpError::BodyTooLarge),
    }
}

fn single_header<'a>(
    headers: &[httparse::Header<'a>],
    name: &str,
) -> Result<Option<&'a [u8]>, HttpError> {
    let mut values = headers
        .iter()
        .filter(|field| field.name.eq_ignore_ascii_case(name))
        .map(|field| field.value);
    let value = values.next();
    if values.next().is_some() {
        return Err(HttpError::BadRequest);
    }
    Ok(value)
}

fn request_head(parsed: &httparse::Request<'_, '_>) -> Result<Request, HttpError> {
    let host = single_header(parsed.headers, "host")?.ok_or(HttpError::BadRequest)?;
    if host.is_empty()
        || !host
            .iter()
            .all(|byte| byte.is_ascii_graphic() && *byte != b',')
    {
        return Err(HttpError::BadRequest);
    }

    if single_header(parsed.headers, "origin")?
        .is_some_and(|origin| std::str::from_utf8(origin).is_err())
    {
        return Err(HttpError::BadRequest);
    }

    let target = parsed.path.ok_or(HttpError::BadRequest)?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let path = decode(path, false)?;
    if !path.starts_with('/') || path.contains("..") || path.contains('\0') {
        return Err(HttpError::BadRequest);
    }

    let query = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            Ok((decode(key, true)?, decode(value, true)?))
        })
        .collect::<Result<_, HttpError>>()?;

    Ok(Request {
        method: parsed.method.ok_or(HttpError::BadRequest)?.into(),
        path,
        query,
        headers: parsed
            .headers
            .iter()
            .map(|field| (field.name.to_ascii_lowercase(), field.value.to_vec()))
            .collect(),
        body: Vec::new(),
    })
}

fn decode(value: &str, form: bool) -> Result<String, HttpError> {
    let mut bytes = value.bytes();
    let mut decoded = Vec::with_capacity(value.len());
    while let Some(byte) = bytes.next() {
        let byte = match byte {
            b'%' => {
                let mut digit = || {
                    bytes
                        .next()
                        .and_then(|byte| char::from(byte).to_digit(16))
                        .and_then(|digit| u8::try_from(digit).ok())
                        .ok_or(HttpError::BadRequest)
                };
                16 * digit()? + digit()?
            }
            b'+' if form => b' ',
            byte => byte,
        };
        decoded.push(byte);
    }
    String::from_utf8(decoded).map_err(|_| HttpError::BadRequest)
}

enum StreamError {
    Io(io::Error),
    Response(Response<'static>),
}

type StreamBody<'a> = Box<dyn FnOnce(&mut dyn Write) -> Result<(), StreamError> + 'a>;

enum Body<'a> {
    Bytes(Cow<'static, [u8]>),
    Stream(StreamBody<'a>),
    Guarded(Box<GuardedBody<'a>>),
}

struct GuardedBody<'a> {
    check: Box<dyn FnOnce() -> Option<Response<'static>> + 'a>,
    body: Body<'a>,
}

pub struct Response<'a> {
    status: u16,
    content_type: &'static str,
    cache_control: &'static str,
    location: Option<String>,
    set_cookie: Option<String>,
    body: Body<'a>,
}

impl<'a> Response<'a> {
    pub fn html(status: u16, body: Html) -> Self {
        Self::bytes(status, "text/html; charset=utf-8", body.into_bytes())
    }

    pub fn text(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self::bytes(status, "text/plain; charset=utf-8", body.into())
    }

    pub fn json(status: u16, body: &impl serde::Serialize) -> Self {
        let (status, body) = serde_json::to_vec(body).map_or_else(
            |_| {
                (
                    500,
                    br#"{"code":"internal","message":"Could not encode the response"}"#.to_vec(),
                )
            },
            |bytes| (status, bytes),
        );
        Self::bytes(status, "application/json", body)
    }

    pub fn bytes(
        status: u16,
        content_type: &'static str,
        body: impl Into<Cow<'static, [u8]>>,
    ) -> Self {
        Self {
            status,
            content_type,
            cache_control: "no-store",
            location: None,
            set_cookie: None,
            body: Body::Bytes(body.into()),
        }
    }

    pub fn redirect(location: String) -> Self {
        if location.bytes().any(|byte| byte.is_ascii_control()) {
            return Self::text(500, "Invalid redirect");
        }
        Self {
            location: Some(location),
            ..Self::text(302, Vec::new())
        }
    }

    pub(crate) fn redirect_with_cookie(cookie: String) -> Self {
        Self {
            location: Some("/".into()),
            set_cookie: Some(cookie),
            ..Self::text(303, Vec::new())
        }
    }

    pub fn stream(
        content_type: &'static str,
        write: impl FnOnce(&mut dyn Write) -> io::Result<()> + 'a,
    ) -> Self {
        Self::stream_body(
            content_type,
            Box::new(|writer| write(writer).map_err(StreamError::Io)),
        )
    }

    pub(crate) fn try_stream(
        content_type: &'static str,
        write: impl FnOnce(&mut dyn Write) -> Result<(), Response<'static>> + 'a,
    ) -> Self {
        Self::stream_body(
            content_type,
            Box::new(|writer| write(writer).map_err(StreamError::Response)),
        )
    }

    fn stream_body(content_type: &'static str, write: StreamBody<'a>) -> Self {
        Self {
            body: Body::Stream(write),
            ..Self::bytes(200, content_type, Vec::new())
        }
    }

    pub(crate) fn no_cache(mut self) -> Self {
        self.cache_control = "no-cache";
        self
    }

    pub(crate) fn before_write(
        mut self,
        check: impl FnOnce() -> Option<Response<'static>> + 'a,
    ) -> Self {
        self.body = Body::Guarded(Box::new(GuardedBody {
            check: Box::new(check),
            body: self.body,
        }));
        self
    }

    pub fn write_to(self, writer: &mut dyn Write) -> io::Result<()> {
        if let Body::Guarded(guarded) = self.body {
            let GuardedBody { check, body } = *guarded;
            if let Some(response) = check() {
                return response.write_to(writer);
            }
            return Self { body, ..self }.write_to(writer);
        }
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nConnection: close\r\nContent-Type: {}\r\nCache-Control: {}\r\n{SECURITY_HEADERS}",
            self.status,
            reason(self.status),
            self.content_type,
            self.cache_control,
        );
        if let Some(location) = self.location {
            let _ = write!(head, "Location: {location}\r\n");
        }

        if let Some(cookie) = self.set_cookie {
            let _ = write!(head, "Set-Cookie: {cookie}\r\n");
        }

        match self.body {
            Body::Guarded(_) => unreachable!(),
            Body::Bytes(bytes) => {
                write!(writer, "{head}Content-Length: {}\r\n\r\n", bytes.len())?;
                writer.write_all(&bytes)
            }
            Body::Stream(write) => {
                head.push_str("\r\n");
                let mut stream = StreamWriter {
                    writer,
                    head: Some(&head),
                };
                match write(&mut stream) {
                    Ok(()) => stream.start(),
                    Err(StreamError::Io(error)) => Err(error),
                    Err(StreamError::Response(response)) if stream.head.is_some() => {
                        response.write_to(writer)
                    }
                    Err(StreamError::Response(_)) => Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "response stream ended before completion",
                    )),
                }
            }
        }
    }
}

struct StreamWriter<'a> {
    writer: &'a mut dyn Write,
    head: Option<&'a str>,
}

impl StreamWriter<'_> {
    fn start(&mut self) -> io::Result<()> {
        // Before the first data arrives, a failed read can still choose an HTTP error status.
        if let Some(head) = self.head.take() {
            self.writer.write_all(head.as_bytes())?;
        }
        Ok(())
    }
}

impl Write for StreamWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.start()?;
        self.writer.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.start()?;
        self.writer.flush()
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        302 => "Found",
        303 => "See Other",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        421 => "Misdirected Request",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Unknown Status",
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(reason(self.status()))
    }
}

impl std::error::Error for HttpError {}
