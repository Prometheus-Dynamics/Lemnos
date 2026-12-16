//! Zero-allocation `#![no_std]` RFC 1035 unicast DNS `A` record query client and cache.
//!
//! Encodes RFC 1035 standard `IN A` queries, wraps them into Ethernet II + IPv4 + UDP/53 frames,
//! tracks one pending query inline, parses incoming replies with a strict backward-only
//! compression-pointer guard, caches resolved IPv4 addresses with wrap-safe monotonic TTL aging
//! and LRU eviction, and expires timed-out queries without heap allocation, floating-point math,
//! 64-bit division, or `unsafe` code.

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

/// Default maximum number of cached host entries in [`DnsCache`].
pub const DEFAULT_DNS_CACHE_MAX_ENTRIES: usize = 8;

/// Maximum cached canonical ASCII hostname length excluding an optional trailing dot (`128`).
pub const DNS_CACHE_MAX_HOST_LEN: usize = 128;

/// Maximum cached DNS `A` record TTL in seconds (24 hours -> `86_400_000` ms, wrap-safe in `u32`).
pub const DNS_CACHE_MAX_TTL_SECS: u32 = 86_400;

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

const fn is_cacheable_ip(ip: Ipv4Addr) -> bool {
    let b = ip.octets();
    let is_broadcast = b[0] == 0xFF && b[1] == 0xFF && b[2] == 0xFF && b[3] == 0xFF;
    !ip.is_unspecified() && !is_broadcast
}

/// Validates `hostname` using the same RFC 1035 label rules as [`encode_dns_a_query`], strips at
/// most one trailing `.`, requires length `1..=DNS_CACHE_MAX_HOST_LEN`, and writes the lowercase
/// canonical ASCII bytes into `out`.
fn canonicalize_cache_host(
    hostname: &str,
    out: &mut [u8; DNS_CACHE_MAX_HOST_LEN],
) -> Option<usize> {
    let raw = hostname.as_bytes();
    let stripped = raw.strip_suffix(b".").unwrap_or(raw);
    if stripped.is_empty() || stripped.len() > DNS_CACHE_MAX_HOST_LEN {
        return None;
    }

    for label in stripped.split(|&b| b == b'.') {
        if label.is_empty() || label.len() > DNS_MAX_LABEL_LEN {
            return None;
        }
        for &b in label {
            if !(b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
                return None;
            }
        }
    }

    for (dst, &src) in out.iter_mut().zip(stripped.iter()) {
        *dst = src.to_ascii_lowercase();
    }
    Some(stripped.len())
}

/// Cached DNS `A` record stored inline inside [`DnsCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DnsCacheEntry {
    host: [u8; DNS_CACHE_MAX_HOST_LEN],
    host_len: u8,
    /// Cached IPv4 host address from the resolved `IN A` record.
    pub ip: Ipv4Addr,
    /// Wrap-safe monotonic timestamp in milliseconds when this entry was inserted or refreshed.
    pub inserted_at_ms: u32,
    /// Wrap-safe monotonic timestamp in milliseconds when this entry was last inserted or hit.
    pub last_used_ms: u32,
    /// Clamped entry time-to-live in milliseconds (`ttl_secs * 1_000`).
    pub ttl_ms: u32,
    /// Clamped entry time-to-live in seconds (`<= DNS_CACHE_MAX_TTL_SECS`).
    pub ttl_secs: u32,
}

impl DnsCacheEntry {
    /// Zeroed placeholder entry usable in `const` and `#![no_std]` contexts.
    pub const EMPTY: Self = Self {
        host: [0; DNS_CACHE_MAX_HOST_LEN],
        host_len: 0,
        ip: Ipv4Addr::UNSPECIFIED,
        inserted_at_ms: 0,
        last_used_ms: 0,
        ttl_ms: 0,
        ttl_secs: 0,
    };

    /// Returns a zeroed placeholder entry equivalent to [`Self::EMPTY`].
    pub const fn empty() -> Self {
        Self::EMPTY
    }

    /// Returns the canonical lowercase ASCII hostname without any trailing dot.
    pub fn host(&self) -> &str {
        let len = usize::from(self.host_len).min(DNS_CACHE_MAX_HOST_LEN);
        core::str::from_utf8(&self.host[..len]).unwrap_or("")
    }

    /// Returns the cached IPv4 address.
    pub const fn ip(&self) -> Ipv4Addr {
        self.ip
    }

    /// Returns `true` when this entry has expired at wrap-safe monotonic timestamp `now_ms`.
    ///
    /// Entries with `ttl_ms == 0` are always treated as expired.
    pub const fn is_expired(&self, now_ms: u32) -> bool {
        self.ttl_ms == 0 || now_ms.wrapping_sub(self.inserted_at_ms) >= self.ttl_ms
    }

    /// Returns the remaining time-to-live in milliseconds at wrap-safe monotonic timestamp
    /// `now_ms`, or `0` once expired.
    pub const fn remaining_ttl_ms(&self, now_ms: u32) -> u32 {
        let elapsed = now_ms.wrapping_sub(self.inserted_at_ms);
        self.ttl_ms.saturating_sub(elapsed)
    }

