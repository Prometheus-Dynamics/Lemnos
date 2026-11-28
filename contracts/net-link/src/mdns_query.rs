//! Zero-allocation `#![no_std]` RFC 6762 / 6763 mDNS active `PTR` query builder and scheduler.
//!
//! Builds multicast DNS-SD `PTR` browse queries with RFC 6762 §7.1 known-answer suppression and
//! schedules shift-based exponential backoff transmissions (`224.0.0.251:5353`, IPv4 TTL `255`)
//! directly into caller-provided Ethernet II buffers with zero heap allocation, zero floating-point
//! math, zero 64-bit division, and zero `unsafe` code.

use crate::frame::{
    ETH_IPV4_UDP_HEADER_LEN, UdpFrameParams, encode_eth_ipv4_udp_in_place, multicast_mac_for_ipv4,
};
use crate::mdns::{DNS_CLASS_IN, DNS_TYPE_PTR, MDNS_HEADER_LEN, MDNS_MULTICAST_IPV4, MDNS_PORT};
use crate::mdns_peers::{MdnsPeer, MdnsPeerCache};
use crate::{Ipv4Addr, MacAddr};
use lemnos_core::{Result, Status};

/// Initial RFC 6762 §5.2 mDNS browse query interval in milliseconds (`1_000` ms).
pub const MDNS_QUERY_BASE_INTERVAL_MS: u64 = 1_000;

/// Maximum capped exponential backoff interval between mDNS browse queries in milliseconds
/// (`60_000` ms).
pub const MDNS_QUERY_MAX_INTERVAL_MS: u64 = 60_000;

/// RFC 6762 §5.4 unicast-response requested (`QU`) bit in the `QCLASS` field (`0x8000`).
pub const MDNS_CLASS_QU_BIT: u16 = 0x8000;

/// Bounded zero-allocation cap on RFC 6762 §7.1 known-answer `PTR` records per query packet.
pub const MDNS_MAX_KNOWN_ANSWERS: usize = 8;

/// Minimum allowed base backoff interval in milliseconds (`500` ms).
const MDNS_QUERY_MIN_BASE_INTERVAL_MS: u64 = 500;

/// Maximum exponential shift applied to `base_interval_ms` (`2^6 = 64`).
const MDNS_QUERY_MAX_BACKOFF_SHIFT: u8 = 6;

/// IPv4 Time-To-Live required for RFC 6762 §11 mDNS frames (`255`).
const MDNS_IPV4_TTL: u8 = 255;

/// RFC 1112 Ethernet multicast MAC address for `224.0.0.251` (`01:00:5e:00:00:fb`).
const MDNS_MULTICAST_MAC: MacAddr = match multicast_mac_for_ipv4(MDNS_MULTICAST_IPV4) {
    Some(mac) => mac,
    None => MacAddr::ZERO,
};

/// Maximum DNS label length in octets (RFC 1035 §2.3.4).
const MAX_LABEL_LEN: usize = 63;

/// Builds an RFC 6762 DNS-SD `PTR` query for `service_type` directly into `out`.
///
/// Accepts both `"_http._tcp"` and `"_http._tcp.local"` (with an optional trailing dot, ASCII
/// case-insensitive). Rejects empty, malformed, or overlong labels with
/// `Err(Status::INVALID_ARGUMENT)` and returns `Err(Status::BUFFER_TOO_SMALL)` when `out` cannot
/// hold the DNS header and question section.
///
/// When `unicast_response` is `true`, sets [`MDNS_CLASS_QU_BIT`] on `QCLASS` (RFC 6762 §5.4).
///
/// Implements RFC 6762 §7.1 known-answer suppression: appends up to [`MDNS_MAX_KNOWN_ANSWERS`]
/// `PTR` answer records for non-expired entries in `known_peers` whose remaining TTL exceeds half
/// of `peer.ttl_secs`, stopping cleanly if an additional record does not fit in `out`.
pub fn build_mdns_ptr_query(
    service_type: &str,
    unicast_response: bool,
    known_peers: &[MdnsPeer],
    now_ms: u64,
    out: &mut [u8],
) -> Result<usize> {
    let (svc_label, proto_label) =
        parse_service_type(service_type).ok_or(Status::INVALID_ARGUMENT)?;

    let owner_labels = [svc_label, proto_label, b"local"];
    let owner_len = wire_name_len(&owner_labels);
    let question_end = MDNS_HEADER_LEN
        .checked_add(owner_len)
        .and_then(|n| n.checked_add(4))
        .ok_or(Status::BUFFER_TOO_SMALL)?;
    if out.len() < question_end {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    let qclass = if unicast_response {
        DNS_CLASS_IN | MDNS_CLASS_QU_BIT
    } else {
        DNS_CLASS_IN
    };

    let mut w = Writer::new(out);
    write_header(&mut w, 0, 0x0000, 1, 0, 0, 0)?;
    w.write_name(&owner_labels)?;
    w.write_u16(DNS_TYPE_PTR)?;
    w.write_u16(qclass)?;

    let mut known_count = 0u16;
    for peer in known_peers {
        if usize::from(known_count) >= MDNS_MAX_KNOWN_ANSWERS {
            break;
        }
        if peer.is_expired(now_ms) || peer.ttl_secs == 0 {
            continue;
        }
        let host = peer.hostname().as_bytes();
        if !is_valid_host_label(host) {
            continue;
        }

        let remaining_ms = peer.expires_at_ms.saturating_sub(now_ms);
        let full_ttl_ms = u64::from(peer.ttl_secs).saturating_mul(1_000);
        if remaining_ms.saturating_mul(2) <= full_ttl_ms {
            continue;
        }

        let clamped_ms = if remaining_ms > u64::from(u32::MAX) {
            u32::MAX
        } else {
            remaining_ms as u32
        };
        let remaining_secs = clamped_ms / 1_000;
        if remaining_secs == 0 {
            continue;
        }

        let target_labels = [host, svc_label, proto_label, b"local"];
        let target_len = wire_name_len(&target_labels);
        let record_len = owner_len + 10 + target_len;
        if w.remaining() < record_len {
            break;
        }

        w.write_name(&owner_labels)?;
        w.write_u16(DNS_TYPE_PTR)?;
        w.write_u16(DNS_CLASS_IN)?;
        w.write_u32(remaining_secs)?;
        w.write_u16(target_len as u16)?;
        w.write_name(&target_labels)?;
        known_count += 1;
    }

    let total_len = w.len();
    out[6..8].copy_from_slice(&known_count.to_be_bytes());
    Ok(total_len)
}

/// Zero-allocation `#![no_std]` scheduler for periodic RFC 6762 §5.2 mDNS `PTR` browse queries
/// with shift-based exponential backoff and §7.1 known-answer suppression.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MdnsQueryScheduler<'a> {
    mac: MacAddr,
    local_ip: Ipv4Addr,
    service_type: &'a str,
    unicast_response: bool,
    active: bool,
    attempts: u8,
    next_query_ms: u64,
    base_interval_ms: u64,
    max_interval_ms: u64,
    next_ip_id: u16,
}

