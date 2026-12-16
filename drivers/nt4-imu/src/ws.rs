//! The client half of a WebSocket (RFC 6455), as far as an NT4 subscriber needs it: the opening
//! request, the server's answer, and frames. A client's frames are masked; a server's never are.

use std::fmt::Write as _;

/// The NT4 subprotocols, newest first. The server picks one in its answer.
pub const PROTOCOLS: &str = "v4.1.networktables.first.wpi.edu, networktables.first.wpi.edu";

pub const CONTINUATION: u8 = 0x0;
pub const TEXT: u8 = 0x1;
pub const BINARY: u8 = 0x2;
pub const CLOSE: u8 = 0x8;
pub const PING: u8 = 0x9;
pub const PONG: u8 = 0xA;

/// The opening request for `path` on `host`, with the 16-byte `key` (base64 in the request).
pub fn request(host: &str, path: &str, key: [u8; 16]) -> String {
    let mut out = String::new();
    // Writing to a String cannot fail.
    let _ = write!(
        out,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: {PROTOCOLS}\r\n\r\n",
        base64(&key)
    );
    out
}

/// Where the server's answer to the opening request ends in `buf` (the byte after its blank
/// line), or `None` while it has not all come.
pub fn answer_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|at| at + 4)
}

/// Whether the server's answer `head` takes the upgrade: status 101 and an NT4 subprotocol.
pub fn answer_ok(head: &[u8]) -> bool {
    let Ok(text) = core::str::from_utf8(head) else {
        return false;
    };
    let mut lines = text.split("\r\n");
    let status_ok = lines.next().is_some_and(|line| {
        let mut words = line.split(' ');
        words.next().is_some_and(|w| w.starts_with("HTTP/1.")) && words.next() == Some("101")
    });
    let protocol_ok = lines.any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.trim().eq_ignore_ascii_case("sec-websocket-protocol")
                && value.trim().ends_with("networktables.first.wpi.edu")
        })
    });
    status_ok && protocol_ok
}

/// One frame from the server.
#[derive(Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    pub fin: bool,
    pub opcode: u8,
    pub payload: &'a [u8],
}

/// Why a frame cannot be taken.
#[derive(Debug, PartialEq, Eq)]
pub enum Bad {
    /// A server's frame is never masked.
    Masked,
    /// Reserved bits set, or an opcode the protocol does not have.
    Reserved,
    /// A control frame over 125 bytes or not final.
    Control,
    /// Larger than the room this client keeps for one frame.
    TooLarge(u64),
}

/// The frame at the front of `buf` and the bytes it takes, `None` while it has not all come.
/// A frame whose payload would pass `room` bytes is refused.
pub fn parse(buf: &[u8], room: usize) -> Result<Option<(Frame<'_>, usize)>, Bad> {
    let [b0, b1, ..] = *buf else {
        return Ok(None);
    };
    if b0 & 0x70 != 0 {
        return Err(Bad::Reserved);
    }
    let opcode = b0 & 0x0F;
    if !matches!(opcode, CONTINUATION | TEXT | BINARY | CLOSE | PING | PONG) {
        return Err(Bad::Reserved);
    }
    if b1 & 0x80 != 0 {
        return Err(Bad::Masked);
    }
    let fin = b0 & 0x80 != 0;
    let (len, head) = match b1 & 0x7F {
        126 => match buf.get(2..4) {
            Some(b) => (u64::from(u16::from_be_bytes([b[0], b[1]])), 4),
            None => return Ok(None),
        },
        127 => match buf.get(2..10) {
            Some(b) => {
                let mut be = [0u8; 8];
                be.copy_from_slice(b);
                (u64::from_be_bytes(be), 10)
            }
            None => return Ok(None),
        },
        n => (u64::from(n), 2),
    };
    if opcode >= CLOSE && (len > 125 || !fin) {
        return Err(Bad::Control);
    }
    if len > room as u64 {
        return Err(Bad::TooLarge(len));
    }
    // len fits in usize: it is at most `room`.
    let end = head + len as usize;
    match buf.get(head..end) {
        Some(payload) => Ok(Some((
            Frame {
                fin,
                opcode,
                payload,
            },
            end,
        ))),
        None => Ok(None),
    }
}

