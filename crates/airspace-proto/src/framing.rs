use std::io::{self, BufRead, ErrorKind, Read, Write};

use serde::{Deserialize, Serialize};

use crate::messages::deserialize_object;
use crate::{Message, Request, RequestFrame, RequestOptions};

pub const MAX_LINE_BYTES: usize = 1024 * 1024;

const WITH_OPTIONS: &str = "with_options";

#[derive(Deserialize)]
struct Tag {
    r#type: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Incoming {
    #[serde(rename = "type")]
    _type: String,
    #[serde(deserialize_with = "deserialize_object")]
    options: RequestOptions,
    #[serde(deserialize_with = "deserialize_object")]
    request: Request,
}

#[derive(Serialize)]
struct Outgoing<'a> {
    r#type: &'static str,
    options: &'a RequestOptions,
    request: &'a Request,
}

/// A clean EOF yields `None`; the newline counts toward the byte limit.
pub fn read_line(reader: &mut impl BufRead) -> io::Result<Option<Message>> {
    read_bytes(reader)?.map(|line| decode(&line)).transpose()
}

/// As [`read_line`], and also takes a request that carries options.
pub fn read_frame(reader: &mut impl BufRead) -> io::Result<Option<RequestFrame>> {
    let Some(line) = read_bytes(reader)? else {
        return Ok(None);
    };
    // The derived `Tag` would also read a JSON array, which `Message` refuses.
    let tagged = line.trim_ascii_start().starts_with(b"{")
        && serde_json::from_slice::<Tag>(&line).is_ok_and(|tag| tag.r#type == WITH_OPTIONS);
    if !tagged {
        return Ok(Some(RequestFrame {
            message: decode(&line)?,
            options: RequestOptions::default(),
        }));
    }

    let framed: Incoming = decode(&line)?;
    framed.request.validate().map_err(invalid_data)?;
    Ok(Some(RequestFrame {
        message: Message::Request(framed.request),
        options: framed.options,
    }))
}

fn read_bytes(reader: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    reader
        .take(MAX_LINE_BYTES as u64 + 1)
        .read_until(b'\n', &mut line)?;
    if line.is_empty() {
        return Ok(None);
    }
    if line.len() > MAX_LINE_BYTES {
        return Err(line_too_long());
    }
    if line.last() != Some(&b'\n') {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "unterminated message",
        ));
    }
    Ok(Some(line))
}

fn decode<'de, T: Deserialize<'de>>(line: &'de [u8]) -> io::Result<T> {
    serde_json::from_slice(line).map_err(invalid_data)
}

fn invalid_data(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, error)
}

/// Buffers one frame so a rejected message leaves the stream untouched.
pub fn write_line(writer: &mut impl Write, message: &Message) -> io::Result<()> {
    write_frame(writer, message)
}

/// Writes the plain request line when no option is set, so that a daemon which predates
/// options reads it.
pub fn write_request(
    writer: &mut impl Write,
    request: &Request,
    options: &RequestOptions,
) -> io::Result<()> {
    if *options == RequestOptions::default() {
        return write_frame(writer, request);
    }
    write_frame(
        writer,
        &Outgoing {
            r#type: WITH_OPTIONS,
            options,
            request,
        },
    )
}

fn write_frame(writer: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let mut line = BoundedLine(Vec::new());
    serde_json::to_writer(&mut line, value).map_err(invalid_data)?;
    line.0.push(b'\n');
    writer.write_all(&line.0)
}

struct BoundedLine(Vec<u8>);

impl Write for BoundedLine {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() >= MAX_LINE_BYTES - self.0.len() {
            return Err(line_too_long());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn line_too_long() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidData,
        "message exceeds the 1 MiB line limit",
    )
}
