//! Zero-allocation `#![no_std]` RFC 4330 SNTPv4 clock synchronization client.
//!
//! Builds complete Ethernet II + IPv4 + UDP + SNTPv4 client request frames, tracks the pending
//! request inline, validates incoming SNTPv4 server reply frames with strict fail-closed stratum
//! and originate-timestamp checks, computes pure-integer microsecond clock offset and round-trip
//! delay, and expires timed-out requests without heap allocation, floating-point math, 64-bit
//! division, or `unsafe` code.

use crate::frame::{
    ETH_IPV4_UDP_HEADER_LEN, IPV4_DEFAULT_TTL, UdpFrameParams, build_eth_ipv4_udp,
    parse_eth_ipv4_udp,
};
use crate::sntp::{
    NtpMode, NtpTimestamp, SNTP_PACKET_LEN, SNTP_PORT, SntpPacket, parse_sntp_server_reply,
};
use crate::{Ipv4Addr, MacAddr};
use lemnos_core::{Result, Status};

/// Wire length in bytes of a complete Ethernet II + IPv4 + UDP + SNTPv4 frame (`90`).
pub const SNTP_FRAME_LEN: usize = ETH_IPV4_UDP_HEADER_LEN + SNTP_PACKET_LEN;

/// Default ephemeral UDP client port used by [`SntpClockClient`].
pub const DEFAULT_SNTP_CLIENT_PORT: u16 = 49_123;

/// Default SNTPv4 request timeout in microseconds (2 seconds).
pub const DEFAULT_SNTP_TIMEOUT_US: u32 = 2_000_000;

/// Minimum valid synchronized SNTP server stratum (`1`; `0` is Kiss-o'-Death / unspecified).
pub const SNTP_MIN_STRATUM: u8 = 1;

/// Maximum valid synchronized SNTP server stratum (`15`; `16` and above are unsynchronized).
pub const SNTP_MAX_STRATUM: u8 = 15;

/// Bitmask covering the IPv4 More Fragments flag (`0x2000`) and 13-bit fragment offset (`0x1FFF`).
const IPV4_FRAG_MASK: u16 = 0x3FFF;

/// Validated clock synchronization sample returned by [`SntpClockClient::ingest_ethernet_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SntpClockSample {
    /// IPv4 address of the responding SNTP server.
    pub server_ip: Ipv4Addr,
    /// Server clock stratum (`SNTP_MIN_STRATUM..=SNTP_MAX_STRATUM`).
    pub stratum: u8,
    /// Four-octet reference clock or upstream source identifier from the server reply.
    pub reference_id: [u8; 4],
    /// Signed clock offset `((t2 - t1) + (t3 - t4)) / 2` in microseconds.
    pub offset_us: i64,
    /// Non-negative round-trip delay `max(0, (t4 - t1) - (t3 - t2))` in microseconds.
    pub rtt_us: u64,
    /// Server transmit timestamp (`t3`) carried in the validated reply.
    pub server_tx_ts: NtpTimestamp,
}

/// Saturating packet counters and clock sample telemetry for [`SntpClockClient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct SntpClientStats {
    /// Total SNTPv4 client request frames encoded and recorded as pending.
    pub sent: u32,
    /// Total validated SNTPv4 server replies matched to the pending request.
    pub received: u32,
    /// Total pending requests expired by [`SntpClockClient::expire_timeout`].
    pub timed_out: u32,
    /// Total server-matching UDP/123 frames rejected during SNTP validation.
    pub rejected: u32,
    /// Round-trip time in microseconds of the most recent valid sample (`0` before any reply).
    pub last_rtt_us: u64,
    /// Maximum observed round-trip time in microseconds (`0` before any reply).
    pub max_rtt_us: u64,
    /// Signed clock offset in microseconds of the most recent valid sample (`0` before any reply).
    pub last_offset_us: i64,
    /// Maximum observed absolute clock offset in microseconds (`0` before any reply).
    pub max_abs_offset_us: u64,
}

impl SntpClientStats {
    /// Returns zeroed SNTP client statistics usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            sent: 0,
            received: 0,
            timed_out: 0,
            rejected: 0,
            last_rtt_us: 0,
            max_rtt_us: 0,
            last_offset_us: 0,
            max_abs_offset_us: 0,
        }
    }
}

/// Active in-flight SNTPv4 client request tracked inline by [`SntpClockClient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SntpPendingRequest {
    /// IPv4 address of the queried SNTP server.
    pub server_ip: Ipv4Addr,
    /// Ephemeral UDP source port used for the request.
    pub client_port: u16,
    /// Client transmit timestamp in microseconds since the Unix epoch.
    pub sent_unix_us: u64,
    /// Wrap-safe monotonic transmit timestamp in microseconds.
    pub sent_mono_us: u32,
    /// Q32.32 NTP transmit timestamp (`t1`) expected back in `originate_ts`.
    pub originate_ts: NtpTimestamp,
}

/// Zero-allocation RFC 4330 SNTPv4 client tracking one pending request at a time.
///
/// Builds raw 90-byte Ethernet II + IPv4 + UDP + SNTPv4 request frames into caller-supplied
/// buffers, validates incoming server replies against the active request's server IP, client UDP
/// port, stratum (`1..=15`), and echoed originate timestamp, computes pure-integer microsecond
/// clock offset and round-trip delay, and expires timed-out requests with wrap-safe monotonic
/// timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SntpClockClient {
    client_port: u16,
    next_ip_id: u16,
    pending: Option<SntpPendingRequest>,
    stats: SntpClientStats,
}

