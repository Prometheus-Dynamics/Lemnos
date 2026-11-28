//! Zero-allocation `#![no_std]` mDNS / DNS-SD peer discovery cache.
//!
//! Passively ingests RFC 6762 / 6763 mDNS responses (`224.0.0.251:5353`) for a configured DNS-SD
//! service type, tracks active peers in a fixed-capacity array with zero heap allocation, honors
//! RFC 6762 §10.1 `TTL = 0` goodbye packets with immediate eviction, and expires stale entries
//! against a caller-supplied monotonic millisecond clock.

use crate::Ipv4Addr;
use crate::frame::parse_eth_ipv4_udp;
use crate::mdns::{
    DNS_CLASS_IN, DNS_TYPE_A, DNS_TYPE_PTR, DNS_TYPE_SRV, DNS_TYPE_TXT, MDNS_HEADER_LEN,
    MDNS_MULTICAST_IPV4, MDNS_PORT,
};

/// Maximum single-label DNS hostname length in octets (RFC 1035 §2.3.4).
pub const MDNS_PEER_MAX_HOST_LEN: usize = 63;

/// Maximum length in bytes of the compact zero-allocation TXT summary buffer
/// (for example `"board=cam,api=v1"`).
pub const MDNS_PEER_MAX_TXT_SUMMARY_LEN: usize = 96;

/// Maximum total wire length of a DNS domain name (RFC 1035 §2.3.4).
const MAX_WIRE_NAME_LEN: usize = 255;

/// Maximum RFC 1035 compression pointer jumps permitted per parsed domain name.
const MAX_COMPRESSION_JUMPS: usize = 16;

/// Maximum labels captured per parsed DNS domain name (`<instance>.<svc>.<proto>.local.` = 4).
const MAX_PARSED_LABELS: usize = 5;

/// Discovered mDNS / DNS-SD peer entry stored inline inside [`MdnsPeerCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MdnsPeer {
    hostname: [u8; MDNS_PEER_MAX_HOST_LEN],
    hostname_len: u8,
    /// IPv4 address advertised in the peer's `A` record.
    pub ipv4: Ipv4Addr,
    /// Service port advertised in the peer's `SRV` record.
    pub port: u16,
    txt_summary: [u8; MDNS_PEER_MAX_TXT_SUMMARY_LEN],
    txt_summary_len: u8,
    /// Monotonic timestamp in milliseconds when the peer was last observed.
    pub last_seen_ms: u64,
    /// Monotonic expiration timestamp in milliseconds (`last_seen_ms + ttl_secs * 1000`).
    pub expires_at_ms: u64,
    /// Effective resource record TTL in seconds (minimum of matched non-zero TTLs).
    pub ttl_secs: u32,
}

impl MdnsPeer {
    /// Zeroed placeholder peer usable for stack-allocated [`MdnsPeerCache::snapshot`] buffers in
    /// `const` and `#![no_std]` contexts.
    pub const EMPTY: Self = Self {
        hostname: [0; MDNS_PEER_MAX_HOST_LEN],
        hostname_len: 0,
        ipv4: Ipv4Addr::UNSPECIFIED,
        port: 0,
        txt_summary: [0; MDNS_PEER_MAX_TXT_SUMMARY_LEN],
        txt_summary_len: 0,
        last_seen_ms: 0,
        expires_at_ms: 0,
        ttl_secs: 0,
    };

    /// Returns a zeroed placeholder peer equivalent to [`Self::EMPTY`].
    pub const fn empty() -> Self {
        Self::EMPTY
    }

    /// Returns the single-label DNS hostname without the `.local` suffix.
    pub fn hostname(&self) -> &str {
        let len = usize::from(self.hostname_len).min(MDNS_PEER_MAX_HOST_LEN);
        core::str::from_utf8(&self.hostname[..len]).unwrap_or("")
    }

    /// Returns the compact comma-joined DNS-SD `TXT` summary string.
    pub fn txt_summary(&self) -> &str {
        let len = usize::from(self.txt_summary_len).min(MDNS_PEER_MAX_TXT_SUMMARY_LEN);
        core::str::from_utf8(&self.txt_summary[..len]).unwrap_or("")
    }

    /// Returns `true` when this peer entry has expired at monotonic timestamp `now_ms`.
    pub const fn is_expired(&self, now_ms: u64) -> bool {
        now_ms >= self.expires_at_ms
    }

    /// Returns `true` when this peer is still active at `now_ms` and has entered the final 25% of
    /// its TTL refresh window (RFC 6762 §5.2).
    pub const fn is_stale(&self, now_ms: u64) -> bool {
        if self.is_expired(now_ms) {
            return false;
        }
        let remaining_ms = self.expires_at_ms.saturating_sub(now_ms);
        let lifetime_ms = self.expires_at_ms.saturating_sub(self.last_seen_ms);
        remaining_ms <= (lifetime_ms >> 2)
    }

    /// Returns the remaining TTL in whole seconds at `now_ms`, or `0` when expired.
    pub const fn remaining_ttl_secs(&self, now_ms: u64) -> u32 {
        if self.is_expired(now_ms) {
            return 0;
        }
        let rem_ms = self.expires_at_ms.saturating_sub(now_ms);
        let secs = div_u64_by_u16(rem_ms, 1_000);
        if secs > u32::MAX as u64 {
            u32::MAX
        } else {
            secs as u32
        }
    }
}

impl Default for MdnsPeer {
    fn default() -> Self {
        Self::EMPTY
    }
}

/// Result of ingesting an mDNS response payload or Ethernet frame into [`MdnsPeerCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PeerCacheEvent {
    /// Frame was not a matching mDNS response, was malformed, or could not be stored because all
    /// slots hold active non-expired peers.
    Ignored,
    /// New peer inserted at the returned slot index.
    Added(usize),
    /// Existing peer refreshed or updated at the returned slot index.
    Updated(usize),
    /// Cached peer evicted immediately by an RFC 6762 §10.1 `TTL = 0` goodbye packet at the
    /// returned slot index.
    Evicted(usize),
}

/// Zero-allocation iterator yielding active (non-expired) peers in an [`MdnsPeerCache`].
#[derive(Debug, Clone)]
pub struct MdnsPeerIter<'a, const MAX_PEERS: usize> {
    slots: &'a [Option<MdnsPeer>; MAX_PEERS],
    index: usize,
    now_ms: u64,
}

impl<'a, const MAX_PEERS: usize> Iterator for MdnsPeerIter<'a, MAX_PEERS> {
    type Item = &'a MdnsPeer;

    fn next(&mut self) -> Option<Self::Item> {
        while self.index < MAX_PEERS {
            let idx = self.index;
            self.index += 1;
            if let Some(peer) = self.slots[idx].as_ref()
                && !peer.is_expired(self.now_ms)
            {
                return Some(peer);
            }
        }
        None
    }
}

impl<const MAX_PEERS: usize> core::iter::FusedIterator for MdnsPeerIter<'_, MAX_PEERS> {}

/// Fixed-capacity zero-allocation mDNS / DNS-SD peer discovery cache.
///
/// Matches incoming RFC 6762 responses for `service_type` (accepting both `"_http._tcp"` and
/// `"_http._tcp.local"` case-insensitively) and tracks up to `MAX_PEERS` active peers inline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MdnsPeerCache<'a, const MAX_PEERS: usize> {
    service_type: &'a str,
    slots: [Option<MdnsPeer>; MAX_PEERS],
}

impl<'a, const MAX_PEERS: usize> MdnsPeerCache<'a, MAX_PEERS> {
    /// Creates an empty peer cache filtering for `service_type` (for example `"_http._tcp"` or
    /// `"_http._tcp.local"`).
    pub const fn new(service_type: &'a str) -> Self {
        Self {
            service_type,
            slots: [None; MAX_PEERS],
        }
    }

