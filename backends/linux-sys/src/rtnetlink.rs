//! The kernel's routing socket (`NETLINK_ROUTE`), for one question: a network interface's link
//! message (`RTM_GETLINK` by name, answered by `RTM_NEWLINK`). What `ip -details link show` reads.
//! Unprivileged processes may ask. Nothing here knows what kind of interface it is: [`attrs`] walks
//! the attributes, and the caller reads the ones it knows.
//!
//! A query allocates nothing: the request is built on the stack, and the answer goes into the
//! caller's buffer.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// `NETLINK_ROUTE` (`include/uapi/linux/netlink.h`).
const NETLINK_ROUTE: libc::c_int = 0;
/// `RTM_NEWLINK`, the answer (`include/uapi/linux/rtnetlink.h`).
const RTM_NEWLINK: u16 = 16;
/// `RTM_GETLINK`, the question.
const RTM_GETLINK: u16 = 18;
/// `NLMSG_ERROR`: the kernel's refusal, or its acknowledgement.
const NLMSG_ERROR: u16 = 2;
/// `NLM_F_REQUEST`.
const NLM_F_REQUEST: u16 = 1;
/// The length of `struct nlmsghdr`.
const NLMSG_HDR: usize = 16;
/// The length of `struct ifinfomsg`.
const IFINFO: usize = 16;
/// `IFNAMSIZ`: an interface name and its terminating NUL.
const IFNAMSIZ: usize = 16;
/// `NLA_TYPE_MASK`: an attribute's type without its nested and byte-order flags.
const NLA_TYPE_MASK: u16 = !(1 << 15 | 1 << 14);

/// `IFLA_IFNAME`: the interface's name (`include/uapi/linux/if_link.h`).
pub const IFLA_IFNAME: u16 = 3;
/// `IFLA_LINKINFO`: the nested attributes of the interface's kind.
pub const IFLA_LINKINFO: u16 = 18;
/// `IFLA_INFO_KIND`, inside [`IFLA_LINKINFO`]: the kind's name (`"can"`, `"vcan"`, `"bridge"`).
pub const IFLA_INFO_KIND: u16 = 1;
/// `IFLA_INFO_DATA`, inside [`IFLA_LINKINFO`]: the kind's own nested attributes.
pub const IFLA_INFO_DATA: u16 = 2;
/// `IFLA_INFO_XSTATS`, inside [`IFLA_LINKINFO`]: the kind's own statistics, one struct.
pub const IFLA_INFO_XSTATS: u16 = 3;

/// A routing socket, opened once and asked many times.
#[derive(Debug)]
pub struct RouteSocket {
    fd: OwnedFd,
    seq: u32,
}

impl RouteSocket {
    /// Opens a close-on-exec routing socket. The kernel picks its port.
    ///
    /// # Errors
    ///
    /// The socket can't be made (`EAFNOSUPPORT` under a service filter without `AF_NETLINK`).
    pub fn open() -> io::Result<Self> {
        // SAFETY: plain socket creation with constant arguments; the result is checked below.
        let raw = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                NETLINK_ROUTE,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `socket` returned a fresh descriptor nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        Ok(Self { fd, seq: 0 })
    }