impl SntpClockClient {
    /// Creates an idle SNTP clock client bound to [`DEFAULT_SNTP_CLIENT_PORT`].
    pub const fn new() -> Self {
        Self::with_client_port(DEFAULT_SNTP_CLIENT_PORT)
    }

    /// Creates an idle SNTP clock client using `client_port` as the UDP source port.
    ///
    /// Falls back to [`DEFAULT_SNTP_CLIENT_PORT`] when `client_port == 0`.
    pub const fn with_client_port(client_port: u16) -> Self {
        let port = if client_port == 0 {
            DEFAULT_SNTP_CLIENT_PORT
        } else {
            client_port
        };
        Self {
            client_port: port,
            next_ip_id: 1,
            pending: None,
            stats: SntpClientStats::zero(),
        }
    }

    /// Returns the configured ephemeral UDP client port.
    pub const fn client_port(&self) -> u16 {
        self.client_port
    }

    /// Returns `true` when an SNTP request is currently awaiting a reply.
    pub const fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Returns a copy of the active pending request, if any.
    pub const fn pending(&self) -> Option<SntpPendingRequest> {
        self.pending
    }

    /// Returns a copy of the cumulative packet and clock sample statistics.
    pub const fn stats(&self) -> SntpClientStats {
        self.stats
    }

    /// Clears any active pending request without modifying cumulative statistics.
    pub fn clear_pending(&mut self) {
        self.pending = None;
    }

    /// Resets cumulative statistics to zero without modifying any active pending request.
    pub fn reset_stats(&mut self) {
        self.stats = SntpClientStats::zero();
    }

    /// Encodes a [`SNTP_FRAME_LEN`]-byte Ethernet II + IPv4 + UDP + SNTPv4 client request frame
    /// into `out` and records it as the active pending request.
    ///
    /// Returns `Ok(SNTP_FRAME_LEN)` on success, `Err(Status::INVALID_ARGUMENT)` when `src_ip` or
    /// `server_ip` is `0.0.0.0` or `now_unix_us` cannot be represented as an NTP era-0 timestamp,
    /// `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < SNTP_FRAME_LEN`, or `Err(Status::BUSY)`
    /// when a previous request is still pending. Leaves client state unchanged on any error.
    #[allow(clippy::too_many_arguments)]
    pub fn build_sntp_request_frame(
        &mut self,
        src_mac: MacAddr,
        dst_mac: MacAddr,
        src_ip: Ipv4Addr,
        server_ip: Ipv4Addr,
        now_unix_us: u64,
        now_mono_us: u32,
        out: &mut [u8],
    ) -> Result<usize> {
        if src_ip.is_unspecified() || server_ip.is_unspecified() {
            return Err(Status::INVALID_ARGUMENT);
        }
        if out.len() < SNTP_FRAME_LEN {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        if self.pending.is_some() {
            return Err(Status::BUSY);
        }

        let originate_ts = NtpTimestamp::from_unix_us(now_unix_us)?;
        let mut sntp_buf = [0u8; SNTP_PACKET_LEN];
        SntpPacket::client_request(originate_ts).encode(&mut sntp_buf);

        let mut params = UdpFrameParams::new(
            src_mac,
            dst_mac,
            src_ip,
            server_ip,
            self.client_port,
            SNTP_PORT,
        );
        params.ttl = IPV4_DEFAULT_TTL;
        params.identification = self.next_ip_id;

        let written = build_eth_ipv4_udp(&params, &sntp_buf, out)?;

        let _ = self.alloc_ip_id();
        self.pending = Some(SntpPendingRequest {
            server_ip,
            client_port: self.client_port,
            sent_unix_us: now_unix_us,
            sent_mono_us: now_mono_us,
            originate_ts,
        });
        self.stats.sent = self.stats.sent.saturating_add(1);

        Ok(written)
    }

    /// Validates an untrusted incoming Ethernet II frame and matches an SNTPv4 server reply
    /// against the active pending request.
    ///
    /// Uses `now_unix_us` as the client receive timestamp (`t4`) for RFC 4330 §5 offset and
    /// round-trip delay computation (clamping negative delays to `0`); `now_mono_us` is accepted
    /// for call-site symmetry with [`Self::build_sntp_request_frame`] and [`Self::expire_timeout`].
    ///
    /// Ignores malformed, truncated, non-IPv4, fragmented, non-UDP, bad-checksum, wrong-port,
    /// wrong-server, or unexpected frames by returning `None`. When a frame matches the pending
    /// server IP and UDP ports (`SNTP_PORT -> client_port`) but fails SNTP validation (malformed
    /// payload, non-Server mode, unsupported version, `leap == 3`, stratum outside
    /// `SNTP_MIN_STRATUM..=SNTP_MAX_STRATUM`, zero `transmit_ts`, or mismatched `originate_ts`),
    /// increments [`SntpClientStats::rejected`], preserves the pending request, and returns `None`.
    pub fn ingest_ethernet_frame(
        &mut self,
        frame: &[u8],
        now_unix_us: u64,
        now_mono_us: u32,
    ) -> Option<SntpClockSample> {
        let _ = now_mono_us;
        let Ok(parsed) = parse_eth_ipv4_udp(frame) else {
            return None;
        };
        if (parsed.ipv4.flags_frag_offset & IPV4_FRAG_MASK) != 0 {
            return None;
        }
        if parsed.udp.src_port != SNTP_PORT || parsed.udp.dst_port != self.client_port {
            return None;
        }
        let pending = self.pending?;
        if parsed.ipv4.src_ip != pending.server_ip || parsed.udp.dst_port != pending.client_port {
            return None;
        }

        let Ok(client_rx) = NtpTimestamp::from_unix_us(now_unix_us) else {
            self.stats.rejected = self.stats.rejected.saturating_add(1);
            return None;
        };
        let Ok(pkt) = SntpPacket::parse(parsed.payload) else {
            self.stats.rejected = self.stats.rejected.saturating_add(1);
            return None;
        };
        if pkt.mode != NtpMode::Server
            || !matches!(pkt.version, 3..=4)
            || pkt.leap == 3
            || !(SNTP_MIN_STRATUM..=SNTP_MAX_STRATUM).contains(&pkt.stratum)
            || pkt.transmit_ts == NtpTimestamp::ZERO
            || pkt.originate_ts != pending.originate_ts
        {
            self.stats.rejected = self.stats.rejected.saturating_add(1);
            return None;
        }

        let Ok(sample) = parse_sntp_server_reply(parsed.payload, pending.originate_ts, client_rx)
        else {
            self.stats.rejected = self.stats.rejected.saturating_add(1);
            return None;
        };

        let rtt_us = u64::try_from(sample.rtt_us).unwrap_or(0);
        let abs_offset_us = sample.offset_us.unsigned_abs();

        self.pending = None;
        if self.stats.received == 0 || rtt_us > self.stats.max_rtt_us {
            self.stats.max_rtt_us = rtt_us;
        }
        if self.stats.received == 0 || abs_offset_us > self.stats.max_abs_offset_us {
            self.stats.max_abs_offset_us = abs_offset_us;
        }
        self.stats.last_rtt_us = rtt_us;
        self.stats.last_offset_us = sample.offset_us;
        self.stats.received = self.stats.received.saturating_add(1);

        Some(SntpClockSample {
            server_ip: pending.server_ip,
            stratum: sample.stratum,
            reference_id: pkt.reference_id,
            offset_us: sample.offset_us,
            rtt_us,
            server_tx_ts: pkt.transmit_ts,
        })
    }

    /// Expires the active pending request when its wrap-safe monotonic age
    /// `now_mono_us.wrapping_sub(pending.sent_mono_us) >= timeout_us`.
    ///
    /// Clears the pending slot, increments [`SntpClientStats::timed_out`], and returns `true` when
    /// expired; returns `false` when no request is pending or the timeout has not elapsed.
    pub fn expire_timeout(&mut self, now_mono_us: u32, timeout_us: u32) -> bool {
        let Some(pending) = self.pending else {
            return false;
        };
        if now_mono_us.wrapping_sub(pending.sent_mono_us) >= timeout_us {
            self.pending = None;
            self.stats.timed_out = self.stats.timed_out.saturating_add(1);
            true
        } else {
            false
        }
    }

    fn alloc_ip_id(&mut self) -> u16 {
        let id = self.next_ip_id;
        self.next_ip_id = self.next_ip_id.wrapping_add(1);
        if self.next_ip_id == 0 {
            self.next_ip_id = 1;
        }
        id
    }
}

impl Default for SntpClockClient {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{ETHERNET_HEADER_LEN, ETHERTYPE_IPV4, IPV4_MIN_HEADER_LEN, UDP_HEADER_LEN};
    use crate::icmp::{IP_PROTO_ICMPV4, internet_checksum};
    use crate::link_local::ETHERTYPE_ARP;
    use crate::responder::{ResponderAction, StaticLinkResponder};
    use crate::sntp::{NTP_VERSION_4, handle_sntp_client_request};

