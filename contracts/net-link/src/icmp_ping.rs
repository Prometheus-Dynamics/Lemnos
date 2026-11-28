//! Zero-allocation `#![no_std]` RFC 792 ICMPv4 Echo (ping) client.
//!
//! Builds complete Ethernet II + IPv4 + ICMPv4 Echo Request frames, tracks in-flight requests in a
//! fixed-capacity inline table, matches incoming ICMPv4 Echo Reply frames with wrap-safe
//! microsecond round-trip timing, and expires timed-out requests without heap allocation,
//! floating-point math, 64-bit division, or `unsafe` code.

use crate::frame::{
    ETHERNET_HEADER_LEN, ETHERTYPE_IPV4, EthernetHeader, IPV4_DEFAULT_TTL, IPV4_MIN_HEADER_LEN,
    Ipv4Header, build_eth_ipv4_packet,
};
use crate::icmp::{
    ICMPV4_HEADER_LEN, ICMPV4_TYPE_ECHO_REPLY, ICMPV4_TYPE_ECHO_REQUEST, IP_PROTO_ICMPV4,
    internet_checksum, verify_internet_checksum,
};
use crate::{Ipv4Addr, MacAddr};
use lemnos_core::{Result, Status};

/// Default ICMPv4 Echo payload length in bytes (`4`-byte send timestamp tag plus `4`-byte magic).
pub const DEFAULT_PING_PAYLOAD_LEN: usize = 8;

/// Wire length in bytes of a complete Ethernet II + IPv4 + ICMPv4 Echo Request frame (`50`).
pub const PING_ECHO_FRAME_LEN: usize =
    ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + ICMPV4_HEADER_LEN + DEFAULT_PING_PAYLOAD_LEN;

/// Default maximum number of concurrent in-flight Echo Requests tracked by [`IcmpPingClient`].
pub const DEFAULT_PING_MAX_INFLIGHT: usize = 8;

/// Default ICMPv4 Echo timeout in microseconds (1 second).
pub const DEFAULT_PING_TIMEOUT_US: u32 = 1_000_000;

/// Four-byte ASCII magic suffix embedded in the default Echo Request payload.
const PING_PAYLOAD_MAGIC: [u8; 4] = *b"LPNG";

/// Bitmask covering the IPv4 More Fragments flag (`0x2000`) and 13-bit fragment offset (`0x1FFF`).
const IPV4_FRAG_MASK: u16 = 0x3FFF;

/// Matched ICMPv4 Echo Reply metadata returned by [`IcmpPingClient::ingest_ethernet_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PingReply {
    /// IPv4 address of the replying peer.
    pub peer_ip: Ipv4Addr,
    /// Matched ICMPv4 Echo identifier.
    pub id: u16,
    /// Matched ICMPv4 Echo sequence number.
    pub seq: u16,
    /// Wrap-safe round-trip time in microseconds (`now_us.wrapping_sub(sent_at_us)`).
    pub rtt_us: u32,
}

/// Active in-flight ICMPv4 Echo Request entry stored inline inside [`IcmpPingClient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PingInflightEntry {
    /// Destination peer IPv4 address.
    pub peer_ip: Ipv4Addr,
    /// ICMPv4 Echo identifier.
    pub id: u16,
    /// ICMPv4 Echo sequence number.
    pub seq: u16,
    /// Wrap-safe monotonic send timestamp in microseconds.
    pub sent_at_us: u32,
}

impl PingInflightEntry {
    /// Zeroed placeholder entry usable for stack-allocated
    /// [`IcmpPingClient::snapshot_inflight`] buffers in `const` and `#![no_std]` contexts.
    pub const EMPTY: Self = Self {
        peer_ip: Ipv4Addr::UNSPECIFIED,
        id: 0,
        seq: 0,
        sent_at_us: 0,
    };

    /// Returns a zeroed placeholder entry equivalent to [`Self::EMPTY`].
    pub const fn empty() -> Self {
        Self::EMPTY
    }
}

impl Default for PingInflightEntry {
    fn default() -> Self {
        Self::EMPTY
    }
}

/// Saturating packet counters and round-trip time statistics for [`IcmpPingClient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PingStats {
    /// Total Echo Requests encoded and recorded as in-flight.
    pub sent: u32,
    /// Total matching Echo Replies received.
    pub received: u32,
    /// Total in-flight Echo Requests expired by [`IcmpPingClient::expire_timeouts`].
    pub timed_out: u32,
    /// Round-trip time in microseconds of the most recent matching reply (`0` before any reply).
    pub last_rtt_us: u32,
    /// Minimum observed round-trip time in microseconds (`0` before any reply).
    pub min_rtt_us: u32,
    /// Maximum observed round-trip time in microseconds (`0` before any reply).
    pub max_rtt_us: u32,
}

impl PingStats {
    /// Returns zeroed ping statistics usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            sent: 0,
            received: 0,
            timed_out: 0,
            last_rtt_us: 0,
            min_rtt_us: 0,
            max_rtt_us: 0,
        }
    }
}

/// Fixed-capacity zero-allocation RFC 792 ICMPv4 Echo (ping) client.
///
/// Tracks up to `MAX_INFLIGHT` outstanding Echo Requests inline, builds raw Ethernet II + IPv4 +
/// ICMPv4 Echo Request frames into caller-supplied buffers, matches incoming Echo Replies by
/// `(peer_ip, id, seq)`, measures wrap-safe microsecond RTTs, and expires timed-out entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IcmpPingClient<const MAX_INFLIGHT: usize> {
    inflight: [Option<PingInflightEntry>; MAX_INFLIGHT],
    next_seq: u16,
    last_sent_seq: u16,
    next_ip_id: u16,
    stats: PingStats,
}