    /// Returns the configured DNS-SD service type filter.
    pub const fn service_type(&self) -> &'a str {
        self.service_type
    }

    /// Returns the fixed maximum number of concurrent peer slots (`MAX_PEERS`).
    pub const fn capacity(&self) -> usize {
        MAX_PEERS
    }

    /// Returns the number of active (non-expired) peers at monotonic timestamp `now_ms`.
    pub fn len(&self, now_ms: u64) -> usize {
        let mut count = 0usize;
        for slot in &self.slots {
            if let Some(peer) = slot
                && !peer.is_expired(now_ms)
            {
                count += 1;
            }
        }
        count
    }

    /// Returns `true` when no non-expired peers exist at monotonic timestamp `now_ms`.
    pub fn is_empty(&self, now_ms: u64) -> bool {
        self.len(now_ms) == 0
    }

    /// Counts `(active, stale, expired)` peer entries across all occupied slots at `now_ms`.
    ///
    /// `stale` is the subset of `active` peers where [`MdnsPeer::is_stale`] returns `true`.
    pub fn count_states(&self, now_ms: u64) -> (usize, usize, usize) {
        let mut active = 0usize;
        let mut stale = 0usize;
        let mut expired = 0usize;
        for peer in self.slots.iter().flatten() {
            if peer.is_expired(now_ms) {
                expired += 1;
            } else {
                active += 1;
                if peer.is_stale(now_ms) {
                    stale += 1;
                }
            }
        }
        (active, stale, expired)
    }

    /// Returns the active (non-expired) peer with the highest `last_seen_ms` at `now_ms`.
    ///
    /// Breaks equal-timestamp ties deterministically in favor of the lowest slot index.
    pub fn latest_active(&self, now_ms: u64) -> Option<&MdnsPeer> {
        let mut best: Option<&MdnsPeer> = None;
        for slot in &self.slots {
            if let Some(peer) = slot
                && !peer.is_expired(now_ms)
            {
                match best {
                    None => best = Some(peer),
                    Some(cur) if peer.last_seen_ms > cur.last_seen_ms => best = Some(peer),
                    _ => {}
                }
            }
        }
        best
    }

    /// Removes every peer entry from the cache.
    pub fn clear(&mut self) {
        self.slots = [None; MAX_PEERS];
    }

    /// Clears all slots whose peer has expired at `now_ms` and returns the number removed.
    pub fn prune_expired(&mut self, now_ms: u64) -> usize {
        let mut removed = 0usize;
        for slot in &mut self.slots {
            if let Some(peer) = slot
                && peer.is_expired(now_ms)
            {
                *slot = None;
                removed += 1;
            }
        }
        removed
    }

    /// Looks up an active peer by single-label hostname (case-insensitive ASCII match), ignoring
    /// expired entries.
    pub fn find_by_hostname(&self, hostname: &str, now_ms: u64) -> Option<&MdnsPeer> {
        let target = hostname.as_bytes();
        for slot in &self.slots {
            if let Some(peer) = slot
                && !peer.is_expired(now_ms)
                && peer.hostname().as_bytes().eq_ignore_ascii_case(target)
            {
                return Some(peer);
            }
        }
        None
    }

    /// Looks up an active peer by IPv4 address, ignoring expired entries.
    pub fn find_by_ipv4(&self, ipv4: Ipv4Addr, now_ms: u64) -> Option<&MdnsPeer> {
        for slot in &self.slots {
            if let Some(peer) = slot
                && !peer.is_expired(now_ms)
                && peer.ipv4 == ipv4
            {
                return Some(peer);
            }
        }
        None
    }

    /// Returns a zero-allocation iterator over every active (non-expired) peer at `now_ms`.
    pub fn iter(&self, now_ms: u64) -> MdnsPeerIter<'_, MAX_PEERS> {
        MdnsPeerIter {
            slots: &self.slots,
            index: 0,
            now_ms,
        }
    }

    /// Copies up to `out.len()` active (non-expired) peers at `now_ms` into `out` and returns the
    /// number written.
    pub fn snapshot(&self, now_ms: u64, out: &mut [MdnsPeer]) -> usize {
        let mut written = 0usize;
        for peer in self.iter(now_ms) {
            if written >= out.len() {
                break;
            }
            out[written] = *peer;
            written += 1;
        }
        written
    }

    /// Parses an untrusted RFC 6762 mDNS UDP payload and updates the peer cache.
    ///
    /// Fails closed with [`PeerCacheEvent::Ignored`] for queries (`QR == 0`), non-zero opcodes or
    /// rcodes, truncated packets, out-of-bounds or cyclic RFC 1035 compression pointers, wrong
    /// service types, invalid peer parameters, or a full cache with no expired slot.
    pub fn ingest_mdns_payload(&mut self, payload: &[u8], now_ms: u64) -> PeerCacheEvent {
        let Some((svc_label, proto_label)) = parse_service_type(self.service_type) else {
            return PeerCacheEvent::Ignored;
        };
        if payload.len() < MDNS_HEADER_LEN {
            return PeerCacheEvent::Ignored;
        }

        let flags = u16::from_be_bytes([payload[2], payload[3]]);
        let is_response = (flags & 0x8000) != 0;
        let opcode = (flags >> 11) & 0x0F;
        let rcode = flags & 0x000F;
        if !is_response || opcode != 0 || rcode != 0 {
            return PeerCacheEvent::Ignored;
        }

        let qdcount = usize::from(u16::from_be_bytes([payload[4], payload[5]]));
        let ancount = usize::from(u16::from_be_bytes([payload[6], payload[7]]));
        let nscount = usize::from(u16::from_be_bytes([payload[8], payload[9]]));
        let arcount = usize::from(u16::from_be_bytes([payload[10], payload[11]]));
        let Some(total_rrs) = ancount
            .checked_add(nscount)
            .and_then(|n| n.checked_add(arcount))
        else {
            return PeerCacheEvent::Ignored;
        };
        if total_rrs == 0 {
            return PeerCacheEvent::Ignored;
        }

        // Skip question section safely with full name validation.
        let mut pos = MDNS_HEADER_LEN;
        for _ in 0..qdcount {
            let Some((_, next_pos)) = parse_dns_name(payload, pos) else {
                return PeerCacheEvent::Ignored;
            };
            let Some(q_end) = next_pos.checked_add(4) else {
                return PeerCacheEvent::Ignored;
            };
            if q_end > payload.len() {
                return PeerCacheEvent::Ignored;
            }
            pos = q_end;
        }

        let rr_start = pos;

        // Pass 1: validate every resource record in the packet and locate the matching SRV record.
        let mut matched_srv: Option<MatchedSrv<'_>> = None;
        for _ in 0..total_rrs {
            let Some((rr, next_pos)) = parse_rr(payload, pos) else {
                return PeerCacheEvent::Ignored;
            };
            pos = next_pos;

            if rr.rclass != DNS_CLASS_IN {
                continue;
            }

            match rr.rtype {
                DNS_TYPE_PTR if rr.name.matches_3(svc_label, proto_label, b"local") => {
                    let Some((_, ptr_end)) = parse_dns_name(payload, rr.rd_start) else {
                        return PeerCacheEvent::Ignored;
                    };
                    if ptr_end != rr.rd_end {
                        return PeerCacheEvent::Ignored;
                    }
                }
                DNS_TYPE_SRV if rr.name.matches_instance(svc_label, proto_label) => {
                    let Some(target_off) = rr.rd_start.checked_add(6) else {
                        return PeerCacheEvent::Ignored;
                    };
                    if target_off > rr.rd_end {
                        return PeerCacheEvent::Ignored;
                    }
                    let port =
                        u16::from_be_bytes([payload[rr.rd_start + 4], payload[rr.rd_start + 5]]);
                    let Some((target_name, target_end)) = parse_dns_name(payload, target_off)
                    else {
                        return PeerCacheEvent::Ignored;
                    };
                    if target_end != rr.rd_end {
                        return PeerCacheEvent::Ignored;
                    }
                    if target_name.matches_local_host()
                        && is_valid_host_label(target_name.labels[0])
                        && matched_srv.is_none()
                    {
                        matched_srv = Some(MatchedSrv {
                            instance: rr.name.labels[0],
                            target_host: target_name.labels[0],
                            port,
                            ttl: rr.ttl,
                        });
                    }
                }
                DNS_TYPE_TXT if rr.name.matches_instance(svc_label, proto_label) => {
                    if !validate_txt_rdata(&payload[rr.rd_start..rr.rd_end]) {
                        return PeerCacheEvent::Ignored;
                    }
                }
                DNS_TYPE_A if rr.rd_end - rr.rd_start != 4 => {
                    return PeerCacheEvent::Ignored;
                }
                _ => {}
            }
        }

        // Pass 2a: no matching SRV in packet; check for standalone TTL = 0 PTR/A goodbyes.
        let Some(srv) = matched_srv else {
            let mut scan_pos = rr_start;
            for _ in 0..total_rrs {
                let Some((rr, next_pos)) = parse_rr(payload, scan_pos) else {
                    return PeerCacheEvent::Ignored;
                };
                scan_pos = next_pos;

                if rr.rclass != DNS_CLASS_IN || rr.ttl != 0 {
                    continue;
                }
                if rr.rtype == DNS_TYPE_PTR && rr.name.matches_3(svc_label, proto_label, b"local") {
                    if let Some((ptr_target, _)) = parse_dns_name(payload, rr.rd_start)
                        && ptr_target.matches_instance(svc_label, proto_label)
                    {
                        let event =
                            self.evict_matching(Some(ptr_target.labels[0]), None, None, now_ms);
                        if event != PeerCacheEvent::Ignored {
                            return event;
                        }
                    }
                } else if rr.rtype == DNS_TYPE_A && rr.name.matches_local_host() {
                    let ip = read_ipv4(payload, rr.rd_start);
                    let event =
                        self.evict_matching(Some(rr.name.labels[0]), None, Some(ip), now_ms);
                    if event != PeerCacheEvent::Ignored {
                        return event;
                    }
                }
            }
            return PeerCacheEvent::Ignored;
        };

        // Pass 2b: correlate PTR, TXT, and A records with the matched SRV record.
        let mut ptr_ttl: Option<u32> = None;
        let mut ptr_has_goodbye = false;
        let mut a_ipv4: Option<Ipv4Addr> = None;
        let mut a_ttl: Option<u32> = None;
        let mut a_has_goodbye = false;
        let mut a_goodbye_ipv4: Option<Ipv4Addr> = None;
        let mut txt_rdata: Option<(&[u8], u32)> = None;

        let mut scan_pos = rr_start;
        for _ in 0..total_rrs {
            let Some((rr, next_pos)) = parse_rr(payload, scan_pos) else {
                return PeerCacheEvent::Ignored;
            };
            scan_pos = next_pos;

            if rr.rclass != DNS_CLASS_IN {
                continue;
            }

            match rr.rtype {
                DNS_TYPE_PTR if rr.name.matches_3(svc_label, proto_label, b"local") => {
                    if let Some((ptr_target, _)) = parse_dns_name(payload, rr.rd_start)
                        && ptr_target.matches_4(srv.instance, svc_label, proto_label, b"local")
                    {
                        if rr.ttl == 0 {
                            ptr_has_goodbye = true;
                        } else {
                            ptr_ttl = Some(ptr_ttl.map_or(rr.ttl, |prev| prev.min(rr.ttl)));
                        }
                    }
                }
                DNS_TYPE_TXT
                    if rr
                        .name
                        .matches_4(srv.instance, svc_label, proto_label, b"local") =>
                {
                    let slice = &payload[rr.rd_start..rr.rd_end];
                    txt_rdata = match txt_rdata {
                        Some((prev_slice, prev_ttl)) if rr.ttl > 0 && prev_ttl > 0 => {
                            Some((prev_slice, prev_ttl.min(rr.ttl)))
                        }
                        Some(existing) => Some(existing),
                        None => Some((slice, rr.ttl)),
                    };
                }
                DNS_TYPE_A if rr.name.matches_2(srv.target_host, b"local") => {
                    let ip = read_ipv4(payload, rr.rd_start);
                    if rr.ttl == 0 {
                        a_has_goodbye = true;
                        if !ip.is_unspecified() && a_goodbye_ipv4.is_none() {
                            a_goodbye_ipv4 = Some(ip);
                        }
                    } else if !ip.is_unspecified() {
                        if a_ipv4.is_none() {
                            a_ipv4 = Some(ip);
                            a_ttl = Some(rr.ttl);
                        } else if let Some(prev_ttl) = a_ttl {
                            a_ttl = Some(prev_ttl.min(rr.ttl));
                        }
                    }
                }
                _ => {}
            }
        }

        // RFC 6762 §10.1: any matched PTR/SRV/A record with TTL == 0 triggers immediate eviction.
        if srv.ttl == 0 || ptr_has_goodbye || a_has_goodbye {
            let goodbye_ip = a_goodbye_ipv4.or(a_ipv4);
            return self.evict_matching(
                Some(srv.target_host),
                Some(srv.instance),
                goodbye_ip,
                now_ms,
            );
        }

        if srv.port == 0 {
            return PeerCacheEvent::Ignored;
        }
        let (Some(ipv4), Some(matched_a_ttl)) = (a_ipv4, a_ttl) else {
            return PeerCacheEvent::Ignored;
        };
        if ipv4.is_unspecified() {
            return PeerCacheEvent::Ignored;
        }

        let mut ttl_secs = srv.ttl.min(matched_a_ttl);
        if let Some(pt) = ptr_ttl
            && pt > 0
        {
            ttl_secs = ttl_secs.min(pt);
        }
        if let Some((_, tt)) = txt_rdata
            && tt > 0
        {
            ttl_secs = ttl_secs.min(tt);
        }

        let formatted_txt = txt_rdata.map(|(rdata, _)| format_txt_summary(rdata));
        let expires_at_ms = now_ms.saturating_add(u64::from(ttl_secs).saturating_mul(1_000));

        self.prune_expired(now_ms);

        // Update existing peer matching hostname (case-insensitive ASCII).
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if let Some(peer) = slot
                && peer
                    .hostname()
                    .as_bytes()
                    .eq_ignore_ascii_case(srv.target_host)
            {
                peer.ipv4 = ipv4;
                peer.port = srv.port;
                if let Some(txt) = formatted_txt {
                    peer.txt_summary = txt.buf;
                    peer.txt_summary_len = txt.len;
                }
                peer.last_seen_ms = now_ms;
                peer.expires_at_ms = expires_at_ms;
                peer.ttl_secs = ttl_secs;
                return PeerCacheEvent::Updated(idx);
            }
        }

        // Insert into first vacant slot.
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if slot.is_none() {
                let txt = formatted_txt.unwrap_or(TxtSummary::EMPTY);
                *slot = Some(build_peer(
                    srv.target_host,
                    ipv4,
                    srv.port,
                    txt,
                    now_ms,
                    ttl_secs,
                ));
                return PeerCacheEvent::Added(idx);
            }
        }

        PeerCacheEvent::Ignored
    }

    /// Parses a raw Ethernet II + IPv4 + UDP frame and ingests it when addressed to the mDNS
    /// multicast group (`224.0.0.251:5353`).
    pub fn ingest_ethernet_frame(&mut self, incoming: &[u8], now_ms: u64) -> PeerCacheEvent {
        let Ok(parsed) = parse_eth_ipv4_udp(incoming) else {
            return PeerCacheEvent::Ignored;
        };
        if parsed.ipv4.dst_ip != MDNS_MULTICAST_IPV4 || parsed.udp.dst_port != MDNS_PORT {
            return PeerCacheEvent::Ignored;
        }
        self.ingest_mdns_payload(parsed.payload, now_ms)
    }

    fn evict_matching(
        &mut self,
        host_a: Option<&[u8]>,
        host_b: Option<&[u8]>,
        ipv4: Option<Ipv4Addr>,
        now_ms: u64,
    ) -> PeerCacheEvent {
        self.prune_expired(now_ms);
        let target_ip = ipv4.filter(|ip| !ip.is_unspecified());
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            let Some(peer) = slot else {
                continue;
            };
            let peer_host = peer.hostname().as_bytes();
            let host_match = host_a.is_some_and(|h| peer_host.eq_ignore_ascii_case(h))
                || host_b.is_some_and(|h| peer_host.eq_ignore_ascii_case(h));
            let ip_match = target_ip.is_some_and(|ip| peer.ipv4 == ip);
            if host_match || ip_match {
                *slot = None;
                return PeerCacheEvent::Evicted(idx);
            }
        }
        PeerCacheEvent::Ignored
    }
}

