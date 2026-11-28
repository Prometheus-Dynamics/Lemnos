//! Zero-allocation `#![no_std]` RFC 6762 / 6763 mDNS and DNS-SD responder codec.
//!
//! Parses incoming DNS/mDNS queries (`224.0.0.251:5353`), safely resolves RFC 1035 label
//! compression with a bounded jump guard, matches case-insensitive `A`, `PTR`, `SRV`, `TXT`, and
//! `ANY` questions (plus `_services._dns-sd._udp.local.` meta-queries), and writes authoritative
//! responses or unsolicited link-up announcements directly into caller-provided buffers with zero
//! heap allocations and zero `unsafe` code.

use crate::Ipv4Addr;
use lemnos_core::{Result, Status};

/// Standard IPv4 mDNS multicast group (`224.0.0.251`, RFC 6762 §3).
pub const MDNS_MULTICAST_IPV4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);

/// Standard UDP port for mDNS (`5353`, RFC 6762 §5.1).
pub const MDNS_PORT: u16 = 5353;

/// Default resource record TTL in seconds (`120 s`, RFC 6762 §10).
pub const MDNS_DEFAULT_TTL_SECS: u32 = 120;

/// Fixed DNS/mDNS wire header size in bytes (RFC 1035 §4.1.1).
pub const MDNS_HEADER_LEN: usize = 12;

/// DNS resource record type `A` (IPv4 host address).
pub const DNS_TYPE_A: u16 = 1;
/// DNS resource record type `PTR` (domain name pointer).
pub const DNS_TYPE_PTR: u16 = 12;
/// DNS resource record type `TXT` (text strings).
pub const DNS_TYPE_TXT: u16 = 16;
/// DNS resource record type `SRV` (service location, RFC 2782).
pub const DNS_TYPE_SRV: u16 = 33;
/// DNS query type `ANY` (`*`).
pub const DNS_TYPE_ANY: u16 = 255;

/// DNS class `IN` (Internet).
pub const DNS_CLASS_IN: u16 = 1;
/// mDNS cache-flush bit (`0x8000`, RFC 6762 §10.2) for unique records (`A`, `SRV`, `TXT`).
pub const MDNS_CLASS_CACHE_FLUSH: u16 = 0x8000;
/// DNS class `IN` with the mDNS cache-flush bit set (`0x8001`).
pub const MDNS_CLASS_IN_FLUSH: u16 = DNS_CLASS_IN | MDNS_CLASS_CACHE_FLUSH;

/// Maximum DNS label length in octets (RFC 1035 §2.3.4).
const MAX_LABEL_LEN: usize = 63;
/// Maximum total wire length of a DNS domain name (RFC 1035 §2.3.4).
const MAX_WIRE_NAME_LEN: usize = 255;
/// Maximum compression pointer jumps permitted per parsed name (loop guard).
const MAX_COMPRESSION_JUMPS: usize = 16;
/// Maximum total TXT RDATA bytes permitted in one record.
const MAX_TXT_RDATA_LEN: usize = 1024;
/// Maximum label slices stored while matching a query name (`_services._dns-sd._udp.local.` = 4).
const MAX_MATCH_LABELS: usize = 5;

/// DNS response flags: `QR = 1` (response) and `AA = 1` (authoritative answer).
const MDNS_RESPONSE_FLAGS: u16 = 0x8400;

/// Board-agnostic mDNS host and DNS-SD service advertisement configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MdnsServiceConfig<'a> {
    /// Single-label host name without `.local` suffix (for example `"node-a1b2c3"`).
    pub hostname: &'a str,
    /// Two-label DNS-SD service type without `.local` suffix (for example `"_http._tcp"`).
    pub service_type: &'a str,
    /// Service port advertised in the `SRV` record (must be non-zero).
    pub port: u16,
    /// IPv4 address advertised in the `A` record (must not be `0.0.0.0`).
    pub ipv4: Ipv4Addr,
    /// Optional DNS-SD `TXT` `"key=value"` entries (each `1..=255` bytes).
    ///
    /// When empty, an RFC 6763 §6.1 empty TXT record (`[0x00]`) is emitted.
    pub txt: &'a [&'a str],
    /// Resource record TTL in seconds (must be non-zero).
    pub ttl_secs: u32,
}

impl<'a> MdnsServiceConfig<'a> {
    /// Creates a service configuration with empty TXT entries and [`MDNS_DEFAULT_TTL_SECS`].
    pub const fn new(hostname: &'a str, service_type: &'a str, port: u16, ipv4: Ipv4Addr) -> Self {
        Self {
            hostname,
            service_type,
            port,
            ipv4,
            txt: &[],
            ttl_secs: MDNS_DEFAULT_TTL_SECS,
        }
    }

