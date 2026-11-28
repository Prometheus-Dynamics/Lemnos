//! Zero-allocation `#![no_std]` RFC 1035 unicast DNS `A` record query client.
//!
//! Encodes RFC 1035 standard `IN A` queries, wraps them into Ethernet II + IPv4 + UDP/53 frames,
//! tracks one pending query inline, parses incoming replies with a strict backward-only
//! compression-pointer guard, and expires timed-out queries using wrap-safe monotonic millisecond
//! timestamps without heap allocation, floating-point math, 64-bit division, or `unsafe` code.

use crate::frame::{
    ETH_IPV4_UDP_HEADER_LEN, IPV4_DEFAULT_TTL, UdpFrameParams, build_eth_ipv4_udp,
    parse_eth_ipv4_udp,
};
use crate::mdns::{DNS_CLASS_IN, DNS_TYPE_A};
use crate::{Ipv4Addr, MacAddr};
use lemnos_core::{Result, Status};

/// Standard UDP port for unicast DNS servers (`53`, RFC 1035 §4.2.1).
pub const DNS_UDP_PORT: u16 = 53;

/// Default ephemeral UDP client port used by [`DnsAQueryClient`] and [`build_a_query_frame`].
pub const DEFAULT_DNS_CLIENT_PORT: u16 = 53_123;

/// Default DNS query timeout in milliseconds (3 seconds).
pub const DEFAULT_DNS_TIMEOUT_MS: u32 = 3_000;

/// Fixed RFC 1035 DNS header length in bytes (`12`).
pub const DNS_HEADER_LEN: usize = 12;

/// Maximum hostname length in ASCII characters excluding an optional trailing dot (`253`).
pub const DNS_MAX_HOSTNAME_LEN: usize = 253;

/// Maximum single DNS label length in octets (`63`, RFC 1035 §2.3.4).
pub const DNS_MAX_LABEL_LEN: usize = 63;

/// Maximum RFC 1035 DNS `A` query packet length in bytes (`12 + 255 + 4 = 271`).
pub const DNS_MAX_QUERY_PACKET_LEN: usize = DNS_HEADER_LEN + 255 + 4;

/// Maximum complete Ethernet II + IPv4 + UDP + DNS `A` query frame length in bytes (`313`).
pub const DNS_MAX_QUERY_FRAME_LEN: usize = ETH_IPV4_UDP_HEADER_LEN + DNS_MAX_QUERY_PACKET_LEN;

/// Maximum RFC 1035 compression pointer jumps allowed while parsing a single domain name (`8`).
pub const DNS_MAX_POINTER_JUMPS: usize = 8;

/// Maximum wire length of an uncompressed RFC 1035 domain name including the root label (`255`).
const DNS_MAX_WIRE_NAME_LEN: usize = 255;

/// Standard query flags with Recursion Desired (`RD = 1`, `QR = 0`, `OPCODE = 0`).
const DNS_QUERY_FLAGS_RD: u16 = 0x0100;

/// Bitmask covering the IPv4 More Fragments flag (`0x2000`) and 13-bit fragment offset (`0x1FFF`).
const IPV4_FRAG_MASK: u16 = 0x3FFF;

/// Resolved IPv4 `A` record returned by [`DnsAQueryClient::ingest_ethernet_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DnsARecord {
    /// Matched 16-bit DNS transaction identifier.
    pub txid: u16,
    /// IPv4 address of the responding DNS server.
    pub server_ip: Ipv4Addr,
    /// Resolved IPv4 host address from the `IN A` resource record.
    pub addr: Ipv4Addr,
    /// Resource record time-to-live in seconds.
    pub ttl_secs: u32,
    /// RFC 1035 response code (`0` = `NOERROR`).
    pub rcode: u8,
}

/// Active in-flight DNS `A` query tracked inline by [`DnsAQueryClient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DnsPendingQuery {
    /// IPv4 address of the queried DNS server.
    pub server_ip: Ipv4Addr,
    /// Ephemeral UDP source port used for the query.
    pub client_port: u16,
    /// 16-bit DNS transaction identifier expected in the reply.
    pub txid: u16,
    /// Wrap-safe monotonic transmit timestamp in milliseconds.
    pub sent_at_ms: u32,
}

/// Saturating packet counters and TTL telemetry for [`DnsAQueryClient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct DnsClientStats {
    /// Total DNS `A` query frames encoded and recorded as pending.
    pub sent: u32,
    /// Total queries resolved to an IPv4 `A` record.
    pub resolved: u32,
    /// Total valid DNS responses with non-zero `RCODE` (such as `NXDOMAIN`) or no `A` record.
    pub nxdomain_or_error: u32,
    /// Total pending queries expired by [`DnsAQueryClient::expire_timeout`].
    pub timed_out: u32,
    /// Total server-matching UDP/53 replies rejected as malformed, wrong `txid`, or unsafe.
    pub rejected: u32,
    /// TTL in seconds of the most recently resolved `A` record (`0` before any resolution).
    pub last_ttl_secs: u32,
    /// Maximum observed TTL in seconds across resolved `A` records (`0` before any resolution).
    pub max_ttl_secs: u32,
}

impl DnsClientStats {
    /// Returns zeroed DNS client statistics usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            sent: 0,
            resolved: 0,
            nxdomain_or_error: 0,
            timed_out: 0,
            rejected: 0,
            last_ttl_secs: 0,
            max_ttl_secs: 0,
        }
    }
}

/// Encodes an RFC 1035 standard `IN A` query (`RD = 1`, `QDCOUNT = 1`) for `hostname` into `out`.
///
/// Strips an optional single trailing `.`, requires total length `1..=DNS_MAX_HOSTNAME_LEN`,
/// rejects empty labels (`..`, leading `.`, or multiple trailing dots), and requires every label
/// to be `1..=DNS_MAX_LABEL_LEN` bytes of ASCII alphanumeric, `-`, or `_`.
///
/// Returns `Ok(len)` on success, `Err(Status::INVALID_ARGUMENT)` for an invalid `hostname`, or
/// `Err(Status::BUFFER_TOO_SMALL)` when `out` cannot hold the encoded DNS packet.
pub fn encode_dns_a_query(hostname: &str, txid: u16, out: &mut [u8]) -> Result<usize> {
    let raw = hostname.as_bytes();
    let stripped = raw.strip_suffix(b".").unwrap_or(raw);
    if stripped.is_empty() || stripped.len() > DNS_MAX_HOSTNAME_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }

    for label in stripped.split(|&b| b == b'.') {
        if label.is_empty() || label.len() > DNS_MAX_LABEL_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        for &b in label {
            if !(b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
                return Err(Status::INVALID_ARGUMENT);
            }
        }
    }

    // Wire QNAME has one length octet per label plus one trailing root zero octet:
    // stripped.len() + 2 <= 255.
    let total_len = DNS_HEADER_LEN + stripped.len() + 2 + 4;
    if out.len() < total_len {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    out[0..2].copy_from_slice(&txid.to_be_bytes());
    out[2..4].copy_from_slice(&DNS_QUERY_FLAGS_RD.to_be_bytes());
    out[4..6].copy_from_slice(&1u16.to_be_bytes());
    out[6..8].copy_from_slice(&0u16.to_be_bytes());
    out[8..10].copy_from_slice(&0u16.to_be_bytes());
    out[10..12].copy_from_slice(&0u16.to_be_bytes());

    let mut pos = DNS_HEADER_LEN;
    for label in stripped.split(|&b| b == b'.') {
        out[pos] = label.len() as u8;
        pos += 1;
        out[pos..pos + label.len()].copy_from_slice(label);
        pos += label.len();
    }
    out[pos] = 0;
    pos += 1;

    out[pos..pos + 2].copy_from_slice(&DNS_TYPE_A.to_be_bytes());
    out[pos + 2..pos + 4].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());
    pos += 4;

    Ok(pos)
}