impl<const MAX_INFLIGHT: usize> IcmpPingClient<MAX_INFLIGHT> {
    /// Creates an empty ping client with sequence numbers starting at `1` and zeroed statistics.
    pub const fn new() -> Self {
        Self {
            inflight: [None; MAX_INFLIGHT],
            next_seq: 1,
            last_sent_seq: 0,
            next_ip_id: 1,
            stats: PingStats::zero(),
        }
    }

    /// Returns the fixed maximum number of concurrent in-flight requests (`MAX_INFLIGHT`).
    pub const fn capacity(&self) -> usize {
        MAX_INFLIGHT
    }

    /// Returns the ICMPv4 sequence number that will be assigned to the next Echo Request.
    pub const fn next_seq(&self) -> u16 {
        self.next_seq
    }

    /// Returns the ICMPv4 sequence number most recently transmitted (`0` before the first send).
    pub const fn last_sent_seq(&self) -> u16 {
        self.last_sent_seq
    }

    /// Returns a copy of the cumulative packet and RTT statistics.
    pub const fn stats(&self) -> PingStats {
        self.stats
    }

    /// Returns the number of currently active in-flight Echo Requests.
    pub fn inflight_len(&self) -> usize {
        let mut count = 0usize;
        for slot in &self.inflight {
            if slot.is_some() {
                count += 1;
            }
        }
        count
    }

    /// Returns `true` when no Echo Requests are currently in flight.
    pub fn is_empty(&self) -> bool {
        self.inflight_len() == 0
    }

    /// Clears all in-flight Echo Request slots while preserving sequence counters and statistics.
    pub fn clear(&mut self) {
        self.inflight = [None; MAX_INFLIGHT];
    }

    /// Resets cumulative packet and RTT statistics to zero while preserving in-flight slots.
    pub fn reset_stats(&mut self) {
        self.stats = PingStats::zero();
    }

    /// Copies up to `out.len()` active in-flight entries into `out` and returns the count written.
    pub fn snapshot_inflight(&self, out: &mut [PingInflightEntry]) -> usize {
        let mut written = 0usize;
        for slot in &self.inflight {
            if let Some(entry) = *slot {
                if written >= out.len() {
                    break;
                }
                out[written] = entry;
                written += 1;
            }
        }
        written
    }