    /// Asks for the link message of the interface named `name`, and puts the kernel's answer in
    /// `reply`. Returns the answer's length: one `RTM_NEWLINK` message, its header included. The
    /// kernel answers a request for one link before `send` returns, so the receive never waits.
    ///
    /// # Errors
    ///
    /// `EINVAL` for a name that can't be an interface's; the kernel's own errno when it refuses
    /// (`ENODEV`: no such interface); `EMSGSIZE` when the answer is longer than `reply`; `EAGAIN`
    /// when no answer came; and the socket's own errors.
    pub fn get_link(&mut self, name: &str, reply: &mut [u8]) -> io::Result<usize> {
        if name.is_empty() || name.len() >= IFNAMSIZ || name.as_bytes().contains(&0) {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        let mut request = [0u8; NLMSG_HDR + IFINFO + 4 + IFNAMSIZ];
        let attr_len = 4 + name.len() + 1;
        let total = NLMSG_HDR + IFINFO + align4(attr_len);
        request[0..4].copy_from_slice(&(total as u32).to_ne_bytes());
        request[4..6].copy_from_slice(&RTM_GETLINK.to_ne_bytes());
        request[6..8].copy_from_slice(&NLM_F_REQUEST.to_ne_bytes());
        request[8..12].copy_from_slice(&seq.to_ne_bytes());
        // Port 0 for the sender: the kernel fills it in. `ifinfomsg` stays zero: any family, the
        // interface named by the attribute, not by index.
        let at = NLMSG_HDR + IFINFO;
        request[at..at + 2].copy_from_slice(&(attr_len as u16).to_ne_bytes());
        request[at + 2..at + 4].copy_from_slice(&IFLA_IFNAME.to_ne_bytes());
        request[at + 4..at + 4 + name.len()].copy_from_slice(name.as_bytes());
        self.send(&request[..total])?;
        loop {
            let len = self.recv(reply)?;
            let Some(header) = reply.get(..NLMSG_HDR) else {
                return Err(io::Error::from_raw_os_error(libc::EPROTO));
            };
            let kind = u16::from_ne_bytes([header[4], header[5]]);
            let answer_seq = u32::from_ne_bytes([header[8], header[9], header[10], header[11]]);
            // An answer to an earlier question this socket gave up on: not this one's.
            if answer_seq != seq {
                continue;
            }
            return match kind {
                RTM_NEWLINK => Ok(len),
                NLMSG_ERROR => {
                    let code = reply
                        .get(NLMSG_HDR..NLMSG_HDR + 4)
                        .map_or(-libc::EPROTO, |b| {
                            i32::from_ne_bytes([b[0], b[1], b[2], b[3]])
                        });
                    Err(io::Error::from_raw_os_error(
                        code.checked_neg().unwrap_or(libc::EPROTO),
                    ))
                }
                _ => Err(io::Error::from_raw_os_error(libc::EPROTO)),
            };
        }
    }

    fn send(&self, request: &[u8]) -> io::Result<()> {
        // SAFETY: all-zero bytes are a valid `sockaddr_nl` (integers only): port 0, the kernel.
        let mut to: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        to.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        loop {
            // SAFETY: `request` is live and readable for its length; `to` is a valid
            // `sockaddr_nl` of the size passed; `self.fd` is a live socket.
            let n = unsafe {
                libc::sendto(
                    self.fd.as_raw_fd(),
                    request.as_ptr().cast(),
                    request.len(),
                    0,
                    (&raw const to).cast(),
                    size_of::<libc::sockaddr_nl>() as libc::socklen_t,
                )
            };
            if n >= 0 {
                return Ok(());
            }
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EINTR) {
                return Err(e);
            }
        }
    }

    /// One message into `reply`, never waiting. A message longer than `reply` is `EMSGSIZE`.
    fn recv(&self, reply: &mut [u8]) -> io::Result<usize> {
        loop {
            // SAFETY: `reply` is live, exclusively borrowed and writable for its length;
            // `self.fd` is a live socket.
            let n = unsafe {
                libc::recv(
                    self.fd.as_raw_fd(),
                    reply.as_mut_ptr().cast(),
                    reply.len(),
                    libc::MSG_DONTWAIT | libc::MSG_TRUNC,
                )
            };
            if n >= 0 {
                let n = n as usize;
                if n > reply.len() {
                    return Err(io::Error::from_raw_os_error(libc::EMSGSIZE));
                }
                return Ok(n);
            }
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EINTR) {
                return Err(e);
            }
        }
    }
}

const fn align4(n: usize) -> usize {
    (n + 3) & !3
}

/// The attributes of a link message (`reply` as [`RouteSocket::get_link`] gave it): after its
/// header and `ifinfomsg`. Empty for a message too short to have any.
#[must_use]
pub fn link_attrs(reply: &[u8]) -> Attrs<'_> {
    let declared = reply
        .get(..4)
        .map_or(0, |b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]) as usize);
    let end = declared.min(reply.len());
    Attrs {
        rest: reply.get(NLMSG_HDR + IFINFO..end).unwrap_or(&[]),
    }
}