    const CLIENT_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x01]);
    const SERVER_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    const OTHER_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02]);

    const CLIENT_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 1);
    const SERVER_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 2);
    const OTHER_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 3);

    fn recompute_ipv4_header_checksum(frame: &mut [u8]) {
        let ip_end = ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN;
        frame[ETHERNET_HEADER_LEN + 10] = 0;
        frame[ETHERNET_HEADER_LEN + 11] = 0;
        let csum = internet_checksum(&frame[ETHERNET_HEADER_LEN..ip_end]).to_be_bytes();
        frame[ETHERNET_HEADER_LEN + 10] = csum[0];
        frame[ETHERNET_HEADER_LEN + 11] = csum[1];
    }

    fn build_server_reply_frame(
        req_frame: &[u8],
        server_rx_unix_us: u64,
        server_tx_unix_us: u64,
        stratum: u8,
        reference_id: [u8; 4],
        out: &mut [u8],
    ) -> usize {
        let parsed = parse_eth_ipv4_udp(req_frame).unwrap();
        let t2 = NtpTimestamp::from_unix_us(server_rx_unix_us).unwrap();
        let t3 = NtpTimestamp::from_unix_us(server_tx_unix_us).unwrap();
        let mut sntp_reply = [0u8; SNTP_PACKET_LEN];
        let _ = handle_sntp_client_request(
            parsed.payload,
            t2,
            t3,
            stratum,
            reference_id,
            &mut sntp_reply,
        )
        .unwrap();

        let params = UdpFrameParams::new(
            parsed.eth.dst_mac,
            parsed.eth.src_mac,
            parsed.ipv4.dst_ip,
            parsed.ipv4.src_ip,
            SNTP_PORT,
            parsed.udp.src_port,
        );
        build_eth_ipv4_udp(&params, &sntp_reply, out).unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn wrap_udp_frame(
        src_mac: MacAddr,
        dst_mac: MacAddr,
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        src_port: u16,
        dst_port: u16,
        payload: &[u8],
        out: &mut [u8],
    ) -> usize {
        let params = UdpFrameParams::new(src_mac, dst_mac, src_ip, dst_ip, src_port, dst_port);
        build_eth_ipv4_udp(&params, payload, out).unwrap()
    }

    #[test]
    fn constants_and_const_constructors() {
        let frame_len = SNTP_FRAME_LEN;
        let default_port = DEFAULT_SNTP_CLIENT_PORT;
        let default_timeout = DEFAULT_SNTP_TIMEOUT_US;
        let min_stratum = SNTP_MIN_STRATUM;
        let max_stratum = SNTP_MAX_STRATUM;

        assert_eq!(frame_len, 90);
        assert_eq!(frame_len, ETH_IPV4_UDP_HEADER_LEN + SNTP_PACKET_LEN);
        assert_eq!(default_port, 49_123);
        assert_eq!(default_timeout, 2_000_000);
        assert_eq!(min_stratum, 1);
        assert_eq!(max_stratum, 15);

        const CONST_DEFAULT_CLIENT: SntpClockClient = SntpClockClient::new();
        const CONST_CUSTOM_CLIENT: SntpClockClient = SntpClockClient::with_client_port(51_234);
        const CONST_ZERO_PORT_CLIENT: SntpClockClient = SntpClockClient::with_client_port(0);
        const CONST_STATS: SntpClientStats = SntpClientStats::zero();
        const CONST_PORT: u16 = CONST_DEFAULT_CLIENT.client_port();
        const CONST_CUSTOM_PORT: u16 = CONST_CUSTOM_CLIENT.client_port();
        const CONST_FALLBACK_PORT: u16 = CONST_ZERO_PORT_CLIENT.client_port();
        const CONST_HAS_PENDING: bool = CONST_DEFAULT_CLIENT.has_pending();
        const CONST_PENDING: Option<SntpPendingRequest> = CONST_DEFAULT_CLIENT.pending();
        const CONST_CLIENT_STATS: SntpClientStats = CONST_DEFAULT_CLIENT.stats();

        let port = CONST_PORT;
        let custom_port = CONST_CUSTOM_PORT;
        let fallback_port = CONST_FALLBACK_PORT;
        let has_pending = CONST_HAS_PENDING;
        let pending = CONST_PENDING;
        let client_stats = CONST_CLIENT_STATS;

        assert_eq!(port, DEFAULT_SNTP_CLIENT_PORT);
        assert_eq!(custom_port, 51_234);
        assert_eq!(fallback_port, DEFAULT_SNTP_CLIENT_PORT);
        assert!(!has_pending);
        assert_eq!(pending, None);
        assert_eq!(client_stats, CONST_STATS);
        assert_eq!(SntpClientStats::default(), CONST_STATS);
        assert_eq!(SntpClockClient::default(), CONST_DEFAULT_CLIENT);
    }

    #[test]
    fn end_to_end_roundtrip_positive_and_negative_offsets_and_stats() {
        let mut client = SntpClockClient::with_client_port(50_123);
        let mut responder = StaticLinkResponder::new(SERVER_MAC, SERVER_IP).with_sntp(2, *b"LOCL");
        let mut req_buf = [0u8; 128];
        let mut reply_buf = [0u8; 128];

        // 1. Round-trip via StaticLinkResponder: positive offset +2_200 us, RTT 600 us.
        let t1_a = 1_764_315_142_000_000u64;
        let server_now_a = 1_764_315_142_002_500u64;
        let t4_a = 1_764_315_142_000_600u64;
        let req_len = client
            .build_sntp_request_frame(
                CLIENT_MAC,
                SERVER_MAC,
                CLIENT_IP,
                SERVER_IP,
                t1_a,
                10_000,
                &mut req_buf,
            )
            .unwrap();
        assert_eq!(req_len, SNTP_FRAME_LEN);
        assert!(client.has_pending());
        let expected_t1_a = NtpTimestamp::from_unix_us(t1_a).unwrap();
        assert_eq!(
            client.pending(),
            Some(SntpPendingRequest {
                server_ip: SERVER_IP,
                client_port: 50_123,
                sent_unix_us: t1_a,
                sent_mono_us: 10_000,
                originate_ts: expected_t1_a,
            })
        );

        // Verify raw wire headers and SNTP payload on the request frame.
        let parsed_req = parse_eth_ipv4_udp(&req_buf[..req_len]).unwrap();
        assert_eq!(parsed_req.eth.src_mac, CLIENT_MAC);
        assert_eq!(parsed_req.eth.dst_mac, SERVER_MAC);
        assert_eq!(parsed_req.eth.ethertype, ETHERTYPE_IPV4);
        assert_eq!(parsed_req.ipv4.src_ip, CLIENT_IP);
        assert_eq!(parsed_req.ipv4.dst_ip, SERVER_IP);
        assert_eq!(parsed_req.ipv4.ttl, IPV4_DEFAULT_TTL);
        assert_eq!(parsed_req.udp.src_port, 50_123);
        assert_eq!(parsed_req.udp.dst_port, SNTP_PORT);
        assert_eq!(parsed_req.payload.len(), SNTP_PACKET_LEN);
        let req_pkt = SntpPacket::parse(parsed_req.payload).unwrap();
        assert_eq!(req_pkt.version, NTP_VERSION_4);
        assert_eq!(req_pkt.mode, NtpMode::Client);
        assert_eq!(req_pkt.transmit_ts, expected_t1_a);

        let ResponderAction::Reply(reply_len) =
            responder.handle_ethernet_frame(&req_buf[..req_len], server_now_a, &mut reply_buf)
        else {
            panic!("expected StaticLinkResponder to reply to SNTPv4 request");
        };
        assert_eq!(reply_len, SNTP_FRAME_LEN);

        let sample_a = client
            .ingest_ethernet_frame(&reply_buf[..reply_len], t4_a, 10_600)
            .unwrap();
        assert_eq!(
            sample_a,
            SntpClockSample {
                server_ip: SERVER_IP,
                stratum: 2,
                reference_id: *b"LOCL",
                offset_us: 2_200,
                rtt_us: 600,
                server_tx_ts: NtpTimestamp::from_unix_us(server_now_a).unwrap(),
            }
        );
        assert!(!client.has_pending());
        assert_eq!(client.pending(), None);
        assert_eq!(
            client.stats(),
            SntpClientStats {
                sent: 1,
                received: 1,
                timed_out: 0,
                rejected: 0,
                last_rtt_us: 600,
                max_rtt_us: 600,
                last_offset_us: 2_200,
                max_abs_offset_us: 2_200,
            }
        );

        // 2. Positive offset +2_500 us with non-zero server processing time (150 us) -> RTT 800 us.
        let t1_b = 1_700_000_000_000_000u64;
        let t2_b = 1_700_000_000_002_900u64;
        let t3_b = 1_700_000_000_003_050u64;
        let t4_b = 1_700_000_000_000_950u64;
        let req_len_b = client
            .build_sntp_request_frame(
                CLIENT_MAC,
                SERVER_MAC,
                CLIENT_IP,
                SERVER_IP,
                t1_b,
                20_000,
                &mut req_buf,
            )
            .unwrap();
        let reply_len_b = build_server_reply_frame(
            &req_buf[..req_len_b],
            t2_b,
            t3_b,
            2,
            *b"GPS\0",
            &mut reply_buf,
        );
        let sample_b = client
            .ingest_ethernet_frame(&reply_buf[..reply_len_b], t4_b, 20_950)
            .unwrap();
        assert_eq!(
            sample_b,
            SntpClockSample {
                server_ip: SERVER_IP,
                stratum: 2,
                reference_id: *b"GPS\0",
                offset_us: 2_500,
                rtt_us: 800,
                server_tx_ts: NtpTimestamp::from_unix_us(t3_b).unwrap(),
            }
        );
        assert_eq!(
            client.stats(),
            SntpClientStats {
                sent: 2,
                received: 2,
                timed_out: 0,
                rejected: 0,
                last_rtt_us: 800,
                max_rtt_us: 800,
                last_offset_us: 2_500,
                max_abs_offset_us: 2_500,
            }
        );

        // 3. Negative offset -3_750 us, RTT 600 us: updates max_abs_offset_us while max_rtt_us stays 800.
        let t1_c = 1_700_000_000_010_000u64;
        let t2_c = 1_700_000_000_006_550u64;
        let t3_c = 1_700_000_000_006_600u64;
        let t4_c = 1_700_000_000_010_650u64;
        let req_len_c = client
            .build_sntp_request_frame(
                CLIENT_MAC,
                SERVER_MAC,
                CLIENT_IP,
                SERVER_IP,
                t1_c,
                30_000,
                &mut req_buf,
            )
            .unwrap();
        let reply_len_c = build_server_reply_frame(
            &req_buf[..req_len_c],
            t2_c,
            t3_c,
            1,
            *b"PPS\0",
            &mut reply_buf,
        );
        let sample_c = client
            .ingest_ethernet_frame(&reply_buf[..reply_len_c], t4_c, 30_650)
            .unwrap();
        assert_eq!(
            sample_c,
            SntpClockSample {
                server_ip: SERVER_IP,
                stratum: 1,
                reference_id: *b"PPS\0",
                offset_us: -3_750,
                rtt_us: 600,
                server_tx_ts: NtpTimestamp::from_unix_us(t3_c).unwrap(),
            }
        );
        assert_eq!(
            client.stats(),
            SntpClientStats {
                sent: 3,
                received: 3,
                timed_out: 0,
                rejected: 0,
                last_rtt_us: 600,
                max_rtt_us: 800,
                last_offset_us: -3_750,
                max_abs_offset_us: 3_750,
            }
        );

        // 4. Negative RFC 4330 delay clamps rtt_us to 0.
        let t1_d = 1_700_000_000_020_000u64;
        let t2_d = 1_700_000_000_020_000u64;
        let t3_d = 1_700_000_000_020_500u64;
        let t4_d = 1_700_000_000_020_100u64;
        let req_len_d = client
            .build_sntp_request_frame(
                CLIENT_MAC,
                SERVER_MAC,
                CLIENT_IP,
                SERVER_IP,
                t1_d,
                40_000,
                &mut req_buf,
            )
            .unwrap();
        let reply_len_d = build_server_reply_frame(
            &req_buf[..req_len_d],
            t2_d,
            t3_d,
            3,
            *b"LOCL",
            &mut reply_buf,
        );
        let sample_d = client
            .ingest_ethernet_frame(&reply_buf[..reply_len_d], t4_d, 40_100)
            .unwrap();
        assert_eq!(sample_d.offset_us, 200);
        assert_eq!(sample_d.rtt_us, 0);
        assert_eq!(client.stats().last_rtt_us, 0);
        assert_eq!(client.stats().max_rtt_us, 800);

        // 5. clear_pending() drops active request without resetting stats; reset_stats() zeroes stats.
        let _ = client
            .build_sntp_request_frame(
                CLIENT_MAC,
                SERVER_MAC,
                CLIENT_IP,
                SERVER_IP,
                t1_d + 1_000_000,
                50_000,
                &mut req_buf,
            )
            .unwrap();
        assert!(client.has_pending());
        client.clear_pending();
        assert!(!client.has_pending());
        assert_eq!(client.stats().sent, 5);
        assert_eq!(client.stats().received, 4);

        client.reset_stats();
        assert_eq!(client.stats(), SntpClientStats::zero());
    }

    #[test]
    fn busy_rejection_timeout_expiry_and_u32_wraparound() {
        let mut client = SntpClockClient::new();
        let mut req_buf = [0u8; SNTP_FRAME_LEN];
        let mut reply_buf = [0u8; SNTP_FRAME_LEN];

        let t1 = 1_764_315_142_000_000u64;
        let sent_mono = u32::MAX - 100;
        let req_len = client
            .build_sntp_request_frame(
                CLIENT_MAC,
                SERVER_MAC,
                CLIENT_IP,
                SERVER_IP,
                t1,
                sent_mono,
                &mut req_buf,
            )
            .unwrap();
        assert_eq!(req_len, SNTP_FRAME_LEN);
        assert!(client.has_pending());

        // Second request while pending fails with BUSY and leaves pending & stats untouched.
        let pending_before = client.pending();
        let stats_before = client.stats();
        assert_eq!(
            client.build_sntp_request_frame(
                CLIENT_MAC,
                SERVER_MAC,
                CLIENT_IP,
                SERVER_IP,
                t1 + 1_000,
                sent_mono.wrapping_add(10),
                &mut req_buf,
            ),
            Err(Status::BUSY)
        );
        assert_eq!(client.pending(), pending_before);
        assert_eq!(client.stats(), stats_before);

        // Wrap-safe timeout across u32::MAX -> 0 boundary with timeout_us = 1_000:
        // At now_mono = 898: elapsed = 898 - (u32::MAX - 100) = 999 < 1_000 (not expired).
        assert!(!client.expire_timeout(898, 1_000));
        assert!(client.has_pending());
        assert_eq!(client.stats().timed_out, 0);

        // At now_mono = 899: elapsed = 1_000 >= 1_000 (expired).
        assert!(client.expire_timeout(899, 1_000));
        assert!(!client.has_pending());
        assert_eq!(client.stats().timed_out, 1);

        // Expiring again when idle returns false without incrementing timed_out.
        assert!(!client.expire_timeout(2_000, 1_000));
        assert_eq!(client.stats().timed_out, 1);

        // Recovery: sending a new request succeeds and completes normally upon reply.
        let t1_next = t1 + 5_000_000;
        let req2_len = client
            .build_sntp_request_frame(
                CLIENT_MAC,
                SERVER_MAC,
                CLIENT_IP,
                SERVER_IP,
                t1_next,
                5_000,
                &mut req_buf,
            )
            .unwrap();
        let reply2_len = build_server_reply_frame(
            &req_buf[..req2_len],
            t1_next + 400,
            t1_next + 500,
            2,
            *b"LOCL",
            &mut reply_buf,
        );
        let sample = client
            .ingest_ethernet_frame(&reply_buf[..reply2_len], t1_next + 900, 5_900)
            .unwrap();
        assert_eq!(sample.offset_us, 0);
        assert_eq!(sample.rtt_us, 800);
        assert!(!client.has_pending());
        assert_eq!(client.stats().sent, 2);
        assert_eq!(client.stats().received, 1);
        assert_eq!(client.stats().timed_out, 1);
    }

    #[test]
    fn fail_closed_rejection_and_rejected_counter() {
        let mut client = SntpClockClient::new();
        let mut req_buf = [0u8; SNTP_FRAME_LEN];
        let mut valid_reply = [0u8; SNTP_FRAME_LEN];

        let t1 = 1_764_315_142_000_000u64;
        let t2 = 1_764_315_142_002_000u64;
        let t3 = 1_764_315_142_002_100u64;
        let t4 = 1_764_315_142_000_500u64;
        let req_len = client
            .build_sntp_request_frame(
                CLIENT_MAC,
                SERVER_MAC,
                CLIENT_IP,
                SERVER_IP,
                t1,
                100_000,
                &mut req_buf,
            )
            .unwrap();
        let reply_len =
            build_server_reply_frame(&req_buf[..req_len], t2, t3, 2, *b"LOCL", &mut valid_reply);
        assert_eq!(reply_len, SNTP_FRAME_LEN);

        // --- Non-matching / malformed transport frames (ignored without incrementing rejected) ---

        // 1. Truncated frames.
        assert_eq!(client.ingest_ethernet_frame(&[], t4, 100_500), None);
        assert_eq!(
            client.ingest_ethernet_frame(&valid_reply[..ETHERNET_HEADER_LEN - 1], t4, 100_500),
            None
        );
        assert_eq!(
            client.ingest_ethernet_frame(
                &valid_reply[..ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN - 1],
                t4,
                100_500
            ),
            None
        );
        assert_eq!(
            client.ingest_ethernet_frame(&valid_reply[..ETH_IPV4_UDP_HEADER_LEN - 1], t4, 100_500),
            None
        );

        // 2. Non-IPv4 EtherType (ARP).
        let mut non_ipv4 = valid_reply;
        non_ipv4[12..14].copy_from_slice(&ETHERTYPE_ARP.to_be_bytes());
        assert_eq!(client.ingest_ethernet_frame(&non_ipv4, t4, 100_500), None);

        // 3. Non-UDP IPv4 protocol (ICMPv4) with valid IPv4 checksum.
        let mut non_udp = valid_reply;
        non_udp[ETHERNET_HEADER_LEN + 9] = IP_PROTO_ICMPV4;
        recompute_ipv4_header_checksum(&mut non_udp);
        assert_eq!(client.ingest_ethernet_frame(&non_udp, t4, 100_500), None);

        // 4. Corrupted IPv4 header checksum.
        let mut bad_ip_csum = valid_reply;
        bad_ip_csum[ETHERNET_HEADER_LEN + 10] ^= 0x01;
        assert_eq!(
            client.ingest_ethernet_frame(&bad_ip_csum, t4, 100_500),
            None
        );

        // 5. Fragmented IPv4 packet (More Fragments and non-zero offset).
        for frag_bits in [0x2000u16, 0x0001u16, 0x6000u16] {
            let mut frag = valid_reply;
            frag[ETHERNET_HEADER_LEN + 6..ETHERNET_HEADER_LEN + 8]
                .copy_from_slice(&frag_bits.to_be_bytes());
            recompute_ipv4_header_checksum(&mut frag);
            assert_eq!(client.ingest_ethernet_frame(&frag, t4, 100_500), None);
        }

        // 6. Corrupted UDP checksum.
        let mut bad_udp_csum = valid_reply;
        bad_udp_csum[SNTP_FRAME_LEN - 1] ^= 0x80;
        assert_eq!(
            client.ingest_ethernet_frame(&bad_udp_csum, t4, 100_500),
            None
        );

        // 7. Wrong UDP source port, wrong UDP destination port, wrong server IP.
        let valid_payload = &valid_reply[ETH_IPV4_UDP_HEADER_LEN..];
        let mut wrong_frame = [0u8; SNTP_FRAME_LEN];
        let len = wrap_udp_frame(
            SERVER_MAC,
            CLIENT_MAC,
            SERVER_IP,
            CLIENT_IP,
            SNTP_PORT + 1,
            client.client_port(),
            valid_payload,
            &mut wrong_frame,
        );
        assert_eq!(
            client.ingest_ethernet_frame(&wrong_frame[..len], t4, 100_500),
            None
        );
        let len = wrap_udp_frame(
            SERVER_MAC,
            CLIENT_MAC,
            SERVER_IP,
            CLIENT_IP,
            SNTP_PORT,
            client.client_port().wrapping_add(1),
            valid_payload,
            &mut wrong_frame,
        );
        assert_eq!(
            client.ingest_ethernet_frame(&wrong_frame[..len], t4, 100_500),
            None
        );
        let len = wrap_udp_frame(
            OTHER_MAC,
            CLIENT_MAC,
            OTHER_IP,
            CLIENT_IP,
            SNTP_PORT,
            client.client_port(),
            valid_payload,
            &mut wrong_frame,
        );
        assert_eq!(
            client.ingest_ethernet_frame(&wrong_frame[..len], t4, 100_500),
            None
        );

        assert_eq!(client.stats().rejected, 0);
        assert!(client.has_pending());

        // --- Server-matching UDP/123 frames with invalid SNTP payloads (increment rejected) ---
        let base_pkt = SntpPacket::parse(valid_payload).unwrap();
        let mut expected_rejected = 0u32;

        // 8. Truncated SNTP payload (< 48 bytes).
        let mut short_udp = [0u8; ETH_IPV4_UDP_HEADER_LEN + 47];
        let short_len = wrap_udp_frame(
            SERVER_MAC,
            CLIENT_MAC,
            SERVER_IP,
            CLIENT_IP,
            SNTP_PORT,
            client.client_port(),
            &valid_payload[..SNTP_PACKET_LEN - 1],
            &mut short_udp,
        );
        assert_eq!(
            client.ingest_ethernet_frame(&short_udp[..short_len], t4, 100_500),
            None
        );
        expected_rejected += 1;

        // 9. Stratum 0 (Kiss-o'-Death), 16 (unsynchronized), and 255.
        for bad_stratum in [0u8, 16, 255] {
            let mut bad = base_pkt;
            bad.stratum = bad_stratum;
            let mut sntp_bytes = [0u8; SNTP_PACKET_LEN];
            bad.encode(&mut sntp_bytes);
            let len = wrap_udp_frame(
                SERVER_MAC,
                CLIENT_MAC,
                SERVER_IP,
                CLIENT_IP,
                SNTP_PORT,
                client.client_port(),
                &sntp_bytes,
                &mut wrong_frame,
            );
            assert_eq!(
                client.ingest_ethernet_frame(&wrong_frame[..len], t4, 100_500),
                None
            );
            expected_rejected += 1;
        }

        // 10. Wrong originate timestamp echo.
        let mut bad_orig = base_pkt;
        bad_orig.originate_ts = NtpTimestamp::new(
            base_pkt.originate_ts.seconds,
            base_pkt.originate_ts.fraction.wrapping_add(1),
        );
        let mut sntp_bytes = [0u8; SNTP_PACKET_LEN];
        bad_orig.encode(&mut sntp_bytes);
        let len = wrap_udp_frame(
            SERVER_MAC,
            CLIENT_MAC,
            SERVER_IP,
            CLIENT_IP,
            SNTP_PORT,
            client.client_port(),
            &sntp_bytes,
            &mut wrong_frame,
        );
        assert_eq!(
            client.ingest_ethernet_frame(&wrong_frame[..len], t4, 100_500),
            None
        );
        expected_rejected += 1;

        // 11. Leap indicator 3 (unsynchronized).
        let mut bad_leap = base_pkt;
        bad_leap.leap = 3;
        bad_leap.encode(&mut sntp_bytes);
        let len = wrap_udp_frame(
            SERVER_MAC,
            CLIENT_MAC,
            SERVER_IP,
            CLIENT_IP,
            SNTP_PORT,
            client.client_port(),
            &sntp_bytes,
            &mut wrong_frame,
        );
        assert_eq!(
            client.ingest_ethernet_frame(&wrong_frame[..len], t4, 100_500),
            None
        );
        expected_rejected += 1;

        // 12. Non-Server NTP modes (Client, Broadcast, raw mode 0).
        for bad_mode in [NtpMode::Client, NtpMode::Broadcast] {
            let mut bad = base_pkt;
            bad.mode = bad_mode;
            bad.encode(&mut sntp_bytes);
            let len = wrap_udp_frame(
                SERVER_MAC,
                CLIENT_MAC,
                SERVER_IP,
                CLIENT_IP,
                SNTP_PORT,
                client.client_port(),
                &sntp_bytes,
                &mut wrong_frame,
            );
            assert_eq!(
                client.ingest_ethernet_frame(&wrong_frame[..len], t4, 100_500),
                None
            );
            expected_rejected += 1;
        }
        base_pkt.encode(&mut sntp_bytes);
        sntp_bytes[0] = NTP_VERSION_4 << 3; // mode 0 (reserved)
        let len = wrap_udp_frame(
            SERVER_MAC,
            CLIENT_MAC,
            SERVER_IP,
            CLIENT_IP,
            SNTP_PORT,
            client.client_port(),
            &sntp_bytes,
            &mut wrong_frame,
        );
        assert_eq!(
            client.ingest_ethernet_frame(&wrong_frame[..len], t4, 100_500),
            None
        );
        expected_rejected += 1;

        // 13. Unsupported NTP version (2) and zero transmit timestamp.
        let mut bad_ver = base_pkt;
        bad_ver.version = 2;
        bad_ver.encode(&mut sntp_bytes);
        let len = wrap_udp_frame(
            SERVER_MAC,
            CLIENT_MAC,
            SERVER_IP,
            CLIENT_IP,
            SNTP_PORT,
            client.client_port(),
            &sntp_bytes,
            &mut wrong_frame,
        );
        assert_eq!(
            client.ingest_ethernet_frame(&wrong_frame[..len], t4, 100_500),
            None
        );
        expected_rejected += 1;

        let mut bad_tx = base_pkt;
        bad_tx.transmit_ts = NtpTimestamp::ZERO;
        bad_tx.encode(&mut sntp_bytes);
        let len = wrap_udp_frame(
            SERVER_MAC,
            CLIENT_MAC,
            SERVER_IP,
            CLIENT_IP,
            SNTP_PORT,
            client.client_port(),
            &sntp_bytes,
            &mut wrong_frame,
        );
        assert_eq!(
            client.ingest_ethernet_frame(&wrong_frame[..len], t4, 100_500),
            None
        );
        expected_rejected += 1;

        // 14. Out-of-range client receive timestamp.
        assert_eq!(
            client.ingest_ethernet_frame(&valid_reply, u64::MAX, 100_500),
            None
        );
        expected_rejected += 1;

        // Pending request stayed intact through every invalid/spoofed packet.
        assert!(client.has_pending());
        assert_eq!(client.stats().received, 0);
        assert_eq!(client.stats().rejected, expected_rejected);

        // 15. Valid reply with trailing Ethernet padding is trimmed and accepted.
        let mut padded_reply = [0xAAu8; SNTP_FRAME_LEN + UDP_HEADER_LEN];
        padded_reply[..SNTP_FRAME_LEN].copy_from_slice(&valid_reply);
        let sample = client
            .ingest_ethernet_frame(&padded_reply, t4, 100_500)
            .unwrap();
        assert_eq!(sample.server_ip, SERVER_IP);
        assert_eq!(sample.stratum, 2);
        assert_eq!(sample.reference_id, *b"LOCL");
        assert_eq!(sample.offset_us, 1_800);
        assert_eq!(sample.rtt_us, 400);
        assert!(!client.has_pending());
        assert_eq!(client.stats().received, 1);
        assert_eq!(client.stats().rejected, expected_rejected);

        // 16. Replay of the same valid frame when idle is ignored without changing stats.
        assert_eq!(
            client.ingest_ethernet_frame(&valid_reply, t4 + 100, 100_600),
            None
        );
        assert_eq!(client.stats().received, 1);
        assert_eq!(client.stats().rejected, expected_rejected);
    }

    #[test]
    fn build_sntp_request_validates_arguments_and_buffer_size() {
        let mut client = SntpClockClient::new();
        let mut out = [0u8; SNTP_FRAME_LEN];
        let now_unix_us = 1_764_315_142_000_000u64;

        // Unspecified source or server IP is rejected with INVALID_ARGUMENT.
        assert_eq!(
            client.build_sntp_request_frame(
                CLIENT_MAC,
                SERVER_MAC,
                Ipv4Addr::UNSPECIFIED,
                SERVER_IP,
                now_unix_us,
                100,
                &mut out,
            ),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            client.build_sntp_request_frame(
                CLIENT_MAC,
                SERVER_MAC,
                CLIENT_IP,
                Ipv4Addr::UNSPECIFIED,
                now_unix_us,
                100,
                &mut out,
            ),
            Err(Status::INVALID_ARGUMENT)
        );

        // Output buffers shorter than SNTP_FRAME_LEN are rejected with BUFFER_TOO_SMALL.
        for short_len in [0usize, 14, ETH_IPV4_UDP_HEADER_LEN, SNTP_FRAME_LEN - 1] {
            assert_eq!(
                client.build_sntp_request_frame(
                    CLIENT_MAC,
                    SERVER_MAC,
                    CLIENT_IP,
                    SERVER_IP,
                    now_unix_us,
                    100,
                    &mut out[..short_len],
                ),
                Err(Status::BUFFER_TOO_SMALL)
            );
        }

        // Unrepresentable NTP era-0 timestamp fails with INVALID_ARGUMENT without mutating state.
        assert_eq!(
            client.build_sntp_request_frame(
                CLIENT_MAC,
                SERVER_MAC,
                CLIENT_IP,
                SERVER_IP,
                u64::MAX,
                100,
                &mut out,
            ),
            Err(Status::INVALID_ARGUMENT)
        );

        assert!(!client.has_pending());
        assert_eq!(client.pending(), None);
        assert_eq!(client.stats(), SntpClientStats::zero());
    }
}