    /// Encodes a [`PING_ECHO_FRAME_LEN`]-byte Ethernet II + IPv4 + ICMPv4 Echo Request frame into
    /// `out`, records it in a free in-flight slot, and returns `(seq, written)`.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` when `src_ip` or `dst_ip` is `0.0.0.0`,
    /// `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < PING_ECHO_FRAME_LEN`, or
    /// `Err(Status::BUSY)` when all `MAX_INFLIGHT` slots are occupied. Leaves client state
    /// unchanged on any error.
    #[allow(clippy::too_many_arguments)]
    pub fn build_echo_request_frame_with_seq(
        &mut self,
        src_mac: MacAddr,
        dst_mac: MacAddr,
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        id: u16,
        now_us: u32,
        out: &mut [u8],
    ) -> Result<(u16, usize)> {
        if src_ip.is_unspecified() || dst_ip.is_unspecified() {
            return Err(Status::INVALID_ARGUMENT);
        }
        if out.len() < PING_ECHO_FRAME_LEN {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        let Some(free_slot) = self.inflight.iter().position(Option::is_none) else {
            return Err(Status::BUSY);
        };

        let seq = self.next_seq;
        let mut icmp = [0u8; ICMPV4_HEADER_LEN + DEFAULT_PING_PAYLOAD_LEN];
        icmp[0] = ICMPV4_TYPE_ECHO_REQUEST;
        icmp[1] = 0;
        icmp[2] = 0;
        icmp[3] = 0;
        icmp[4..6].copy_from_slice(&id.to_be_bytes());
        icmp[6..8].copy_from_slice(&seq.to_be_bytes());
        icmp[8..12].copy_from_slice(&now_us.to_be_bytes());
        icmp[12..16].copy_from_slice(&PING_PAYLOAD_MAGIC);
        let csum = internet_checksum(&icmp).to_be_bytes();
        icmp[2] = csum[0];
        icmp[3] = csum[1];

        let ip_id = self.next_ip_id;
        let written = build_eth_ipv4_packet(
            src_mac,
            dst_mac,
            src_ip,
            dst_ip,
            IP_PROTO_ICMPV4,
            IPV4_DEFAULT_TTL,
            ip_id,
            &icmp,
            out,
        )?;

        let _ = self.alloc_ip_id();
        self.next_seq = seq.wrapping_add(1);
        self.last_sent_seq = seq;
        self.inflight[free_slot] = Some(PingInflightEntry {
            peer_ip: dst_ip,
            id,
            seq,
            sent_at_us: now_us,
        });
        self.stats.sent = self.stats.sent.saturating_add(1);

        Ok((seq, written))
    }

    /// Encodes a [`PING_ECHO_FRAME_LEN`]-byte Ethernet II + IPv4 + ICMPv4 Echo Request frame into
    /// `out`, records it in a free in-flight slot, and returns the number of bytes written.
    ///
    /// The assigned sequence number can be read from [`Self::last_sent_seq`] after a successful
    /// call, or obtained directly via [`Self::build_echo_request_frame_with_seq`].
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` when `src_ip` or `dst_ip` is `0.0.0.0`,
    /// `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < PING_ECHO_FRAME_LEN`, or
    /// `Err(Status::BUSY)` when all `MAX_INFLIGHT` slots are occupied.
    #[allow(clippy::too_many_arguments)]
    pub fn build_echo_request_frame(
        &mut self,
        src_mac: MacAddr,
        dst_mac: MacAddr,
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        id: u16,
        now_us: u32,
        out: &mut [u8],
    ) -> Result<usize> {
        let (_seq, written) = self
            .build_echo_request_frame_with_seq(src_mac, dst_mac, src_ip, dst_ip, id, now_us, out)?;
        Ok(written)
    }

    /// Validates an untrusted incoming Ethernet II frame and matches an ICMPv4 Echo Reply against
    /// the in-flight table.
    ///
    /// Rejects malformed, truncated, non-IPv4, fragmented, non-ICMPv4, non-Echo-Reply, bad
    /// checksum, and unmatched frames by returning `None`. On a match, frees the in-flight slot,
    /// updates [`PingStats`] with wrap-safe microsecond RTT, and returns `Some(PingReply)`.
    pub fn ingest_ethernet_frame(&mut self, frame: &[u8], now_us: u32) -> Option<PingReply> {
        let Ok((eth, eth_payload)) = EthernetHeader::parse(frame) else {
            return None;
        };
        if eth.ethertype != ETHERTYPE_IPV4 {
            return None;
        }
        let Ok((ipv4, ip_payload)) = Ipv4Header::parse(eth_payload) else {
            return None;
        };
        if (ipv4.flags_frag_offset & IPV4_FRAG_MASK) != 0 {
            return None;
        }
        if ipv4.protocol != IP_PROTO_ICMPV4 {
            return None;
        }
        if ip_payload.len() < ICMPV4_HEADER_LEN {
            return None;
        }
        if ip_payload[0] != ICMPV4_TYPE_ECHO_REPLY || ip_payload[1] != 0 {
            return None;
        }
        if !verify_internet_checksum(ip_payload) {
            return None;
        }

        let id = u16::from_be_bytes([ip_payload[4], ip_payload[5]]);
        let seq = u16::from_be_bytes([ip_payload[6], ip_payload[7]]);

        for slot in &mut self.inflight {
            if let Some(entry) = *slot
                && entry.peer_ip == ipv4.src_ip
                && entry.id == id
                && entry.seq == seq
            {
                *slot = None;
                let rtt_us = now_us.wrapping_sub(entry.sent_at_us);
                if self.stats.received == 0 {
                    self.stats.min_rtt_us = rtt_us;
                    self.stats.max_rtt_us = rtt_us;
                } else {
                    if rtt_us < self.stats.min_rtt_us {
                        self.stats.min_rtt_us = rtt_us;
                    }
                    if rtt_us > self.stats.max_rtt_us {
                        self.stats.max_rtt_us = rtt_us;
                    }
                }
                self.stats.last_rtt_us = rtt_us;
                self.stats.received = self.stats.received.saturating_add(1);
                return Some(PingReply {
                    peer_ip: entry.peer_ip,
                    id,
                    seq,
                    rtt_us,
                });
            }
        }

        None
    }

    /// Expires all in-flight Echo Requests whose wrap-safe elapsed age
    /// `now_us.wrapping_sub(sent_at_us) >= timeout_us`, frees their slots, adds the expired count
    /// to [`PingStats::timed_out`], and returns the number expired.
    pub fn expire_timeouts(&mut self, now_us: u32, timeout_us: u32) -> u32 {
        let mut expired = 0u32;
        for slot in &mut self.inflight {
            if let Some(entry) = *slot
                && now_us.wrapping_sub(entry.sent_at_us) >= timeout_us
            {
                *slot = None;
                expired = expired.saturating_add(1);
            }
        }
        self.stats.timed_out = self.stats.timed_out.saturating_add(expired);
        expired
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

impl<const MAX_INFLIGHT: usize> Default for IcmpPingClient<MAX_INFLIGHT> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::icmp::handle_icmpv4_echo_request;
    use crate::link_local::ETHERTYPE_ARP;
    use crate::responder::{ResponderAction, StaticLinkResponder};

    const LOCAL_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x01]);
    const PEER_A_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    const PEER_B_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02]);

    const LOCAL_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 1);
    const PEER_A_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 2);
    const PEER_B_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 3);

    fn reply_via_icmp_helper(req_frame: &[u8], out: &mut [u8]) -> usize {
        let (eth, ip_bytes) = EthernetHeader::parse(req_frame).unwrap();
        let (ipv4, icmp_req) = Ipv4Header::parse(ip_bytes).unwrap();
        let mut icmp_reply = [0u8; 64];
        let info = handle_icmpv4_echo_request(icmp_req, &mut icmp_reply).unwrap();
        build_eth_ipv4_packet(
            eth.dst_mac,
            eth.src_mac,
            ipv4.dst_ip,
            ipv4.src_ip,
            IP_PROTO_ICMPV4,
            IPV4_DEFAULT_TTL,
            ipv4.identification.wrapping_add(1),
            &icmp_reply[..info.packet_len],
            out,
        )
        .unwrap()
    }

    fn recompute_ipv4_header_checksum(frame: &mut [u8]) {
        let ip_end = ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN;
        frame[ETHERNET_HEADER_LEN + 10] = 0;
        frame[ETHERNET_HEADER_LEN + 11] = 0;
        let csum = internet_checksum(&frame[ETHERNET_HEADER_LEN..ip_end]).to_be_bytes();
        frame[ETHERNET_HEADER_LEN + 10] = csum[0];
        frame[ETHERNET_HEADER_LEN + 11] = csum[1];
    }

    fn recompute_icmp_checksum(frame: &mut [u8], frame_len: usize) {
        let icmp_start = ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN;
        frame[icmp_start + 2] = 0;
        frame[icmp_start + 3] = 0;
        let csum = internet_checksum(&frame[icmp_start..frame_len]).to_be_bytes();
        frame[icmp_start + 2] = csum[0];
        frame[icmp_start + 3] = csum[1];
    }

    #[test]
    fn constants_and_const_constructors() {
        let payload_len = DEFAULT_PING_PAYLOAD_LEN;
        let frame_len = PING_ECHO_FRAME_LEN;
        let max_inflight = DEFAULT_PING_MAX_INFLIGHT;
        let timeout_us = DEFAULT_PING_TIMEOUT_US;

        assert_eq!(payload_len, 8);
        assert_eq!(frame_len, 50);
        assert_eq!(
            frame_len,
            ETHERNET_HEADER_LEN
                + IPV4_MIN_HEADER_LEN
                + ICMPV4_HEADER_LEN
                + DEFAULT_PING_PAYLOAD_LEN
        );
        assert_eq!(max_inflight, 8);
        assert_eq!(timeout_us, 1_000_000);

        const CONST_CLIENT: IcmpPingClient<DEFAULT_PING_MAX_INFLIGHT> = IcmpPingClient::new();
        const CONST_ZERO_CAP: IcmpPingClient<0> = IcmpPingClient::new();
        const CONST_STATS: PingStats = PingStats::zero();
        const CONST_EMPTY_ENTRY: PingInflightEntry = PingInflightEntry::empty();
        const CONST_CAP: usize = CONST_CLIENT.capacity();
        const CONST_NEXT_SEQ: u16 = CONST_CLIENT.next_seq();
        const CONST_LAST_SEQ: u16 = CONST_CLIENT.last_sent_seq();
        const CONST_CLIENT_STATS: PingStats = CONST_CLIENT.stats();

        let cap = CONST_CAP;
        let next_seq = CONST_NEXT_SEQ;
        let last_seq = CONST_LAST_SEQ;
        let client_stats = CONST_CLIENT_STATS;

        assert_eq!(cap, 8);
        assert_eq!(next_seq, 1);
        assert_eq!(last_seq, 0);
        assert_eq!(client_stats, CONST_STATS);
        assert_eq!(PingStats::default(), CONST_STATS);
        assert_eq!(CONST_EMPTY_ENTRY, PingInflightEntry::EMPTY);
        assert_eq!(PingInflightEntry::default(), PingInflightEntry::EMPTY);
        assert_eq!(CONST_CLIENT.inflight_len(), 0);
        assert!(CONST_CLIENT.is_empty());

        let default_client: IcmpPingClient<4> = IcmpPingClient::default();
        assert_eq!(default_client.capacity(), 4);
        assert_eq!(default_client.next_seq(), 1);
        assert!(default_client.is_empty());

        // Zero-capacity client always rejects sends with BUSY and leaves state untouched.
        let mut zero_cap = CONST_ZERO_CAP;
        assert_eq!(zero_cap.capacity(), 0);
        assert!(zero_cap.is_empty());
        let mut out = [0u8; PING_ECHO_FRAME_LEN];
        assert_eq!(
            zero_cap.build_echo_request_frame(
                LOCAL_MAC, PEER_A_MAC, LOCAL_IP, PEER_A_IP, 0x1234, 1_000, &mut out
            ),
            Err(Status::BUSY)
        );
        assert_eq!(zero_cap.next_seq(), 1);
        assert_eq!(zero_cap.last_sent_seq(), 0);
        assert_eq!(zero_cap.stats(), PingStats::zero());
    }

    #[test]
    fn roundtrip_with_responder_and_icmp_helper() {
        let mut client: IcmpPingClient<4> = IcmpPingClient::new();
        let mut responder = StaticLinkResponder::new(PEER_A_MAC, PEER_A_IP);
        let mut req_buf = [0u8; 64];
        let mut reply_buf = [0u8; 64];

        // 1. Round-trip through StaticLinkResponder.
        let req_len = client
            .build_echo_request_frame(
                LOCAL_MAC,
                PEER_A_MAC,
                LOCAL_IP,
                PEER_A_IP,
                0xBEEF,
                10_000,
                &mut req_buf,
            )
            .unwrap();
        assert_eq!(req_len, PING_ECHO_FRAME_LEN);
        assert_eq!(client.last_sent_seq(), 1);
        assert_eq!(client.next_seq(), 2);
        assert_eq!(client.inflight_len(), 1);
        assert!(!client.is_empty());

        // Verify raw wire headers and checksums on the request frame.
        let (eth, ip_bytes) = EthernetHeader::parse(&req_buf[..req_len]).unwrap();
        assert_eq!(eth.src_mac, LOCAL_MAC);
        assert_eq!(eth.dst_mac, PEER_A_MAC);
        assert_eq!(eth.ethertype, ETHERTYPE_IPV4);
        let (ipv4, icmp_bytes) = Ipv4Header::parse(ip_bytes).unwrap();
        assert_eq!(ipv4.src_ip, LOCAL_IP);
        assert_eq!(ipv4.dst_ip, PEER_A_IP);
        assert_eq!(ipv4.protocol, IP_PROTO_ICMPV4);
        assert_eq!(ipv4.ttl, IPV4_DEFAULT_TTL);
        assert_eq!(
            ipv4.total_len as usize,
            IPV4_MIN_HEADER_LEN + ICMPV4_HEADER_LEN + DEFAULT_PING_PAYLOAD_LEN
        );
        assert_eq!(icmp_bytes[0], ICMPV4_TYPE_ECHO_REQUEST);
        assert_eq!(icmp_bytes[1], 0);
        assert!(verify_internet_checksum(icmp_bytes));
        assert_eq!(u16::from_be_bytes([icmp_bytes[4], icmp_bytes[5]]), 0xBEEF);
        assert_eq!(u16::from_be_bytes([icmp_bytes[6], icmp_bytes[7]]), 1);
        assert_eq!(
            u32::from_be_bytes([icmp_bytes[8], icmp_bytes[9], icmp_bytes[10], icmp_bytes[11]]),
            10_000
        );
        assert_eq!(&icmp_bytes[12..16], b"LPNG");

        let ResponderAction::Reply(reply_len) =
            responder.handle_ethernet_frame(&req_buf[..req_len], 0, &mut reply_buf)
        else {
            panic!("expected StaticLinkResponder to reply to ICMPv4 Echo Request");
        };
        assert_eq!(reply_len, PING_ECHO_FRAME_LEN);

        let reply = client
            .ingest_ethernet_frame(&reply_buf[..reply_len], 10_350)
            .unwrap();
        assert_eq!(
            reply,
            PingReply {
                peer_ip: PEER_A_IP,
                id: 0xBEEF,
                seq: 1,
                rtt_us: 350,
            }
        );
        assert!(client.is_empty());
        assert_eq!(
            client.stats(),
            PingStats {
                sent: 1,
                received: 1,
                timed_out: 0,
                last_rtt_us: 350,
                min_rtt_us: 350,
                max_rtt_us: 350,
            }
        );

        // 2. Faster second ping via handle_icmpv4_echo_request updates min_rtt_us and last_rtt_us.
        let (seq2, req2_len) = client
            .build_echo_request_frame_with_seq(
                LOCAL_MAC,
                PEER_A_MAC,
                LOCAL_IP,
                PEER_A_IP,
                0xBEEF,
                20_000,
                &mut req_buf,
            )
            .unwrap();
        assert_eq!(seq2, 2);
        let reply2_len = reply_via_icmp_helper(&req_buf[..req2_len], &mut reply_buf);
        let reply2 = client
            .ingest_ethernet_frame(&reply_buf[..reply2_len], 20_120)
            .unwrap();
        assert_eq!(reply2.seq, 2);
        assert_eq!(reply2.rtt_us, 120);
        assert_eq!(
            client.stats(),
            PingStats {
                sent: 2,
                received: 2,
                timed_out: 0,
                last_rtt_us: 120,
                min_rtt_us: 120,
                max_rtt_us: 350,
            }
        );

        // 3. Slower third ping updates max_rtt_us and last_rtt_us.
        let req3_len = client
            .build_echo_request_frame(
                LOCAL_MAC,
                PEER_A_MAC,
                LOCAL_IP,
                PEER_A_IP,
                0xBEEF,
                30_000,
                &mut req_buf,
            )
            .unwrap();
        let reply3_len = reply_via_icmp_helper(&req_buf[..req3_len], &mut reply_buf);
        let reply3 = client
            .ingest_ethernet_frame(&reply_buf[..reply3_len], 30_900)
            .unwrap();
        assert_eq!(reply3.seq, 3);
        assert_eq!(reply3.rtt_us, 900);
        assert_eq!(
            client.stats(),
            PingStats {
                sent: 3,
                received: 3,
                timed_out: 0,
                last_rtt_us: 900,
                min_rtt_us: 120,
                max_rtt_us: 900,
            }
        );

        // 4. clear() drops in-flight slots without clearing stats; reset_stats() zeroes stats.
        let _ = client
            .build_echo_request_frame(
                LOCAL_MAC,
                PEER_A_MAC,
                LOCAL_IP,
                PEER_A_IP,
                0xBEEF,
                40_000,
                &mut req_buf,
            )
            .unwrap();
        assert_eq!(client.inflight_len(), 1);
        client.clear();
        assert!(client.is_empty());
        assert_eq!(client.stats().sent, 4);
        assert_eq!(client.stats().received, 3);

        client.reset_stats();
        assert_eq!(client.stats(), PingStats::zero());
    }

    #[test]
    fn concurrent_inflight_peers_out_of_order_and_snapshot() {
        let mut client: IcmpPingClient<4> = IcmpPingClient::new();
        let mut req1 = [0u8; PING_ECHO_FRAME_LEN];
        let mut req2 = [0u8; PING_ECHO_FRAME_LEN];
        let mut req3 = [0u8; PING_ECHO_FRAME_LEN];
        let mut rep1 = [0u8; PING_ECHO_FRAME_LEN];
        let mut rep2 = [0u8; PING_ECHO_FRAME_LEN];
        let mut rep3 = [0u8; PING_ECHO_FRAME_LEN];

        let (seq1, len1) = client
            .build_echo_request_frame_with_seq(
                LOCAL_MAC, PEER_A_MAC, LOCAL_IP, PEER_A_IP, 0x0011, 1_000, &mut req1,
            )
            .unwrap();
        let (seq2, len2) = client
            .build_echo_request_frame_with_seq(
                LOCAL_MAC, PEER_B_MAC, LOCAL_IP, PEER_B_IP, 0x0022, 1_100, &mut req2,
            )
            .unwrap();
        let (seq3, len3) = client
            .build_echo_request_frame_with_seq(
                LOCAL_MAC, PEER_A_MAC, LOCAL_IP, PEER_A_IP, 0x0011, 1_200, &mut req3,
            )
            .unwrap();
        assert_eq!((seq1, seq2, seq3), (1, 2, 3));
        assert_eq!(client.inflight_len(), 3);

        // Snapshot into truncated and full buffers.
        let mut short_snap = [PingInflightEntry::EMPTY; 2];
        assert_eq!(client.snapshot_inflight(&mut short_snap), 2);
        assert_eq!(short_snap[0].peer_ip, PEER_A_IP);
        assert_eq!(short_snap[0].seq, 1);
        assert_eq!(short_snap[1].peer_ip, PEER_B_IP);
        assert_eq!(short_snap[1].seq, 2);

        let mut full_snap = [PingInflightEntry::EMPTY; 4];
        assert_eq!(client.snapshot_inflight(&mut full_snap), 3);
        assert_eq!(full_snap[2].peer_ip, PEER_A_IP);
        assert_eq!(full_snap[2].seq, 3);

        let rlen1 = reply_via_icmp_helper(&req1[..len1], &mut rep1);
        let rlen2 = reply_via_icmp_helper(&req2[..len2], &mut rep2);
        let rlen3 = reply_via_icmp_helper(&req3[..len3], &mut rep3);

        // Receive replies out of order: seq 3, then seq 1, then seq 2.
        assert_eq!(
            client.ingest_ethernet_frame(&rep3[..rlen3], 1_500),
            Some(PingReply {
                peer_ip: PEER_A_IP,
                id: 0x0011,
                seq: 3,
                rtt_us: 300,
            })
        );
        assert_eq!(client.inflight_len(), 2);

        assert_eq!(
            client.ingest_ethernet_frame(&rep1[..rlen1], 1_700),
            Some(PingReply {
                peer_ip: PEER_A_IP,
                id: 0x0011,
                seq: 1,
                rtt_us: 700,
            })
        );
        assert_eq!(client.inflight_len(), 1);

        assert_eq!(
            client.ingest_ethernet_frame(&rep2[..rlen2], 1_900),
            Some(PingReply {
                peer_ip: PEER_B_IP,
                id: 0x0022,
                seq: 2,
                rtt_us: 800,
            })
        );
        assert!(client.is_empty());
        assert_eq!(
            client.stats(),
            PingStats {
                sent: 3,
                received: 3,
                timed_out: 0,
                last_rtt_us: 800,
                min_rtt_us: 300,
                max_rtt_us: 800,
            }
        );
    }

    #[test]
    fn table_full_rejects_until_reply_or_timeout() {
        let mut client: IcmpPingClient<2> = IcmpPingClient::new();
        let mut req1 = [0u8; PING_ECHO_FRAME_LEN];
        let mut req2 = [0u8; PING_ECHO_FRAME_LEN];
        let mut req3 = [0u8; PING_ECHO_FRAME_LEN];
        let mut rep1 = [0u8; PING_ECHO_FRAME_LEN];

        let len1 = client
            .build_echo_request_frame(
                LOCAL_MAC, PEER_A_MAC, LOCAL_IP, PEER_A_IP, 0x0100, 1_000, &mut req1,
            )
            .unwrap();
        let _len2 = client
            .build_echo_request_frame(
                LOCAL_MAC, PEER_B_MAC, LOCAL_IP, PEER_B_IP, 0x0100, 1_500, &mut req2,
            )
            .unwrap();
        assert_eq!(client.inflight_len(), 2);
        assert_eq!(client.next_seq(), 3);

        // Table is full; next send fails with BUSY and does not advance sequence or stats.
        assert_eq!(
            client.build_echo_request_frame(
                LOCAL_MAC, PEER_A_MAC, LOCAL_IP, PEER_A_IP, 0x0100, 1_600, &mut req3
            ),
            Err(Status::BUSY)
        );
        assert_eq!(client.next_seq(), 3);
        assert_eq!(client.stats().sent, 2);

        // Matching reply frees one slot so sending succeeds again.
        let rlen1 = reply_via_icmp_helper(&req1[..len1], &mut rep1);
        assert!(
            client
                .ingest_ethernet_frame(&rep1[..rlen1], 1_700)
                .is_some()
        );
        assert_eq!(client.inflight_len(), 1);

        let (seq3, _) = client
            .build_echo_request_frame_with_seq(
                LOCAL_MAC, PEER_A_MAC, LOCAL_IP, PEER_A_IP, 0x0100, 2_000, &mut req3,
            )
            .unwrap();
        assert_eq!(seq3, 3);
        assert_eq!(client.inflight_len(), 2);

        // Table is full again; expire the older entry (sent at 1_500, timeout 1_000 -> expires at 2_500).
        assert_eq!(
            client.build_echo_request_frame(
                LOCAL_MAC, PEER_A_MAC, LOCAL_IP, PEER_A_IP, 0x0100, 2_400, &mut req1
            ),
            Err(Status::BUSY)
        );
        assert_eq!(client.expire_timeouts(2_500, 1_000), 1);
        assert_eq!(client.inflight_len(), 1);
        assert_eq!(client.stats().timed_out, 1);

        // Freed slot allows another request.
        let (seq4, _) = client
            .build_echo_request_frame_with_seq(
                LOCAL_MAC, PEER_A_MAC, LOCAL_IP, PEER_A_IP, 0x0100, 2_600, &mut req1,
            )
            .unwrap();
        assert_eq!(seq4, 4);
        assert_eq!(client.inflight_len(), 2);
    }

    #[test]
    fn wrap_safe_rtt_timeout_expiry_and_seq_wrap() {
        let mut client: IcmpPingClient<4> = IcmpPingClient::new();
        let mut req1 = [0u8; PING_ECHO_FRAME_LEN];
        let mut req2 = [0u8; PING_ECHO_FRAME_LEN];
        let mut rep1 = [0u8; PING_ECHO_FRAME_LEN];

        let t1 = u32::MAX - 500;
        let t2 = u32::MAX - 100;

        let len1 = client
            .build_echo_request_frame(
                LOCAL_MAC, PEER_A_MAC, LOCAL_IP, PEER_A_IP, 0xCAFE, t1, &mut req1,
            )
            .unwrap();
        let _len2 = client
            .build_echo_request_frame(
                LOCAL_MAC, PEER_B_MAC, LOCAL_IP, PEER_B_IP, 0xCAFE, t2, &mut req2,
            )
            .unwrap();

        // Reply arrives after u32::MAX -> 0 wraparound: 250 - (u32::MAX - 500) = 751 us.
        let rlen1 = reply_via_icmp_helper(&req1[..len1], &mut rep1);
        let reply1 = client.ingest_ethernet_frame(&rep1[..rlen1], 250).unwrap();
        assert_eq!(reply1.rtt_us, 751);

        // Entry 2 was sent at u32::MAX - 100; with timeout = 1_000:
        // At now_us = 898: elapsed = 898 - (u32::MAX - 100) = 999 (not expired yet).
        assert_eq!(client.expire_timeouts(898, 1_000), 0);
        assert_eq!(client.inflight_len(), 1);
        // At now_us = 899: elapsed = 1_000 (expired).
        assert_eq!(client.expire_timeouts(899, 1_000), 1);
        assert!(client.is_empty());
        assert_eq!(client.stats().timed_out, 1);

        // Sequence number wraps cleanly from u16::MAX to 0.
        client.next_seq = u16::MAX;
        let (seq_max, len_max) = client
            .build_echo_request_frame_with_seq(
                LOCAL_MAC, PEER_A_MAC, LOCAL_IP, PEER_A_IP, 0x0042, 5_000, &mut req1,
            )
            .unwrap();
        let (seq_zero, len_zero) = client
            .build_echo_request_frame_with_seq(
                LOCAL_MAC, PEER_A_MAC, LOCAL_IP, PEER_A_IP, 0x0042, 5_100, &mut req2,
            )
            .unwrap();
        assert_eq!(seq_max, u16::MAX);
        assert_eq!(seq_zero, 0);
        assert_eq!(client.next_seq(), 1);

        let rlen_max = reply_via_icmp_helper(&req1[..len_max], &mut rep1);
        assert_eq!(
            client.ingest_ethernet_frame(&rep1[..rlen_max], 5_050),
            Some(PingReply {
                peer_ip: PEER_A_IP,
                id: 0x0042,
                seq: u16::MAX,
                rtt_us: 50,
            })
        );
        let rlen_zero = reply_via_icmp_helper(&req2[..len_zero], &mut rep1);
        assert_eq!(
            client.ingest_ethernet_frame(&rep1[..rlen_zero], 5_100),
            Some(PingReply {
                peer_ip: PEER_A_IP,
                id: 0x0042,
                seq: 0,
                rtt_us: 0,
            })
        );
        assert_eq!(client.stats().min_rtt_us, 0);
    }

    #[test]
    fn fail_closed_rejection_padding_trim_and_duplicate_reply() {
        let mut client: IcmpPingClient<4> = IcmpPingClient::new();
        let mut req = [0u8; PING_ECHO_FRAME_LEN];
        let mut valid_reply = [0u8; 64];

        let req_len = client
            .build_echo_request_frame(
                LOCAL_MAC, PEER_A_MAC, LOCAL_IP, PEER_A_IP, 0x4321, 50_000, &mut req,
            )
            .unwrap();
        let reply_len = reply_via_icmp_helper(&req[..req_len], &mut valid_reply);
        assert_eq!(reply_len, PING_ECHO_FRAME_LEN);

        // 1. Truncated Ethernet / IPv4 / ICMP frames.
        assert_eq!(client.ingest_ethernet_frame(&[], 50_100), None);
        assert_eq!(
            client.ingest_ethernet_frame(&valid_reply[..ETHERNET_HEADER_LEN - 1], 50_100),
            None
        );
        assert_eq!(
            client.ingest_ethernet_frame(
                &valid_reply[..ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN - 1],
                50_100
            ),
            None
        );
        assert_eq!(
            client.ingest_ethernet_frame(
                &valid_reply[..ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + ICMPV4_HEADER_LEN - 1],
                50_100
            ),
            None
        );

        // 2. Non-IPv4 EtherType (ARP).
        let mut non_ipv4 = valid_reply;
        non_ipv4[12..14].copy_from_slice(&ETHERTYPE_ARP.to_be_bytes());
        assert_eq!(
            client.ingest_ethernet_frame(&non_ipv4[..reply_len], 50_100),
            None
        );

        // 3. Non-ICMPv4 IPv4 protocol (UDP = 17) with valid IPv4 checksum.
        let mut non_icmp = valid_reply;
        non_icmp[ETHERNET_HEADER_LEN + 9] = 17;
        recompute_ipv4_header_checksum(&mut non_icmp);
        assert_eq!(
            client.ingest_ethernet_frame(&non_icmp[..reply_len], 50_100),
            None
        );

        // 4. Corrupted IPv4 header checksum.
        let mut bad_ip_csum = valid_reply;
        bad_ip_csum[ETHERNET_HEADER_LEN + 10] ^= 0x01;
        assert_eq!(
            client.ingest_ethernet_frame(&bad_ip_csum[..reply_len], 50_100),
            None
        );

        // 5. Fragmented IPv4 packet: More Fragments flag (0x2000) and non-zero offset (0x0001).
        for frag_bits in [0x2000u16, 0x0001u16, 0x6000u16] {
            let mut frag = valid_reply;
            frag[ETHERNET_HEADER_LEN + 6..ETHERNET_HEADER_LEN + 8]
                .copy_from_slice(&frag_bits.to_be_bytes());
            recompute_ipv4_header_checksum(&mut frag);
            assert_eq!(
                client.ingest_ethernet_frame(&frag[..reply_len], 50_100),
                None
            );
        }

        // 6. Echo Request (type 8) instead of Echo Reply (type 0).
        assert_eq!(client.ingest_ethernet_frame(&req[..req_len], 50_100), None);

        // 7. Non-zero ICMP code (code 1) with valid ICMP checksum.
        let mut bad_code = valid_reply;
        bad_code[ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + 1] = 1;
        recompute_icmp_checksum(&mut bad_code, reply_len);
        assert_eq!(
            client.ingest_ethernet_frame(&bad_code[..reply_len], 50_100),
            None
        );

        // 8. Corrupted ICMP checksum.
        let mut bad_icmp_csum = valid_reply;
        bad_icmp_csum[reply_len - 1] ^= 0x80;
        assert_eq!(
            client.ingest_ethernet_frame(&bad_icmp_csum[..reply_len], 50_100),
            None
        );

        // 9. Mismatched peer IP.
        let mut wrong_peer = valid_reply;
        wrong_peer[ETHERNET_HEADER_LEN + 12..ETHERNET_HEADER_LEN + 16]
            .copy_from_slice(&PEER_B_IP.octets());
        recompute_ipv4_header_checksum(&mut wrong_peer);
        assert_eq!(
            client.ingest_ethernet_frame(&wrong_peer[..reply_len], 50_100),
            None
        );

        // 10. Mismatched ICMP identifier.
        let icmp_start = ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN;
        let mut wrong_id = valid_reply;
        wrong_id[icmp_start + 4..icmp_start + 6].copy_from_slice(&0x9999u16.to_be_bytes());
        recompute_icmp_checksum(&mut wrong_id, reply_len);
        assert_eq!(
            client.ingest_ethernet_frame(&wrong_id[..reply_len], 50_100),
            None
        );

        // 11. Mismatched ICMP sequence number.
        let mut wrong_seq = valid_reply;
        wrong_seq[icmp_start + 6..icmp_start + 8].copy_from_slice(&0x0002u16.to_be_bytes());
        recompute_icmp_checksum(&mut wrong_seq, reply_len);
        assert_eq!(
            client.ingest_ethernet_frame(&wrong_seq[..reply_len], 50_100),
            None
        );

        // 12. IPv4 payload shorter than 8-byte ICMP header.
        let mut short_icmp = valid_reply;
        short_icmp[ETHERNET_HEADER_LEN + 2..ETHERNET_HEADER_LEN + 4]
            .copy_from_slice(&((IPV4_MIN_HEADER_LEN + 4) as u16).to_be_bytes());
        recompute_ipv4_header_checksum(&mut short_icmp);
        assert_eq!(
            client.ingest_ethernet_frame(&short_icmp[..reply_len], 50_100),
            None
        );

        // In-flight slot is still intact after all rejected frames.
        assert_eq!(client.inflight_len(), 1);
        assert_eq!(client.stats().received, 0);

        // 13. Valid reply with 14 bytes of trailing Ethernet padding (64-byte frame) is trimmed
        // by IPv4 total_len and accepted.
        let mut padded_reply = [0xAAu8; 64];
        padded_reply[..reply_len].copy_from_slice(&valid_reply[..reply_len]);
        assert_eq!(
            client.ingest_ethernet_frame(&padded_reply, 50_420),
            Some(PingReply {
                peer_ip: PEER_A_IP,
                id: 0x4321,
                seq: 1,
                rtt_us: 420,
            })
        );
        assert!(client.is_empty());
        assert_eq!(client.stats().received, 1);

        // 14. Duplicate replay of the same reply is ignored because the slot was already freed.
        assert_eq!(
            client.ingest_ethernet_frame(&valid_reply[..reply_len], 50_500),
            None
        );
        assert_eq!(client.stats().received, 1);
    }

    #[test]
    fn build_echo_request_validates_arguments_and_buffer_size() {
        let mut client: IcmpPingClient<4> = IcmpPingClient::new();
        let mut out = [0u8; PING_ECHO_FRAME_LEN];

        // Unspecified source or destination IP is rejected with INVALID_ARGUMENT.
        assert_eq!(
            client.build_echo_request_frame(
                LOCAL_MAC,
                PEER_A_MAC,
                Ipv4Addr::UNSPECIFIED,
                PEER_A_IP,
                1,
                100,
                &mut out
            ),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            client.build_echo_request_frame(
                LOCAL_MAC,
                PEER_A_MAC,
                LOCAL_IP,
                Ipv4Addr::UNSPECIFIED,
                1,
                100,
                &mut out
            ),
            Err(Status::INVALID_ARGUMENT)
        );

        // Output buffers shorter than PING_ECHO_FRAME_LEN are rejected with BUFFER_TOO_SMALL.
        for short_len in [0usize, 14, 34, PING_ECHO_FRAME_LEN - 1] {
            assert_eq!(
                client.build_echo_request_frame(
                    LOCAL_MAC,
                    PEER_A_MAC,
                    LOCAL_IP,
                    PEER_A_IP,
                    1,
                    100,
                    &mut out[..short_len]
                ),
                Err(Status::BUFFER_TOO_SMALL)
            );
        }

        // No error path mutated client state.
        assert_eq!(client.next_seq(), 1);
        assert_eq!(client.last_sent_seq(), 0);
        assert!(client.is_empty());
        assert_eq!(client.stats(), PingStats::zero());
    }
}