    /// Attaches DNS-SD `TXT` key-value entries.
    pub const fn with_txt(mut self, txt: &'a [&'a str]) -> Self {
        self.txt = txt;
        self
    }

    /// Overrides the resource record TTL in seconds.
    pub const fn with_ttl(mut self, ttl_secs: u32) -> Self {
        self.ttl_secs = ttl_secs;
        self
    }

    /// Validates host name, service type labels, port, IPv4 address, TTL, and TXT entries.
    ///
    /// Rejects invalid inputs with `Err(Status::INVALID_ARGUMENT)`.
    pub const fn validate(self) -> Result<Self> {
        if !is_valid_host_label(self.hostname.as_bytes()) {
            return Err(Status::INVALID_ARGUMENT);
        }
        if parse_service_type_labels(self.service_type.as_bytes()).is_none() {
            return Err(Status::INVALID_ARGUMENT);
        }
        if self.port == 0 || self.ipv4.is_unspecified() || self.ttl_secs == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mut total_txt = 0usize;
        let mut i = 0usize;
        while i < self.txt.len() {
            let entry_len = self.txt[i].len();
            if entry_len == 0 || entry_len > 255 {
                return Err(Status::INVALID_ARGUMENT);
            }
            total_txt += 1 + entry_len;
            if total_txt > MAX_TXT_RDATA_LEN {
                return Err(Status::INVALID_ARGUMENT);
            }
            i += 1;
        }
        Ok(self)
    }
}

/// Parses an incoming mDNS query packet and writes an authoritative response into `out`.
///
/// - Returns `Ok(Some(len))` when one or more questions matched `cfg` and a response of `len`
///   bytes was written to `out`.
/// - Returns `Ok(None)` when `packet` is a valid mDNS response (`QR = 1`), has a non-zero opcode,
///   contains zero questions, or has no questions matching `cfg`.
/// - Returns `Err(Status::INVALID_ARGUMENT)` for invalid `cfg` or malformed/truncated packets
///   (including header `< 12` bytes, truncated questions, oversized labels, invalid compression
///   tags, out-of-bounds compression pointers, or compression pointer loops).
/// - Returns `Err(Status::BUFFER_TOO_SMALL)` when `out` cannot hold the encoded response.
pub fn handle_mdns_query(
    cfg: &MdnsServiceConfig<'_>,
    packet: &[u8],
    out: &mut [u8],
) -> Result<Option<usize>> {
    cfg.validate()?;
    let (svc_label, proto_label) =
        parse_service_type_labels(cfg.service_type.as_bytes()).ok_or(Status::INVALID_ARGUMENT)?;

    if packet.len() < MDNS_HEADER_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }

    let query_id = u16::from_be_bytes([packet[0], packet[1]]);
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    let is_response = (flags & 0x8000) != 0;
    let opcode = (flags >> 11) & 0x0F;
    if is_response || opcode != 0 {
        return Ok(None);
    }

    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    if qdcount == 0 {
        return Ok(None);
    }

    let host_bytes = cfg.hostname.as_bytes();
    let mut ans_meta_ptr = false;
    let mut ans_ptr = false;
    let mut ans_srv = false;
    let mut ans_txt = false;
    let mut ans_a = false;
    let mut add_srv = false;
    let mut add_txt = false;
    let mut add_a = false;

    let mut pos = MDNS_HEADER_LEN;
    for _ in 0..qdcount {
        let (name, next_pos) = parse_dns_name(packet, pos)?;
        let q_end = next_pos.checked_add(4).ok_or(Status::INVALID_ARGUMENT)?;
        if q_end > packet.len() {
            return Err(Status::INVALID_ARGUMENT);
        }
        let qtype = u16::from_be_bytes([packet[next_pos], packet[next_pos + 1]]);
        let qclass = u16::from_be_bytes([packet[next_pos + 2], packet[next_pos + 3]]) & 0x7FFF;
        pos = q_end;

        if qclass != DNS_CLASS_IN && qclass != DNS_TYPE_ANY {
            continue;
        }
        if name.overflow {
            continue;
        }

        if name.matches_2(host_bytes, b"local") {
            if qtype == DNS_TYPE_A || qtype == DNS_TYPE_ANY {
                ans_a = true;
            }
        } else if name.matches_3(svc_label, proto_label, b"local") {
            if qtype == DNS_TYPE_PTR || qtype == DNS_TYPE_ANY {
                ans_ptr = true;
                add_srv = true;
                add_txt = true;
                add_a = true;
            }
        } else if name.matches_4(host_bytes, svc_label, proto_label, b"local") {
            match qtype {
                DNS_TYPE_SRV => {
                    ans_srv = true;
                    add_a = true;
                }
                DNS_TYPE_TXT => {
                    ans_txt = true;
                }
                DNS_TYPE_ANY => {
                    ans_srv = true;
                    ans_txt = true;
                    add_a = true;
                }
                _ => {}
            }
        } else if name.matches_4(b"_services", b"_dns-sd", b"_udp", b"local")
            && (qtype == DNS_TYPE_PTR || qtype == DNS_TYPE_ANY)
        {
            ans_meta_ptr = true;
        }
    }

    if !ans_meta_ptr && !ans_ptr && !ans_srv && !ans_txt && !ans_a {
        return Ok(None);
    }

    // Deduplicate additional records that are already included in the answer section.
    if ans_srv {
        add_srv = false;
    }
    if ans_txt {
        add_txt = false;
    }
    if ans_a {
        add_a = false;
    }

    let ancount = u16::from(ans_meta_ptr)
        + u16::from(ans_ptr)
        + u16::from(ans_srv)
        + u16::from(ans_txt)
        + u16::from(ans_a);
    let arcount = u16::from(add_srv) + u16::from(add_txt) + u16::from(add_a);

    let mut w = Writer::new(out);
    write_header(
        &mut w,
        query_id,
        MDNS_RESPONSE_FLAGS,
        0,
        ancount,
        0,
        arcount,
    )?;

    if ans_meta_ptr {
        write_meta_ptr_record(&mut w, svc_label, proto_label, cfg.ttl_secs)?;
    }
    if ans_ptr {
        write_ptr_record(&mut w, host_bytes, svc_label, proto_label, cfg.ttl_secs)?;
    }
    if ans_srv {
        write_srv_record(
            &mut w,
            host_bytes,
            svc_label,
            proto_label,
            cfg.port,
            cfg.ttl_secs,
        )?;
    }
    if ans_txt {
        write_txt_record(
            &mut w,
            host_bytes,
            svc_label,
            proto_label,
            cfg.txt,
            cfg.ttl_secs,
        )?;
    }
    if ans_a {
        write_a_record(&mut w, host_bytes, cfg.ipv4, cfg.ttl_secs)?;
    }

    if add_srv {
        write_srv_record(
            &mut w,
            host_bytes,
            svc_label,
            proto_label,
            cfg.port,
            cfg.ttl_secs,
        )?;
    }
    if add_txt {
        write_txt_record(
            &mut w,
            host_bytes,
            svc_label,
            proto_label,
            cfg.txt,
            cfg.ttl_secs,
        )?;
    }
    if add_a {
        write_a_record(&mut w, host_bytes, cfg.ipv4, cfg.ttl_secs)?;
    }

    Ok(Some(w.len()))
}