/// Writes one final, masked client frame of `payload` into `out` and returns its length, or
/// `None` when `out` is too small.
pub fn encode(opcode: u8, payload: &[u8], mask: [u8; 4], out: &mut [u8]) -> Option<usize> {
    let len = payload.len();
    let head = match len {
        0..=125 => 2,
        126..=0xFFFF => 4,
        _ => 10,
    };
    let total = head + 4 + len;
    let out = out.get_mut(..total)?;
    out[0] = 0x80 | opcode;
    match head {
        2 => out[1] = 0x80 | len as u8,
        4 => {
            out[1] = 0x80 | 126;
            out[2..4].copy_from_slice(&(len as u16).to_be_bytes());
        }
        _ => {
            out[1] = 0x80 | 127;
            out[2..10].copy_from_slice(&(len as u64).to_be_bytes());
        }
    }
    out[head..head + 4].copy_from_slice(&mask);
    for (i, (o, p)) in out[head + 4..].iter_mut().zip(payload).enumerate() {
        *o = p ^ mask[i % 4];
    }
    Some(total)
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[(n >> (18 - 6 * i) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_rfc_example() {
        // RFC 6455 section 1.3: the nonce "the sample nonce".
        assert_eq!(base64(b"the sample nonce"), "dGhlIHNhbXBsZSBub25jZQ==");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
    }

    #[test]
    fn a_masked_frame_round_trips_and_a_server_frame_parses() {
        let mut out = [0u8; 300];
        let n = encode(TEXT, b"hello", [1, 2, 3, 4], &mut out).unwrap();
        assert_eq!(n, 2 + 4 + 5);
        assert_eq!(out[0], 0x81);
        assert_eq!(out[1], 0x80 | 5);
        let unmasked: Vec<u8> = out[6..n]
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ [1, 2, 3, 4][i % 4])
            .collect();
        assert_eq!(unmasked, b"hello");
        let long = [7u8; 200];
        let n = encode(BINARY, &long, [0; 4], &mut out).unwrap();
        assert_eq!((out[1] & 0x7F, n), (126, 4 + 4 + 200));

        let server = [0x82, 3, 9, 8, 7, 0x89, 0];
        let (frame, used) = parse(&server, 64).unwrap().unwrap();
        assert_eq!(
            (frame.fin, frame.opcode, frame.payload, used),
            (true, BINARY, &[9, 8, 7][..], 5)
        );
        let (ping, _) = parse(&server[5..], 64).unwrap().unwrap();
        assert_eq!(ping.opcode, PING);
        assert_eq!(
            parse(&server[..4], 64),
            Ok(None),
            "the payload has not all come"
        );
        assert_eq!(parse(&[0x82], 64), Ok(None));
    }

    #[test]
    fn bad_frames_are_refused() {
        assert_eq!(parse(&[0x82, 0x81, 0, 0, 0, 0, 1], 64), Err(Bad::Masked));
        assert_eq!(parse(&[0xC2, 0], 64), Err(Bad::Reserved));
        assert_eq!(parse(&[0x83, 0], 64), Err(Bad::Reserved));
        assert_eq!(
            parse(&[0x09, 0], 64),
            Err(Bad::Control),
            "a ping that is not final"
        );
        assert_eq!(parse(&[0x82, 126, 0x01, 0x00], 64), Err(Bad::TooLarge(256)));
    }

    #[test]
    fn the_answer_must_upgrade_to_nt4() {
        let good = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nSec-WebSocket-Protocol: v4.1.networktables.first.wpi.edu\r\n\r\n";
        assert_eq!(answer_end(good), Some(good.len()));
        assert!(answer_ok(good));
        assert!(!answer_ok(b"HTTP/1.1 404 Not Found\r\n\r\n"));
        assert!(!answer_ok(
            b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n"
        ));
        assert_eq!(answer_end(b"HTTP/1.1 101 Sw"), None);
        let req = request("127.0.0.1:5810", "/nt/lemnosd", *b"the sample nonce");
        assert!(req.starts_with("GET /nt/lemnosd HTTP/1.1\r\n"));
        assert!(req.contains("Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"));
        assert!(req.ends_with("\r\n\r\n"));
    }
}