impl<'a> MdnsQueryScheduler<'a> {
    /// Creates an inactive query scheduler with [`MDNS_QUERY_BASE_INTERVAL_MS`],
    /// [`MDNS_QUERY_MAX_INTERVAL_MS`], `unicast_response == false`, and
    /// `next_action_ms() == u64::MAX`.
    pub const fn new(mac: MacAddr, local_ip: Ipv4Addr, service_type: &'a str) -> Self {
        Self {
            mac,
            local_ip,
            service_type,
            unicast_response: false,
            active: false,
            attempts: 0,
            next_query_ms: u64::MAX,
            base_interval_ms: MDNS_QUERY_BASE_INTERVAL_MS,
            max_interval_ms: MDNS_QUERY_MAX_INTERVAL_MS,
            next_ip_id: 1,
        }
    }

    /// Sets whether emitted queries request unicast responses (`QU` bit, RFC 6762 §5.4).
    pub const fn with_unicast_response(mut self, qu: bool) -> Self {
        self.unicast_response = qu;
        self
    }

    /// Configures exponential backoff bounds in milliseconds (`base_ms` clamped to at least
    /// `500` ms, `max_ms` clamped to at least `base_ms`).
    pub const fn with_backoff_bounds(mut self, base_ms: u64, max_ms: u64) -> Self {
        let clamped_base = if base_ms < MDNS_QUERY_MIN_BASE_INTERVAL_MS {
            MDNS_QUERY_MIN_BASE_INTERVAL_MS
        } else {
            base_ms
        };
        let clamped_max = if max_ms < clamped_base {
            clamped_base
        } else {
            max_ms
        };
        self.base_interval_ms = clamped_base;
        self.max_interval_ms = clamped_max;
        self
    }