/// Builds an unsolicited gratuitous mDNS announcement (`PTR` + `SRV` + `TXT` + `A`) directly into
/// `out` for transmission to `224.0.0.251:5353` on link-up (RFC 6762 §8.3).
///
/// Returns the exact number of bytes written, `Err(Status::INVALID_ARGUMENT)` if `cfg` is invalid,
/// or `Err(Status::BUFFER_TOO_SMALL)` if `out` cannot hold the packet.
pub fn build_mdns_announcement(cfg: &MdnsServiceConfig<'_>, out: &mut [u8]) -> Result<usize> {
    cfg.validate()?;
    let (svc_label, proto_label) =
        parse_service_type_labels(cfg.service_type.as_bytes()).ok_or(Status::INVALID_ARGUMENT)?;
    let host_bytes = cfg.hostname.as_bytes();

    let mut w = Writer::new(out);
    write_header(&mut w, 0, MDNS_RESPONSE_FLAGS, 0, 4, 0, 0)?;
    write_ptr_record(&mut w, host_bytes, svc_label, proto_label, cfg.ttl_secs)?;
    write_srv_record(
        &mut w,
        host_bytes,
        svc_label,
        proto_label,
        cfg.port,
        cfg.ttl_secs,
    )?;
    write_txt_record(
        &mut w,
        host_bytes,
        svc_label,
        proto_label,
        cfg.txt,
        cfg.ttl_secs,
    )?;
    write_a_record(&mut w, host_bytes, cfg.ipv4, cfg.ttl_secs)?;
    Ok(w.len())
}

struct ParsedName<'a> {
    labels: [&'a [u8]; MAX_MATCH_LABELS],
    count: usize,
    overflow: bool,
}

impl<'a> ParsedName<'a> {
    const fn empty() -> Self {
        Self {
            labels: [&[]; MAX_MATCH_LABELS],
            count: 0,
            overflow: false,
        }
    }

    fn matches_2(&self, l0: &[u8], l1: &[u8]) -> bool {
        !self.overflow
            && self.count == 2
            && eq_ascii_ignore_case(self.labels[0], l0)
            && eq_ascii_ignore_case(self.labels[1], l1)
    }