struct MatchedSrv<'a> {
    instance: &'a [u8],
    target_host: &'a [u8],
    port: u16,
    ttl: u32,
}

#[derive(Clone, Copy)]
struct TxtSummary {
    buf: [u8; MDNS_PEER_MAX_TXT_SUMMARY_LEN],
    len: u8,
}

impl TxtSummary {
    const EMPTY: Self = Self {
        buf: [0; MDNS_PEER_MAX_TXT_SUMMARY_LEN],
        len: 0,
    };
}

/// Divides `n` by non-zero `d` using only 32-bit division and constant shifts so 32-bit targets
/// emit no 64-bit division helpers (`__udivdi3`, `__umoddi3`).
#[inline(always)]
const fn div_u64_by_u16(n: u64, d: u16) -> u64 {
    let d32 = d as u32;
    let hi = (n >> 32) as u32;
    let lo = n as u32;

    let w3 = hi >> 16;
    let w2 = hi & 0xFFFF;
    let w1 = lo >> 16;
    let w0 = lo & 0xFFFF;

    let q3 = w3 / d32;
    let r3 = w3 % d32;

    let n2 = (r3 << 16) | w2;
    let q2 = n2 / d32;
    let r2 = n2 % d32;

    let n1 = (r2 << 16) | w1;
    let q1 = n1 / d32;
    let r1 = n1 % d32;

    let n0 = (r1 << 16) | w0;
    let q0 = n0 / d32;

    let q_hi = (q3 << 16) | q2;
    let q_lo = (q1 << 16) | q0;
    ((q_hi as u64) << 32) | (q_lo as u64)
}

fn build_peer(
    host: &[u8],
    ipv4: Ipv4Addr,
    port: u16,
    txt: TxtSummary,
    now_ms: u64,
    ttl_secs: u32,
) -> MdnsPeer {
    let mut hostname = [0u8; MDNS_PEER_MAX_HOST_LEN];
    let host_len = host.len().min(MDNS_PEER_MAX_HOST_LEN);
    hostname[..host_len].copy_from_slice(&host[..host_len]);
    let expires_at_ms = now_ms.saturating_add(u64::from(ttl_secs).saturating_mul(1_000));
    MdnsPeer {
        hostname,
        hostname_len: host_len as u8,
        ipv4,
        port,
        txt_summary: txt.buf,
        txt_summary_len: txt.len,
        last_seen_ms: now_ms,
        expires_at_ms,
        ttl_secs,
    }
}

fn read_ipv4(packet: &[u8], off: usize) -> Ipv4Addr {
    Ipv4Addr::new(
        packet[off],
        packet[off + 1],
        packet[off + 2],
        packet[off + 3],
    )
}

struct ParsedName<'a> {
    labels: [&'a [u8]; MAX_PARSED_LABELS],
    count: usize,
    overflow: bool,
}

impl<'a> ParsedName<'a> {
    const fn empty() -> Self {
        Self {
            labels: [&[]; MAX_PARSED_LABELS],
            count: 0,
            overflow: false,
        }
    }

    fn matches_2(&self, l0: &[u8], l1: &[u8]) -> bool {
        !self.overflow
            && self.count == 2
            && self.labels[0].eq_ignore_ascii_case(l0)
            && self.labels[1].eq_ignore_ascii_case(l1)
    }

    fn matches_3(&self, l0: &[u8], l1: &[u8], l2: &[u8]) -> bool {
        !self.overflow
            && self.count == 3
            && self.labels[0].eq_ignore_ascii_case(l0)
            && self.labels[1].eq_ignore_ascii_case(l1)
            && self.labels[2].eq_ignore_ascii_case(l2)
    }

    fn matches_4(&self, l0: &[u8], l1: &[u8], l2: &[u8], l3: &[u8]) -> bool {
        !self.overflow
            && self.count == 4
            && self.labels[0].eq_ignore_ascii_case(l0)
            && self.labels[1].eq_ignore_ascii_case(l1)
            && self.labels[2].eq_ignore_ascii_case(l2)
            && self.labels[3].eq_ignore_ascii_case(l3)
    }

    fn matches_local_host(&self) -> bool {
        !self.overflow
            && self.count == 2
            && !self.labels[0].is_empty()
            && self.labels[1].eq_ignore_ascii_case(b"local")
    }