/// The attributes in `bytes`, a nested attribute's payload.
#[must_use]
pub fn attrs(bytes: &[u8]) -> Attrs<'_> {
    Attrs { rest: bytes }
}

/// Netlink attributes, in order: each one's type (its flags taken off) and payload. Stops at the
/// first attribute whose length is not whole, so a short or damaged message gives fewer, never a
/// read past its end.
#[derive(Debug, Clone)]
pub struct Attrs<'a> {
    rest: &'a [u8],
}

impl<'a> Iterator for Attrs<'a> {
    type Item = (u16, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let header = self.rest.get(..4)?;
        let len = usize::from(u16::from_ne_bytes([header[0], header[1]]));
        let kind = u16::from_ne_bytes([header[2], header[3]]) & NLA_TYPE_MASK;
        if len < 4 || len > self.rest.len() {
            self.rest = &[];
            return None;
        }
        let payload = &self.rest[4..len];
        self.rest = self.rest.get(align4(len)..).unwrap_or(&[]);
        Some((kind, payload))
    }
}

/// The first attribute of type `kind` in `attrs`.
#[must_use]
pub fn find<'a>(attrs: Attrs<'a>, kind: u16) -> Option<&'a [u8]> {
    attrs.into_iter().find(|(k, _)| *k == kind).map(|(_, v)| v)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One attribute, padded.
    fn attr(kind: u16, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&((4 + payload.len()) as u16).to_ne_bytes());
        out.extend_from_slice(&kind.to_ne_bytes());
        out.extend_from_slice(payload);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        out
    }

    #[test]
    fn attributes_are_walked_in_order_with_their_flags_taken_off() {
        let nested = 1u16 << 15 | IFLA_LINKINFO;
        let bytes = [
            attr(IFLA_IFNAME, b"can0\0"),
            attr(nested, &attr(IFLA_INFO_KIND, b"can")),
        ]
        .concat();
        let seen: Vec<_> = attrs(&bytes).collect();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0], (IFLA_IFNAME, &b"can0\0"[..]));
        assert_eq!(seen[1].0, IFLA_LINKINFO);
        assert_eq!(find(attrs(seen[1].1), IFLA_INFO_KIND), Some(&b"can"[..]));
    }

    #[test]
    fn a_damaged_attribute_ends_the_walk_without_reading_past_the_end() {
        let mut bytes = attr(IFLA_IFNAME, b"lo\0");
        // Says 200 bytes, has 4.
        bytes.extend_from_slice(&200u16.to_ne_bytes());
        bytes.extend_from_slice(&IFLA_LINKINFO.to_ne_bytes());
        assert_eq!(attrs(&bytes).count(), 1);
        // A length under the header's own.
        assert_eq!(attrs(&[2, 0, 3, 0, 9, 9]).count(), 0);
        assert_eq!(link_attrs(&[1, 2, 3]).count(), 0);
    }

    /// The real kernel, unprivileged: the loopback interface's link message names it, and a name
    /// no interface has is refused with `ENODEV`. A routing socket is not a device node.
    #[test]
    fn the_kernel_answers_for_loopback_and_refuses_a_missing_name() {
        let mut socket = RouteSocket::open().unwrap();
        let mut reply = [0u8; 8192];
        let len = socket.get_link("lo", &mut reply).unwrap();
        assert_eq!(
            find(link_attrs(&reply[..len]), IFLA_IFNAME),
            Some(&b"lo\0"[..])
        );
        let error = socket.get_link("lemnosnone0", &mut reply).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENODEV));
        // The socket goes on answering after a refusal.
        assert!(socket.get_link("lo", &mut reply).is_ok());
        let error = socket
            .get_link("a-name-far-too-long", &mut reply)
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EINVAL));
        let error = socket.get_link("lo", &mut [0u8; 32]).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EMSGSIZE));
    }
}