    fn matches_3(&self, l0: &[u8], l1: &[u8], l2: &[u8]) -> bool {
        !self.overflow
            && self.count == 3
            && eq_ascii_ignore_case(self.labels[0], l0)
            && eq_ascii_ignore_case(self.labels[1], l1)
            && eq_ascii_ignore_case(self.labels[2], l2)
    }

    fn matches_4(&self, l0: &[u8], l1: &[u8], l2: &[u8], l3: &[u8]) -> bool {
        !self.overflow
            && self.count == 4
            && eq_ascii_ignore_case(self.labels[0], l0)
            && eq_ascii_ignore_case(self.labels[1], l1)
            && eq_ascii_ignore_case(self.labels[2], l2)
            && eq_ascii_ignore_case(self.labels[3], l3)
    }
}

fn parse_dns_name<'a>(packet: &'a [u8], start: usize) -> Result<(ParsedName<'a>, usize)> {
    let mut name = ParsedName::empty();
    let mut cur = start;
    let mut next_pos = start;
    let mut jumped = false;
    let mut jumps = 0usize;
    let mut wire_len = 0usize;

    loop {
        if cur >= packet.len() {
            return Err(Status::INVALID_ARGUMENT);
        }
        let tag = packet[cur];
        if tag == 0 {
            wire_len += 1;
            if wire_len > MAX_WIRE_NAME_LEN {
                return Err(Status::INVALID_ARGUMENT);
            }
            if !jumped {
                next_pos = cur + 1;
            }
            return Ok((name, next_pos));
        }

        let tag_bits = tag & 0xC0;
        if tag_bits == 0xC0 {
            let ptr_lo_idx = cur.checked_add(1).ok_or(Status::INVALID_ARGUMENT)?;
            if ptr_lo_idx >= packet.len() {
                return Err(Status::INVALID_ARGUMENT);
            }
            let target = (((tag & 0x3F) as usize) << 8) | (packet[ptr_lo_idx] as usize);
            if target >= packet.len() {
                return Err(Status::INVALID_ARGUMENT);
            }
            if !jumped {
                next_pos = cur + 2;
                jumped = true;
            }
            jumps += 1;
            if jumps > MAX_COMPRESSION_JUMPS {
                return Err(Status::INVALID_ARGUMENT);
            }
            cur = target;
            continue;
        }
        if tag_bits != 0 {
            return Err(Status::INVALID_ARGUMENT);
        }

        let len = tag as usize;
        let label_start = cur.checked_add(1).ok_or(Status::INVALID_ARGUMENT)?;
        let label_end = label_start
            .checked_add(len)
            .ok_or(Status::INVALID_ARGUMENT)?;
        if label_end > packet.len() {
            return Err(Status::INVALID_ARGUMENT);
        }
        wire_len += 1 + len;
        if wire_len > MAX_WIRE_NAME_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }

        if name.count < MAX_MATCH_LABELS {
            name.labels[name.count] = &packet[label_start..label_end];
            name.count += 1;
        } else {
            name.overflow = true;
        }
        cur = label_end;
    }
}

fn eq_ascii_ignore_case(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if !a[i].eq_ignore_ascii_case(&b[i]) {
            return false;
        }
        i += 1;
    }
    true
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

/// Splits a two-label service type like `b"_http._tcp"` into `(b"_http", b"_tcp")`.
const fn parse_service_type_labels(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut dot_pos: Option<usize> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'.' {
            if dot_pos.is_some() {
                return None;
            }
            dot_pos = Some(i);
        }
        i += 1;
    }
    let Some(dot) = dot_pos else {
        return None;
    };
    let (first, rest) = bytes.split_at(dot);
    let (_, second) = rest.split_at(1);
    if !is_valid_service_label(first) || !is_valid_service_label(second) {
        return None;
    }
    Some((first, second))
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