    fn matches_canonical(&self, canonical: &[u8]) -> bool {
        usize::from(self.host_len) == canonical.len() && &self.host[..canonical.len()] == canonical
    }
}

impl Default for DnsCacheEntry {
    fn default() -> Self {
        Self::EMPTY
    }
}

/// Saturating lookup, insertion, eviction, and expiration counters for [`DnsCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct DnsCacheStats {
    /// Total live cache hits returned by [`DnsCache::lookup`].
    pub hits: u32,
    /// Total cache misses returned by [`DnsCache::lookup`] (including expired or invalid names).
    pub misses: u32,
    /// Total entries inserted into an empty, expired, or evicted slot.
    pub inserts: u32,
    /// Total live existing entries updated in place by [`DnsCache::insert`].
    pub updates: u32,
    /// Total live entries evicted via LRU replacement when inserting into a full cache.
    pub evictions: u32,
    /// Total expired entries cleared on lookup, prune, overwrite, or slot reuse.
    pub expirations: u32,
    /// Total insertions rejected for zero capacity, invalid hostname, or invalid IPv4 address.
    pub rejected: u32,
}

impl DnsCacheStats {
    /// Returns zeroed cache statistics usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            hits: 0,
            misses: 0,
            inserts: 0,
            updates: 0,
            evictions: 0,
            expirations: 0,
            rejected: 0,
        }
    }
}

/// Fixed-capacity zero-allocation DNS `A` record cache with wrap-safe TTL aging and LRU eviction.
///
/// Stores up to `MAX_ENTRIES` canonical lowercase ASCII hostnames inline, clamps TTLs to
/// [`DNS_CACHE_MAX_TTL_SECS`], honors RFC 1035 `TTL = 0` records without caching them, reuses
/// expired slots before evicting any live entry, and evicts the least-recently-used live entry
/// when full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DnsCache<const MAX_ENTRIES: usize = DEFAULT_DNS_CACHE_MAX_ENTRIES> {
    slots: [Option<DnsCacheEntry>; MAX_ENTRIES],
    stats: DnsCacheStats,
}

impl<const MAX_ENTRIES: usize> DnsCache<MAX_ENTRIES> {
    /// Creates an empty DNS `A` record cache with zeroed statistics.
    pub const fn new() -> Self {
        Self {
            slots: [None; MAX_ENTRIES],
            stats: DnsCacheStats::zero(),
        }
    }

    /// Returns the fixed maximum number of cache slots (`MAX_ENTRIES`).
    pub const fn capacity(&self) -> usize {
        MAX_ENTRIES
    }

    /// Returns the number of live (non-expired) entries at wrap-safe monotonic timestamp `now_ms`.
    pub fn len(&self, now_ms: u32) -> usize {
        let mut count = 0usize;
        for slot in &self.slots {
            if let Some(entry) = slot.as_ref()
                && !entry.is_expired(now_ms)
            {
                count += 1;
            }
        }
        count
    }

    /// Returns `true` when no live entries remain at wrap-safe monotonic timestamp `now_ms`.
    pub fn is_empty(&self, now_ms: u32) -> bool {
        self.len(now_ms) == 0
    }

    /// Returns a copy of the cumulative cache statistics.
    pub const fn stats(&self) -> DnsCacheStats {
        self.stats
    }

    /// Resets cumulative cache statistics to zero without modifying cached entries.
    pub fn reset_stats(&mut self) {
        self.stats = DnsCacheStats::zero();
    }

    /// Removes all entries from the cache without modifying cumulative statistics.
    pub fn clear(&mut self) {
        self.slots.fill(None);
    }