/// Encodes a complete Ethernet II + IPv4 + UDP/53 DNS `A` query frame with explicit source port
/// and IPv4 identification into `out`.
///
/// Falls back to [`DEFAULT_DNS_CLIENT_PORT`] when `src_port == 0`. Returns
/// `Err(Status::INVALID_ARGUMENT)` when `src_ip` or `dns_ip` is [`Ipv4Addr::UNSPECIFIED`] or
/// `hostname` is invalid, and `Err(Status::BUFFER_TOO_SMALL)` when `out` cannot hold the frame.
#[allow(clippy::too_many_arguments)]
pub fn build_a_query_frame_with_ports(
    src_mac: MacAddr,
    dst_mac: MacAddr,
    src_ip: Ipv4Addr,
    dns_ip: Ipv4Addr,
    hostname: &str,
    txid: u16,
    src_port: u16,
    ip_id: u16,
    out: &mut [u8],
) -> Result<usize> {
    if src_ip.is_unspecified() || dns_ip.is_unspecified() {
        return Err(Status::INVALID_ARGUMENT);
    }
    let effective_src_port = if src_port == 0 {
        DEFAULT_DNS_CLIENT_PORT
    } else {
        src_port
    };

    let mut query_buf = [0u8; DNS_MAX_QUERY_PACKET_LEN];
    let query_len = encode_dns_a_query(hostname, txid, &mut query_buf)?;

    let mut params = UdpFrameParams::new(
        src_mac,
        dst_mac,
        src_ip,
        dns_ip,
        effective_src_port,
        DNS_UDP_PORT,
    );
    params.ttl = IPV4_DEFAULT_TTL;
    params.identification = ip_id;
    build_eth_ipv4_udp(&params, &query_buf[..query_len], out)
}

/// Encodes a complete Ethernet II + IPv4 + UDP/53 DNS `A` query frame using
/// [`DEFAULT_DNS_CLIENT_PORT`] and IPv4 identification `0` into `out`.
///
/// Returns `Err(Status::INVALID_ARGUMENT)` when `src_ip` or `dns_ip` is
/// [`Ipv4Addr::UNSPECIFIED`] or `hostname` is invalid, and `Err(Status::BUFFER_TOO_SMALL)` when
/// `out` cannot hold the complete frame.
#[allow(clippy::too_many_arguments)]
pub fn build_a_query_frame(
    src_mac: MacAddr,
    dst_mac: MacAddr,
    src_ip: Ipv4Addr,
    dns_ip: Ipv4Addr,
    hostname: &str,
    txid: u16,
    out: &mut [u8],
) -> Result<usize> {
    build_a_query_frame_with_ports(
        src_mac,
        dst_mac,
        src_ip,
        dns_ip,
        hostname,
        txid,
        DEFAULT_DNS_CLIENT_PORT,
        0,
        out,
    )
}

/// Advances past an RFC 1035 domain name starting at `offset` inside `packet`, validating labels
/// and compression pointers fail-closed.
///
/// Rejects reserved label length tags (`0x40`/`0x80`), truncated labels or pointers, wire names
/// exceeding 255 bytes, forward/self/cyclic compression pointers (`target >= chain_start`), and
/// pointer chains exceeding [`DNS_MAX_POINTER_JUMPS`].
///
/// Returns `Some(next_offset)` pointing immediately after the root `0x00` octet (if uncompressed)
/// or immediately after the first 2-byte compression pointer (if compressed), and `None` on any
/// malformed or unsafe encoding.
pub fn skip_dns_name(packet: &[u8], offset: usize) -> Option<usize> {
    let mut cur = offset;
    let mut chain_start = offset;
    let mut next_offset = offset;
    let mut jumped = false;
    let mut jumps = 0usize;
    let mut wire_len = 0usize;

    loop {
        if cur >= packet.len() {
            return None;
        }
        let tag = packet[cur];
        if tag == 0 {
            wire_len = wire_len.checked_add(1)?;
            if wire_len > DNS_MAX_WIRE_NAME_LEN {
                return None;
            }
            if !jumped {
                next_offset = cur.checked_add(1)?;
            }
            return Some(next_offset);
        }

        let tag_bits = tag & 0xC0;
        if tag_bits == 0xC0 {
            let lo_idx = cur.checked_add(1)?;
            if lo_idx >= packet.len() {
                return None;
            }
            let target = (((tag & 0x3F) as usize) << 8) | (packet[lo_idx] as usize);
            // Strictly backward pointer guard: target must be in bounds, strictly before the
            // current position, and strictly before the start of the active label chain so
            // forward jumps, self-loops, and multi-hop cycles are impossible.
            if target >= packet.len() || target >= cur || target >= chain_start {
                return None;
            }
            if !jumped {
                next_offset = cur.checked_add(2)?;
                jumped = true;
            }
            jumps += 1;
            if jumps > DNS_MAX_POINTER_JUMPS {
                return None;
            }
            chain_start = target;
            cur = target;
            continue;
        }
        if tag_bits != 0 {
            return None;
        }

        let label_len = tag as usize;
        let label_end = cur.checked_add(1)?.checked_add(label_len)?;
        if label_end > packet.len() {
            return None;
        }
        wire_len = wire_len.checked_add(1)?.checked_add(label_len)?;
        if wire_len > DNS_MAX_WIRE_NAME_LEN {
            return None;
        }
        cur = label_end;
    }
}