fn wire_name_len(labels: &[&[u8]]) -> usize {
    let mut total = 1usize; // root 0x00 terminator
    for label in labels {
        total += 1 + label.len();
    }
    total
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

fn write_meta_ptr_record(
    w: &mut Writer<'_>,
    svc: &[u8],
    proto: &[u8],
    ttl_secs: u32,
) -> Result<()> {
    let target = [svc, proto, b"local"];
    let rdlen = wire_name_len(&target) as u16;
    w.write_name(&[b"_services", b"_dns-sd", b"_udp", b"local"])?;
    w.write_u16(DNS_TYPE_PTR)?;
    w.write_u16(DNS_CLASS_IN)?;
    w.write_u32(ttl_secs)?;
    w.write_u16(rdlen)?;
    w.write_name(&target)
}

fn write_ptr_record(
    w: &mut Writer<'_>,
    host: &[u8],
    svc: &[u8],
    proto: &[u8],
    ttl_secs: u32,
) -> Result<()> {
    let target = [host, svc, proto, b"local"];
    let rdlen = wire_name_len(&target) as u16;
    w.write_name(&[svc, proto, b"local"])?;
    w.write_u16(DNS_TYPE_PTR)?;
    w.write_u16(DNS_CLASS_IN)?;
    w.write_u32(ttl_secs)?;
    w.write_u16(rdlen)?;
    w.write_name(&target)
}

fn write_srv_record(
    w: &mut Writer<'_>,
    host: &[u8],
    svc: &[u8],
    proto: &[u8],
    port: u16,
    ttl_secs: u32,
) -> Result<()> {
    let target = [host, b"local"];
    let rdlen = (6 + wire_name_len(&target)) as u16;
    w.write_name(&[host, svc, proto, b"local"])?;
    w.write_u16(DNS_TYPE_SRV)?;
    w.write_u16(MDNS_CLASS_IN_FLUSH)?;
    w.write_u32(ttl_secs)?;
    w.write_u16(rdlen)?;
    w.write_u16(0)?; // priority
    w.write_u16(0)?; // weight
    w.write_u16(port)?;
    w.write_name(&target)
}

fn write_txt_record(
    w: &mut Writer<'_>,
    host: &[u8],
    svc: &[u8],
    proto: &[u8],
    txt: &[&str],
    ttl_secs: u32,
) -> Result<()> {
    let rdlen: usize = if txt.is_empty() {
        1
    } else {
        let mut total = 0usize;
        for entry in txt {
            total += 1 + entry.len();
        }
        total
    };
    w.write_name(&[host, svc, proto, b"local"])?;
    w.write_u16(DNS_TYPE_TXT)?;
    w.write_u16(MDNS_CLASS_IN_FLUSH)?;
    w.write_u32(ttl_secs)?;
    w.write_u16(rdlen as u16)?;
    if txt.is_empty() {
        w.write_u8(0)?;
    } else {
        for entry in txt {
            w.write_u8(entry.len() as u8)?;
            w.write_bytes(entry.as_bytes())?;
        }
    }
    Ok(())
}

fn write_a_record(w: &mut Writer<'_>, host: &[u8], ipv4: Ipv4Addr, ttl_secs: u32) -> Result<()> {
    w.write_name(&[host, b"local"])?;
    w.write_u16(DNS_TYPE_A)?;
    w.write_u16(MDNS_CLASS_IN_FLUSH)?;
    w.write_u32(ttl_secs)?;
    w.write_u16(4)?;
    w.write_bytes(&ipv4.octets())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_query(id: u16, labels: &[&[u8]], qtype: u16, qclass: u16, out: &mut [u8]) -> usize {
        let mut w = Writer::new(out);
        write_header(&mut w, id, 0x0000, 1, 0, 0, 0).unwrap();
        w.write_name(labels).unwrap();
        w.write_u16(qtype).unwrap();
        w.write_u16(qclass).unwrap();
        w.len()
    }

    fn read_u16(buf: &[u8], off: usize) -> u16 {
        u16::from_be_bytes([buf[off], buf[off + 1]])
    }

    fn read_u32(buf: &[u8], off: usize) -> u32 {
        u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
    }

    #[test]
    fn constants_and_config_validation() {
        assert_eq!(MDNS_MULTICAST_IPV4, Ipv4Addr::new(224, 0, 0, 251));
        assert_eq!(MDNS_PORT, 5353);
        assert_eq!(MDNS_DEFAULT_TTL_SECS, 120);

        const VALID: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-a1b2c3", "_http._tcp", 80, Ipv4Addr::new(10, 42, 7, 1))
                .with_txt(&["path=/", "ver=1"])
                .with_ttl(60);
        let valid = VALID;
        assert_eq!(valid.validate(), Ok(valid));

        // Invalid hostnames
        assert_eq!(
            MdnsServiceConfig::new("", "_http._tcp", 80, Ipv4Addr::new(10, 0, 0, 1)).validate(),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            MdnsServiceConfig::new("-bad", "_http._tcp", 80, Ipv4Addr::new(10, 0, 0, 1)).validate(),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            MdnsServiceConfig::new("bad-", "_http._tcp", 80, Ipv4Addr::new(10, 0, 0, 1)).validate(),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            MdnsServiceConfig::new("a.b", "_http._tcp", 80, Ipv4Addr::new(10, 0, 0, 1)).validate(),
            Err(Status::INVALID_ARGUMENT)
        );
        let too_long = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert_eq!(too_long.len(), 64);
        assert_eq!(
            MdnsServiceConfig::new(too_long, "_http._tcp", 80, Ipv4Addr::new(10, 0, 0, 1))
                .validate(),
            Err(Status::INVALID_ARGUMENT)
        );

        // Invalid service_type, port, ipv4, ttl, txt
        assert_eq!(
            MdnsServiceConfig::new("node-1", "_http", 80, Ipv4Addr::new(10, 0, 0, 1)).validate(),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            MdnsServiceConfig::new("node-1", "_http._tcp.local", 80, Ipv4Addr::new(10, 0, 0, 1))
                .validate(),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            MdnsServiceConfig::new("node-1", "_http._tcp", 0, Ipv4Addr::new(10, 0, 0, 1))
                .validate(),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            MdnsServiceConfig::new("node-1", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED).validate(),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            MdnsServiceConfig::new("node-1", "_http._tcp", 80, Ipv4Addr::new(10, 0, 0, 1))
                .with_ttl(0)
                .validate(),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            MdnsServiceConfig::new("node-1", "_http._tcp", 80, Ipv4Addr::new(10, 0, 0, 1))
                .with_txt(&[""])
                .validate(),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn answers_case_insensitive_a_query_with_flush_bit() {
        let cfg = MdnsServiceConfig::new(
            "node-a1b2c3",
            "_http._tcp",
            80,
            Ipv4Addr::new(10, 42, 19, 1),
        );
        let mut qbuf = [0u8; 128];
        let qlen = build_query(
            0,
            &[b"NODE-A1B2C3", b"LOCAL"],
            DNS_TYPE_A,
            DNS_CLASS_IN | 0x8000, // QU bit set
            &mut qbuf,
        );

        let mut resp = [0u8; 256];
        let rlen = handle_mdns_query(&cfg, &qbuf[..qlen], &mut resp)
            .unwrap()
            .expect("expected A response");
        assert_eq!(read_u16(&resp, 0), 0);
        assert_eq!(read_u16(&resp, 2), MDNS_RESPONSE_FLAGS);
        assert_eq!(read_u16(&resp, 4), 0); // QDCOUNT
        assert_eq!(read_u16(&resp, 6), 1); // ANCOUNT
        assert_eq!(read_u16(&resp, 8), 0); // NSCOUNT
        assert_eq!(read_u16(&resp, 10), 0); // ARCOUNT

        let (name, off) = parse_dns_name(&resp[..rlen], MDNS_HEADER_LEN).unwrap();
        assert!(name.matches_2(b"node-a1b2c3", b"local"));
        assert_eq!(read_u16(&resp, off), DNS_TYPE_A);
        assert_eq!(read_u16(&resp, off + 2), MDNS_CLASS_IN_FLUSH);
        assert_eq!(read_u32(&resp, off + 4), MDNS_DEFAULT_TTL_SECS);
        assert_eq!(read_u16(&resp, off + 8), 4);
        assert_eq!(&resp[off + 10..off + 14], &[10, 42, 19, 1]);
        assert_eq!(off + 14, rlen);
    }

    #[test]
    fn answers_ptr_srv_txt_any_and_meta_queries() {
        let cfg = MdnsServiceConfig::new(
            "cam-010203",
            "_http._tcp",
            8080,
            Ipv4Addr::new(10, 42, 5, 1),
        )
        .with_txt(&["path=/api", "proto=v1"]);

        // PTR query for _http._tcp.local. -> 1 answer (PTR) + 3 additional (SRV, TXT, A)
        let mut qbuf = [0u8; 128];
        let qlen = build_query(
            0,
            &[b"_HTTP", b"_tcp", b"local"],
            DNS_TYPE_PTR,
            DNS_CLASS_IN,
            &mut qbuf,
        );
        let mut resp = [0u8; 512];
        let rlen = handle_mdns_query(&cfg, &qbuf[..qlen], &mut resp)
            .unwrap()
            .unwrap();
        assert_eq!(read_u16(&resp, 6), 1); // ANCOUNT = PTR
        assert_eq!(read_u16(&resp, 10), 3); // ARCOUNT = SRV + TXT + A

        // First record is PTR with shared class IN (no cache-flush bit)
        let (ptr_name, mut off) = parse_dns_name(&resp[..rlen], MDNS_HEADER_LEN).unwrap();
        assert!(ptr_name.matches_3(b"_http", b"_tcp", b"local"));
        assert_eq!(read_u16(&resp, off), DNS_TYPE_PTR);
        assert_eq!(read_u16(&resp, off + 2), DNS_CLASS_IN);
        let ptr_rdlen = read_u16(&resp, off + 8) as usize;
        let (target, _) = parse_dns_name(&resp[..rlen], off + 10).unwrap();
        assert!(target.matches_4(b"cam-010203", b"_http", b"_tcp", b"local"));
        off += 10 + ptr_rdlen;

        // Second record (additional) is SRV with flush bit and port 8080
        let (srv_name, srv_off) = parse_dns_name(&resp[..rlen], off).unwrap();
        assert!(srv_name.matches_4(b"cam-010203", b"_http", b"_tcp", b"local"));
        assert_eq!(read_u16(&resp, srv_off), DNS_TYPE_SRV);
        assert_eq!(read_u16(&resp, srv_off + 2), MDNS_CLASS_IN_FLUSH);
        assert_eq!(read_u16(&resp, srv_off + 14), 8080);

        // SRV query for instance -> 1 answer (SRV) + 1 additional (A)
        let qlen = build_query(
            0,
            &[b"cam-010203", b"_http", b"_tcp", b"local"],
            DNS_TYPE_SRV,
            DNS_CLASS_IN,
            &mut qbuf,
        );
        let rlen = handle_mdns_query(&cfg, &qbuf[..qlen], &mut resp)
            .unwrap()
            .unwrap();
        assert!(rlen > MDNS_HEADER_LEN);
        assert_eq!(read_u16(&resp, 6), 1);
        assert_eq!(read_u16(&resp, 10), 1);

        // TXT query for instance -> 1 answer (TXT), 0 additional
        let qlen = build_query(
            0,
            &[b"cam-010203", b"_http", b"_tcp", b"local"],
            DNS_TYPE_TXT,
            DNS_CLASS_IN,
            &mut qbuf,
        );
        let rlen = handle_mdns_query(&cfg, &qbuf[..qlen], &mut resp)
            .unwrap()
            .unwrap();
        assert_eq!(read_u16(&resp, 6), 1);
        assert_eq!(read_u16(&resp, 10), 0);
        let (_, txt_off) = parse_dns_name(&resp[..rlen], MDNS_HEADER_LEN).unwrap();
        assert_eq!(read_u16(&resp, txt_off), DNS_TYPE_TXT);
        let txt_rdlen = read_u16(&resp, txt_off + 8) as usize;
        assert_eq!(
            &resp[txt_off + 10..txt_off + 10 + txt_rdlen],
            b"\x09path=/api\x08proto=v1"
        );

        // Meta-query _services._dns-sd._udp.local. -> 1 answer (PTR -> _http._tcp.local.)
        let qlen = build_query(
            0,
            &[b"_services", b"_dns-sd", b"_udp", b"local"],
            DNS_TYPE_PTR,
            DNS_CLASS_IN,
            &mut qbuf,
        );
        let rlen = handle_mdns_query(&cfg, &qbuf[..qlen], &mut resp)
            .unwrap()
            .unwrap();
        assert_eq!(read_u16(&resp, 6), 1);
        let (_, m_off) = parse_dns_name(&resp[..rlen], MDNS_HEADER_LEN).unwrap();
        assert_eq!(read_u16(&resp, m_off), DNS_TYPE_PTR);
        let (m_target, _) = parse_dns_name(&resp[..rlen], m_off + 10).unwrap();
        assert!(m_target.matches_3(b"_http", b"_tcp", b"local"));

        // Non-matching host returns Ok(None)
        let qlen = build_query(
            0,
            &[b"other", b"local"],
            DNS_TYPE_A,
            DNS_CLASS_IN,
            &mut qbuf,
        );
        assert_eq!(handle_mdns_query(&cfg, &qbuf[..qlen], &mut resp), Ok(None));
    }

    #[test]
    fn handles_rfc1035_compression_and_rejects_loops_and_malformed_packets() {
        let cfg = MdnsServiceConfig::new("node-1", "_http._tcp", 80, Ipv4Addr::new(10, 42, 1, 1));

        // Build a 2-question packet where Q2 uses a compression pointer to Q1's ".local." suffix!
        let mut pkt = [0u8; 128];
        let mut w = Writer::new(&mut pkt);
        write_header(&mut w, 0, 0, 2, 0, 0, 0).unwrap();
        // Q1 at offset 12: "other" (6 bytes) + "local" (offset 18, 6 bytes) + 0x00 (offset 24)
        w.write_name(&[b"other", b"local"]).unwrap();
        w.write_u16(DNS_TYPE_A).unwrap();
        w.write_u16(DNS_CLASS_IN).unwrap();
        // Q2: "node-1" + pointer 0xC0 0x12 (offset 18 = "local\0")
        w.write_u8(6).unwrap();
        w.write_bytes(b"node-1").unwrap();
        w.write_u8(0xC0).unwrap();
        w.write_u8(18).unwrap();
        w.write_u16(DNS_TYPE_A).unwrap();
        w.write_u16(DNS_CLASS_IN).unwrap();
        let plen = w.len();

        let mut resp = [0u8; 256];
        let rlen = handle_mdns_query(&cfg, &pkt[..plen], &mut resp)
            .unwrap()
            .expect("compressed Q2 must match");
        assert_eq!(read_u16(&resp, 6), 1);
        assert!(rlen > MDNS_HEADER_LEN);

        // Self-referential compression pointer loop at offset 12 -> Err(INVALID_ARGUMENT)
        let mut loop_pkt = [0u8; 20];
        loop_pkt[5] = 1; // QDCOUNT = 1
        loop_pkt[12] = 0xC0;
        loop_pkt[13] = 12; // points to itself!
        assert_eq!(
            handle_mdns_query(&cfg, &loop_pkt, &mut resp),
            Err(Status::INVALID_ARGUMENT)
        );

        // Out-of-bounds compression pointer -> Err(INVALID_ARGUMENT)
        let mut oob_pkt = [0u8; 20];
        oob_pkt[5] = 1;
        oob_pkt[12] = 0xC0;
        oob_pkt[13] = 200;
        assert_eq!(
            handle_mdns_query(&cfg, &oob_pkt, &mut resp),
            Err(Status::INVALID_ARGUMENT)
        );

        // Reserved label tag bits (0x40) -> Err(INVALID_ARGUMENT)
        let mut bad_tag = [0u8; 20];
        bad_tag[5] = 1;
        bad_tag[12] = 0x41;
        assert_eq!(
            handle_mdns_query(&cfg, &bad_tag, &mut resp),
            Err(Status::INVALID_ARGUMENT)
        );

        // Truncated header (< 12 bytes) -> Err(INVALID_ARGUMENT)
        assert_eq!(
            handle_mdns_query(&cfg, &[0u8; 11], &mut resp),
            Err(Status::INVALID_ARGUMENT)
        );

        // Truncated question (missing QTYPE/QCLASS) -> Err(INVALID_ARGUMENT)
        let mut trunc_q = [0u8; 15];
        trunc_q[5] = 1;
        trunc_q[12] = 0; // root name, only 2 bytes remain
        assert_eq!(
            handle_mdns_query(&cfg, &trunc_q, &mut resp),
            Err(Status::INVALID_ARGUMENT)
        );

        // Response packet (QR = 1) is ignored cleanly -> Ok(None)
        let mut qr_pkt = [0u8; 20];
        qr_pkt[2] = 0x84;
        assert_eq!(handle_mdns_query(&cfg, &qr_pkt, &mut resp), Ok(None));

        // Too-small output buffer -> Err(BUFFER_TOO_SMALL)
        let mut tiny = [0u8; 16];
        assert_eq!(
            handle_mdns_query(&cfg, &pkt[..plen], &mut tiny),
            Err(Status::BUFFER_TOO_SMALL)
        );
    }

    #[test]
    fn builds_gratuitous_announcement_with_ptr_srv_txt_a() {
        let cfg = MdnsServiceConfig::new(
            "node-deadbe",
            "_http._tcp",
            80,
            Ipv4Addr::new(10, 42, 99, 1),
        );
        let mut buf = [0u8; 512];
        let len = build_mdns_announcement(&cfg, &mut buf).unwrap();
        assert!(len > MDNS_HEADER_LEN);
        assert_eq!(read_u16(&buf, 0), 0);
        assert_eq!(read_u16(&buf, 2), MDNS_RESPONSE_FLAGS);
        assert_eq!(read_u16(&buf, 4), 0);
        assert_eq!(read_u16(&buf, 6), 4); // PTR + SRV + TXT + A
        assert_eq!(read_u16(&buf, 8), 0);
        assert_eq!(read_u16(&buf, 10), 0);

        // Walk all 4 answer records and verify their exact types and final offset == len.
        let mut off = MDNS_HEADER_LEN;
        let expected_types = [DNS_TYPE_PTR, DNS_TYPE_SRV, DNS_TYPE_TXT, DNS_TYPE_A];
        for expected in expected_types {
            let (_, next) = parse_dns_name(&buf[..len], off).unwrap();
            assert_eq!(read_u16(&buf, next), expected);
            let rdlen = read_u16(&buf, next + 8) as usize;
            if expected == DNS_TYPE_TXT {
                // Empty TXT produces RFC 6763 single 0x00 byte
                assert_eq!(rdlen, 1);
                assert_eq!(buf[next + 10], 0);
            } else if expected == DNS_TYPE_A {
                assert_eq!(rdlen, 4);
                assert_eq!(&buf[next + 10..next + 14], &[10, 42, 99, 1]);
            }
            off = next + 10 + rdlen;
        }
        assert_eq!(off, len);

        // Too-small buffer fails closed with BUFFER_TOO_SMALL
        let mut small = [0u8; 32];
        assert_eq!(
            build_mdns_announcement(&cfg, &mut small),
            Err(Status::BUFFER_TOO_SMALL)
        );
    }
}