    /// Inserts or updates a hostname-to-IPv4 mapping at wrap-safe monotonic timestamp `now_ms`.
    ///
    /// Rejects zero-capacity caches, invalid or overly long hostnames, `0.0.0.0`, and
    /// `255.255.255.255` by incrementing [`DnsCacheStats::rejected`] and returning `false`.
    ///
    /// An RFC 1035 zero-TTL record (`ttl_s == 0`) is never cached: any existing entry for `host`
    /// is removed and `false` is returned without incrementing [`DnsCacheStats::rejected`].
    ///
    /// Positive TTLs are clamped to [`DNS_CACHE_MAX_TTL_SECS`]. Existing hostnames are matched
    /// case-insensitively (ignoring a single optional trailing `.`) and updated in place. New
    /// hostnames use the first empty slot, then the first expired slot, and finally evict the
    /// least-recently-used live entry (ties broken by lowest slot index).
    pub fn insert(&mut self, host: &str, ip: Ipv4Addr, ttl_s: u32, now_ms: u32) -> bool {
        if MAX_ENTRIES == 0 || !is_cacheable_ip(ip) {
            self.stats.rejected = self.stats.rejected.saturating_add(1);
            return false;
        }

        let mut canonical = [0u8; DNS_CACHE_MAX_HOST_LEN];
        let Some(host_len) = canonicalize_cache_host(host, &mut canonical) else {
            self.stats.rejected = self.stats.rejected.saturating_add(1);
            return false;
        };
        let key = &canonical[..host_len];

        if ttl_s == 0 {
            for slot in &mut self.slots {
                if slot
                    .as_ref()
                    .is_some_and(|entry| entry.matches_canonical(key))
                {
                    *slot = None;
                    break;
                }
            }
            return false;
        }

        let clamped_ttl_s = ttl_s.min(DNS_CACHE_MAX_TTL_SECS);
        let ttl_ms = clamped_ttl_s * 1_000;

        for slot in &mut self.slots {
            if let Some(entry) = slot.as_mut()
                && entry.matches_canonical(key)
            {
                let was_expired = entry.is_expired(now_ms);
                entry.ip = ip;
                entry.inserted_at_ms = now_ms;
                entry.last_used_ms = now_ms;
                entry.ttl_ms = ttl_ms;
                entry.ttl_secs = clamped_ttl_s;
                if was_expired {
                    self.stats.expirations = self.stats.expirations.saturating_add(1);
                    self.stats.inserts = self.stats.inserts.saturating_add(1);
                } else {
                    self.stats.updates = self.stats.updates.saturating_add(1);
                }
                return true;
            }
        }

        let mut empty_idx: Option<usize> = None;
        let mut expired_idx: Option<usize> = None;
        let mut lru: Option<(usize, u32)> = None;

        for (idx, slot) in self.slots.iter().enumerate() {
            match slot {
                None => {
                    if empty_idx.is_none() {
                        empty_idx = Some(idx);
                    }
                }
                Some(entry) => {
                    if entry.is_expired(now_ms) {
                        if expired_idx.is_none() {
                            expired_idx = Some(idx);
                        }
                    } else {
                        let age = now_ms.wrapping_sub(entry.last_used_ms);
                        match lru {
                            None => lru = Some((idx, age)),
                            Some((_, best_age)) if age > best_age => lru = Some((idx, age)),
                            Some(_) => {}
                        }
                    }
                }
            }
        }

        let target_idx = if let Some(idx) = empty_idx {
            idx
        } else if let Some(idx) = expired_idx {
            self.stats.expirations = self.stats.expirations.saturating_add(1);
            idx
        } else if let Some((idx, _)) = lru {
            self.stats.evictions = self.stats.evictions.saturating_add(1);
            idx
        } else {
            return false;
        };

        self.slots[target_idx] = Some(DnsCacheEntry {
            host: canonical,
            host_len: host_len as u8,
            ip,
            inserted_at_ms: now_ms,
            last_used_ms: now_ms,
            ttl_ms,
            ttl_secs: clamped_ttl_s,
        });
        self.stats.inserts = self.stats.inserts.saturating_add(1);
        true
    }

    /// Looks up `host` at wrap-safe monotonic timestamp `now_ms`, updating LRU recency and
    /// statistics.
    ///
    /// Matches case-insensitively and ignores a single optional trailing `.`. Returns `Some(ip)`
    /// and updates `last_used_ms = now_ms` on a live hit. Clears any matching expired entry,
    /// updates expiration and miss counters, and returns `None` on expiry, absence, or invalid
    /// hostname.
    pub fn lookup(&mut self, host: &str, now_ms: u32) -> Option<Ipv4Addr> {
        let mut canonical = [0u8; DNS_CACHE_MAX_HOST_LEN];
        let Some(host_len) = canonicalize_cache_host(host, &mut canonical) else {
            self.stats.misses = self.stats.misses.saturating_add(1);
            return None;
        };
        let key = &canonical[..host_len];

        for slot in &mut self.slots {
            let expired = match slot.as_mut() {
                Some(entry) if entry.matches_canonical(key) => {
                    if entry.is_expired(now_ms) {
                        true
                    } else {
                        entry.last_used_ms = now_ms;
                        self.stats.hits = self.stats.hits.saturating_add(1);
                        return Some(entry.ip);
                    }
                }
                _ => continue,
            };
            if expired {
                *slot = None;
                self.stats.expirations = self.stats.expirations.saturating_add(1);
                self.stats.misses = self.stats.misses.saturating_add(1);
                return None;
            }
        }

        self.stats.misses = self.stats.misses.saturating_add(1);
        None
    }

    /// Inspects a live cached entry for `host` at `now_ms` without updating LRU recency or
    /// statistics.
    pub fn peek(&self, host: &str, now_ms: u32) -> Option<&DnsCacheEntry> {
        let mut canonical = [0u8; DNS_CACHE_MAX_HOST_LEN];
        let host_len = canonicalize_cache_host(host, &mut canonical)?;
        let key = &canonical[..host_len];

        for slot in &self.slots {
            if let Some(entry) = slot.as_ref()
                && entry.matches_canonical(key)
            {
                return if entry.is_expired(now_ms) {
                    None
                } else {
                    Some(entry)
                };
            }
        }
        None
    }

    /// Removes the entry matching `host` (case-insensitively, ignoring an optional trailing `.`).
    ///
    /// Returns `true` when an entry was removed, or `false` when not present or `host` is invalid.
    pub fn remove(&mut self, host: &str) -> bool {
        let mut canonical = [0u8; DNS_CACHE_MAX_HOST_LEN];
        let Some(host_len) = canonicalize_cache_host(host, &mut canonical) else {
            return false;
        };
        let key = &canonical[..host_len];

        for slot in &mut self.slots {
            if slot
                .as_ref()
                .is_some_and(|entry| entry.matches_canonical(key))
            {
                *slot = None;
                return true;
            }
        }
        false
    }

