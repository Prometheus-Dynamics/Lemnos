//! Zero-allocation `#![no_std]` RFC 1071 Internet Checksum and RFC 792 ICMPv4 Echo responder.
//!
//! Computes and verifies 16-bit one's-complement Internet Checksums and transforms validated
//! ICMPv4 Echo Request messages into Echo Reply messages without heap allocation, floating-point
//! instructions, 64-bit division, or `unsafe` code.

use lemnos_core::{Result, Status};

/// IPv4 protocol number for ICMPv4 (IANA / RFC 792).
pub const IP_PROTO_ICMPV4: u8 = 1;

/// Fixed ICMPv4 Echo header length in bytes (type, code, checksum, identifier, sequence).
pub const ICMPV4_HEADER_LEN: usize = 8;

/// ICMPv4 message type for Echo Reply (`0`, RFC 792).
pub const ICMPV4_TYPE_ECHO_REPLY: u8 = 0;

/// ICMPv4 message type for Echo Request (`8`, RFC 792).
pub const ICMPV4_TYPE_ECHO_REQUEST: u8 = 8;

/// Computes the RFC 1071 16-bit one's-complement Internet Checksum over `data`.
///
/// Sums big-endian 16-bit words (padding a trailing odd byte with a zero low octet), folds all
/// carries into 16 bits, and returns the bitwise one's complement.
pub const fn internet_checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    let mut i = 0;
    while i + 1 < data.len() {
        let word = u16::from_be_bytes([data[i], data[i + 1]]) as u32;
        sum += word;
        if sum >= 0xFFFF_0000 {
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        i += 2;
    }
    if i < data.len() {
        let word = u16::from_be_bytes([data[i], 0]) as u32;
        sum += word;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

/// Returns `true` when `data` satisfies the RFC 1071 Internet Checksum (`internet_checksum == 0`).
pub const fn verify_internet_checksum(data: &[u8]) -> bool {
    internet_checksum(data) == 0
}

/// Metadata describing a validated ICMPv4 Echo Request / Reply message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Icmpv4EchoInfo {
    /// Echo identifier copied from bytes `4..6`.
    pub identifier: u16,
    /// Echo sequence number copied from bytes `6..8`.
    pub sequence: u16,
    /// Length of the echoed payload in bytes (`packet_len - ICMPV4_HEADER_LEN`).
    pub payload_len: usize,
    /// Total ICMPv4 packet length in bytes.
    pub packet_len: usize,
}

/// Validates an untrusted ICMPv4 Echo Request and writes an Echo Reply into `reply_out`.
///
/// Returns `Err(Status::INVALID_ARGUMENT)` for truncated packets or invalid checksums,
/// `Err(Status::NOT_SUPPORTED)` for non-Echo-Request messages or non-zero codes, and
/// `Err(Status::BUFFER_TOO_SMALL)` when `reply_out.len() < request.len()`.
pub fn handle_icmpv4_echo_request(request: &[u8], reply_out: &mut [u8]) -> Result<Icmpv4EchoInfo> {
    if request.len() < ICMPV4_HEADER_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    if request[0] != ICMPV4_TYPE_ECHO_REQUEST || request[1] != 0 {
        return Err(Status::NOT_SUPPORTED);
    }
    if !verify_internet_checksum(request) {
        return Err(Status::INVALID_ARGUMENT);
    }
    if reply_out.len() < request.len() {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    let len = request.len();
    let identifier = u16::from_be_bytes([request[4], request[5]]);
    let sequence = u16::from_be_bytes([request[6], request[7]]);

    reply_out[..len].copy_from_slice(request);
    reply_out[0] = ICMPV4_TYPE_ECHO_REPLY;
    reply_out[2] = 0;
    reply_out[3] = 0;

    let checksum = internet_checksum(&reply_out[..len]).to_be_bytes();
    reply_out[2] = checksum[0];
    reply_out[3] = checksum[1];

    Ok(Icmpv4EchoInfo {
        identifier,
        sequence,
        payload_len: len - ICMPV4_HEADER_LEN,
        packet_len: len,
    })
}

/// Validates an untrusted ICMPv4 Echo Request and rewrites it into an Echo Reply in place.
///
/// Leaves `buf` unmodified on any error. Returns `Err(Status::INVALID_ARGUMENT)` for truncated
/// packets or invalid checksums and `Err(Status::NOT_SUPPORTED)` for non-Echo-Request messages
/// or non-zero codes.
pub fn handle_icmpv4_echo_request_in_place(buf: &mut [u8]) -> Result<Icmpv4EchoInfo> {
    if buf.len() < ICMPV4_HEADER_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    if buf[0] != ICMPV4_TYPE_ECHO_REQUEST || buf[1] != 0 {
        return Err(Status::NOT_SUPPORTED);
    }
    if !verify_internet_checksum(buf) {
        return Err(Status::INVALID_ARGUMENT);
    }

    let len = buf.len();
    let identifier = u16::from_be_bytes([buf[4], buf[5]]);
    let sequence = u16::from_be_bytes([buf[6], buf[7]]);

    buf[0] = ICMPV4_TYPE_ECHO_REPLY;
    buf[2] = 0;
    buf[3] = 0;

    let checksum = internet_checksum(buf).to_be_bytes();
    buf[2] = checksum[0];
    buf[3] = checksum[1];

    Ok(Icmpv4EchoInfo {
        identifier,
        sequence,
        payload_len: len - ICMPV4_HEADER_LEN,
        packet_len: len,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_echo_request(id: u16, seq: u16, payload: &[u8], out: &mut [u8]) -> usize {
        let len = ICMPV4_HEADER_LEN + payload.len();
        out[0] = ICMPV4_TYPE_ECHO_REQUEST;
        out[1] = 0;
        out[2] = 0;
        out[3] = 0;
        out[4..6].copy_from_slice(&id.to_be_bytes());
        out[6..8].copy_from_slice(&seq.to_be_bytes());
        out[ICMPV4_HEADER_LEN..len].copy_from_slice(payload);
        let csum = internet_checksum(&out[..len]).to_be_bytes();
        out[2] = csum[0];
        out[3] = csum[1];
        len
    }

    #[test]
    fn rfc1071_example_vector_checksum_and_verify() {
        // RFC 1071 §3 example octet sequence: sum = 0xddf2, one's complement = 0x220d.
        let rfc_data = [0x00u8, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7];
        assert_eq!(internet_checksum(&rfc_data), 0x220d);

        let mut with_csum = [0x00u8, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7, 0x22, 0x0d];
        assert!(verify_internet_checksum(&with_csum));

        // Flipping any bit invalidates the checksum.
        with_csum[3] ^= 0x01;
        assert!(!verify_internet_checksum(&with_csum));

        // Empty slice and single odd byte.
        assert_eq!(internet_checksum(&[]), 0xFFFF);
        assert!(!verify_internet_checksum(&[]));
        assert_eq!(internet_checksum(&[0xAB]), 0x54FF);
        assert!(verify_internet_checksum(&[0xAB, 0x00, 0x54, 0xFF]));
    }

    #[test]
    fn echo_responder_handles_empty_odd_and_even_payloads() {
        // 1. Odd-length payload ("abc") with hand-verified checksums.
        let mut req_odd = [0u8; 32];
        let odd_len = build_echo_request(0x1234, 0x0001, b"abc", &mut req_odd);
        assert_eq!(odd_len, 11);
        assert_eq!(u16::from_be_bytes([req_odd[2], req_odd[3]]), 0x2168);
        assert!(verify_internet_checksum(&req_odd[..odd_len]));

        let mut reply_odd = [0u8; 32];
        let info = handle_icmpv4_echo_request(&req_odd[..odd_len], &mut reply_odd).unwrap();
        assert_eq!(
            info,
            Icmpv4EchoInfo {
                identifier: 0x1234,
                sequence: 0x0001,
                payload_len: 3,
                packet_len: 11,
            }
        );
        assert_eq!(reply_odd[0], ICMPV4_TYPE_ECHO_REPLY);
        assert_eq!(reply_odd[1], 0);
        assert_eq!(u16::from_be_bytes([reply_odd[2], reply_odd[3]]), 0x2968);
        assert!(verify_internet_checksum(&reply_odd[..odd_len]));
        assert_eq!(&reply_odd[ICMPV4_HEADER_LEN..odd_len], b"abc");

        // In-place responder matches copy responder byte for byte.
        let mut in_place_odd = req_odd;
        let info_ip = handle_icmpv4_echo_request_in_place(&mut in_place_odd[..odd_len]).unwrap();
        assert_eq!(info_ip, info);
        assert_eq!(&in_place_odd[..odd_len], &reply_odd[..odd_len]);

        // 2. Empty payload with id=0, seq=0 (reply checksum must be 0xFFFF and verify true).
        let mut req_zero = [0u8; ICMPV4_HEADER_LEN];
        let zero_len = build_echo_request(0, 0, &[], &mut req_zero);
        assert_eq!(zero_len, ICMPV4_HEADER_LEN);
        assert_eq!(u16::from_be_bytes([req_zero[2], req_zero[3]]), 0xF7FF);

        let mut reply_zero = [0u8; ICMPV4_HEADER_LEN];
        let info_zero = handle_icmpv4_echo_request(&req_zero, &mut reply_zero).unwrap();
        assert_eq!(
            info_zero,
            Icmpv4EchoInfo {
                identifier: 0,
                sequence: 0,
                payload_len: 0,
                packet_len: ICMPV4_HEADER_LEN,
            }
        );
        assert_eq!(u16::from_be_bytes([reply_zero[2], reply_zero[3]]), 0xFFFF);
        assert!(verify_internet_checksum(&reply_zero));

        // 3. Standard 56-byte even payload (64-byte ICMP message).
        let mut payload_56 = [0u8; 56];
        let mut idx = 0;
        while idx < payload_56.len() {
            payload_56[idx] = idx as u8;
            idx += 1;
        }
        let mut req_even = [0u8; 64];
        let even_len = build_echo_request(0xBEEF, 0x0042, &payload_56, &mut req_even);
        assert_eq!(even_len, 64);

        let mut reply_even = [0u8; 64];
        let info_even = handle_icmpv4_echo_request(&req_even, &mut reply_even).unwrap();
        assert_eq!(
            info_even,
            Icmpv4EchoInfo {
                identifier: 0xBEEF,
                sequence: 0x0042,
                payload_len: 56,
                packet_len: 64,
            }
        );
        assert_eq!(reply_even[0], ICMPV4_TYPE_ECHO_REPLY);
        assert!(verify_internet_checksum(&reply_even));
        assert_eq!(&reply_even[ICMPV4_HEADER_LEN..], &payload_56);

        let mut in_place_even = req_even;
        let info_even_ip = handle_icmpv4_echo_request_in_place(&mut in_place_even).unwrap();
        assert_eq!(info_even_ip, info_even);
        assert_eq!(in_place_even, reply_even);
    }

    #[test]
    fn echo_responder_rejects_short_corrupted_non_echo_and_small_output() {
        let mut req = [0u8; 16];
        let len = build_echo_request(0x0010, 0x0020, b"hello", &mut req);
        let mut out = [0u8; 16];

        // Truncated packets (< 8 bytes).
        for short_len in 0..ICMPV4_HEADER_LEN {
            assert_eq!(
                handle_icmpv4_echo_request(&req[..short_len], &mut out),
                Err(Status::INVALID_ARGUMENT)
            );
            let mut short_buf = [0u8; ICMPV4_HEADER_LEN];
            assert_eq!(
                handle_icmpv4_echo_request_in_place(&mut short_buf[..short_len]),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Non-echo ICMP types (Echo Reply = 0, Destination Unreachable = 3).
        for bad_type in [ICMPV4_TYPE_ECHO_REPLY, 3u8, 11] {
            let mut non_echo = req;
            non_echo[0] = bad_type;
            non_echo[2] = 0;
            non_echo[3] = 0;
            let csum = internet_checksum(&non_echo[..len]).to_be_bytes();
            non_echo[2] = csum[0];
            non_echo[3] = csum[1];
            let original = non_echo;

            assert_eq!(
                handle_icmpv4_echo_request(&non_echo[..len], &mut out),
                Err(Status::NOT_SUPPORTED)
            );
            assert_eq!(
                handle_icmpv4_echo_request_in_place(&mut non_echo[..len]),
                Err(Status::NOT_SUPPORTED)
            );
            assert_eq!(non_echo, original);
        }

        // Non-zero code on Echo Request is rejected as NOT_SUPPORTED.
        let mut bad_code = req;
        bad_code[1] = 1;
        bad_code[2] = 0;
        bad_code[3] = 0;
        let csum = internet_checksum(&bad_code[..len]).to_be_bytes();
        bad_code[2] = csum[0];
        bad_code[3] = csum[1];
        assert_eq!(
            handle_icmpv4_echo_request(&bad_code[..len], &mut out),
            Err(Status::NOT_SUPPORTED)
        );
        assert_eq!(
            handle_icmpv4_echo_request_in_place(&mut bad_code[..len]),
            Err(Status::NOT_SUPPORTED)
        );

        // Corrupted checksum (flip bit in payload).
        let mut corrupted = req;
        corrupted[len - 1] ^= 0x80;
        let original_corrupted = corrupted;
        assert_eq!(
            handle_icmpv4_echo_request(&corrupted[..len], &mut out),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            handle_icmpv4_echo_request_in_place(&mut corrupted[..len]),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(corrupted, original_corrupted);

        // Output buffer smaller than request length.
        assert_eq!(
            handle_icmpv4_echo_request(&req[..len], &mut out[..len - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );
    }
}
