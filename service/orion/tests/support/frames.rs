//! Whole frames with their descriptors, for the test proxy and the test relay. A frame is `[u32 LE length][body]`,
//! the wire's framing on a socket, and its descriptors travel as `SCM_RIGHTS` on its first byte (see
//! `shm/fdpass`). A receive takes exactly one frame, so no descriptor is attached to another frame's bytes;
//! a send puts each frame's descriptors on its first byte.

use std::io::{ErrorKind, IoSlice, IoSliceMut};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;

/// Bytes of a frame's length prefix.
pub const HEADER: usize = 4;
/// The most descriptors one frame may carry through the proxy (`shm/fdpass`'s `MAX_FDS`).
pub const FDS: usize = 16;
/// The largest frame body the proxy will take; a longer length prefix is not a frame of this protocol.
pub const MAX_BODY: usize = 16 << 20;

/// Receives one whole frame into `frame` (its length prefix and body) and the descriptors tied to it. The
/// length is peeked first, so the receive takes exactly this frame and no more. `None` when the connection is
/// over or broken, or the length is not one this protocol sends.
pub fn receive(from: &UnixStream, frame: &mut Vec<u8>) -> Option<Vec<OwnedFd>> {
    let mut header = [0u8; HEADER];
    let (_, peeked) = rustix::net::recv(
        from,
        &mut header[..],
        rustix::net::RecvFlags::PEEK | rustix::net::RecvFlags::WAITALL,
    )
    .ok()?;
    if peeked != HEADER {
        return None;
    }
    let body = usize::try_from(u32::from_le_bytes(header)).ok()?;
    if body > MAX_BODY {
        return None;
    }
    frame.clear();
    frame.resize(HEADER + body, 0);
    let mut received_space =
        [std::mem::MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(FDS))];
    let mut received = rustix::net::RecvAncillaryBuffer::new(&mut received_space);
    let mut iov = [IoSliceMut::new(frame)];
    let message = rustix::net::recvmsg(
        from,
        &mut iov,
        &mut received,
        rustix::net::RecvFlags::WAITALL,
    )
    .ok()?;
    if message.bytes != HEADER + body {
        return None;
    }
    let mut fds = Vec::new();
    for message in received.drain() {
        if let rustix::net::RecvAncillaryMessage::ScmRights(incoming) = message {
            fds.extend(incoming);
        }
    }
    Some(fds)
}

/// Sends all of `bytes`, with `fds` on the first send. `false` when the connection is broken.
pub fn send_all(to: &UnixStream, mut bytes: &[u8], fds: Vec<OwnedFd>) -> bool {
    let borrowed: Vec<BorrowedFd<'_>> = fds.iter().map(AsFd::as_fd).collect();
    let mut first = true;
    while !bytes.is_empty() {
        let mut sent_space =
            [std::mem::MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(FDS + 1))];
        let mut out = rustix::net::SendAncillaryBuffer::new(&mut sent_space);
        if first && !borrowed.is_empty() {
            assert!(out.push(rustix::net::SendAncillaryMessage::ScmRights(&borrowed)));
        }
        match rustix::net::sendmsg(
            to,
            &[IoSlice::new(bytes)],
            &mut out,
            rustix::net::SendFlags::empty(),
        ) {
            Ok(0) => return false,
            Ok(n) => {
                bytes = &bytes[n..];
                first = false;
            }
            Err(error) if std::io::Error::from(error).kind() == ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    true
}