/// Parses an untrusted RFC 1035 DNS reply packet for `expected_txid` and extracts the first
/// `IN A` record's IPv4 address and TTL in seconds.
///
/// - Returns `Ok(Some((addr, ttl_secs)))` when `RCODE == 0` and an `IN A` answer record is found
///   (skipping any preceding `CNAME` or other answer records cleanly).
/// - Returns `Ok(None)` when the packet is a well-formed DNS response for `expected_txid` that
///   carries a non-zero `RCODE` (for example `NXDOMAIN` or `SERVFAIL`) or contains no `IN A`
///   answer record.
/// - Returns `Err(Status::INVALID_ARGUMENT)` for truncated packets, wrong `txid`, `QR == 0`,
///   non-zero `OPCODE`, `TC == 1` (truncated), malformed/cyclic compression pointers, truncated
///   questions or answer RRs, or `IN A` records with `RDLENGTH != 4`.
pub fn parse_dns_a_response(packet: &[u8], expected_txid: u16) -> Result<Option<(Ipv4Addr, u32)>> {
    if packet.len() < DNS_HEADER_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }

    let txid = u16::from_be_bytes([packet[0], packet[1]]);
    if txid != expected_txid {
        return Err(Status::INVALID_ARGUMENT);
    }

    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    let is_response = (flags & 0x8000) != 0;
    let opcode = (flags >> 11) & 0x0F;
    let is_truncated = (flags & 0x0200) != 0;
    if !is_response || opcode != 0 || is_truncated {
        return Err(Status::INVALID_ARGUMENT);
    }

    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let ancount = u16::from_be_bytes([packet[6], packet[7]]) as usize;

    let mut pos = DNS_HEADER_LEN;
    for _ in 0..qdcount {
        let name_end = skip_dns_name(packet, pos).ok_or(Status::INVALID_ARGUMENT)?;
        let q_end = name_end.checked_add(4).ok_or(Status::INVALID_ARGUMENT)?;
        if q_end > packet.len() {
            return Err(Status::INVALID_ARGUMENT);
        }
        pos = q_end;
    }

    let rcode = (flags & 0x000F) as u8;
    if rcode != 0 {
        return Ok(None);
    }

    for _ in 0..ancount {
        let rr_name_end = skip_dns_name(packet, pos).ok_or(Status::INVALID_ARGUMENT)?;
        let hdr_end = rr_name_end
            .checked_add(10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        if hdr_end > packet.len() {
            return Err(Status::INVALID_ARGUMENT);
        }

        let rtype = u16::from_be_bytes([packet[rr_name_end], packet[rr_name_end + 1]]);
        let rclass = u16::from_be_bytes([packet[rr_name_end + 2], packet[rr_name_end + 3]]);
        let ttl = u32::from_be_bytes([
            packet[rr_name_end + 4],
            packet[rr_name_end + 5],
            packet[rr_name_end + 6],
            packet[rr_name_end + 7],
        ]);
        let rdlength =
            u16::from_be_bytes([packet[rr_name_end + 8], packet[rr_name_end + 9]]) as usize;
        let rdata_end = hdr_end
            .checked_add(rdlength)
            .ok_or(Status::INVALID_ARGUMENT)?;
        if rdata_end > packet.len() {
            return Err(Status::INVALID_ARGUMENT);
        }

        if rtype == DNS_TYPE_A && (rclass & 0x7FFF) == DNS_CLASS_IN {
            if rdlength != 4 {
                return Err(Status::INVALID_ARGUMENT);
            }
            let addr = Ipv4Addr::new(
                packet[hdr_end],
                packet[hdr_end + 1],
                packet[hdr_end + 2],
                packet[hdr_end + 3],
            );
            return Ok(Some((addr, ttl)));
        }

        pos = rdata_end;
    }

    Ok(None)
}

/// Zero-allocation RFC 1035 unicast DNS `A` query client tracking one pending query at a time.
///
/// Encodes Ethernet II + IPv4 + UDP/53 query frames into caller-provided buffers, validates
/// incoming UDP/53 reply frames against the pending server IP, client UDP port, and `txid`,
/// safely resolves compressed answer names, and expires timed-out queries using wrap-safe
/// monotonic millisecond timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DnsAQueryClient {
    client_port: u16,
    next_ip_id: u16,
    pending: Option<DnsPendingQuery>,
    stats: DnsClientStats,
}

impl DnsAQueryClient {
    /// Creates an idle DNS `A` query client bound to [`DEFAULT_DNS_CLIENT_PORT`].
    pub const fn new() -> Self {
        Self::with_client_port(DEFAULT_DNS_CLIENT_PORT)
    }

    /// Creates an idle DNS `A` query client using `client_port` as the UDP source port.
    ///
    /// Falls back to [`DEFAULT_DNS_CLIENT_PORT`] when `client_port == 0`.
    pub const fn with_client_port(client_port: u16) -> Self {
        let port = if client_port == 0 {
            DEFAULT_DNS_CLIENT_PORT
        } else {
            client_port
        };
        Self {
            client_port: port,
            next_ip_id: 1,
            pending: None,
            stats: DnsClientStats::zero(),
        }
    }

    /// Returns the configured ephemeral UDP client port.
    pub const fn client_port(&self) -> u16 {
        self.client_port
    }

    /// Returns `true` when a DNS query is currently awaiting a reply.
    pub const fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Returns a copy of the active pending query, if any.
    pub const fn pending(&self) -> Option<DnsPendingQuery> {
        self.pending
    }

    /// Returns a copy of the cumulative query and TTL statistics.
    pub const fn stats(&self) -> DnsClientStats {
        self.stats
    }

    /// Clears any active pending query without modifying cumulative statistics.
    pub fn clear_pending(&mut self) {
        self.pending = None;
    }

    /// Resets cumulative statistics to zero without modifying any active pending query.
    pub fn reset_stats(&mut self) {
        self.stats = DnsClientStats::zero();
    }

    /// Encodes an Ethernet II + IPv4 + UDP/53 DNS `A` query frame into `out` and records it as
    /// the active pending query.
    ///
    /// Returns `Err(Status::BUSY)` if a query is already pending, `Err(Status::INVALID_ARGUMENT)`
    /// if `src_ip` or `dns_ip` is `0.0.0.0` or `hostname` is invalid, or
    /// `Err(Status::BUFFER_TOO_SMALL)` if `out` cannot hold the frame. Leaves client state
    /// unchanged on any error.
    #[allow(clippy::too_many_arguments)]
    pub fn start_query_frame(
        &mut self,
        src_mac: MacAddr,
        dst_mac: MacAddr,
        src_ip: Ipv4Addr,
        dns_ip: Ipv4Addr,
        hostname: &str,
        txid: u16,
        now_ms: u32,
        out: &mut [u8],
    ) -> Result<usize> {
        if self.pending.is_some() {
            return Err(Status::BUSY);
        }

        let written = build_a_query_frame_with_ports(
            src_mac,
            dst_mac,
            src_ip,
            dns_ip,
            hostname,
            txid,
            self.client_port,
            self.next_ip_id,
            out,
        )?;

        let _ = self.alloc_ip_id();
        self.pending = Some(DnsPendingQuery {
            server_ip: dns_ip,
            client_port: self.client_port,
            txid,
            sent_at_ms: now_ms,
        });
        self.stats.sent = self.stats.sent.saturating_add(1);

        Ok(written)
    }

    /// Validates an untrusted incoming Ethernet II frame and matches a DNS reply against the
    /// active pending query.
    ///
    /// Ignores malformed, truncated, non-IPv4, fragmented, non-UDP, bad-checksum, wrong-port,
    /// wrong-server, or unexpected frames by returning `None`. When a frame matches the pending
    /// DNS server IP and UDP ports (`53 -> client_port`):
    /// - A valid `NOERROR` reply with an `IN A` record clears the pending query, updates
    ///   resolution and TTL statistics, and returns `Some(DnsARecord)`.
    /// - A valid DNS reply with a non-zero `RCODE` (such as `NXDOMAIN`) or without an `IN A`
    ///   record clears the pending query, increments [`DnsClientStats::nxdomain_or_error`], and
    ///   returns `None`.
    /// - A malformed, wrong-`txid`, truncated (`TC = 1`), `QR = 0`, or pointer-unsafe reply
    ///   preserves the pending query, increments [`DnsClientStats::rejected`], and returns `None`.
    pub fn ingest_ethernet_frame(&mut self, frame: &[u8]) -> Option<DnsARecord> {
        let Ok(parsed) = parse_eth_ipv4_udp(frame) else {
            return None;
        };
        if (parsed.ipv4.flags_frag_offset & IPV4_FRAG_MASK) != 0 {
            return None;
        }
        if parsed.udp.src_port != DNS_UDP_PORT || parsed.udp.dst_port != self.client_port {
            return None;
        }
        let pending = self.pending?;
        if parsed.ipv4.src_ip != pending.server_ip || parsed.udp.dst_port != pending.client_port {
            return None;
        }

        match parse_dns_a_response(parsed.payload, pending.txid) {
            Ok(Some((addr, ttl_secs))) => {
                self.pending = None;
                if self.stats.resolved == 0 || ttl_secs > self.stats.max_ttl_secs {
                    self.stats.max_ttl_secs = ttl_secs;
                }
                self.stats.last_ttl_secs = ttl_secs;
                self.stats.resolved = self.stats.resolved.saturating_add(1);
                Some(DnsARecord {
                    txid: pending.txid,
                    server_ip: pending.server_ip,
                    addr,
                    ttl_secs,
                    rcode: 0,
                })
            }
            Ok(None) => {
                self.pending = None;
                self.stats.nxdomain_or_error = self.stats.nxdomain_or_error.saturating_add(1);
                None
            }
            Err(_) => {
                self.stats.rejected = self.stats.rejected.saturating_add(1);
                None
            }
        }
    }