    /// Returns `true` when periodic browse querying is active.
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// Returns the configured DNS-SD service type string.
    pub const fn service_type(&self) -> &'a str {
        self.service_type
    }

    /// Returns the currently configured local IPv4 source address.
    pub const fn local_ip(&self) -> Ipv4Addr {
        self.local_ip
    }

    /// Returns the number of consecutive browse queries emitted since activation or refresh.
    pub const fn attempts(&self) -> u8 {
        self.attempts
    }

    /// Returns the monotonic timestamp in milliseconds when the next query is due (`u64::MAX` when
    /// inactive).
    pub const fn next_action_ms(&self) -> u64 {
        self.next_query_ms
    }

    /// Updates the local IPv4 address at monotonic timestamp `now_ms`.
    ///
    /// - Passing [`Ipv4Addr::UNSPECIFIED`] clears `local_ip` and stops querying.
    /// - Passing a valid address activates the scheduler (or resets backoff when the IP changed)
    ///   so a browse query fires immediately at `now_ms`.
    /// - Passing the same valid address while already active is an idempotent no-op.
    pub fn set_local_ip(&mut self, local_ip: Ipv4Addr, now_ms: u64) {
        if local_ip.is_unspecified() {
            self.local_ip = Ipv4Addr::UNSPECIFIED;
            self.stop();
            return;
        }
        let changed = self.local_ip != local_ip;
        self.local_ip = local_ip;
        if !self.active || changed {
            self.active = true;
            self.attempts = 0;
            self.next_query_ms = now_ms;
        }
    }

    /// Stops periodic browse querying and resets backoff state.
    pub fn stop(&mut self) {
        self.active = false;
        self.attempts = 0;
        self.next_query_ms = u64::MAX;
    }

    /// Resets exponential backoff so an immediate browse query fires on the next poll when a valid
    /// local IPv4 address is configured.
    pub fn trigger_refresh(&mut self, now_ms: u64) {
        self.attempts = 0;
        if self.local_ip.is_unspecified() {
            self.active = false;
            self.next_query_ms = u64::MAX;
        } else {
            self.active = true;
            self.next_query_ms = now_ms;
        }
    }

    /// Emits the next due multicast mDNS `PTR` query frame into `eth_reply_buf` without known
    /// answers.
    pub fn poll_tx(&mut self, now_ms: u64, eth_reply_buf: &mut [u8]) -> Option<usize> {
        self.poll_tx_with_known_answers(now_ms, &[], eth_reply_buf)
    }

    /// Emits the next due multicast mDNS `PTR` query frame (`224.0.0.251:5353`, IPv4 TTL `255`)
    /// into `eth_reply_buf`, including RFC 6762 §7.1 known-answer records from `known_peers`.
    ///
    /// Returns `None` without mutating scheduler state when inactive, when `local_ip` is
    /// unspecified, when `now_ms < next_action_ms()`, when `eth_reply_buf` is too small, or when
    /// `service_type` is invalid.
    pub fn poll_tx_with_known_answers(
        &mut self,
        now_ms: u64,
        known_peers: &[MdnsPeer],
        eth_reply_buf: &mut [u8],
    ) -> Option<usize> {
        if !self.active || self.local_ip.is_unspecified() || now_ms < self.next_query_ms {
            return None;
        }
        if eth_reply_buf.len() <= ETH_IPV4_UDP_HEADER_LEN {
            return None;
        }

        let mdns_len = build_mdns_ptr_query(
            self.service_type,
            self.unicast_response,
            known_peers,
            now_ms,
            &mut eth_reply_buf[ETH_IPV4_UDP_HEADER_LEN..],
        )
        .ok()?;

        let mut params = UdpFrameParams::new(
            self.mac,
            MDNS_MULTICAST_MAC,
            self.local_ip,
            MDNS_MULTICAST_IPV4,
            MDNS_PORT,
            MDNS_PORT,
        );
        params.ttl = MDNS_IPV4_TTL;
        params.identification = self.next_ip_id;
        let frame_len = encode_eth_ipv4_udp_in_place(&params, mdns_len, eth_reply_buf).ok()?;

        self.advance_ip_id();
        let shift = u32::from(self.attempts.min(MDNS_QUERY_MAX_BACKOFF_SHIFT));
        let scaled = if self.base_interval_ms > (u64::MAX >> shift) {
            u64::MAX
        } else {
            self.base_interval_ms << shift
        };
        let delay = scaled.min(self.max_interval_ms);
        self.attempts = self.attempts.saturating_add(1);
        self.next_query_ms = now_ms.saturating_add(delay);

        Some(frame_len)
    }

    /// Snapshots up to [`MDNS_MAX_KNOWN_ANSWERS`] active peers from `cache` on the stack and emits
    /// the next due mDNS `PTR` query frame with known-answer suppression.
    pub fn poll_tx_for_cache<const N: usize>(
        &mut self,
        now_ms: u64,
        cache: &MdnsPeerCache<'_, N>,
        eth_reply_buf: &mut [u8],
    ) -> Option<usize> {
        if !self.active || self.local_ip.is_unspecified() || now_ms < self.next_query_ms {
            return None;
        }
        let mut tmp = [MdnsPeer::EMPTY; MDNS_MAX_KNOWN_ANSWERS];
        let count = cache.snapshot(now_ms, &mut tmp);
        self.poll_tx_with_known_answers(now_ms, &tmp[..count], eth_reply_buf)
    }

    fn advance_ip_id(&mut self) {
        self.next_ip_id = self.next_ip_id.wrapping_add(1);
        if self.next_ip_id == 0 {
            self.next_ip_id = 1;
        }
    }
}

const fn is_valid_label_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

