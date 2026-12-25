use std::io::{self, ErrorKind, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;

use rustix::io::Errno;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};

const STDIO_FDS: usize = 3;

/// Sends `bytes` with exactly three descriptors (stdin, stdout, stderr) attached to the same
/// `sendmsg`; returns how many bytes that call sent.
pub fn send_with_fds(
    socket: BorrowedFd<'_>,
    bytes: &[u8],
    fds: &[BorrowedFd<'_>],
) -> io::Result<usize> {
    if fds.len() != STDIO_FDS || bytes.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "descriptors travel as exactly three beside at least one byte",
        ));
    }
    send_some(socket, bytes, fds)
}

/// Sends all of `line` with up to three descriptors attached to its first byte.
pub fn send_descriptors(
    socket: &UnixStream,
    line: &[u8],
    fds: &[BorrowedFd<'_>],
) -> io::Result<()> {
    if fds.len() > STDIO_FDS || line.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "at most three descriptors travel beside at least one byte",
        ));
    }
    let mut sent = send_some(socket.as_fd(), line, fds)?;
    while sent < line.len() {
        sent += send_some(socket.as_fd(), &line[sent..], &[])?;
    }
    Ok(())
}

fn send_some(socket: BorrowedFd<'_>, bytes: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<usize> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(STDIO_FDS))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
        return Err(io::Error::other("descriptor buffer too small"));
    }
    loop {
        match sendmsg(
            socket,
            &[IoSlice::new(bytes)],
            &mut control,
            SendFlags::NOSIGNAL,
        ) {
            Err(Errno::INTR) => {}
            result => return result.map_err(io::Error::from),
        }
    }
}

/// Reads into `buf`, returning the byte count and the descriptors that arrived with them.
/// Any count other than none or three is refused and every received descriptor is closed.
pub fn recv_with_fds(
    socket: BorrowedFd<'_>,
    buf: &mut [u8],
) -> io::Result<(usize, Option<[OwnedFd; 3]>)> {
    // One slot of slack lets a four-descriptor set be refused by its count; larger sets set CTRUNC.
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(STDIO_FDS + 1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let received = loop {
        match recvmsg(
            socket,
            &mut [IoSliceMut::new(buf)],
            &mut control,
            RecvFlags::CMSG_CLOEXEC,
        ) {
            Err(Errno::INTR) => {}
            result => break result?,
        }
    };
    let mut fds = Vec::new();
    for message in control.drain() {
        if let RecvAncillaryMessage::ScmRights(rights) = message {
            fds.extend(rights);
        }
    }
    if received.flags.contains(ReturnFlags::CTRUNC) {
        return Err(refused("descriptor set was truncated"));
    }
    match <[OwnedFd; STDIO_FDS]>::try_from(fds) {
        Ok(fds) => Ok((received.bytes, Some(fds))),
        Err(fds) if fds.is_empty() => Ok((received.bytes, None)),
        Err(_) => Err(refused("expected exactly three descriptors")),
    }
}

fn refused(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_descriptors_sends_a_whole_line_with_up_to_three_descriptors() {
        let file = tempfile::tempfile().unwrap();
        let (left, right) = UnixStream::pair().unwrap();
        for (line, count) in [(&b"x\n"[..], 4), (b"", 1), (b"", 0)] {
            let error = send_descriptors(&left, line, &vec![file.as_fd(); count]).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidInput, "{count} descriptors");
        }
        // Longer than a socket holds, so it takes more than one call.
        let line = [vec![b'x'; 1 << 20], b"\n".to_vec()].concat();
        let expected = line.clone();
        let sender = std::thread::spawn(move || {
            for count in [3, 0] {
                send_descriptors(&left, &line, &vec![file.as_fd(); count]).unwrap();
            }
        });
        for passed in [true, false] {
            let mut read = Vec::new();
            let mut first = true;
            while read.len() < expected.len() {
                let mut buf = vec![0; expected.len() - read.len()];
                let (count, fds) = recv_with_fds(right.as_fd(), &mut buf).unwrap();
                assert_eq!(fds.is_some(), passed && first);
                first = false;
                read.extend_from_slice(&buf[..count]);
            }
            let complete = read == expected;
            assert!(complete);
        }
        sender.join().unwrap();
    }
}
