use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileExt as _, OpenOptionsExt as _};
use std::path::Path;

use airspace_model::format_size;
use rustix::io::Errno;

use crate::traits::HostError;

pub(crate) const CHUNK: usize = 64 << 10;
const RECORD: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Channel {
    Stdout,
    Stderr,
}

/// One entry of an output index: the log holds `channel`'s bytes from the previous record's `end`
/// up to this one's.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexRecord {
    pub channel: Channel,
    pub end: u64,
}

impl IndexRecord {
    fn encode(self) -> [u8; RECORD] {
        let channel: u32 = match self.channel {
            Channel::Stdout => 1,
            Channel::Stderr => 2,
        };
        let mut bytes = [0; RECORD];
        bytes[..4].copy_from_slice(&channel.to_le_bytes());
        bytes[8..].copy_from_slice(&self.end.to_le_bytes());
        bytes
    }

    fn decode(bytes: [u8; RECORD]) -> Option<Self> {
        let [a, b, c, d, 0, 0, 0, 0, end @ ..] = bytes else {
            return None;
        };
        let channel = match u32::from_le_bytes([a, b, c, d]) {
            1 => Channel::Stdout,
            2 => Channel::Stderr,
            _ => return None,
        };
        Some(Self {
            channel,
            end: u64::from_le_bytes(end),
        })
    }
}

/// Appends output to a log and its optional index. It stops at the cap or first failure, because a
/// gap in the middle could not be told from output the command never wrote.
#[derive(Debug)]
pub(crate) struct LogWriter {
    files: Option<Files>,
    /// Bytes of output the log may hold; the line that says it was cut comes on top.
    max_bytes: Option<u64>,
    cut: bool,
}

#[derive(Debug)]
struct Files {
    log: File,
    index: Option<File>,
    end: u64,
}

impl LogWriter {
    pub(crate) fn open(log: &Path, index: &Path, max_bytes: Option<u64>) -> Self {
        Self::open_files(log, Some(index), max_bytes)
    }

    pub(crate) fn open_merged(log: &Path, max_bytes: u64) -> Self {
        Self::open_files(log, None, Some(max_bytes))
    }

    fn open_files(log: &Path, index: Option<&Path>, max_bytes: Option<u64>) -> Self {
        let append = |path: &Path| {
            OpenOptions::new()
                .read(true)
                .append(true)
                .create(true)
                .mode(0o600)
                .open(path)
        };
        let open = || -> io::Result<Files> {
            let log = append(log)?;
            let index = index.map(append).transpose()?;
            let end = match &index {
                Some(index) => cut_to_last_record(&log, index)?,
                None => log.metadata()?.len(),
            };
            Ok(Files { log, index, end })
        };
        let files = open().ok();
        // A log already past the cap includes the notice from an earlier writer.
        let cut = max_bytes.is_some_and(|max| files.as_ref().is_some_and(|files| files.end > max));
        Self {
            files,
            max_bytes,
            cut,
        }
    }

    pub(crate) fn append(&mut self, channel: Channel, bytes: &[u8]) {
        let Some(files) = self.files.as_mut().filter(|_| !self.cut) else {
            return;
        };
        let stored = match self.max_bytes {
            None => files.append(channel, bytes),
            Some(max) => {
                let room = max - files.end;
                if bytes.len() as u64 <= room {
                    files.append(channel, bytes)
                } else {
                    self.cut = true;
                    let fits = usize::try_from(room).unwrap_or(bytes.len());
                    files.cut(channel, &bytes[..fits], max)
                }
            }
        };
        if stored.is_err() {
            self.files = None;
        }
    }

    pub(crate) fn lost(&self) -> bool {
        self.cut || self.files.is_none()
    }
}

/// Cuts off what a killed writer left after its last whole record and returns where that record
/// ends. A record covers everything since the one before, so appending after such a tail would
/// credit it to the new writer's channel.
fn cut_to_last_record(log: &File, index: &File) -> io::Result<u64> {
    let indexed = index.metadata()?.len();
    let whole = indexed - indexed % RECORD as u64;
    let end = match whole.checked_sub(RECORD as u64) {
        Some(last) => {
            let mut bytes = [0; RECORD];
            index.read_exact_at(&mut bytes, last)?;
            IndexRecord::decode(bytes)
                .ok_or(io::ErrorKind::InvalidData)?
                .end
        }
        None => 0,
    };
    let length = log.metadata()?.len();
    if end > length {
        return Err(io::ErrorKind::InvalidData.into());
    }
    if indexed > whole {
        index.set_len(whole)?;
    }
    if length > end {
        log.set_len(end)?;
    }
    Ok(end)
}