const fn is_valid_host_label(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > MAX_LABEL_LEN {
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
    if bytes.is_empty() || bytes.len() > MAX_LABEL_LEN {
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

fn wire_name_len(labels: &[&[u8]]) -> usize {
    let mut total = 1usize; // root 0x00 terminator
    for label in labels {
        total += 1 + label.len();
    }
    total
}

struct Writer<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> Writer<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    const fn len(&self) -> usize {
        self.pos
    }

    const fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn write_u8(&mut self, v: u8) -> Result<()> {
        let next = self.pos.checked_add(1).ok_or(Status::BUFFER_TOO_SMALL)?;
        if next > self.buf.len() {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        self.buf[self.pos] = v;
        self.pos = next;
        Ok(())
    }

    fn write_u16(&mut self, v: u16) -> Result<()> {
        self.write_bytes(&v.to_be_bytes())
    }

    fn write_u32(&mut self, v: u32) -> Result<()> {
        self.write_bytes(&v.to_be_bytes())
    }

    fn write_bytes(&mut self, data: &[u8]) -> Result<()> {
        let next = self
            .pos
            .checked_add(data.len())
            .ok_or(Status::BUFFER_TOO_SMALL)?;
        if next > self.buf.len() {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        self.buf[self.pos..next].copy_from_slice(data);
        self.pos = next;
        Ok(())
    }

    fn write_name(&mut self, labels: &[&[u8]]) -> Result<()> {
        for label in labels {
            self.write_u8(label.len() as u8)?;
            self.write_bytes(label)?;
        }
        self.write_u8(0)
    }
}

fn write_header(
    w: &mut Writer<'_>,
    id: u16,
    flags: u16,
    qdcount: u16,
    ancount: u16,
    nscount: u16,
    arcount: u16,
) -> Result<()> {
    w.write_u16(id)?;
    w.write_u16(flags)?;
    w.write_u16(qdcount)?;
    w.write_u16(ancount)?;
    w.write_u16(nscount)?;
    w.write_u16(arcount)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::parse_eth_ipv4_udp;
    use crate::mdns::{MdnsServiceConfig, build_mdns_announcement};
    use crate::mdns_peers::PeerCacheEvent;
    use crate::responder::{ResponderAction, StaticLinkResponder};

    fn read_u16(buf: &[u8], off: usize) -> u16 {
        u16::from_be_bytes([buf[off], buf[off + 1]])
    }

    fn read_u32(buf: &[u8], off: usize) -> u32 {
        u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
    }

    fn make_peer(
        hostname: &str,
        ipv4: Ipv4Addr,
        port: u16,
        ttl_secs: u32,
        seen_ms: u64,
    ) -> MdnsPeer {
        let cfg = MdnsServiceConfig::new(hostname, "_http._tcp", port, ipv4).with_ttl(ttl_secs);
        let mut pkt = [0u8; 512];
        let len = build_mdns_announcement(&cfg, &mut pkt).unwrap();
        let mut cache = MdnsPeerCache::<1>::new("_http._tcp");
        assert_eq!(
            cache.ingest_mdns_payload(&pkt[..len], seen_ms),
            PeerCacheEvent::Added(0)
        );
        let mut out = [MdnsPeer::EMPTY; 1];
        assert_eq!(cache.snapshot(seen_ms, &mut out), 1);
        out[0]
    }

    fn parse_uncompressed_name<'a>(
        buf: &'a [u8],
        start: usize,
        out: &mut [&'a [u8]],
    ) -> (usize, usize) {
        let mut pos = start;
        let mut count = 0usize;
        loop {
            let len = usize::from(buf[pos]);
            pos += 1;
            if len == 0 {
                return (count, pos);
            }
            out[count] = &buf[pos..pos + len];
            count += 1;
            pos += len;
        }
    }

    #[test]
    fn constants_and_const_constructors() {
        let base_ms = MDNS_QUERY_BASE_INTERVAL_MS;
        let max_ms = MDNS_QUERY_MAX_INTERVAL_MS;
        let qu_bit = MDNS_CLASS_QU_BIT;
        let max_ka = MDNS_MAX_KNOWN_ANSWERS;

        assert_eq!(base_ms, 1_000);
        assert_eq!(max_ms, 60_000);
        assert_eq!(qu_bit, 0x8000);
        assert_eq!(max_ka, 8);

        const MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        const IP: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 1);
        const DEFAULT_SCHED: MdnsQueryScheduler<'static> =
            MdnsQueryScheduler::new(MAC, IP, "_http._tcp");
        const QU_CLAMPED_SCHED: MdnsQueryScheduler<'static> =
            MdnsQueryScheduler::new(MAC, IP, "_http._tcp.local")
                .with_unicast_response(true)
                .with_backoff_bounds(100, 200);
        const MAX_CLAMPED_SCHED: MdnsQueryScheduler<'static> =
            MdnsQueryScheduler::new(MAC, IP, "_http._tcp").with_backoff_bounds(2_000, 1_000);

        let sched = DEFAULT_SCHED;
        assert!(!sched.is_active());
        assert_eq!(sched.service_type(), "_http._tcp");
        assert_eq!(sched.local_ip(), IP);
        assert_eq!(sched.attempts(), 0);
        assert_eq!(sched.next_action_ms(), u64::MAX);
        assert!(!sched.unicast_response);
        assert_eq!(sched.base_interval_ms, 1_000);
        assert_eq!(sched.max_interval_ms, 60_000);

        let clamped = QU_CLAMPED_SCHED;
        assert!(clamped.unicast_response);
        assert_eq!(clamped.base_interval_ms, 500);
        assert_eq!(clamped.max_interval_ms, 500);

        let max_clamped = MAX_CLAMPED_SCHED;
        assert_eq!(max_clamped.base_interval_ms, 2_000);
        assert_eq!(max_clamped.max_interval_ms, 2_000);
    }

    #[test]
    fn build_mdns_ptr_query_wire_format_and_normalization() {
        let variants = [
            "_http._tcp",
            "_http._tcp.",
            "_http._tcp.local",
            "_http._tcp.local.",
        ];
        for svc in variants {
            let mut buf = [0xAAu8; 64];
            let len = build_mdns_ptr_query(svc, false, &[], 0, &mut buf).unwrap();
            assert_eq!(len, 34);
            assert_eq!(read_u16(&buf, 0), 0); // ID
            assert_eq!(read_u16(&buf, 2), 0x0000); // FLAGS
            assert_eq!(read_u16(&buf, 4), 1); // QDCOUNT
            assert_eq!(read_u16(&buf, 6), 0); // ANCOUNT
            assert_eq!(read_u16(&buf, 8), 0); // NSCOUNT
            assert_eq!(read_u16(&buf, 10), 0); // ARCOUNT

            let mut labels: [&[u8]; 4] = [&[]; 4];
            let (count, next) = parse_uncompressed_name(&buf[..len], MDNS_HEADER_LEN, &mut labels);
            assert_eq!(count, 3);
            assert_eq!(labels[0], b"_http");
            assert_eq!(labels[1], b"_tcp");
            assert_eq!(labels[2], b"local");
            assert_eq!(read_u16(&buf, next), DNS_TYPE_PTR);
            assert_eq!(read_u16(&buf, next + 2), DNS_CLASS_IN);
            assert_eq!(next + 4, len);
        }

        // Case-insensitive `.LOCAL.` suffix and QU unicast-response bit.
        let mut qu_buf = [0u8; 64];
        let qu_len = build_mdns_ptr_query("_HTTP._TCP.LOCAL.", true, &[], 0, &mut qu_buf).unwrap();
        assert_eq!(qu_len, 34);
        let mut labels: [&[u8]; 4] = [&[]; 4];
        let (count, next) =
            parse_uncompressed_name(&qu_buf[..qu_len], MDNS_HEADER_LEN, &mut labels);
        assert_eq!(count, 3);
        assert_eq!(labels[0], b"_HTTP");
        assert_eq!(labels[1], b"_TCP");
        assert_eq!(labels[2], b"local");
        assert_eq!(read_u16(&qu_buf, next), DNS_TYPE_PTR);
        assert_eq!(
            read_u16(&qu_buf, next + 2),
            DNS_CLASS_IN | MDNS_CLASS_QU_BIT
        );
    }

    #[test]
    fn build_mdns_ptr_query_validation_and_buffer_errors() {
        let mut buf = [0x5Au8; 128];
        let invalid_types = [
            "",
            ".",
            "_http",
            "_http.",
            "._tcp",
            ".local",
            ".local.",
            "_http._tcp.example",
            "_http._tcp..local",
            "_http._tcp..",
            "_http.bad label",
            "_http._tcp.local..",
            "a.b.c",
        ];
        for svc in invalid_types {
            assert_eq!(
                build_mdns_ptr_query(svc, false, &[], 0, &mut buf),
                Err(Status::INVALID_ARGUMENT),
                "expected invalid service type for {svc:?}"
            );
        }

        // 64-byte label exceeds RFC 1035 63-byte label limit.
        let overlong = "_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa._tcp";
        assert_eq!(overlong.split('.').next().unwrap().len(), 64);
        assert_eq!(
            build_mdns_ptr_query(overlong, false, &[], 0, &mut buf),
            Err(Status::INVALID_ARGUMENT)
        );

        // Buffer smaller than the 34-byte header + question fails with BUFFER_TOO_SMALL.
        for small_len in [0usize, 1, 11, 12, 33] {
            let mut small = [0xCCu8; 33];
            assert_eq!(
                build_mdns_ptr_query("_http._tcp", false, &[], 0, &mut small[..small_len]),
                Err(Status::BUFFER_TOO_SMALL)
            );
            assert!(small[..small_len].iter().all(|&b| b == 0xCC));
        }

        // Exact-size 34-byte buffer succeeds.
        let mut exact = [0u8; 34];
        assert_eq!(
            build_mdns_ptr_query("_http._tcp", false, &[], 0, &mut exact),
            Ok(34)
        );
    }

    #[test]
    fn build_mdns_ptr_query_known_answer_suppression_boundaries_and_cap() {
        // Peer seen at t=1_000 with TTL=120 s (expires at 121_000, half TTL = 60_000 ms).
        let peer = make_peer("node-01", Ipv4Addr::new(10, 42, 1, 10), 80, 120, 1_000);

        // At t=60_999: remaining_ms = 60_001 (> 50% of 120_000) -> included with TTL=60.
        let mut buf = [0u8; 256];
        let len = build_mdns_ptr_query("_http._tcp", false, &[peer], 60_999, &mut buf).unwrap();
        assert_eq!(read_u16(&buf, 4), 1); // QDCOUNT
        assert_eq!(read_u16(&buf, 6), 1); // ANCOUNT
        let mut labels: [&[u8]; 4] = [&[]; 4];
        let (_, q_name_end) = parse_uncompressed_name(&buf[..len], MDNS_HEADER_LEN, &mut labels);
        let ans_start = q_name_end + 4;
        let (owner_n, rr_meta) = parse_uncompressed_name(&buf[..len], ans_start, &mut labels);
        assert_eq!(owner_n, 3);
        assert_eq!(labels[0], b"_http");
        assert_eq!(labels[1], b"_tcp");
        assert_eq!(labels[2], b"local");
        assert_eq!(read_u16(&buf, rr_meta), DNS_TYPE_PTR);
        assert_eq!(read_u16(&buf, rr_meta + 2), DNS_CLASS_IN);
        assert_eq!(read_u32(&buf, rr_meta + 4), 60);
        let rdlen = usize::from(read_u16(&buf, rr_meta + 8));
        let rdata_start = rr_meta + 10;
        let (target_n, target_end) = parse_uncompressed_name(&buf[..len], rdata_start, &mut labels);
        assert_eq!(target_n, 4);
        assert_eq!(labels[0], b"node-01");
        assert_eq!(labels[1], b"_http");
        assert_eq!(labels[2], b"_tcp");
        assert_eq!(labels[3], b"local");
        assert_eq!(target_end - rdata_start, rdlen);
        assert_eq!(target_end, len);

        // At t=61_000: remaining_ms = 60_000 (== 50% of 120_000) -> omitted so peer is refreshed.
        let half_len =
            build_mdns_ptr_query("_http._tcp", false, &[peer], 61_000, &mut buf).unwrap();
        assert_eq!(half_len, 34);
        assert_eq!(read_u16(&buf, 6), 0);

        // At t=121_000 (expired) -> omitted.
        let exp_len =
            build_mdns_ptr_query("_http._tcp", false, &[peer], 121_000, &mut buf).unwrap();
        assert_eq!(exp_len, 34);
        assert_eq!(read_u16(&buf, 6), 0);

        // More than MDNS_MAX_KNOWN_ANSWERS fresh peers -> capped at MDNS_MAX_KNOWN_ANSWERS.
        let peers = [
            make_peer("node-01", Ipv4Addr::new(10, 42, 1, 1), 80, 120, 1_000),
            make_peer("node-02", Ipv4Addr::new(10, 42, 1, 2), 80, 120, 1_000),
            make_peer("node-03", Ipv4Addr::new(10, 42, 1, 3), 80, 120, 1_000),
            make_peer("node-04", Ipv4Addr::new(10, 42, 1, 4), 80, 120, 1_000),
            make_peer("node-05", Ipv4Addr::new(10, 42, 1, 5), 80, 120, 1_000),
            make_peer("node-06", Ipv4Addr::new(10, 42, 1, 6), 80, 120, 1_000),
            make_peer("node-07", Ipv4Addr::new(10, 42, 1, 7), 80, 120, 1_000),
            make_peer("node-08", Ipv4Addr::new(10, 42, 1, 8), 80, 120, 1_000),
            make_peer("node-09", Ipv4Addr::new(10, 42, 1, 9), 80, 120, 1_000),
            make_peer("node-10", Ipv4Addr::new(10, 42, 1, 10), 80, 120, 1_000),
        ];
        let mut big_buf = [0u8; 1024];
        let cap_len =
            build_mdns_ptr_query("_http._tcp", false, &peers, 5_000, &mut big_buf).unwrap();
        assert_eq!(usize::from(read_u16(&big_buf, 6)), MDNS_MAX_KNOWN_ANSWERS);
        assert!(cap_len > 34);

        // Tight buffer that fits question + 1 RR (88 bytes) stops cleanly without failing.
        let mut tight = [0u8; 90];
        let tight_len =
            build_mdns_ptr_query("_http._tcp", false, &peers, 5_000, &mut tight).unwrap();
        assert_eq!(tight_len, len);
        assert_eq!(read_u16(&tight, 6), 1);
    }

    #[test]
    fn loopback_scheduler_responder_peer_cache_end_to_end() {
        let client_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let client_ip = Ipv4Addr::new(10, 42, 7, 1);
        let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
        let peer_ip = Ipv4Addr::new(10, 42, 7, 2);

        let mut sched =
            MdnsQueryScheduler::new(client_mac, Ipv4Addr::UNSPECIFIED, "_http._tcp.local");
        sched.set_local_ip(client_ip, 1_000);

        let mdns_cfg = MdnsServiceConfig::new("peer-01", "_http._tcp", 8080, peer_ip)
            .with_txt(&["role=sensor", "api=v1"])
            .with_ttl(120);
        let mut responder = StaticLinkResponder::new(peer_mac, peer_ip).with_mdns(mdns_cfg);
        let mut cache = MdnsPeerCache::<4>::new("_http._tcp");

        let mut query_frame = [0u8; 256];
        let query_len = sched.poll_tx(1_000, &mut query_frame).unwrap();

        // Inspect L2/L3/L4 headers on the emitted query frame.
        let parsed_q = parse_eth_ipv4_udp(&query_frame[..query_len]).unwrap();
        assert_eq!(parsed_q.eth.src_mac, client_mac);
        assert_eq!(
            parsed_q.eth.dst_mac,
            MacAddr::new([0x01, 0x00, 0x5E, 0x00, 0x00, 0xFB])
        );
        assert_eq!(parsed_q.ipv4.src_ip, client_ip);
        assert_eq!(parsed_q.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
        assert_eq!(parsed_q.ipv4.ttl, 255);
        assert_eq!(parsed_q.udp.src_port, MDNS_PORT);
        assert_eq!(parsed_q.udp.dst_port, MDNS_PORT);

        // Responder answers the PTR query with PTR + SRV + TXT + A.
        let mut reply_frame = [0u8; 512];
        let ResponderAction::Reply(reply_len) =
            responder.handle_ethernet_frame(&query_frame[..query_len], 1_000_000, &mut reply_frame)
        else {
            panic!("expected StaticLinkResponder to reply to mDNS PTR query");
        };

        // Peer cache ingests the responder's Ethernet frame and discovers peer-01.
        assert_eq!(
            cache.ingest_ethernet_frame(&reply_frame[..reply_len], 1_050),
            PeerCacheEvent::Added(0)
        );
        let discovered = cache.find_by_hostname("peer-01", 1_050).unwrap();
        assert_eq!(discovered.hostname(), "peer-01");
        assert_eq!(discovered.ipv4, peer_ip);
        assert_eq!(discovered.port, 8080);
        assert_eq!(discovered.txt_summary(), "role=sensor,api=v1");
        assert_eq!(discovered.ttl_secs, 120);

        // Verify unicast-response (QU bit) query also interoperates cleanly.
        let mut qu_sched = MdnsQueryScheduler::new(client_mac, client_ip, "_http._tcp")
            .with_unicast_response(true);
        qu_sched.trigger_refresh(2_000);
        let qu_len = qu_sched.poll_tx(2_000, &mut query_frame).unwrap();
        let ResponderAction::Reply(qu_reply_len) =
            responder.handle_ethernet_frame(&query_frame[..qu_len], 2_000_000, &mut reply_frame)
        else {
            panic!("expected StaticLinkResponder to reply to QU mDNS PTR query");
        };
        assert_eq!(
            cache.ingest_ethernet_frame(&reply_frame[..qu_reply_len], 2_050),
            PeerCacheEvent::Updated(0)
        );
    }

    #[test]
    fn poll_tx_for_cache_known_answer_suppression() {
        let client_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let client_ip = Ipv4Addr::new(10, 42, 7, 1);

        let mut cache = MdnsPeerCache::<4>::new("_http._tcp");
        let mut pkt = [0u8; 512];

        // Fresh peer: TTL=120 s at t=1_000 -> expires 121_000; at t=12_000 remaining=109 s (>60 s).
        let fresh_cfg =
            MdnsServiceConfig::new("peer-fresh", "_http._tcp", 80, Ipv4Addr::new(10, 42, 7, 10))
                .with_ttl(120);
        let n = build_mdns_announcement(&fresh_cfg, &mut pkt).unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&pkt[..n], 1_000),
            PeerCacheEvent::Added(0)
        );

        // Stale peer: TTL=20 s at t=1_000 -> expires 21_000; at t=12_000 remaining=9 s (<=10 s).
        let stale_cfg =
            MdnsServiceConfig::new("peer-stale", "_http._tcp", 80, Ipv4Addr::new(10, 42, 7, 11))
                .with_ttl(20);
        let n = build_mdns_announcement(&stale_cfg, &mut pkt).unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&pkt[..n], 1_000),
            PeerCacheEvent::Added(1)
        );

        // Expired peer: TTL=5 s at t=1_000 -> expires 6_000; at t=12_000 expired.
        let exp_cfg =
            MdnsServiceConfig::new("peer-exp", "_http._tcp", 80, Ipv4Addr::new(10, 42, 7, 12))
                .with_ttl(5);
        let n = build_mdns_announcement(&exp_cfg, &mut pkt).unwrap();
        assert_eq!(
            cache.ingest_mdns_payload(&pkt[..n], 1_000),
            PeerCacheEvent::Added(2)
        );

        let mut sched = MdnsQueryScheduler::new(client_mac, client_ip, "_http._tcp");
        sched.set_local_ip(client_ip, 12_000);

        let mut frame = [0u8; 512];
        let frame_len = sched.poll_tx_for_cache(12_000, &cache, &mut frame).unwrap();
        let parsed = parse_eth_ipv4_udp(&frame[..frame_len]).unwrap();
        assert_eq!(read_u16(parsed.payload, 4), 1); // QDCOUNT
        assert_eq!(read_u16(parsed.payload, 6), 1); // ANCOUNT (only peer-fresh)

        let mut labels: [&[u8]; 4] = [&[]; 4];
        let (_, q_end) = parse_uncompressed_name(parsed.payload, MDNS_HEADER_LEN, &mut labels);
        let (_, rr_meta) = parse_uncompressed_name(parsed.payload, q_end + 4, &mut labels);
        assert_eq!(read_u16(parsed.payload, rr_meta), DNS_TYPE_PTR);
        assert_eq!(read_u16(parsed.payload, rr_meta + 2), DNS_CLASS_IN);
        assert_eq!(read_u32(parsed.payload, rr_meta + 4), 109);
        let (target_n, _) = parse_uncompressed_name(parsed.payload, rr_meta + 10, &mut labels);
        assert_eq!(target_n, 4);
        assert_eq!(labels[0], b"peer-fresh");
        assert_eq!(labels[1], b"_http");
        assert_eq!(labels[2], b"_tcp");
        assert_eq!(labels[3], b"local");
    }

    #[test]
    fn exponential_backoff_refresh_stop_ip_changes_and_undersized_buffer() {
        let mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let ip1 = Ipv4Addr::new(10, 42, 7, 1);
        let ip2 = Ipv4Addr::new(10, 42, 7, 2);
        let mut buf = [0u8; 256];

        let mut sched = MdnsQueryScheduler::new(mac, ip1, "_http._tcp");
        // Starts inactive.
        assert!(!sched.is_active());
        assert_eq!(sched.poll_tx(1_000, &mut buf), None);

        // Activate at t=1_000.
        sched.set_local_ip(ip1, 1_000);
        assert!(sched.is_active());
        assert_eq!(sched.attempts(), 0);
        assert_eq!(sched.next_action_ms(), 1_000);

        let expected_delays = [
            1_000u64, 2_000, 4_000, 8_000, 16_000, 32_000, 60_000, 60_000,
        ];
        let mut now_ms = 1_000u64;
        for (idx, &delay) in expected_delays.iter().enumerate() {
            if idx > 0 {
                assert_eq!(sched.poll_tx(now_ms - 1, &mut buf), None);
            }
            let frame_len = sched.poll_tx(now_ms, &mut buf).unwrap();
            let parsed = parse_eth_ipv4_udp(&buf[..frame_len]).unwrap();
            assert_eq!(parsed.ipv4.identification, (idx + 1) as u16);
            assert_eq!(parsed.ipv4.src_ip, ip1);
            assert_eq!(sched.attempts(), (idx + 1) as u8);
            assert_eq!(sched.next_action_ms(), now_ms + delay);
            now_ms += delay;
        }

        // Idempotent set_local_ip with the same IP while active preserves backoff.
        let saved_attempts = sched.attempts();
        let saved_next = sched.next_action_ms();
        sched.set_local_ip(ip1, now_ms - 5_000);
        assert_eq!(sched.attempts(), saved_attempts);
        assert_eq!(sched.next_action_ms(), saved_next);

        // trigger_refresh resets backoff immediately.
        let refresh_t = now_ms - 5_000;
        sched.trigger_refresh(refresh_t);
        assert!(sched.is_active());
        assert_eq!(sched.attempts(), 0);
        assert_eq!(sched.next_action_ms(), refresh_t);

        // Undersized buffers return None without mutating scheduler state.
        let before = sched;
        let mut tiny_header = [0u8; ETH_IPV4_UDP_HEADER_LEN];
        assert_eq!(sched.poll_tx(refresh_t, &mut tiny_header), None);
        assert_eq!(sched, before);

        let mut tiny_payload = [0u8; ETH_IPV4_UDP_HEADER_LEN + 20];
        assert_eq!(sched.poll_tx(refresh_t, &mut tiny_payload), None);
        assert_eq!(sched, before);

        // Full buffer now succeeds and schedules base interval (+1_000 ms).
        let refreshed_len = sched.poll_tx(refresh_t, &mut buf).unwrap();
        assert!(refreshed_len > ETH_IPV4_UDP_HEADER_LEN);
        assert_eq!(sched.attempts(), 1);
        assert_eq!(sched.next_action_ms(), refresh_t + 1_000);

        // IP change resets backoff and emits with the new source IP.
        let ip_change_t = refresh_t + 500;
        sched.set_local_ip(ip2, ip_change_t);
        assert_eq!(sched.local_ip(), ip2);
        assert_eq!(sched.attempts(), 0);
        assert_eq!(sched.next_action_ms(), ip_change_t);
        let len2 = sched.poll_tx(ip_change_t, &mut buf).unwrap();
        let parsed2 = parse_eth_ipv4_udp(&buf[..len2]).unwrap();
        assert_eq!(parsed2.ipv4.src_ip, ip2);

        // stop() silences queries; trigger_refresh re-activates because ip2 is valid.
        sched.stop();
        assert!(!sched.is_active());
        assert_eq!(sched.attempts(), 0);
        assert_eq!(sched.next_action_ms(), u64::MAX);
        assert_eq!(sched.poll_tx(ip_change_t + 10_000, &mut buf), None);

        sched.trigger_refresh(ip_change_t + 10_000);
        assert!(sched.is_active());
        assert!(sched.poll_tx(ip_change_t + 10_000, &mut buf).is_some());

        // set_local_ip(0.0.0.0) clears IP and silences queries even after trigger_refresh.
        sched.set_local_ip(Ipv4Addr::UNSPECIFIED, ip_change_t + 20_000);
        assert!(!sched.is_active());
        assert_eq!(sched.local_ip(), Ipv4Addr::UNSPECIFIED);
        assert_eq!(sched.next_action_ms(), u64::MAX);
        assert_eq!(sched.poll_tx(ip_change_t + 20_000, &mut buf), None);

        sched.trigger_refresh(ip_change_t + 21_000);
        assert!(!sched.is_active());
        assert_eq!(sched.next_action_ms(), u64::MAX);
        assert_eq!(sched.poll_tx(ip_change_t + 21_000, &mut buf), None);

        // Invalid service type returns None without advancing state.
        let mut bad_sched = MdnsQueryScheduler::new(mac, ip1, "invalid");
        bad_sched.set_local_ip(ip1, 5_000);
        let bad_before = bad_sched;
        assert_eq!(bad_sched.poll_tx(5_000, &mut buf), None);
        assert_eq!(bad_sched, bad_before);

        // Custom backoff bounds (500 ms base, 1_500 ms cap): 500 -> 1_000 -> 1_500 -> 1_500.
        let mut custom =
            MdnsQueryScheduler::new(mac, ip1, "_http._tcp").with_backoff_bounds(500, 1_500);
        custom.set_local_ip(ip1, 10_000);
        let mut t = 10_000u64;
        for expected_delay in [500u64, 1_000, 1_500, 1_500] {
            assert!(custom.poll_tx(t, &mut buf).is_some());
            assert_eq!(custom.next_action_ms(), t + expected_delay);
            t += expected_delay;
        }
    }
}