    fn matches_instance(&self, svc: &[u8], proto: &[u8]) -> bool {
        !self.overflow
            && self.count == 4
            && !self.labels[0].is_empty()
            && self.labels[1].eq_ignore_ascii_case(svc)
            && self.labels[2].eq_ignore_ascii_case(proto)
            && self.labels[3].eq_ignore_ascii_case(b"local")
    }
}

struct ParsedRr<'a> {
    name: ParsedName<'a>,
    rtype: u16,
    rclass: u16,
    ttl: u32,
    rd_start: usize,
    rd_end: usize,
}

fn parse_rr(packet: &[u8], pos: usize) -> Option<(ParsedRr<'_>, usize)> {
    let (name, off) = parse_dns_name(packet, pos)?;
    let rd_start = off.checked_add(10)?;
    if rd_start > packet.len() {
        return None;
    }
    let rtype = u16::from_be_bytes([packet[off], packet[off + 1]]);
    let rclass = u16::from_be_bytes([packet[off + 2], packet[off + 3]]) & 0x7FFF;
    let ttl = u32::from_be_bytes([
        packet[off + 4],
        packet[off + 5],
        packet[off + 6],
        packet[off + 7],
    ]);
    let rdlen = usize::from(u16::from_be_bytes([packet[off + 8], packet[off + 9]]));
    let rd_end = rd_start.checked_add(rdlen)?;
    if rd_end > packet.len() {
        return None;
    }
    Some((
        ParsedRr {
            name,
            rtype,
            rclass,
            ttl,
            rd_start,
            rd_end,
        },
        rd_end,
    ))
}

fn parse_dns_name(packet: &[u8], start: usize) -> Option<(ParsedName<'_>, usize)> {
    let mut name = ParsedName::empty();
    let mut cur = start;
    let mut next_pos = start;
    let mut jumped = false;
    let mut jumps = 0usize;
    let mut wire_len = 0usize;

    loop {
        if cur >= packet.len() {
            return None;
        }
        let tag = packet[cur];
        if tag == 0 {
            wire_len += 1;
            if wire_len > MAX_WIRE_NAME_LEN {
                return None;
            }
            if !jumped {
                next_pos = cur + 1;
            }
            return Some((name, next_pos));
        }

        let tag_bits = tag & 0xC0;
        if tag_bits == 0xC0 {
            let ptr_lo_idx = cur.checked_add(1)?;
            if ptr_lo_idx >= packet.len() {
                return None;
            }
            let target = (usize::from(tag & 0x3F) << 8) | usize::from(packet[ptr_lo_idx]);
            if target >= packet.len() {
                return None;
            }
            if !jumped {
                next_pos = cur + 2;
                jumped = true;
            }
            jumps += 1;
            if jumps > MAX_COMPRESSION_JUMPS {
                return None;
            }
            cur = target;
            continue;
        }
        if tag_bits != 0 {
            return None;
        }

        let len = usize::from(tag);
        let label_start = cur.checked_add(1)?;
        let label_end = label_start.checked_add(len)?;
        if label_end > packet.len() {
            return None;
        }
        wire_len += 1 + len;
        if wire_len > MAX_WIRE_NAME_LEN {
            return None;
        }

        if name.count < MAX_PARSED_LABELS {
            name.labels[name.count] = &packet[label_start..label_end];
            name.count += 1;
        } else {
            name.overflow = true;
        }
        cur = label_end;
    }
}

fn validate_txt_rdata(rdata: &[u8]) -> bool {
    let mut pos = 0usize;
    while pos < rdata.len() {
        let entry_len = usize::from(rdata[pos]);
        let Some(end) = pos.checked_add(1).and_then(|s| s.checked_add(entry_len)) else {
            return false;
        };
        if end > rdata.len() {
            return false;
        }
        pos = end;
    }
    true
}

fn format_txt_summary(rdata: &[u8]) -> TxtSummary {
    let mut buf = [0u8; MDNS_PEER_MAX_TXT_SUMMARY_LEN];
    let mut used = 0usize;
    let mut pos = 0usize;

    while pos < rdata.len() {
        let entry_len = usize::from(rdata[pos]);
        let start = pos + 1;
        let Some(end) = start.checked_add(entry_len) else {
            break;
        };
        if end > rdata.len() {
            break;
        }
        pos = end;

        if entry_len == 0 {
            continue;
        }
        let raw = &rdata[start..end];
        if raw.iter().any(|&b| b < 0x20 || b == 0x7F) {
            continue;
        }
        let Ok(entry_str) = core::str::from_utf8(raw) else {
            continue;
        };
        let entry_bytes = entry_str.as_bytes();
        let sep = usize::from(used > 0);
        if used + sep + entry_bytes.len() <= MDNS_PEER_MAX_TXT_SUMMARY_LEN {
            if used > 0 {
                buf[used] = b',';
                used += 1;
            }
            buf[used..used + entry_bytes.len()].copy_from_slice(entry_bytes);
            used += entry_bytes.len();
        } else if used == 0 {
            // Single entry exceeds the summary buffer: truncate cleanly on a UTF-8 boundary.
            let mut cap = MDNS_PEER_MAX_TXT_SUMMARY_LEN.min(entry_bytes.len());
            while cap > 0 && !entry_str.is_char_boundary(cap) {
                cap -= 1;
            }
            buf[..cap].copy_from_slice(&entry_bytes[..cap]);
            used = cap;
            break;
        } else {
            // Stop on the entry boundary so no partial entry or trailing comma is emitted.
            break;
        }
    }

    TxtSummary {
        buf,
        len: used as u8,
    }
}

const fn is_valid_label_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

const fn is_valid_host_label(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > MDNS_PEER_MAX_HOST_LEN {
        return false;
    }
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    let mut i = 0usize;
    while i < bytes.len() {
        if !is_valid_label_char(bytes[i]) {
            return false;
        }
        i += 1;
    }
    true
}

const fn is_valid_service_label(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > MDNS_PEER_MAX_HOST_LEN {
        return false;
    }
    let mut i = 0usize;
    while i < bytes.len() {
        if !is_valid_label_char(bytes[i]) {
            return false;
        }
        i += 1;
    }
    true
}