    /// Clears all entries expired at wrap-safe monotonic timestamp `now_ms`, adds the removed
    /// count to [`DnsCacheStats::expirations`], and returns the number of pruned entries.
    pub fn prune(&mut self, now_ms: u32) -> usize {
        let mut removed = 0usize;
        for slot in &mut self.slots {
            if slot.as_ref().is_some_and(|entry| entry.is_expired(now_ms)) {
                *slot = None;
                removed += 1;
            }
        }
        if removed > 0 {
            let delta = u32::try_from(removed).unwrap_or(u32::MAX);
            self.stats.expirations = self.stats.expirations.saturating_add(delta);
        }
        removed
    }
}

impl<const MAX_ENTRIES: usize> Default for DnsCache<MAX_ENTRIES> {
    fn default() -> Self {
        Self::new()
    }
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
    pending_host: [u8; DNS_CACHE_MAX_HOST_LEN],
    pending_host_len: u8,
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
            pending_host: [0; DNS_CACHE_MAX_HOST_LEN],
            pending_host_len: 0,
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

    /// Returns the canonical lowercase ASCII hostname of the active pending query when it fits
    /// within [`DNS_CACHE_MAX_HOST_LEN`].
    pub fn pending_hostname(&self) -> Option<&str> {
        if self.pending.is_none() || self.pending_host_len == 0 {
            return None;
        }
        let len = usize::from(self.pending_host_len).min(DNS_CACHE_MAX_HOST_LEN);
        core::str::from_utf8(&self.pending_host[..len]).ok()
    }

    /// Returns a copy of the cumulative query and TTL statistics.
    pub const fn stats(&self) -> DnsClientStats {
        self.stats
    }