    /// Expires the active pending query when its wrap-safe monotonic age
    /// `now_ms.wrapping_sub(pending.sent_at_ms) >= timeout_ms`.
    ///
    /// Clears the pending slot, increments [`DnsClientStats::timed_out`], and returns `true` when
    /// expired; returns `false` when no query is pending or the timeout has not elapsed.
    pub fn expire_timeout(&mut self, now_ms: u32, timeout_ms: u32) -> bool {
        let Some(pending) = self.pending else {
            return false;
        };
        if now_ms.wrapping_sub(pending.sent_at_ms) >= timeout_ms {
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

impl Default for DnsAQueryClient {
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

    const CLIENT_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x10]);
    const DNS_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x53]);
    const OTHER_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x99]);

    const CLIENT_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 1);
    const DNS_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 53);
    const OTHER_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 99);

    const DNS_TYPE_CNAME: u16 = 5;

    fn recompute_ipv4_header_checksum(frame: &mut [u8]) {
        let ip_end = ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN;
        frame[ETHERNET_HEADER_LEN + 10] = 0;
        frame[ETHERNET_HEADER_LEN + 11] = 0;
        let csum = internet_checksum(&frame[ETHERNET_HEADER_LEN..ip_end]).to_be_bytes();
        frame[ETHERNET_HEADER_LEN + 10] = csum[0];
        frame[ETHERNET_HEADER_LEN + 11] = csum[1];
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

    /// Builds an RFC 1035 DNS reply for `api.example.com` with:
    /// - Answer 1: CNAME (`0xC00C` -> `edge.example.com` via pointer to `example.com`)
    /// - Answer 2: IN A (pointer to `edge.example.com`) -> `a_ip`, `a_ttl`
    fn build_cname_and_a_reply_pkt(txid: u16, a_ip: Ipv4Addr, a_ttl: u32, out: &mut [u8]) -> usize {
        out[0..2].copy_from_slice(&txid.to_be_bytes());
        out[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
        out[4..6].copy_from_slice(&1u16.to_be_bytes()); // QDCOUNT = 1
        out[6..8].copy_from_slice(&2u16.to_be_bytes()); // ANCOUNT = 2
        out[8..10].copy_from_slice(&0u16.to_be_bytes());
        out[10..12].copy_from_slice(&0u16.to_be_bytes());

        let mut pos = DNS_HEADER_LEN;
        let qname_off = pos; // 12
        out[pos] = 3;
        out[pos + 1..pos + 4].copy_from_slice(b"api");
        pos += 4;
        let domain_off = pos; // 16 ("example.com.")
        out[pos] = 7;
        out[pos + 1..pos + 8].copy_from_slice(b"example");
        pos += 8;
        out[pos] = 3;
        out[pos + 1..pos + 4].copy_from_slice(b"com");
        pos += 4;
        out[pos] = 0;
        pos += 1;
        out[pos..pos + 2].copy_from_slice(&DNS_TYPE_A.to_be_bytes());
        out[pos + 2..pos + 4].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());
        pos += 4;

        // Answer 1: CNAME api.example.com -> edge.example.com
        out[pos] = 0xC0 | ((qname_off >> 8) as u8);
        out[pos + 1] = (qname_off & 0xFF) as u8;
        pos += 2;
        out[pos..pos + 2].copy_from_slice(&DNS_TYPE_CNAME.to_be_bytes());
        out[pos + 2..pos + 4].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());
        out[pos + 4..pos + 8].copy_from_slice(&60u32.to_be_bytes());
        out[pos + 8..pos + 10].copy_from_slice(&7u16.to_be_bytes());
        pos += 10;
        let cname_target_off = pos;
        out[pos] = 4;
        out[pos + 1..pos + 5].copy_from_slice(b"edge");
        pos += 5;
        out[pos] = 0xC0 | ((domain_off >> 8) as u8);
        out[pos + 1] = (domain_off & 0xFF) as u8;
        pos += 2;

        // Answer 2: A edge.example.com -> a_ip
        out[pos] = 0xC0 | ((cname_target_off >> 8) as u8);
        out[pos + 1] = (cname_target_off & 0xFF) as u8;
        pos += 2;
        out[pos..pos + 2].copy_from_slice(&DNS_TYPE_A.to_be_bytes());
        out[pos + 2..pos + 4].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());
        out[pos + 4..pos + 8].copy_from_slice(&a_ttl.to_be_bytes());
        out[pos + 8..pos + 10].copy_from_slice(&4u16.to_be_bytes());
        pos += 10;
        out[pos..pos + 4].copy_from_slice(&a_ip.octets());
        pos += 4;

        pos
    }

    fn build_simple_reply_pkt(txid: u16, rcode: u8, out: &mut [u8]) -> usize {
        let len = encode_dns_a_query("api.example.com", txid, out).unwrap();
        let flags = 0x8180u16 | u16::from(rcode & 0x0F);
        out[2..4].copy_from_slice(&flags.to_be_bytes());
        len
    }

    fn build_pointer_chain(hops: usize, out: &mut [u8]) -> (usize, usize) {
        out[..DNS_HEADER_LEN].fill(0);
        out[12] = 1;
        out[13] = b'a';
        out[14] = 0;
        let mut prev = 12usize;
        let mut pos = 15usize;
        for _ in 0..hops {
            out[pos] = 0xC0 | ((prev >> 8) as u8);
            out[pos + 1] = (prev & 0xFF) as u8;
            prev = pos;
            pos += 2;
        }
        (prev, pos)
    }

    #[test]
    fn constants_and_const_constructors() {
        let udp_port = DNS_UDP_PORT;
        let default_port = DEFAULT_DNS_CLIENT_PORT;
        let default_timeout = DEFAULT_DNS_TIMEOUT_MS;
        let header_len = DNS_HEADER_LEN;
        let max_host = DNS_MAX_HOSTNAME_LEN;
        let max_label = DNS_MAX_LABEL_LEN;
        let max_pkt = DNS_MAX_QUERY_PACKET_LEN;
        let max_frame = DNS_MAX_QUERY_FRAME_LEN;
        let max_jumps = DNS_MAX_POINTER_JUMPS;

        assert_eq!(udp_port, 53);
        assert_eq!(default_port, 53_123);
        assert_eq!(default_timeout, 3_000);
        assert_eq!(header_len, 12);
        assert_eq!(max_host, 253);
        assert_eq!(max_label, 63);
        assert_eq!(max_pkt, 271);
        assert_eq!(max_frame, 313);
        assert_eq!(max_frame, ETH_IPV4_UDP_HEADER_LEN + max_pkt);
        assert_eq!(max_jumps, 8);

        const CONST_DEFAULT: DnsAQueryClient = DnsAQueryClient::new();
        const CONST_CUSTOM: DnsAQueryClient = DnsAQueryClient::with_client_port(54_321);
        const CONST_ZERO_PORT: DnsAQueryClient = DnsAQueryClient::with_client_port(0);
        const CONST_STATS: DnsClientStats = DnsClientStats::zero();
        const CONST_PORT: u16 = CONST_DEFAULT.client_port();
        const CONST_CUSTOM_PORT: u16 = CONST_CUSTOM.client_port();
        const CONST_FALLBACK_PORT: u16 = CONST_ZERO_PORT.client_port();
        const CONST_HAS_PENDING: bool = CONST_DEFAULT.has_pending();
        const CONST_PENDING: Option<DnsPendingQuery> = CONST_DEFAULT.pending();
        const CONST_CLIENT_STATS: DnsClientStats = CONST_DEFAULT.stats();

        let port = CONST_PORT;
        let custom_port = CONST_CUSTOM_PORT;
        let fallback_port = CONST_FALLBACK_PORT;
        let has_pending = CONST_HAS_PENDING;
        let pending = CONST_PENDING;
        let client_stats = CONST_CLIENT_STATS;

        assert_eq!(port, DEFAULT_DNS_CLIENT_PORT);
        assert_eq!(custom_port, 54_321);
        assert_eq!(fallback_port, DEFAULT_DNS_CLIENT_PORT);
        assert!(!has_pending);
        assert_eq!(pending, None);
        assert_eq!(client_stats, CONST_STATS);
        assert_eq!(DnsClientStats::default(), CONST_STATS);
        assert_eq!(DnsAQueryClient::default(), CONST_DEFAULT);
    }

    #[test]
    fn encode_dns_a_query_validates_hostnames_and_wire_format() {
        let mut buf_plain = [0u8; DNS_MAX_QUERY_PACKET_LEN];
        let mut buf_dot = [0u8; DNS_MAX_QUERY_PACKET_LEN];

        let n1 = encode_dns_a_query("api.example.com", 0x1234, &mut buf_plain).unwrap();
        let n2 = encode_dns_a_query("api.example.com.", 0x1234, &mut buf_dot).unwrap();
        assert_eq!(n1, n2);
        assert_eq!(n1, 12 + 17 + 4);
        assert_eq!(&buf_plain[..n1], &buf_dot[..n2]);

        let expected: [u8; 33] = [
            0x12, 0x34, // txid
            0x01, 0x00, // flags: standard query + RD
            0x00, 0x01, // QDCOUNT = 1
            0x00, 0x00, // ANCOUNT = 0
            0x00, 0x00, // NSCOUNT = 0
            0x00, 0x00, // ARCOUNT = 0
            3, b'a', b'p', b'i', 7, b'e', b'x', b'a', b'm', b'p', b'l', b'e', 3, b'c', b'o', b'm',
            0, // root
            0x00, 0x01, // QTYPE = A
            0x00, 0x01, // QCLASS = IN
        ];
        assert_eq!(&buf_plain[..n1], &expected);

        // Single label with underscore and hyphen.
        let n_single = encode_dns_a_query("_node-01", 0xBEEF, &mut buf_plain).unwrap();
        assert_eq!(n_single, 12 + 10 + 4);

        // Max 253-character hostname (63 + 1 + 63 + 1 + 63 + 1 + 61 = 253) and with trailing dot.
        let mut max_host_bytes = [b'a'; 254];
        max_host_bytes[63] = b'.';
        max_host_bytes[127] = b'.';
        max_host_bytes[191] = b'.';
        max_host_bytes[253] = b'.';
        let max_host_no_dot = core::str::from_utf8(&max_host_bytes[..253]).unwrap();
        let max_host_with_dot = core::str::from_utf8(&max_host_bytes[..254]).unwrap();

        let n_max = encode_dns_a_query(max_host_no_dot, 0xCAFE, &mut buf_plain).unwrap();
        let n_max_dot = encode_dns_a_query(max_host_with_dot, 0xCAFE, &mut buf_dot).unwrap();
        assert_eq!(n_max, DNS_MAX_QUERY_PACKET_LEN);
        assert_eq!(n_max_dot, DNS_MAX_QUERY_PACKET_LEN);
        assert_eq!(&buf_plain[..n_max], &buf_dot[..n_max_dot]);

        // Reject invalid hostnames.
        let bad_64_label = [b'x'; 64];
        let bad_64_str = core::str::from_utf8(&bad_64_label).unwrap();
        let mut bad_254_bytes = [b'a'; 254];
        bad_254_bytes[63] = b'.';
        bad_254_bytes[127] = b'.';
        bad_254_bytes[191] = b'.';
        let bad_254_str = core::str::from_utf8(&bad_254_bytes).unwrap();

        for bad in [
            "",
            ".",
            "..",
            ".example.com",
            "example..com",
            "example.com..",
            bad_64_str,
            bad_254_str,
            "bad host.com",
            "bad/host.com",
            "bad:host.com",
            "bad@host.com",
            "caf\u{00E9}.com",
        ] {
            assert_eq!(
                encode_dns_a_query(bad, 1, &mut buf_plain),
                Err(Status::INVALID_ARGUMENT),
                "expected INVALID_ARGUMENT for {bad:?}"
            );
        }

        // Buffer too small.
        assert_eq!(
            encode_dns_a_query("api.example.com", 0x1234, &mut buf_plain[..32]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(
            encode_dns_a_query("api.example.com", 0x1234, &mut []),
            Err(Status::BUFFER_TOO_SMALL)
        );
    }

    #[test]
    fn build_a_query_frame_and_client_cname_plus_a_resolution() {
        let mut frame_buf = [0u8; DNS_MAX_QUERY_FRAME_LEN];

        // Standalone helper validation & wire check.
        assert_eq!(
            build_a_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                Ipv4Addr::UNSPECIFIED,
                DNS_IP,
                "api.example.com",
                0x1111,
                &mut frame_buf,
            ),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_a_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                CLIENT_IP,
                Ipv4Addr::UNSPECIFIED,
                "api.example.com",
                0x1111,
                &mut frame_buf,
            ),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_a_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                CLIENT_IP,
                DNS_IP,
                "api.example.com",
                0x1111,
                &mut frame_buf[..ETH_IPV4_UDP_HEADER_LEN + 10],
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );

        let raw_len = build_a_query_frame(
            CLIENT_MAC,
            DNS_MAC,
            CLIENT_IP,
            DNS_IP,
            "api.example.com",
            0x2222,
            &mut frame_buf,
        )
        .unwrap();
        let parsed_raw = parse_eth_ipv4_udp(&frame_buf[..raw_len]).unwrap();
        assert_eq!(parsed_raw.eth.src_mac, CLIENT_MAC);
        assert_eq!(parsed_raw.eth.dst_mac, DNS_MAC);
        assert_eq!(parsed_raw.eth.ethertype, ETHERTYPE_IPV4);
        assert_eq!(parsed_raw.ipv4.src_ip, CLIENT_IP);
        assert_eq!(parsed_raw.ipv4.dst_ip, DNS_IP);
        assert_eq!(parsed_raw.udp.src_port, DEFAULT_DNS_CLIENT_PORT);
        assert_eq!(parsed_raw.udp.dst_port, DNS_UDP_PORT);
        assert_eq!(
            u16::from_be_bytes([parsed_raw.payload[0], parsed_raw.payload[1]]),
            0x2222
        );

        // Stateful client round-trip with CNAME + compressed A record.
        let mut client = DnsAQueryClient::with_client_port(54_001);
        let mut reply_pkt = [0u8; 256];
        let mut reply_frame = [0u8; 384];

        let q1_len = client
            .start_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                CLIENT_IP,
                DNS_IP,
                "api.example.com",
                0xA1B2,
                1_000,
                &mut frame_buf,
            )
            .unwrap();
        assert!(client.has_pending());
        assert_eq!(
            client.pending(),
            Some(DnsPendingQuery {
                server_ip: DNS_IP,
                client_port: 54_001,
                txid: 0xA1B2,
                sent_at_ms: 1_000,
            })
        );
        let parsed_q1 = parse_eth_ipv4_udp(&frame_buf[..q1_len]).unwrap();
        assert_eq!(parsed_q1.udp.src_port, 54_001);
        assert_eq!(parsed_q1.udp.dst_port, DNS_UDP_PORT);
        assert_eq!(parsed_q1.ipv4.identification, 1);

        let r1_pkt_len = build_cname_and_a_reply_pkt(
            0xA1B2,
            Ipv4Addr::new(198, 51, 100, 42),
            300,
            &mut reply_pkt,
        );
        let r1_frame_len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            54_001,
            &reply_pkt[..r1_pkt_len],
            &mut reply_frame,
        );
        let rec1 = client
            .ingest_ethernet_frame(&reply_frame[..r1_frame_len])
            .unwrap();
        assert_eq!(
            rec1,
            DnsARecord {
                txid: 0xA1B2,
                server_ip: DNS_IP,
                addr: Ipv4Addr::new(198, 51, 100, 42),
                ttl_secs: 300,
                rcode: 0,
            }
        );
        assert!(!client.has_pending());
        assert_eq!(
            client.stats(),
            DnsClientStats {
                sent: 1,
                resolved: 1,
                nxdomain_or_error: 0,
                timed_out: 0,
                rejected: 0,
                last_ttl_secs: 300,
                max_ttl_secs: 300,
            }
        );

        // Second query with lower TTL (120 s): max_ttl_secs stays 300.
        let _ = client
            .start_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                CLIENT_IP,
                DNS_IP,
                "api.example.com",
                0xA1B3,
                2_000,
                &mut frame_buf,
            )
            .unwrap();
        let r2_pkt_len = build_cname_and_a_reply_pkt(
            0xA1B3,
            Ipv4Addr::new(198, 51, 100, 43),
            120,
            &mut reply_pkt,
        );
        let r2_frame_len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            54_001,
            &reply_pkt[..r2_pkt_len],
            &mut reply_frame,
        );
        let rec2 = client
            .ingest_ethernet_frame(&reply_frame[..r2_frame_len])
            .unwrap();
        assert_eq!(rec2.addr, Ipv4Addr::new(198, 51, 100, 43));
        assert_eq!(rec2.ttl_secs, 120);
        assert_eq!(client.stats().last_ttl_secs, 120);
        assert_eq!(client.stats().max_ttl_secs, 300);

        // Third query with higher TTL (600 s): max_ttl_secs advances to 600.
        let _ = client
            .start_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                CLIENT_IP,
                DNS_IP,
                "api.example.com",
                0xA1B4,
                3_000,
                &mut frame_buf,
            )
            .unwrap();
        let r3_pkt_len = build_cname_and_a_reply_pkt(
            0xA1B4,
            Ipv4Addr::new(198, 51, 100, 44),
            600,
            &mut reply_pkt,
        );
        let r3_frame_len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            54_001,
            &reply_pkt[..r3_pkt_len],
            &mut reply_frame,
        );
        let rec3 = client
            .ingest_ethernet_frame(&reply_frame[..r3_frame_len])
            .unwrap();
        assert_eq!(rec3.ttl_secs, 600);
        assert_eq!(client.stats().resolved, 3);
        assert_eq!(client.stats().last_ttl_secs, 600);
        assert_eq!(client.stats().max_ttl_secs, 600);

        // clear_pending keeps stats; reset_stats zeroes stats.
        let _ = client
            .start_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                CLIENT_IP,
                DNS_IP,
                "api.example.com",
                0xA1B5,
                4_000,
                &mut frame_buf,
            )
            .unwrap();
        client.clear_pending();
        assert!(!client.has_pending());
        assert_eq!(client.stats().sent, 4);
        client.reset_stats();
        assert_eq!(client.stats(), DnsClientStats::zero());
    }

    #[test]
    fn nxdomain_servfail_and_empty_answer_handling() {
        let mut client = DnsAQueryClient::new();
        let mut query_frame = [0u8; DNS_MAX_QUERY_FRAME_LEN];
        let mut reply_pkt = [0u8; 256];
        let mut reply_frame = [0u8; 384];

        // 1. NXDOMAIN (RCODE = 3), 2. SERVFAIL (RCODE = 2), 3. NOERROR with ANCOUNT = 0 (NODATA).
        for (idx, rcode) in [3u8, 2, 0].into_iter().enumerate() {
            let txid = 0x3000 + idx as u16;
            let _ = client
                .start_query_frame(
                    CLIENT_MAC,
                    DNS_MAC,
                    CLIENT_IP,
                    DNS_IP,
                    "missing.example.com",
                    txid,
                    100 + idx as u32,
                    &mut query_frame,
                )
                .unwrap();
            let pkt_len = build_simple_reply_pkt(txid, rcode, &mut reply_pkt);
            let frame_len = wrap_udp_frame(
                DNS_MAC,
                CLIENT_MAC,
                DNS_IP,
                CLIENT_IP,
                DNS_UDP_PORT,
                client.client_port(),
                &reply_pkt[..pkt_len],
                &mut reply_frame,
            );
            assert_eq!(
                client.ingest_ethernet_frame(&reply_frame[..frame_len]),
                None
            );
            assert!(!client.has_pending());
            assert_eq!(client.stats().nxdomain_or_error, (idx + 1) as u32);
            assert_eq!(client.stats().rejected, 0);
        }

        // 4. NOERROR with ANCOUNT = 1 containing only a CNAME (no A record).
        let txid = 0x3003;
        let _ = client
            .start_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                CLIENT_IP,
                DNS_IP,
                "api.example.com",
                txid,
                200,
                &mut query_frame,
            )
            .unwrap();
        let full_len =
            build_cname_and_a_reply_pkt(txid, Ipv4Addr::new(192, 0, 2, 1), 60, &mut reply_pkt);
        // Trim Answer 2 (16 bytes) and set ANCOUNT = 1.
        reply_pkt[6..8].copy_from_slice(&1u16.to_be_bytes());
        let cname_only_len = full_len - 16;
        let frame_len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            client.client_port(),
            &reply_pkt[..cname_only_len],
            &mut reply_frame,
        );
        assert_eq!(
            client.ingest_ethernet_frame(&reply_frame[..frame_len]),
            None
        );
        assert!(!client.has_pending());
        assert_eq!(client.stats().nxdomain_or_error, 4);
        assert_eq!(client.stats().rejected, 0);
    }

    #[test]
    fn fail_closed_compression_pointer_and_packet_security() {
        // --- Direct skip_dns_name security checks ---
        // Self-referencing pointer at offset 12 (0xC0 0x0C).
        let mut self_loop = [0u8; 20];
        self_loop[12] = 0xC0;
        self_loop[13] = 0x0C;
        assert_eq!(skip_dns_name(&self_loop, 12), None);

        // Label + pointer looping back to start of same label chain (\x01a\xC0\x0C).
        let mut label_loop = [0u8; 20];
        label_loop[12] = 1;
        label_loop[13] = b'a';
        label_loop[14] = 0xC0;
        label_loop[15] = 0x0C;
        assert_eq!(skip_dns_name(&label_loop, 12), None);

        // Forward pointer jump (offset 12 -> offset 16).
        let mut fwd_ptr = [0u8; 24];
        fwd_ptr[12] = 0xC0;
        fwd_ptr[13] = 0x10;
        fwd_ptr[16] = 1;
        fwd_ptr[17] = b'a';
        fwd_ptr[18] = 0;
        assert_eq!(skip_dns_name(&fwd_ptr, 12), None);

        // Mutual 2-hop cycle (12 -> 14, 14 -> 12) starting at 14.
        let mut mutual = [0u8; 20];
        mutual[12] = 0xC0;
        mutual[13] = 0x0E;
        mutual[14] = 0xC0;
        mutual[15] = 0x0C;
        assert_eq!(skip_dns_name(&mutual, 14), None);

        // Exact jump limit (8 jumps) succeeds; 9 jumps fails.
        let mut chain_buf = [0u8; 64];
        let (start_8, end_8) = build_pointer_chain(DNS_MAX_POINTER_JUMPS, &mut chain_buf);
        assert_eq!(skip_dns_name(&chain_buf[..end_8], start_8), Some(end_8));
        let (start_9, end_9) = build_pointer_chain(DNS_MAX_POINTER_JUMPS + 1, &mut chain_buf);
        assert_eq!(skip_dns_name(&chain_buf[..end_9], start_9), None);

        // Reserved label-length top bits 0x40 and 0x80 rejected.
        for bad_tag in [0x40u8, 0x41, 0x80, 0xBF] {
            let pkt = [bad_tag, b'a', 0];
            assert_eq!(skip_dns_name(&pkt, 0), None);
        }

        // Truncated pointer and out-of-bounds label rejected.
        assert_eq!(skip_dns_name(&[0xC0], 0), None);
        assert_eq!(skip_dns_name(&[5, b'a', b'b'], 0), None);

        // --- End-to-end client rejection tests ---
        let mut client = DnsAQueryClient::new();
        let mut query_frame = [0u8; DNS_MAX_QUERY_FRAME_LEN];
        let txid = 0x55AA;
        let _ = client
            .start_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                CLIENT_IP,
                DNS_IP,
                "api.example.com",
                txid,
                5_000,
                &mut query_frame,
            )
            .unwrap();

        let mut valid_pkt = [0u8; 128];
        let valid_pkt_len =
            build_cname_and_a_reply_pkt(txid, Ipv4Addr::new(203, 0, 113, 10), 180, &mut valid_pkt);
        let mut valid_frame = [0u8; 256];
        let valid_frame_len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            client.client_port(),
            &valid_pkt[..valid_pkt_len],
            &mut valid_frame,
        );

        // Transport-level mismatches (ignored without incrementing rejected).
        assert_eq!(client.ingest_ethernet_frame(&[]), None);
        assert_eq!(
            client.ingest_ethernet_frame(&valid_frame[..ETHERNET_HEADER_LEN - 1]),
            None
        );
        assert_eq!(
            client.ingest_ethernet_frame(&valid_frame[..ETH_IPV4_UDP_HEADER_LEN - 1]),
            None
        );

        let mut non_ipv4 = valid_frame;
        non_ipv4[12..14].copy_from_slice(&ETHERTYPE_ARP.to_be_bytes());
        assert_eq!(
            client.ingest_ethernet_frame(&non_ipv4[..valid_frame_len]),
            None
        );

        let mut non_udp = valid_frame;
        non_udp[ETHERNET_HEADER_LEN + 9] = IP_PROTO_ICMPV4;
        recompute_ipv4_header_checksum(&mut non_udp);
        assert_eq!(
            client.ingest_ethernet_frame(&non_udp[..valid_frame_len]),
            None
        );

        let mut bad_ip_csum = valid_frame;
        bad_ip_csum[ETHERNET_HEADER_LEN + 10] ^= 0x01;
        assert_eq!(
            client.ingest_ethernet_frame(&bad_ip_csum[..valid_frame_len]),
            None
        );

        let mut bad_udp_csum = valid_frame;
        bad_udp_csum[valid_frame_len - 1] ^= 0x80;
        assert_eq!(
            client.ingest_ethernet_frame(&bad_udp_csum[..valid_frame_len]),
            None
        );

        for frag_bits in [0x2000u16, 0x0001u16, 0x6000u16] {
            let mut frag = valid_frame;
            frag[ETHERNET_HEADER_LEN + 6..ETHERNET_HEADER_LEN + 8]
                .copy_from_slice(&frag_bits.to_be_bytes());
            recompute_ipv4_header_checksum(&mut frag);
            assert_eq!(client.ingest_ethernet_frame(&frag[..valid_frame_len]), None);
        }

        let mut wrong_frame = [0u8; 256];
        let len = wrap_udp_frame(
            OTHER_MAC,
            CLIENT_MAC,
            OTHER_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            client.client_port(),
            &valid_pkt[..valid_pkt_len],
            &mut wrong_frame,
        );
        assert_eq!(client.ingest_ethernet_frame(&wrong_frame[..len]), None);

        let len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT + 1,
            client.client_port(),
            &valid_pkt[..valid_pkt_len],
            &mut wrong_frame,
        );
        assert_eq!(client.ingest_ethernet_frame(&wrong_frame[..len]), None);

        let len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            client.client_port().wrapping_add(1),
            &valid_pkt[..valid_pkt_len],
            &mut wrong_frame,
        );
        assert_eq!(client.ingest_ethernet_frame(&wrong_frame[..len]), None);

        assert_eq!(client.stats().rejected, 0);
        assert!(client.has_pending());

        // Server-matching UDP/53 packets with invalid DNS payloads (increment rejected).
        let mut expected_rejected = 0u32;

        // 1. Short DNS header (< 12 bytes).
        let len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            client.client_port(),
            &valid_pkt[..DNS_HEADER_LEN - 1],
            &mut wrong_frame,
        );
        assert_eq!(client.ingest_ethernet_frame(&wrong_frame[..len]), None);
        expected_rejected += 1;

        // 2. Wrong txid.
        let mut bad_txid = valid_pkt;
        bad_txid[0..2].copy_from_slice(&txid.wrapping_add(1).to_be_bytes());
        let len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            client.client_port(),
            &bad_txid[..valid_pkt_len],
            &mut wrong_frame,
        );
        assert_eq!(client.ingest_ethernet_frame(&wrong_frame[..len]), None);
        expected_rejected += 1;

        // 3. QR == 0 (query echoed back instead of response).
        let mut bad_qr = valid_pkt;
        bad_qr[2] &= !0x80;
        let len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            client.client_port(),
            &bad_qr[..valid_pkt_len],
            &mut wrong_frame,
        );
        assert_eq!(client.ingest_ethernet_frame(&wrong_frame[..len]), None);
        expected_rejected += 1;

        // 4. TC == 1 (truncated response).
        let mut bad_tc = valid_pkt;
        bad_tc[2] |= 0x02;
        let len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            client.client_port(),
            &bad_tc[..valid_pkt_len],
            &mut wrong_frame,
        );
        assert_eq!(client.ingest_ethernet_frame(&wrong_frame[..len]), None);
        expected_rejected += 1;

        // 5. Self-referencing compression pointer in question section (0xC0 0x0C at offset 12).
        let mut bad_loop = [0u8; 20];
        bad_loop[0..2].copy_from_slice(&txid.to_be_bytes());
        bad_loop[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
        bad_loop[4..6].copy_from_slice(&1u16.to_be_bytes());
        bad_loop[12] = 0xC0;
        bad_loop[13] = 0x0C;
        let len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            client.client_port(),
            &bad_loop,
            &mut wrong_frame,
        );
        assert_eq!(client.ingest_ethernet_frame(&wrong_frame[..len]), None);
        expected_rejected += 1;

        // 6. Excessive compression pointer jump chain (9 jumps across 10 questions).
        let mut qjump_pkt = [0u8; 128];
        qjump_pkt[0..2].copy_from_slice(&txid.to_be_bytes());
        qjump_pkt[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
        qjump_pkt[4..6].copy_from_slice(&10u16.to_be_bytes()); // QDCOUNT = 10
        qjump_pkt[12] = 1;
        qjump_pkt[13] = b'a';
        qjump_pkt[14] = 0;
        qjump_pkt[15..17].copy_from_slice(&DNS_TYPE_A.to_be_bytes());
        qjump_pkt[17..19].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());
        let mut qp = 19usize;
        let mut prev_q = 12usize;
        for _ in 0..9 {
            let cur_q = qp;
            qjump_pkt[qp] = 0xC0 | ((prev_q >> 8) as u8);
            qjump_pkt[qp + 1] = (prev_q & 0xFF) as u8;
            qjump_pkt[qp + 2..qp + 4].copy_from_slice(&DNS_TYPE_A.to_be_bytes());
            qjump_pkt[qp + 4..qp + 6].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());
            prev_q = cur_q;
            qp += 6;
        }
        let len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            client.client_port(),
            &qjump_pkt[..qp],
            &mut wrong_frame,
        );
        assert_eq!(client.ingest_ethernet_frame(&wrong_frame[..len]), None);
        expected_rejected += 1;

        // 7. Truncated RDATA (drop last byte of A record IPv4 address).
        let len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            client.client_port(),
            &valid_pkt[..valid_pkt_len - 1],
            &mut wrong_frame,
        );
        assert_eq!(client.ingest_ethernet_frame(&wrong_frame[..len]), None);
        expected_rejected += 1;

        // 8. Malformed A record with RDLENGTH = 3 (instead of 4).
        let mut bad_rdlen = valid_pkt;
        bad_rdlen[valid_pkt_len - 6..valid_pkt_len - 4].copy_from_slice(&3u16.to_be_bytes());
        let len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            client.client_port(),
            &bad_rdlen[..valid_pkt_len - 1],
            &mut wrong_frame,
        );
        assert_eq!(client.ingest_ethernet_frame(&wrong_frame[..len]), None);
        expected_rejected += 1;

        // Pending query remained intact across all rejected packets.
        assert!(client.has_pending());
        assert_eq!(client.stats().resolved, 0);
        assert_eq!(client.stats().rejected, expected_rejected);

        // Valid reply with trailing Ethernet padding is trimmed and accepted.
        let mut padded_frame = [0xAAu8; 256];
        padded_frame[..valid_frame_len].copy_from_slice(&valid_frame[..valid_frame_len]);
        let rec = client
            .ingest_ethernet_frame(&padded_frame[..valid_frame_len + UDP_HEADER_LEN + 10])
            .unwrap();
        assert_eq!(rec.addr, Ipv4Addr::new(203, 0, 113, 10));
        assert_eq!(rec.ttl_secs, 180);
        assert_eq!(rec.txid, txid);
        assert_eq!(rec.rcode, 0);
        assert!(!client.has_pending());
        assert_eq!(client.stats().resolved, 1);
        assert_eq!(client.stats().rejected, expected_rejected);

        // Replay when idle is ignored without changing stats.
        assert_eq!(
            client.ingest_ethernet_frame(&valid_frame[..valid_frame_len]),
            None
        );
        assert_eq!(client.stats().resolved, 1);
        assert_eq!(client.stats().rejected, expected_rejected);
    }

    #[test]
    fn busy_rejection_and_wrap_safe_timeout() {
        let mut client = DnsAQueryClient::new();
        let mut query_frame = [0u8; DNS_MAX_QUERY_FRAME_LEN];
        let mut reply_pkt = [0u8; 128];
        let mut reply_frame = [0u8; 256];

        let sent_at = u32::MAX - 500;
        let _ = client
            .start_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                CLIENT_IP,
                DNS_IP,
                "api.example.com",
                0x7001,
                sent_at,
                &mut query_frame,
            )
            .unwrap();
        assert!(client.has_pending());

        // Second query while pending fails with BUSY and leaves state untouched.
        let pending_before = client.pending();
        let stats_before = client.stats();
        assert_eq!(
            client.start_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                CLIENT_IP,
                DNS_IP,
                "other.example.com",
                0x7002,
                sent_at.wrapping_add(10),
                &mut query_frame,
            ),
            Err(Status::BUSY)
        );
        assert_eq!(client.pending(), pending_before);
        assert_eq!(client.stats(), stats_before);

        // Wrap-safe timeout across u32::MAX -> 0 with timeout_ms = DEFAULT_DNS_TIMEOUT_MS (3_000):
        // At 2_498: elapsed = 2_498 - (u32::MAX - 500) = 2_999 < 3_000 -> not expired.
        assert!(!client.expire_timeout(2_498, DEFAULT_DNS_TIMEOUT_MS));
        assert!(client.has_pending());
        assert_eq!(client.stats().timed_out, 0);

        // At 2_499: elapsed = 3_000 >= 3_000 -> expired.
        assert!(client.expire_timeout(2_499, DEFAULT_DNS_TIMEOUT_MS));
        assert!(!client.has_pending());
        assert_eq!(client.stats().timed_out, 1);

        // Expiring again when idle returns false without incrementing timed_out.
        assert!(!client.expire_timeout(5_000, DEFAULT_DNS_TIMEOUT_MS));
        assert_eq!(client.stats().timed_out, 1);

        // Recovery: a subsequent query succeeds and resolves cleanly.
        let _ = client
            .start_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                CLIENT_IP,
                DNS_IP,
                "api.example.com",
                0x7003,
                5_000,
                &mut query_frame,
            )
            .unwrap();
        let r_len =
            build_cname_and_a_reply_pkt(0x7003, Ipv4Addr::new(192, 0, 2, 77), 240, &mut reply_pkt);
        let f_len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            client.client_port(),
            &reply_pkt[..r_len],
            &mut reply_frame,
        );
        let rec = client.ingest_ethernet_frame(&reply_frame[..f_len]).unwrap();
        assert_eq!(rec.addr, Ipv4Addr::new(192, 0, 2, 77));
        assert_eq!(rec.ttl_secs, 240);
        assert!(!client.has_pending());
        assert_eq!(client.stats().sent, 2);
        assert_eq!(client.stats().resolved, 1);
        assert_eq!(client.stats().timed_out, 1);
    }
}