impl Files {
    /// Stores the part that still fits, then says on a line of its own that the log ends here.
    fn cut(&mut self, channel: Channel, head: &[u8], max: u64) -> io::Result<()> {
        self.append(channel, head)?;
        let mut last = *b"\n";
        if let Some(before) = self.end.checked_sub(1) {
            self.log.read_exact_at(&mut last, before)?;
        }
        let newline = if last == *b"\n" { "" } else { "\n" };
        let notice = format!(
            "{newline}airspace: log cut at {}; the job keeps running and later output is dropped\n",
            format_size(max)
        );
        self.append(Channel::Stderr, notice.as_bytes())
    }

    /// The data goes first, so that no index record ever points past it.
    fn append(&mut self, channel: Channel, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let written = match self.log.write(bytes) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => written,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            self.end += written as u64;
            if let Some(index) = &mut self.index {
                let record = IndexRecord {
                    channel,
                    end: self.end,
                };
                index.write_all(&record.encode())?;
            }
            bytes = &bytes[written..];
        }
        Ok(())
    }
}

/// Reads a log through its index while a shim may still append to both. It keeps its own offsets,
/// so any number of followers can share the same open files.
#[derive(Debug)]
pub struct LogFollower {
    log: OwnedFd,
    index: OwnedFd,
    next_record: u64,
    position: u64,
    log_length: u64,
    part: Option<IndexRecord>,
}

impl LogFollower {
    pub fn new(log: OwnedFd, index: OwnedFd) -> Self {
        Self {
            log,
            index,
            next_record: 0,
            position: 0,
            log_length: 0,
            part: None,
        }
    }

    /// Replaces the contents of `buf` with the next bytes of one channel, at most 64 KiB; `None`
    /// when no whole record is left to read for now.
    pub fn next_chunk(&mut self, buf: &mut Vec<u8>) -> Result<Option<Channel>, HostError> {
        buf.clear();
        let part = loop {
            match self.part {
                Some(part) if part.end > self.position => break part,
                _ => self.part = self.read_record()?,
            }
            if self.part.is_none() {
                return Ok(None);
            }
        };
        let left = usize::try_from(part.end - self.position).unwrap_or(usize::MAX);
        buf.resize(left.min(CHUNK), 0);
        let read = read_at(&self.log, buf, self.position);
        buf.truncate(read.unwrap_or(0));
        read.map_err(|err| HostError::io("output log", err.into()))?;
        if buf.is_empty() {
            return Err(contradiction("the log is shorter than its index says"));
        }
        self.position += buf.len() as u64;
        Ok(Some(part.channel))
    }

    /// Moves past a record only when it is valid, so a bad one gives the same error again.
    fn read_record(&mut self) -> Result<Option<IndexRecord>, HostError> {
        let mut bytes = [0; RECORD];
        let read = read_at(&self.index, &mut bytes, self.next_record)
            .map_err(|err| HostError::io("output index", err.into()))?;
        if read < RECORD {
            return Ok(None);
        }
        let record =
            IndexRecord::decode(bytes).ok_or_else(|| contradiction("a record is malformed"))?;
        if record.end < self.position {
            return Err(contradiction("a record goes backwards"));
        }
        if record.end > self.log_length {
            let stat = rustix::fs::fstat(&self.log)
                .map_err(|err| HostError::io("output log", err.into()))?;
            self.log_length = u64::try_from(stat.st_size).unwrap_or(0);
        }
        if record.end > self.log_length {
            return Err(contradiction("a record points past the end of the log"));
        }
        self.next_record += RECORD as u64;
        Ok(Some(record))
    }
}

fn contradiction(detail: &str) -> HostError {
    HostError::parse("output index", detail)
}

fn read_at(file: &OwnedFd, buf: &mut [u8], offset: u64) -> Result<usize, Errno> {
    rustix::io::retry_on_intr(|| rustix::io::pread(file, &mut *buf, offset))
}