/// Splits `"_http._tcp"` or `"_http._tcp.local"` (with optional trailing dot, ASCII
/// case-insensitive) into `(b"_http", b"_tcp")`.
fn parse_service_type(service_type: &str) -> Option<(&[u8], &[u8])> {
    let mut bytes = service_type.as_bytes();
    if let Some(stripped) = bytes.strip_suffix(b".") {
        bytes = stripped;
    }
    if bytes.len() > 6 && bytes[bytes.len() - 6..].eq_ignore_ascii_case(b".local") {
        bytes = &bytes[..bytes.len() - 6];
    }

    let mut dot_pos: Option<usize> = None;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'.' {
            if dot_pos.is_some() {
                return None;
            }
            dot_pos = Some(idx);
        }
    }
    let dot = dot_pos?;
    let (svc, rest) = bytes.split_at(dot);
    let proto = &rest[1..];
    if !is_valid_service_label(svc) || !is_valid_service_label(proto) {
        return None;
    }
    Some((svc, proto))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MacAddr;
    use crate::frame::{
        UdpFrameParams, build_eth_arp_frame, build_eth_ipv4_packet, build_eth_ipv4_udp,
        multicast_mac_for_ipv4,
    };
    use crate::icmp::{ICMPV4_TYPE_ECHO_REQUEST, IP_PROTO_ICMPV4, internet_checksum};
    use crate::link_local::ArpPacket;
    use crate::mdns::{
        MDNS_CLASS_IN_FLUSH, MDNS_DEFAULT_TTL_SECS, MdnsAnnounceScheduler, MdnsServiceConfig,
        MdnsTxKind, build_mdns_announcement, build_mdns_goodbye, handle_mdns_query,
    };

    struct TestWriter<'a> {
        buf: &'a mut [u8],
        pos: usize,
    }

    impl<'a> TestWriter<'a> {
        fn new(buf: &'a mut [u8]) -> Self {
            Self { buf, pos: 0 }
        }

        fn len(&self) -> usize {
            self.pos
        }

        fn u8(&mut self, v: u8) {
            self.buf[self.pos] = v;
            self.pos += 1;
        }

        fn u16(&mut self, v: u16) {
            self.bytes(&v.to_be_bytes());
        }

        fn u32(&mut self, v: u32) {
            self.bytes(&v.to_be_bytes());
        }

        fn bytes(&mut self, data: &[u8]) {
            self.buf[self.pos..self.pos + data.len()].copy_from_slice(data);
            self.pos += data.len();
        }

        fn name(&mut self, labels: &[&[u8]]) {
            for label in labels {
                self.u8(label.len() as u8);
                self.bytes(label);
            }
            self.u8(0);
        }

        fn header(
            &mut self,
            id: u16,
            flags: u16,
            qdcount: u16,
            ancount: u16,
            nscount: u16,
            arcount: u16,
        ) {
            self.u16(id);
            self.u16(flags);
            self.u16(qdcount);
            self.u16(ancount);
            self.u16(nscount);
            self.u16(arcount);
        }
    }

    #[test]
    fn constants_const_constructors_and_service_type_variants() {
        let max_host = MDNS_PEER_MAX_HOST_LEN;
        let max_txt = MDNS_PEER_MAX_TXT_SUMMARY_LEN;
        assert_eq!(max_host, 63);
        assert_eq!(max_txt, 96);

        const CACHE_INIT: MdnsPeerCache<'static, 4> = MdnsPeerCache::new("_http._tcp");
        const CACHE_LOCAL: MdnsPeerCache<'static, 2> = MdnsPeerCache::new("_HTTP._TCP.LOCAL");
        const EMPTY_PEER: MdnsPeer = MdnsPeer::empty();

        let cache = CACHE_INIT;
        assert_eq!(cache.service_type(), "_http._tcp");
        assert_eq!(cache.capacity(), 4);
        assert_eq!(cache.len(0), 0);
        assert!(cache.is_empty(0));

        let empty = EMPTY_PEER;
        assert_eq!(empty, MdnsPeer::EMPTY);
        assert_eq!(empty, MdnsPeer::default());
        assert_eq!(empty.hostname(), "");
        assert_eq!(empty.txt_summary(), "");
        assert!(empty.is_expired(0));

        // Service type configured with `.local` suffix (and uppercase) matches `_http._tcp`.
        let cfg = MdnsServiceConfig::new("node-1", "_http._tcp", 80, Ipv4Addr::new(10, 42, 1, 1))
            .with_txt(&["board=cam", "api=v1"]);
        let mut pkt = [0u8; 512];
        let plen = build_mdns_announcement(&cfg, &mut pkt).unwrap();

        let mut cache_local = CACHE_LOCAL;
        assert_eq!(cache_local.service_type(), "_HTTP._TCP.LOCAL");
        assert_eq!(
            cache_local.ingest_mdns_payload(&pkt[..plen], 1_000),
            PeerCacheEvent::Added(0)
        );
        let peer = cache_local.find_by_hostname("node-1", 1_000).unwrap();
        assert_eq!(peer.hostname(), "node-1");
        assert_eq!(peer.ipv4, Ipv4Addr::new(10, 42, 1, 1));
        assert_eq!(peer.port, 80);
        assert_eq!(peer.txt_summary(), "board=cam,api=v1");

        // Trailing dot `.local.` also matches.
        let mut cache_dot = MdnsPeerCache::<2>::new("_http._tcp.local.");
        assert_eq!(
            cache_dot.ingest_mdns_payload(&pkt[..plen], 500),
            PeerCacheEvent::Added(0)
        );
    }

    #[test]
    fn roundtrip_with_announcement_goodbye_query_and_scheduler_ethernet_frames() {
        let mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let ip1 = Ipv4Addr::new(10, 42, 7, 1);
        let ip2 = Ipv4Addr::new(10, 42, 7, 2);
        let cfg = MdnsServiceConfig::new("node-334455", "_http._tcp", 8080, Ipv4Addr::UNSPECIFIED)
            .with_txt(&["board=cam", "api=v1"])
            .with_ttl(120);

        let mut sched = MdnsAnnounceScheduler::new(mac, cfg);
        let mut cache = MdnsPeerCache::<4>::new("_http._tcp");
        let mut frame = [0u8; 512];

        // Link up -> scheduler emits full Ethernet+IPv4+UDP multicast announcement.
        sched.on_ipv4_ready(ip1, 1_000);
        let (kind, len) = sched.poll_tx(1_000, &mut frame).unwrap();
        assert_eq!(kind, MdnsTxKind::Announcement);
        assert_eq!(
            cache.ingest_ethernet_frame(&frame[..len], 1_000),
            PeerCacheEvent::Added(0)
        );

        let peer = cache.find_by_hostname("NODE-334455", 1_000).unwrap();
        assert_eq!(peer.hostname(), "node-334455");
        assert_eq!(peer.ipv4, ip1);
        assert_eq!(peer.port, 8080);
        assert_eq!(peer.txt_summary(), "board=cam,api=v1");
        assert_eq!(peer.last_seen_ms, 1_000);
        assert_eq!(peer.ttl_secs, 120);
        assert_eq!(peer.expires_at_ms, 121_000);
        assert!(!peer.is_expired(120_999));
        assert!(peer.is_expired(121_000));

        // Second startup burst refreshes the same slot without adding duplicates.
        let (kind, len) = sched.poll_tx(2_000, &mut frame).unwrap();
        assert_eq!(kind, MdnsTxKind::Announcement);
        assert_eq!(
            cache.ingest_ethernet_frame(&frame[..len], 2_000),
            PeerCacheEvent::Updated(0)
        );
        assert_eq!(cache.len(2_000), 1);
        assert_eq!(
            cache.find_by_ipv4(ip1, 2_000).unwrap().expires_at_ms,
            122_000
        );

        // IP change -> scheduler emits TTL = 0 goodbye for ip1 then announcement for ip2.
        sched.on_ipv4_ready(ip2, 5_000);
        let (kind, len) = sched.poll_tx(5_000, &mut frame).unwrap();
        assert_eq!(kind, MdnsTxKind::Goodbye);
        assert_eq!(
            cache.ingest_ethernet_frame(&frame[..len], 5_000),
            PeerCacheEvent::Evicted(0)
        );
        assert!(cache.is_empty(5_000));

        let (kind, len) = sched.poll_tx(5_000, &mut frame).unwrap();
        assert_eq!(kind, MdnsTxKind::Announcement);
        assert_eq!(
            cache.ingest_ethernet_frame(&frame[..len], 5_000),
            PeerCacheEvent::Added(0)
        );
        assert_eq!(
            cache.find_by_hostname("node-334455", 5_000).unwrap().ipv4,
            ip2
        );

        // Graceful shutdown goodbye evicts peer again.
        sched.on_shutdown(6_000);
        let (kind, len) = sched.poll_tx(6_000, &mut frame).unwrap();
        assert_eq!(kind, MdnsTxKind::Goodbye);
        assert_eq!(
            cache.ingest_ethernet_frame(&frame[..len], 6_000),
            PeerCacheEvent::Evicted(0)
        );
        assert!(cache.is_empty(6_000));

        // Interoperability with `handle_mdns_query` PTR response (ANCOUNT=1, ARCOUNT=3)
        // and SRV response (ANCOUNT=1, ARCOUNT=1 without TXT preserving existing TXT summary).
        let responder_cfg = MdnsServiceConfig::new("node-query", "_http._tcp", 9000, ip1)
            .with_txt(&["board=cam", "api=v1"])
            .with_ttl(60);
        let mut qbuf = [0u8; 64];
        let mut qw = TestWriter::new(&mut qbuf);
        qw.header(0, 0, 1, 0, 0, 0);
        qw.name(&[b"_http", b"_tcp", b"local"]);
        qw.u16(DNS_TYPE_PTR);
        qw.u16(DNS_CLASS_IN);
        let qlen = qw.len();

        let mut resp = [0u8; 512];
        let rlen = handle_mdns_query(&responder_cfg, &qbuf[..qlen], &mut resp)
            .unwrap()
            .unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&resp[..rlen], 10_000),
            PeerCacheEvent::Added(0)
        );
        assert_eq!(
            cache
                .find_by_hostname("node-query", 10_000)
                .unwrap()
                .txt_summary(),
            "board=cam,api=v1"
        );

        // SRV-only query response updates port/TTL while preserving existing TXT summary.
        let updated_cfg =
            MdnsServiceConfig::new("node-query", "_http._tcp", 9001, ip2).with_ttl(90);
        let mut sqbuf = [0u8; 64];
        let mut sqw = TestWriter::new(&mut sqbuf);
        sqw.header(0, 0, 1, 0, 0, 0);
        sqw.name(&[b"node-query", b"_http", b"_tcp", b"local"]);
        sqw.u16(DNS_TYPE_SRV);
        sqw.u16(DNS_CLASS_IN);
        let sqlen = sqw.len();
        let srlen = handle_mdns_query(&updated_cfg, &sqbuf[..sqlen], &mut resp)
            .unwrap()
            .unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&resp[..srlen], 12_000),
            PeerCacheEvent::Updated(0)
        );
        let refreshed = cache.find_by_hostname("node-query", 12_000).unwrap();
        assert_eq!(refreshed.ipv4, ip2);
        assert_eq!(refreshed.port, 9001);
        assert_eq!(refreshed.ttl_secs, 90);
        assert_eq!(refreshed.txt_summary(), "board=cam,api=v1");

        // Direct `build_mdns_goodbye` evicts it.
        let mut gb = [0u8; 512];
        let gblen = build_mdns_goodbye(&updated_cfg, &mut gb).unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&gb[..gblen], 13_000),
            PeerCacheEvent::Evicted(0)
        );
        assert!(cache.is_empty(13_000));
    }

    #[test]
    fn multiple_peers_updates_expiry_iter_snapshot_and_slot_reuse() {
        let mut cache = MdnsPeerCache::<3>::new("_http._tcp");
        let mut pkt = [0u8; 512];

        let p1 = MdnsServiceConfig::new("peer-a", "_http._tcp", 80, Ipv4Addr::new(10, 42, 1, 1))
            .with_txt(&["board=cam", "api=v1"])
            .with_ttl(10);
        let p2 = MdnsServiceConfig::new("peer-b", "_http._tcp", 81, Ipv4Addr::new(10, 42, 2, 1))
            .with_txt(&["role=aux"])
            .with_ttl(30);
        let p3 = MdnsServiceConfig::new("peer-c", "_http._tcp", 82, Ipv4Addr::new(10, 42, 3, 1))
            .with_ttl(60);
        let p4 = MdnsServiceConfig::new("peer-d", "_http._tcp", 83, Ipv4Addr::new(10, 42, 4, 1))
            .with_ttl(60);

        let l1 = build_mdns_announcement(&p1, &mut pkt).unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&pkt[..l1], 1_000),
            PeerCacheEvent::Added(0)
        );

        let l2 = build_mdns_announcement(&p2, &mut pkt).unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&pkt[..l2], 2_000),
            PeerCacheEvent::Added(1)
        );

        let l3 = build_mdns_announcement(&p3, &mut pkt).unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&pkt[..l3], 3_000),
            PeerCacheEvent::Added(2)
        );
        assert_eq!(cache.len(3_000), 3);

        // Cache full of active peers -> 4th peer is ignored.
        let l4 = build_mdns_announcement(&p4, &mut pkt).unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&pkt[..l4], 3_500),
            PeerCacheEvent::Ignored
        );
        assert_eq!(cache.find_by_hostname("peer-d", 3_500), None);

        // Case-insensitive update refreshes IP, port, TXT, and TTL in place.
        let p2_upd =
            MdnsServiceConfig::new("PEER-B", "_http._tcp", 8081, Ipv4Addr::new(10, 42, 2, 2))
                .with_txt(&["role=aux", "rev=2"])
                .with_ttl(40);
        let l2u = build_mdns_announcement(&p2_upd, &mut pkt).unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&pkt[..l2u], 4_000),
            PeerCacheEvent::Updated(1)
        );
        let updated = cache.find_by_hostname("peer-b", 4_000).unwrap();
        assert_eq!(updated.hostname(), "peer-b");
        assert_eq!(updated.ipv4, Ipv4Addr::new(10, 42, 2, 2));
        assert_eq!(updated.port, 8081);
        assert_eq!(updated.txt_summary(), "role=aux,rev=2");
        assert_eq!(updated.expires_at_ms, 44_000);

        // `iter` and `snapshot` report active peers; smaller slice truncates cleanly.
        let mut iter_count = 0usize;
        for peer in cache.iter(5_000) {
            assert!(!peer.is_expired(5_000));
            iter_count += 1;
        }
        assert_eq!(iter_count, 3);

        let mut small_snap = [MdnsPeer::EMPTY; 2];
        assert_eq!(cache.snapshot(5_000, &mut small_snap), 2);
        assert_eq!(small_snap[0].hostname(), "peer-a");
        assert_eq!(small_snap[1].hostname(), "peer-b");

        // At t = 11_000 ms, peer-a (1_000 + 10_000) expires while peer-b and peer-c stay active.
        assert_eq!(cache.len(10_999), 3);
        assert_eq!(cache.len(11_000), 2);
        assert_eq!(cache.find_by_hostname("peer-a", 11_000), None);
        assert_eq!(
            cache.find_by_ipv4(Ipv4Addr::new(10, 42, 1, 1), 11_000),
            None
        );

        let mut full_snap = [MdnsPeer::EMPTY; 4];
        assert_eq!(cache.snapshot(11_000, &mut full_snap), 2);
        assert_eq!(full_snap[0].hostname(), "peer-b");
        assert_eq!(full_snap[1].hostname(), "peer-c");

        // Expired slot 0 is reclaimed automatically when peer-d arrives!
        let l4 = build_mdns_announcement(&p4, &mut pkt).unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&pkt[..l4], 11_000),
            PeerCacheEvent::Added(0)
        );
        assert_eq!(cache.len(11_000), 3);
        assert_eq!(cache.find_by_hostname("peer-d", 11_000).unwrap().port, 83);

        // Explicit `prune_expired` removes expired peers and returns the count.
        assert_eq!(cache.prune_expired(44_000), 1); // peer-b expired at 44_000
        assert_eq!(cache.prune_expired(44_000), 0);
        assert_eq!(cache.len(44_000), 2);

        cache.clear();
        assert!(cache.is_empty(44_000));

        // Zero-capacity cache always ignores insertions without panicking.
        let l1 = build_mdns_announcement(&p1, &mut pkt).unwrap();
        let mut zero_cap = MdnsPeerCache::<0>::new("_http._tcp");
        assert_eq!(zero_cap.capacity(), 0);
        assert_eq!(
            zero_cap.ingest_mdns_payload(&pkt[..l1], 1_000),
            PeerCacheEvent::Ignored
        );
    }

    #[test]
    fn standalone_goodbyes_and_compressed_out_of_order_records() {
        let mut cache = MdnsPeerCache::<4>::new("_http._tcp");

        // Hand-build a response with:
        // - 1 question (skipped safely)
        // - Unrelated AAAA record (ignored safely)
        // - A record BEFORE SRV (TTL = 45), using compression
        // - PTR record (TTL = 120) targeting compressed `<instance>._http._tcp.local.`
        // - SRV record (TTL = 60) with compressed target `<host>.local.`
        // - TXT record (TTL = 90) with `"board=cam"` + `"api=v1"`
        // Expected effective TTL = min(45, 60, 90, 120) = 45.
        let mut pkt = [0u8; 512];
        let mut w = TestWriter::new(&mut pkt);
        w.header(0, 0x8400, 1, 5, 0, 0);

        // Question at offset 12: `_http._tcp.local.`
        let svc_name_off = w.len() as u16;
        w.name(&[b"_http", b"_tcp", b"local"]);
        let local_off = svc_name_off + 11; // 1+5 + 1+4 = 11 -> points at `\x05local\x00`
        w.u16(DNS_TYPE_PTR);
        w.u16(DNS_CLASS_IN);

        // RR1: AAAA record for `other.local.` (16-byte RDATA, ignored cleanly)
        w.name(&[b"other", b"local"]);
        w.u16(28); // AAAA
        w.u16(MDNS_CLASS_IN_FLUSH);
        w.u32(120);
        w.u16(16);
        w.bytes(&[0u8; 16]);

        // RR2: A record for `host-c1.local.` BEFORE SRV (TTL = 45)
        let host_name_off = w.len() as u16;
        w.u8(7);
        w.bytes(b"host-c1");
        w.u16(0xC000 | local_off);
        w.u16(DNS_TYPE_A);
        w.u16(MDNS_CLASS_IN_FLUSH);
        w.u32(45);
        w.u16(4);
        w.bytes(&[10, 42, 55, 9]);

        // RR3: PTR `_http._tcp.local.` -> `inst-c1._http._tcp.local.` (TTL = 120)
        w.u16(0xC000 | svc_name_off);
        w.u16(DNS_TYPE_PTR);
        w.u16(DNS_CLASS_IN);
        w.u32(120);
        w.u16(1 + 7 + 2); // `\x07inst-c1` + 2-byte ptr to `_http._tcp.local.`
        let inst_name_off = w.len() as u16;
        w.u8(7);
        w.bytes(b"inst-c1");
        w.u16(0xC000 | svc_name_off);

        // RR4: SRV `inst-c1._http._tcp.local.` -> port 443, target `host-c1.local.` (TTL = 60)
        w.u16(0xC000 | inst_name_off);
        w.u16(DNS_TYPE_SRV);
        w.u16(MDNS_CLASS_IN_FLUSH);
        w.u32(60);
        w.u16(6 + 2); // prio + weight + port + 2-byte compressed pointer to `host-c1.local.`
        w.u16(0);
        w.u16(0);
        w.u16(443);
        w.u16(0xC000 | host_name_off);

        // RR5: TXT `inst-c1._http._tcp.local.` (TTL = 90)
        w.u16(0xC000 | inst_name_off);
        w.u16(DNS_TYPE_TXT);
        w.u16(MDNS_CLASS_IN_FLUSH);
        w.u32(90);
        w.u16(1 + 9 + 1 + 6);
        w.u8(9);
        w.bytes(b"board=cam");
        w.u8(6);
        w.bytes(b"api=v1");
        let plen = w.len();

        assert_eq!(
            cache.ingest_mdns_payload(&pkt[..plen], 10_000),
            PeerCacheEvent::Added(0)
        );
        let peer = cache.find_by_hostname("host-c1", 10_000).unwrap();
        assert_eq!(peer.ipv4, Ipv4Addr::new(10, 42, 55, 9));
        assert_eq!(peer.port, 443);
        assert_eq!(peer.ttl_secs, 45);
        assert_eq!(peer.expires_at_ms, 55_000);
        assert_eq!(peer.txt_summary(), "board=cam,api=v1");

        // Standalone TTL = 0 `A` goodbye matched by IPv4 evicts immediately.
        let mut a_gb = [0u8; 128];
        let mut aw = TestWriter::new(&mut a_gb);
        aw.header(0, 0x8400, 0, 1, 0, 0);
        aw.name(&[b"other-alias", b"local"]);
        aw.u16(DNS_TYPE_A);
        aw.u16(MDNS_CLASS_IN_FLUSH);
        aw.u32(0);
        aw.u16(4);
        aw.bytes(&[10, 42, 55, 9]);
        let a_gb_len = aw.len();
        assert_eq!(
            cache.ingest_mdns_payload(&a_gb[..a_gb_len], 11_000),
            PeerCacheEvent::Evicted(0)
        );
        assert!(cache.is_empty(11_000));
        // Duplicate goodbye for absent peer returns Ignored.
        assert_eq!(
            cache.ingest_mdns_payload(&a_gb[..a_gb_len], 11_000),
            PeerCacheEvent::Ignored
        );

        // Standalone TTL = 0 `PTR` goodbye evicts by hostname.
        let cfg = MdnsServiceConfig::new("peer-ptr", "_http._tcp", 80, Ipv4Addr::new(10, 42, 8, 1));
        let mut ann = [0u8; 512];
        let alen = build_mdns_announcement(&cfg, &mut ann).unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&ann[..alen], 20_000),
            PeerCacheEvent::Added(0)
        );

        let mut ptr_gb = [0u8; 128];
        let mut pw = TestWriter::new(&mut ptr_gb);
        pw.header(0, 0x8400, 0, 1, 0, 0);
        pw.name(&[b"_http", b"_tcp", b"local"]);
        pw.u16(DNS_TYPE_PTR);
        pw.u16(DNS_CLASS_IN);
        pw.u32(0);
        pw.u16(1 + 8 + 1 + 5 + 1 + 4 + 1 + 5 + 1);
        pw.name(&[b"PEER-PTR", b"_http", b"_tcp", b"local"]);
        let ptr_gb_len = pw.len();
        assert_eq!(
            cache.ingest_mdns_payload(&ptr_gb[..ptr_gb_len], 21_000),
            PeerCacheEvent::Evicted(0)
        );

        // Standalone TTL = 0 `SRV` goodbye evicts by hostname.
        assert_eq!(
            cache.ingest_mdns_payload(&ann[..alen], 22_000),
            PeerCacheEvent::Added(0)
        );
        let mut srv_gb = [0u8; 128];
        let mut sw = TestWriter::new(&mut srv_gb);
        sw.header(0, 0x8400, 0, 1, 0, 0);
        sw.name(&[b"peer-ptr", b"_http", b"_tcp", b"local"]);
        sw.u16(DNS_TYPE_SRV);
        sw.u16(MDNS_CLASS_IN_FLUSH);
        sw.u32(0);
        sw.u16(6 + 1 + 8 + 1 + 5 + 1);
        sw.u16(0);
        sw.u16(0);
        sw.u16(80);
        sw.name(&[b"peer-ptr", b"local"]);
        let srv_gb_len = sw.len();
        assert_eq!(
            cache.ingest_mdns_payload(&srv_gb[..srv_gb_len], 23_000),
            PeerCacheEvent::Evicted(0)
        );
        assert!(cache.is_empty(23_000));
    }

    #[test]
    fn txt_summary_truncation_and_utf8_boundaries() {
        let mut cache = MdnsPeerCache::<4>::new("_http._tcp");
        let mut pkt = [0u8; 512];

        // Entry-boundary truncation: two 50-byte entries -> second doesn't fit, no dangling comma.
        let entry1 = "k1=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"; // 50 bytes
        let entry2 = "k2=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"; // 50 bytes
        assert_eq!(entry1.len(), 50);
        assert_eq!(entry2.len(), 50);
        let txt1 = [entry1, entry2];
        let cfg1 =
            MdnsServiceConfig::new("txt-bound", "_http._tcp", 80, Ipv4Addr::new(10, 0, 0, 1))
                .with_txt(&txt1);
        let len1 = build_mdns_announcement(&cfg1, &mut pkt).unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&pkt[..len1], 1_000),
            PeerCacheEvent::Added(0)
        );
        assert_eq!(
            cache
                .find_by_hostname("txt-bound", 1_000)
                .unwrap()
                .txt_summary(),
            entry1
        );

        // Single oversized entry with multi-byte UTF-8 straddling byte 96 truncates cleanly on a
        // character boundary without panicking.
        // 95 ASCII bytes + 2-byte UTF-8 "é" (0xC3, 0xA9) = 97 bytes total.
        let mut utf8_bytes = [b'x'; 97];
        utf8_bytes[95] = 0xC3;
        utf8_bytes[96] = 0xA9;
        let utf8_entry = core::str::from_utf8(&utf8_bytes).unwrap();
        let txt2 = [utf8_entry];
        let cfg2 = MdnsServiceConfig::new("txt-utf8", "_http._tcp", 80, Ipv4Addr::new(10, 0, 0, 2))
            .with_txt(&txt2);
        let len2 = build_mdns_announcement(&cfg2, &mut pkt).unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&pkt[..len2], 1_000),
            PeerCacheEvent::Added(1)
        );
        let summary2 = cache
            .find_by_hostname("txt-utf8", 1_000)
            .unwrap()
            .txt_summary();
        assert_eq!(summary2.len(), 95);
        assert!(summary2.bytes().all(|b| b == b'x'));

        // Binary / invalid-UTF-8 TXT entry is skipped while valid entries are kept.
        let mut bin_pkt = [0u8; 256];
        let mut w = TestWriter::new(&mut bin_pkt);
        w.header(0, 0x8400, 0, 3, 0, 0);
        w.name(&[b"txt-bin", b"_http", b"_tcp", b"local"]);
        w.u16(DNS_TYPE_SRV);
        w.u16(MDNS_CLASS_IN_FLUSH);
        w.u32(MDNS_DEFAULT_TTL_SECS);
        w.u16(6 + 1 + 7 + 1 + 5 + 1);
        w.u16(0);
        w.u16(0);
        w.u16(80);
        w.name(&[b"txt-bin", b"local"]);

        w.name(&[b"txt-bin", b"_http", b"_tcp", b"local"]);
        w.u16(DNS_TYPE_TXT);
        w.u16(MDNS_CLASS_IN_FLUSH);
        w.u32(MDNS_DEFAULT_TTL_SECS);
        w.u16(1 + 3 + 1 + 6);
        w.u8(3);
        w.bytes(&[0xFF, 0xFE, 0x00]); // invalid UTF-8 + control byte -> skipped
        w.u8(6);
        w.bytes(b"api=v2");

        w.name(&[b"txt-bin", b"local"]);
        w.u16(DNS_TYPE_A);
        w.u16(MDNS_CLASS_IN_FLUSH);
        w.u32(MDNS_DEFAULT_TTL_SECS);
        w.u16(4);
        w.bytes(&[10, 0, 0, 3]);
        let blen = w.len();

        assert_eq!(
            cache.ingest_mdns_payload(&bin_pkt[..blen], 1_000),
            PeerCacheEvent::Added(2)
        );
        assert_eq!(
            cache
                .find_by_hostname("txt-bin", 1_000)
                .unwrap()
                .txt_summary(),
            "api=v2"
        );
    }

    #[test]
    fn fails_closed_on_queries_wrong_service_malformed_loops_and_non_mdns_frames() {
        let mut cache = MdnsPeerCache::<4>::new("_http._tcp");

        // 1. Truncated header (< 12 bytes)
        assert_eq!(
            cache.ingest_mdns_payload(&[0x84; 11], 1_000),
            PeerCacheEvent::Ignored
        );

        // 2. Query packet (QR = 0)
        let mut query = [0u8; 64];
        let mut qw = TestWriter::new(&mut query);
        qw.header(0, 0x0000, 1, 0, 0, 0);
        qw.name(&[b"_http", b"_tcp", b"local"]);
        qw.u16(DNS_TYPE_PTR);
        qw.u16(DNS_CLASS_IN);
        let qlen = qw.len();
        assert_eq!(
            cache.ingest_mdns_payload(&query[..qlen], 1_000),
            PeerCacheEvent::Ignored
        );

        // 3. Wrong service type (`_ssh._tcp` vs `_http._tcp`)
        let ssh_cfg =
            MdnsServiceConfig::new("ssh-host", "_ssh._tcp", 22, Ipv4Addr::new(10, 0, 0, 5));
        let mut ssh_pkt = [0u8; 512];
        let ssh_len = build_mdns_announcement(&ssh_cfg, &mut ssh_pkt).unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&ssh_pkt[..ssh_len], 1_000),
            PeerCacheEvent::Ignored
        );

        // 4. Compression pointer loop in answer name
        let mut loop_pkt = [0u8; 32];
        loop_pkt[2] = 0x84; // QR = 1, AA = 1
        loop_pkt[7] = 1; // ANCOUNT = 1
        loop_pkt[12] = 0xC0;
        loop_pkt[13] = 12; // points to itself!
        assert_eq!(
            cache.ingest_mdns_payload(&loop_pkt, 1_000),
            PeerCacheEvent::Ignored
        );

        // 5. Out-of-bounds compression pointer
        let mut oob_pkt = [0u8; 32];
        oob_pkt[2] = 0x84;
        oob_pkt[7] = 1;
        oob_pkt[12] = 0xC0;
        oob_pkt[13] = 250;
        assert_eq!(
            cache.ingest_mdns_payload(&oob_pkt, 1_000),
            PeerCacheEvent::Ignored
        );

        // 6. Reserved label tag bits (0x40)
        let mut bad_tag = [0u8; 32];
        bad_tag[2] = 0x84;
        bad_tag[7] = 1;
        bad_tag[12] = 0x41;
        assert_eq!(
            cache.ingest_mdns_payload(&bad_tag, 1_000),
            PeerCacheEvent::Ignored
        );

        // 7. Truncated valid announcement (every prefix shorter than full packet is ignored)
        let valid_cfg =
            MdnsServiceConfig::new("good-node", "_http._tcp", 80, Ipv4Addr::new(10, 42, 9, 1))
                .with_txt(&["board=cam", "api=v1"]);
        let mut valid_pkt = [0u8; 512];
        let valid_len = build_mdns_announcement(&valid_cfg, &mut valid_pkt).unwrap();
        for trunc_len in 0..valid_len {
            assert_eq!(
                cache.ingest_mdns_payload(&valid_pkt[..trunc_len], 1_000),
                PeerCacheEvent::Ignored,
                "truncated length {trunc_len} must be ignored"
            );
        }

        // 8. Malformed TXT RDATA (entry length past rd_end)
        let mut bad_txt = [0u8; 256];
        let mut tw = TestWriter::new(&mut bad_txt);
        tw.header(0, 0x8400, 0, 3, 0, 0);
        tw.name(&[b"bad-txt", b"_http", b"_tcp", b"local"]);
        tw.u16(DNS_TYPE_SRV);
        tw.u16(MDNS_CLASS_IN_FLUSH);
        tw.u32(120);
        tw.u16(6 + 1 + 7 + 1 + 5 + 1);
        tw.u16(0);
        tw.u16(0);
        tw.u16(80);
        tw.name(&[b"bad-txt", b"local"]);
        tw.name(&[b"bad-txt", b"_http", b"_tcp", b"local"]);
        tw.u16(DNS_TYPE_TXT);
        tw.u16(MDNS_CLASS_IN_FLUSH);
        tw.u32(120);
        tw.u16(3);
        tw.u8(10); // claims 10 bytes, only 2 follow!
        tw.bytes(b"ab");
        tw.name(&[b"bad-txt", b"local"]);
        tw.u16(DNS_TYPE_A);
        tw.u16(MDNS_CLASS_IN_FLUSH);
        tw.u32(120);
        tw.u16(4);
        tw.bytes(&[10, 0, 0, 9]);
        let bad_txt_len = tw.len();
        assert_eq!(
            cache.ingest_mdns_payload(&bad_txt[..bad_txt_len], 1_000),
            PeerCacheEvent::Ignored
        );

        // 9. Invalid service_type on cache itself fails closed
        let mut bad_cache = MdnsPeerCache::<2>::new("_http");
        assert_eq!(
            bad_cache.ingest_mdns_payload(&valid_pkt[..valid_len], 1_000),
            PeerCacheEvent::Ignored
        );

        // 10. Non-mDNS Ethernet frames (ARP, ICMP, wrong dst IP, wrong dst port, truncated)
        let src_mac = MacAddr::new([0x02, 0x01, 0x02, 0x03, 0x04, 0x05]);
        let mcast_mac = multicast_mac_for_ipv4(MDNS_MULTICAST_IPV4).unwrap();
        let src_ip = Ipv4Addr::new(10, 42, 9, 1);

        let mut arp_frame = [0u8; 64];
        let arp = ArpPacket::probe(src_mac, src_ip);
        let arp_len =
            build_eth_arp_frame(src_mac, MacAddr::BROADCAST, &arp, &mut arp_frame).unwrap();
        assert_eq!(
            cache.ingest_ethernet_frame(&arp_frame[..arp_len], 1_000),
            PeerCacheEvent::Ignored
        );

        let mut icmp_body = [0u8; 12];
        icmp_body[0] = ICMPV4_TYPE_ECHO_REQUEST;
        let csum = internet_checksum(&icmp_body).to_be_bytes();
        icmp_body[2] = csum[0];
        icmp_body[3] = csum[1];
        let mut icmp_frame = [0u8; 64];
        let icmp_len = build_eth_ipv4_packet(
            src_mac,
            mcast_mac,
            src_ip,
            MDNS_MULTICAST_IPV4,
            IP_PROTO_ICMPV4,
            64,
            1,
            &icmp_body,
            &mut icmp_frame,
        )
        .unwrap();
        assert_eq!(
            cache.ingest_ethernet_frame(&icmp_frame[..icmp_len], 1_000),
            PeerCacheEvent::Ignored
        );

        let mut wrong_ip_frame = [0u8; 512];
        let wrong_ip_params = UdpFrameParams::new(
            src_mac,
            mcast_mac,
            src_ip,
            Ipv4Addr::new(10, 42, 9, 2),
            MDNS_PORT,
            MDNS_PORT,
        );
        let wrong_ip_len = build_eth_ipv4_udp(
            &wrong_ip_params,
            &valid_pkt[..valid_len],
            &mut wrong_ip_frame,
        )
        .unwrap();
        assert_eq!(
            cache.ingest_ethernet_frame(&wrong_ip_frame[..wrong_ip_len], 1_000),
            PeerCacheEvent::Ignored
        );

        let mut wrong_port_frame = [0u8; 512];
        let wrong_port_params = UdpFrameParams::new(
            src_mac,
            mcast_mac,
            src_ip,
            MDNS_MULTICAST_IPV4,
            MDNS_PORT,
            5354,
        );
        let wrong_port_len = build_eth_ipv4_udp(
            &wrong_port_params,
            &valid_pkt[..valid_len],
            &mut wrong_port_frame,
        )
        .unwrap();
        assert_eq!(
            cache.ingest_ethernet_frame(&wrong_port_frame[..wrong_port_len], 1_000),
            PeerCacheEvent::Ignored
        );

        assert_eq!(
            cache.ingest_ethernet_frame(&[0u8; 10], 1_000),
            PeerCacheEvent::Ignored
        );
        assert!(cache.is_empty(1_000));
    }

    #[test]
    fn peer_stale_remaining_ttl_and_cache_inspection_helpers() {
        let mut cache = MdnsPeerCache::<4>::new("_http._tcp");
        assert_eq!(cache.count_states(1_000), (0, 0, 0));
        assert_eq!(cache.latest_active(1_000), None);

        // Empty placeholder peer is expired and not stale.
        assert!(MdnsPeer::EMPTY.is_expired(0));
        assert!(!MdnsPeer::EMPTY.is_stale(0));
        assert_eq!(MdnsPeer::EMPTY.remaining_ttl_secs(0), 0);

        let mut buf = [0u8; 512];

        // Peer A: ttl = 120s at t = 1_000 -> expires at 121_000, stale threshold = 30_000ms (t >= 91_000).
        let cfg_a =
            MdnsServiceConfig::new("node-a", "_http._tcp", 8080, Ipv4Addr::new(10, 0, 0, 1))
                .with_ttl(120);
        let len_a = build_mdns_announcement(&cfg_a, &mut buf).unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&buf[..len_a], 1_000),
            PeerCacheEvent::Added(0)
        );

        let peer_a = cache.find_by_hostname("node-a", 1_000).unwrap();
        assert!(!peer_a.is_expired(1_000));
        assert!(!peer_a.is_stale(1_000));
        assert_eq!(peer_a.remaining_ttl_secs(1_000), 120);
        assert_eq!(peer_a.remaining_ttl_secs(1_001), 119);
        assert!(!peer_a.is_stale(90_999));
        assert_eq!(peer_a.remaining_ttl_secs(90_999), 30);
        assert!(peer_a.is_stale(91_000));
        assert_eq!(peer_a.remaining_ttl_secs(91_000), 30);
        assert!(peer_a.is_stale(120_999));
        assert_eq!(peer_a.remaining_ttl_secs(120_999), 0);
        assert!(peer_a.is_expired(121_000));
        assert!(!peer_a.is_stale(121_000));
        assert_eq!(peer_a.remaining_ttl_secs(121_000), 0);

        // Peer B: ttl = 20s at t = 5_000 -> expires at 25_000 (will expire before t = 95_000).
        let cfg_b =
            MdnsServiceConfig::new("node-b", "_http._tcp", 8081, Ipv4Addr::new(10, 0, 0, 2))
                .with_ttl(20);
        let len_b = build_mdns_announcement(&cfg_b, &mut buf).unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&buf[..len_b], 5_000),
            PeerCacheEvent::Added(1)
        );

        // Peer C: ttl = 200s at t = 5_000 -> ties Peer B on last_seen_ms, still fresh at t = 95_000.
        let cfg_c =
            MdnsServiceConfig::new("node-c", "_http._tcp", 8082, Ipv4Addr::new(10, 0, 0, 3))
                .with_ttl(200);
        let len_c = build_mdns_announcement(&cfg_c, &mut buf).unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&buf[..len_c], 5_000),
            PeerCacheEvent::Added(2)
        );

        // At t = 5_000: all 3 active, 0 stale, 0 expired. Tie on last_seen_ms = 5_000 picks slot 1 (node-b).
        assert_eq!(cache.count_states(5_000), (3, 0, 0));
        assert_eq!(cache.latest_active(5_000).unwrap().hostname(), "node-b");

        // At t = 20_000: Peer B enters final 25% (5_000ms remaining <= 5_000ms); A and C are fresh.
        assert_eq!(cache.count_states(20_000), (3, 1, 0));

        // At t = 95_000: Peer A is active + stale (26s left <= 30s), Peer B is expired,
        // Peer C is active + fresh (110s left > 50s).
        assert_eq!(cache.count_states(95_000), (2, 1, 1));
        assert_eq!(cache.latest_active(95_000).unwrap().hostname(), "node-c");

        // Pruning at t = 95_000 removes only expired Peer B.
        assert_eq!(cache.prune_expired(95_000), 1);
        assert_eq!(cache.count_states(95_000), (2, 1, 0));

        // Large 64-bit timestamps exercise chunked div_u64_by_u16 above 2^32 ms.
        let base_ms: u64 = 5_000_000_000_000;
        let len_a = build_mdns_announcement(&cfg_a, &mut buf).unwrap();
        let mut hi_cache = MdnsPeerCache::<2>::new("_http._tcp");
        assert_eq!(
            hi_cache.ingest_mdns_payload(&buf[..len_a], base_ms),
            PeerCacheEvent::Added(0)
        );
        let hi_peer = hi_cache.latest_active(base_ms + 12_345).unwrap();
        assert_eq!(hi_peer.remaining_ttl_secs(base_ms + 12_345), 107);
        assert!(!hi_peer.is_stale(base_ms + 89_999));
        assert!(hi_peer.is_stale(base_ms + 90_000));

        // Saturation guard when expires_at_ms - now_ms exceeds u32::MAX seconds.
        let mut huge = MdnsPeer::EMPTY;
        huge.last_seen_ms = 0;
        huge.expires_at_ms = u64::MAX;
        assert_eq!(huge.remaining_ttl_secs(0), u32::MAX);
    }
}