    /// Clears any active pending query without modifying cumulative statistics.
    pub fn clear_pending(&mut self) {
        self.clear_pending_slot();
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
        self.pending_host.fill(0);
        if let Some(len) = canonicalize_cache_host(hostname, &mut self.pending_host) {
            self.pending_host_len = len as u8;
        } else {
            self.pending_host_len = 0;
        }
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
                self.clear_pending_slot();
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
                self.clear_pending_slot();
                self.stats.nxdomain_or_error = self.stats.nxdomain_or_error.saturating_add(1);
                None
            }
            Err(_) => {
                self.stats.rejected = self.stats.rejected.saturating_add(1);
                None
            }
        }
    }

    /// Validates an untrusted incoming Ethernet II frame against the active pending query and
    /// inserts any resolved `IN A` record into `cache` at wrap-safe monotonic timestamp `now_ms`.
    ///
    /// Behaves identically to [`Self::ingest_ethernet_frame`], additionally caching resolved
    /// records whose pending hostname fits within [`DNS_CACHE_MAX_HOST_LEN`]. Ignored, rejected,
    /// or `NXDOMAIN`/error frames leave `cache` unchanged; zero-TTL records invalidate any
    /// existing entry for that hostname without being cached.
    pub fn ingest_ethernet_frame_into_cache<const MAX_ENTRIES: usize>(
        &mut self,
        frame: &[u8],
        now_ms: u32,
        cache: &mut DnsCache<MAX_ENTRIES>,
    ) -> Option<DnsARecord> {
        let mut host_buf = [0u8; DNS_CACHE_MAX_HOST_LEN];
        let host_len = if self.pending.is_some() && self.pending_host_len > 0 {
            let len = usize::from(self.pending_host_len).min(DNS_CACHE_MAX_HOST_LEN);
            host_buf[..len].copy_from_slice(&self.pending_host[..len]);
            len
        } else {
            0
        };

        let record = self.ingest_ethernet_frame(frame)?;
        if host_len > 0
            && let Ok(host) = core::str::from_utf8(&host_buf[..host_len])
        {
            let _ = cache.insert(host, record.addr, record.ttl_secs, now_ms);
        }
        Some(record)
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
            self.clear_pending_slot();
            self.stats.timed_out = self.stats.timed_out.saturating_add(1);
            true
        } else {
            false
        }
    }

    fn clear_pending_slot(&mut self) {
        self.pending = None;
        let len = usize::from(self.pending_host_len).min(DNS_CACHE_MAX_HOST_LEN);
        self.pending_host[..len].fill(0);
        self.pending_host_len = 0;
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

    #[test]
    fn dns_cache_constants_const_constructors_and_zero_capacity() {
        let default_max = DEFAULT_DNS_CACHE_MAX_ENTRIES;
        let max_host = DNS_CACHE_MAX_HOST_LEN;
        let max_ttl = DNS_CACHE_MAX_TTL_SECS;

        assert_eq!(default_max, 8);
        assert_eq!(max_host, 128);
        assert_eq!(max_ttl, 86_400);

        const EMPTY_ENTRY: DnsCacheEntry = DnsCacheEntry::EMPTY;
        const EMPTY_FN_ENTRY: DnsCacheEntry = DnsCacheEntry::empty();
        const EMPTY_IP: Ipv4Addr = EMPTY_ENTRY.ip();
        const EMPTY_EXPIRED: bool = EMPTY_ENTRY.is_expired(0);
        const EMPTY_REM: u32 = EMPTY_ENTRY.remaining_ttl_ms(0);
        const ZERO_STATS: DnsCacheStats = DnsCacheStats::zero();
        const CONST_CACHE: DnsCache = DnsCache::new();
        const CONST_CAP: usize = CONST_CACHE.capacity();
        const CONST_STATS: DnsCacheStats = CONST_CACHE.stats();

        let empty_ip = EMPTY_IP;
        let empty_expired = EMPTY_EXPIRED;
        let empty_rem = EMPTY_REM;
        let const_cap = CONST_CAP;
        let const_stats = CONST_STATS;

        assert_eq!(EMPTY_ENTRY, EMPTY_FN_ENTRY);
        assert_eq!(DnsCacheEntry::default(), EMPTY_ENTRY);
        assert_eq!(EMPTY_ENTRY.host(), "");
        assert_eq!(empty_ip, Ipv4Addr::UNSPECIFIED);
        assert!(empty_expired);
        assert_eq!(empty_rem, 0);
        assert_eq!(const_cap, DEFAULT_DNS_CACHE_MAX_ENTRIES);
        assert_eq!(const_stats, ZERO_STATS);
        assert_eq!(DnsCacheStats::default(), ZERO_STATS);
        assert_eq!(DnsCache::default(), CONST_CACHE);
        assert_eq!(CONST_CACHE.len(0), 0);
        assert!(CONST_CACHE.is_empty(0));

        // Zero-capacity cache rejects inserts cleanly and misses lookups.
        let mut zero_cache: DnsCache<0> = DnsCache::new();
        assert_eq!(zero_cache.capacity(), 0);
        assert!(zero_cache.is_empty(100));
        assert!(!zero_cache.insert("node-a.local", Ipv4Addr::new(10, 0, 0, 1), 60, 100));
        assert_eq!(zero_cache.lookup("node-a.local", 100), None);
        assert_eq!(zero_cache.peek("node-a.local", 100), None);
        assert!(!zero_cache.remove("node-a.local"));
        assert_eq!(zero_cache.prune(100), 0);
        assert_eq!(zero_cache.stats().rejected, 1);
        assert_eq!(zero_cache.stats().misses, 1);
        assert_eq!(zero_cache.stats().inserts, 0);
    }

    #[test]
    fn dns_cache_canonicalization_validation_ttl_zero_and_clamping() {
        let mut cache: DnsCache<4> = DnsCache::new();
        let ip1 = Ipv4Addr::new(10, 42, 7, 10);
        let ip2 = Ipv4Addr::new(10, 42, 7, 11);

        // Case-insensitive ASCII matching + optional single trailing dot equivalence.
        assert!(cache.insert("Node-A.Local.", ip1, 60, 1_000));
        assert_eq!(cache.len(1_000), 1);
        assert!(!cache.is_empty(1_000));
        assert_eq!(cache.lookup("node-a.local", 1_500), Some(ip1));
        assert_eq!(cache.lookup("NODE-a.LOCAL.", 2_000), Some(ip1));

        let entry = cache.peek("Node-A.Local", 2_500).unwrap();
        assert_eq!(entry.host(), "node-a.local");
        assert_eq!(entry.ip(), ip1);
        assert_eq!(entry.inserted_at_ms, 1_000);
        assert_eq!(entry.last_used_ms, 2_000);
        assert_eq!(entry.ttl_secs, 60);
        assert_eq!(entry.ttl_ms, 60_000);
        assert_eq!(entry.remaining_ttl_ms(2_500), 58_500);

        // Updating a live entry increments updates (not inserts).
        assert!(cache.insert("NODE-A.local", ip2, 120, 3_000));
        assert_eq!(cache.lookup("node-a.local.", 3_500), Some(ip2));
        assert_eq!(cache.stats().inserts, 1);
        assert_eq!(cache.stats().updates, 1);
        assert_eq!(cache.stats().hits, 3);

        // RFC 1035 TTL = 0 invalidates existing entry without caching or counting as rejected.
        let rejected_before = cache.stats().rejected;
        assert!(!cache.insert("Node-A.Local.", ip1, 0, 4_000));
        assert_eq!(cache.stats().rejected, rejected_before);
        assert_eq!(cache.len(4_000), 0);
        assert_eq!(cache.peek("node-a.local", 4_000), None);
        assert!(!cache.insert("fresh-zero.local", ip1, 0, 4_000));
        assert_eq!(cache.stats().rejected, rejected_before);
        assert_eq!(cache.peek("fresh-zero.local", 4_000), None);

        // TTL > DNS_CACHE_MAX_TTL_SECS is clamped to 86_400 s (86_400_000 ms).
        assert!(cache.insert("capped.local", ip1, u32::MAX, 5_000));
        let capped = cache.peek("capped.local", 5_000).unwrap();
        assert_eq!(capped.ttl_secs, DNS_CACHE_MAX_TTL_SECS);
        assert_eq!(capped.ttl_ms, DNS_CACHE_MAX_TTL_SECS * 1_000);

        // Reject unspecified (0.0.0.0) and broadcast (255.255.255.255) IPv4 addresses.
        assert!(!cache.insert("bad-zero.local", Ipv4Addr::UNSPECIFIED, 60, 5_000));
        assert!(!cache.insert(
            "bad-bcast.local",
            Ipv4Addr::new(255, 255, 255, 255),
            60,
            5_000
        ));
        assert_eq!(cache.stats().rejected, 2);

        // 128-byte hostname (with and without trailing dot) succeeds; 129-byte hostname rejected.
        let mut max_128 = [b'a'; 129];
        max_128[63] = b'.';
        max_128[124] = b'.';
        max_128[128] = b'.';
        let host_128 = core::str::from_utf8(&max_128[..128]).unwrap();
        let host_128_dot = core::str::from_utf8(&max_128[..129]).unwrap();
        assert!(cache.insert(host_128_dot, ip2, 30, 5_000));
        assert_eq!(cache.lookup(host_128, 5_100), Some(ip2));

        let mut too_long_129 = [b'b'; 129];
        too_long_129[63] = b'.';
        too_long_129[125] = b'.';
        let host_129 = core::str::from_utf8(&too_long_129).unwrap();

        let bad_64_label = [b'z'; 64];
        let bad_64_str = core::str::from_utf8(&bad_64_label).unwrap();
        let mut expected_rejected = 2u32;
        for bad in [
            "",
            ".",
            "..",
            ".node.local",
            "node..local",
            "node.local..",
            bad_64_str,
            host_129,
            "bad host.local",
            "bad/host.local",
            "caf\u{00E9}.local",
        ] {
            assert!(
                !cache.insert(bad, ip1, 60, 5_000),
                "expected insert rejection for {bad:?}"
            );
            expected_rejected += 1;
            let misses_before = cache.stats().misses;
            assert_eq!(cache.lookup(bad, 5_000), None);
            assert_eq!(cache.stats().misses, misses_before + 1);
            assert_eq!(cache.peek(bad, 5_000), None);
            assert!(!cache.remove(bad));
        }
        assert_eq!(cache.stats().rejected, expected_rejected);

        // remove, clear, and reset_stats.
        assert!(cache.remove("CAPPED.LOCAL."));
        assert!(!cache.remove("capped.local"));
        assert_eq!(cache.len(5_100), 1);
        cache.clear();
        assert!(cache.is_empty(5_100));
        assert!(cache.stats().inserts > 0);
        cache.reset_stats();
        assert_eq!(cache.stats(), DnsCacheStats::zero());
    }

    #[test]
    fn dns_cache_wrap_safe_ttl_aging_prune_and_expired_reinsert() {
        let mut cache: DnsCache<4> = DnsCache::new();
        let ip1 = Ipv4Addr::new(198, 51, 100, 1);
        let ip2 = Ipv4Addr::new(198, 51, 100, 2);
        let ip3 = Ipv4Addr::new(198, 51, 100, 3);

        // Insert across u32::MAX wrap boundary: t0 = u32::MAX - 4_000, TTL = 10 s (10_000 ms).
        let t0 = u32::MAX - 4_000;
        assert!(cache.insert("wrap-a.local", ip1, 10, t0));
        assert!(cache.insert("wrap-b.local", ip2, 20, t0));

        // At 5_998: elapsed = 9_999 ms -> both live.
        assert_eq!(cache.len(5_998), 2);
        let e_a = cache.peek("wrap-a.local", 5_998).unwrap();
        assert!(!e_a.is_expired(5_998));
        assert_eq!(e_a.remaining_ttl_ms(5_998), 1);

        // At 5_999: elapsed = 10_000 ms -> wrap-a expired, wrap-b still live (10_000 ms left).
        assert_eq!(cache.len(5_999), 1);
        assert_eq!(cache.peek("wrap-a.local", 5_999), None);
        assert_eq!(
            cache
                .peek("wrap-b.local", 5_999)
                .unwrap()
                .remaining_ttl_ms(5_999),
            10_000
        );

        // Looking up an expired entry clears it and increments expirations + misses.
        assert_eq!(cache.lookup("wrap-a.local", 5_999), None);
        assert_eq!(cache.stats().expirations, 1);
        assert_eq!(cache.stats().misses, 1);

        // Re-inserting an expired entry for the same host counts expiration + insert (not update).
        assert!(cache.insert("wrap-c.local", ip3, 5, 10_000));
        assert!(cache.insert("WRAP-C.local.", ip1, 30, 15_000));
        assert_eq!(cache.stats().expirations, 2);
        assert_eq!(cache.stats().inserts, 4);
        assert_eq!(cache.stats().updates, 0);
        assert_eq!(cache.lookup("wrap-c.local", 15_100), Some(ip1));

        // prune() clears all expired entries and adds count to stats.expirations.
        // At 45_000: wrap-b (expired at 15_999) and wrap-c (expired at 45_000) are both expired.
        assert_eq!(cache.prune(45_000), 2);
        assert_eq!(cache.prune(45_000), 0);
        assert!(cache.is_empty(45_000));
        assert_eq!(cache.stats().expirations, 4);
    }

    #[test]
    fn dns_cache_expired_slot_reuse_and_lru_eviction() {
        let ip1 = Ipv4Addr::new(192, 0, 2, 1);
        let ip2 = Ipv4Addr::new(192, 0, 2, 2);
        let ip3 = Ipv4Addr::new(192, 0, 2, 3);

        // 1. Expired slot is reused before evicting any live entry, even if the live entry has an
        //    older last_used_ms.
        let mut reuse_cache: DnsCache<2> = DnsCache::new();
        assert!(reuse_cache.insert("long.local", ip1, 60, 1_000));
        assert!(reuse_cache.insert("short.local", ip2, 5, 2_000));
        assert!(reuse_cache.insert("fresh.local", ip3, 30, 7_000));
        assert_eq!(reuse_cache.peek("long.local", 7_000).unwrap().ip(), ip1);
        assert_eq!(reuse_cache.peek("fresh.local", 7_000).unwrap().ip(), ip3);
        assert_eq!(reuse_cache.peek("short.local", 7_000), None);
        assert_eq!(reuse_cache.stats().expirations, 1);
        assert_eq!(reuse_cache.stats().evictions, 0);
        assert_eq!(reuse_cache.stats().inserts, 3);

        // 2. Wrap-safe LRU eviction updated by lookup(), while peek() does NOT perturb LRU.
        let mut lru_cache: DnsCache<2> = DnsCache::new();
        assert!(lru_cache.insert("a.local", ip1, 60, u32::MAX - 20));
        assert!(lru_cache.insert("b.local", ip2, 60, u32::MAX - 5));
        // Touch a.local via lookup -> now b.local is least recently used.
        assert_eq!(lru_cache.lookup("a.local", 10), Some(ip1));
        // Peek b.local -> must NOT refresh b.local's LRU timestamp.
        assert_eq!(lru_cache.peek("b.local", 15).unwrap().ip(), ip2);
        assert_eq!(
            lru_cache.peek("b.local", 15).unwrap().last_used_ms,
            u32::MAX - 5
        );
        // Insert c.local at 20 -> evicts b.local (age 26 > a.local age 10).
        assert!(lru_cache.insert("c.local", ip3, 60, 20));
        assert_eq!(lru_cache.peek("a.local", 20).unwrap().ip(), ip1);
        assert_eq!(lru_cache.peek("c.local", 20).unwrap().ip(), ip3);
        assert_eq!(lru_cache.peek("b.local", 20), None);
        assert_eq!(lru_cache.stats().evictions, 1);

        // 3. Equal-age LRU tie is broken by lowest slot index.
        let mut tie_cache: DnsCache<2> = DnsCache::new();
        assert!(tie_cache.insert("slot0.local", ip1, 60, 100));
        assert!(tie_cache.insert("slot1.local", ip2, 60, 100));
        assert!(tie_cache.insert("slot2.local", ip3, 60, 200));
        assert_eq!(tie_cache.peek("slot0.local", 200), None);
        assert_eq!(tie_cache.peek("slot1.local", 200).unwrap().ip(), ip2);
        assert_eq!(tie_cache.peek("slot2.local", 200).unwrap().ip(), ip3);
        assert_eq!(tie_cache.stats().evictions, 1);
    }

    #[test]
    fn dns_client_ingest_into_cache_end_to_end() {
        let mut client = DnsAQueryClient::with_client_port(54_111);
        let mut cache: DnsCache<4> = DnsCache::new();
        let mut query_frame = [0u8; DNS_MAX_QUERY_FRAME_LEN];
        let mut reply_pkt = [0u8; 256];
        let mut reply_frame = [0u8; 384];

        assert_eq!(client.pending_hostname(), None);

        // 1. Start query with mixed case + trailing dot, reject bad pointer reply first, then
        //    resolve cleanly into cache.
        let _ = client
            .start_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                CLIENT_IP,
                DNS_IP,
                "Api.Example.COM.",
                0x9001,
                1_000,
                &mut query_frame,
            )
            .unwrap();
        assert_eq!(client.pending_hostname(), Some("api.example.com"));

        // Self-looping compression pointer reply is rejected and leaves pending + cache intact.
        let mut bad_loop = [0u8; 20];
        bad_loop[0..2].copy_from_slice(&0x9001u16.to_be_bytes());
        bad_loop[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
        bad_loop[4..6].copy_from_slice(&1u16.to_be_bytes());
        bad_loop[12] = 0xC0;
        bad_loop[13] = 0x0C;
        let bad_len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            54_111,
            &bad_loop,
            &mut reply_frame,
        );
        assert_eq!(
            client.ingest_ethernet_frame_into_cache(&reply_frame[..bad_len], 1_050, &mut cache),
            None
        );
        assert_eq!(client.pending_hostname(), Some("api.example.com"));
        assert_eq!(cache.stats(), DnsCacheStats::zero());

        // Valid CNAME + A reply populates cache under canonical lowercase name.
        let resolved_ip = Ipv4Addr::new(198, 51, 100, 88);
        let r1_len = build_cname_and_a_reply_pkt(0x9001, resolved_ip, 120, &mut reply_pkt);
        let f1_len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            54_111,
            &reply_pkt[..r1_len],
            &mut reply_frame,
        );
        let rec1 = client
            .ingest_ethernet_frame_into_cache(&reply_frame[..f1_len], 1_100, &mut cache)
            .unwrap();
        assert_eq!(rec1.addr, resolved_ip);
        assert_eq!(rec1.ttl_secs, 120);
        assert_eq!(client.pending_hostname(), None);
        assert_eq!(cache.lookup("API.example.com", 2_000), Some(resolved_ip));
        assert_eq!(cache.stats().inserts, 1);
        assert_eq!(cache.stats().hits, 1);

        // 2. NXDOMAIN reply clears pending_hostname and leaves cache untouched.
        let _ = client
            .start_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                CLIENT_IP,
                DNS_IP,
                "missing.example.com",
                0x9002,
                3_000,
                &mut query_frame,
            )
            .unwrap();
        assert_eq!(client.pending_hostname(), Some("missing.example.com"));
        let nx_pkt_len = build_simple_reply_pkt(0x9002, 3, &mut reply_pkt);
        let nx_frame_len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            54_111,
            &reply_pkt[..nx_pkt_len],
            &mut reply_frame,
        );
        let stats_before_nx = cache.stats();
        assert_eq!(
            client.ingest_ethernet_frame_into_cache(
                &reply_frame[..nx_frame_len],
                3_050,
                &mut cache
            ),
            None
        );
        assert_eq!(client.pending_hostname(), None);
        assert_eq!(cache.stats(), stats_before_nx);
        assert_eq!(cache.peek("missing.example.com", 3_050), None);

        // 3. Zero-TTL reply returns Some(record) while invalidating existing cache entry and not
        //    caching the zero-TTL record.
        let _ = client
            .start_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                CLIENT_IP,
                DNS_IP,
                "api.example.com",
                0x9003,
                4_000,
                &mut query_frame,
            )
            .unwrap();
        let zero_ttl_ip = Ipv4Addr::new(198, 51, 100, 99);
        let z_pkt_len = build_cname_and_a_reply_pkt(0x9003, zero_ttl_ip, 0, &mut reply_pkt);
        let z_frame_len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            54_111,
            &reply_pkt[..z_pkt_len],
            &mut reply_frame,
        );
        let rec_zero = client
            .ingest_ethernet_frame_into_cache(&reply_frame[..z_frame_len], 4_050, &mut cache)
            .unwrap();
        assert_eq!(rec_zero.addr, zero_ttl_ip);
        assert_eq!(rec_zero.ttl_secs, 0);
        assert_eq!(client.pending_hostname(), None);
        assert_eq!(cache.peek("api.example.com", 4_050), None);
        assert_eq!(cache.stats().rejected, 0);

        // 4. Long valid hostname (> 128 bytes) works with start_query_frame and
        //    ingest_ethernet_frame_into_cache without polluting cache or incrementing rejected.
        let mut long_host_bytes = [b'x'; 140];
        long_host_bytes[63] = b'.';
        long_host_bytes[127] = b'.';
        let long_host = core::str::from_utf8(&long_host_bytes).unwrap();
        let _ = client
            .start_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                CLIENT_IP,
                DNS_IP,
                long_host,
                0x9004,
                5_000,
                &mut query_frame,
            )
            .unwrap();
        assert!(client.has_pending());
        assert_eq!(client.pending_hostname(), None);
        let long_pkt_len =
            build_cname_and_a_reply_pkt(0x9004, Ipv4Addr::new(203, 0, 113, 5), 60, &mut reply_pkt);
        let long_frame_len = wrap_udp_frame(
            DNS_MAC,
            CLIENT_MAC,
            DNS_IP,
            CLIENT_IP,
            DNS_UDP_PORT,
            54_111,
            &reply_pkt[..long_pkt_len],
            &mut reply_frame,
        );
        let stats_before_long = cache.stats();
        let rec_long = client
            .ingest_ethernet_frame_into_cache(&reply_frame[..long_frame_len], 5_050, &mut cache)
            .unwrap();
        assert_eq!(rec_long.addr, Ipv4Addr::new(203, 0, 113, 5));
        assert_eq!(cache.stats(), stats_before_long);

        // 5. clear_pending and expire_timeout both clear pending_hostname.
        let _ = client
            .start_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                CLIENT_IP,
                DNS_IP,
                "clear-me.local",
                0x9005,
                6_000,
                &mut query_frame,
            )
            .unwrap();
        assert_eq!(client.pending_hostname(), Some("clear-me.local"));
        client.clear_pending();
        assert_eq!(client.pending_hostname(), None);

        let _ = client
            .start_query_frame(
                CLIENT_MAC,
                DNS_MAC,
                CLIENT_IP,
                DNS_IP,
                "timeout-me.local",
                0x9006,
                7_000,
                &mut query_frame,
            )
            .unwrap();
        assert_eq!(client.pending_hostname(), Some("timeout-me.local"));
        assert!(client.expire_timeout(10_000, DEFAULT_DNS_TIMEOUT_MS));
        assert_eq!(client.pending_hostname(), None);
    }
}
