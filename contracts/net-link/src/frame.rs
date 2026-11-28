//! Zero-allocation `#![no_std]` Ethernet II, RFC 791 IPv4, and RFC 768 UDP raw-frame codec.
//!
//! Parses and encodes 14-byte Ethernet II headers, 20-byte IPv4 headers (with RFC 1071 header
//! checksum verification and generation), 8-byte UDP headers (with RFC 768 IPv4 pseudo-header
//! checksum verification and generation), and Ethernet-framed ARP and IPv4 packets without heap
//! allocation, floating-point math, 64-bit division, or `unsafe` code.

use crate::icmp::{internet_checksum, verify_internet_checksum};
use crate::link_local::{ARP_PACKET_LEN, ArpPacket, ETHERTYPE_ARP};
use crate::{Ipv4Addr, MacAddr};
use lemnos_core::{Result, Status};

/// Fixed length in bytes of an Ethernet II frame header (destination MAC, source MAC, EtherType).
pub const ETHERNET_HEADER_LEN: usize = 14;

/// IEEE 802 EtherType for Internet Protocol version 4 (`0x0800`).
pub const ETHERTYPE_IPV4: u16 = 0x0800;

/// Minimum length in bytes of an RFC 791 IPv4 header without options (`IHL = 5`).
pub const IPV4_MIN_HEADER_LEN: usize = 20;

/// Default IPv4 Time-To-Live hop limit (`64`, RFC 1700).
pub const IPV4_DEFAULT_TTL: u8 = 64;

/// IPv4 protocol number for User Datagram Protocol (`17`, IANA / RFC 768).
pub const IP_PROTO_UDP: u8 = 17;

/// Fixed length in bytes of an RFC 768 UDP header.
pub const UDP_HEADER_LEN: usize = 8;

/// Combined wire length in bytes of Ethernet II, minimum IPv4, and UDP headers (`42`).
pub const ETH_IPV4_UDP_HEADER_LEN: usize =
    ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + UDP_HEADER_LEN;

/// IPv4 flags word with Don't Fragment (`DF`) set and fragment offset zero (`0x4000`).
const IPV4_FLAGS_DF: u16 = 0x4000;

/// Maps an IPv4 multicast address (`224.0.0.0/4`) to its RFC 1112 §6.4 Ethernet multicast MAC.
///
/// Returns `Some(01:00:5e:<b1 & 0x7f>:<b2>:<b3>)` when `(b0 & 0xF0) == 0xE0`, and `None`
/// otherwise.
pub const fn multicast_mac_for_ipv4(addr: Ipv4Addr) -> Option<MacAddr> {
    let b = addr.octets();
    if (b[0] & 0xF0) == 0xE0 {
        Some(MacAddr([0x01, 0x00, 0x5E, b[1] & 0x7F, b[2], b[3]]))
    } else {
        None
    }
}

/// Parsed 14-byte Ethernet II frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EthernetHeader {
    /// Destination IEEE 802 MAC address.
    pub dst_mac: MacAddr,
    /// Source IEEE 802 MAC address.
    pub src_mac: MacAddr,
    /// Big-endian 16-bit EtherType field (for example [`ETHERTYPE_IPV4`] or [`ETHERTYPE_ARP`]).
    pub ethertype: u16,
}

impl EthernetHeader {
    /// Parses a 14-byte Ethernet II header from `frame` and returns `(header, payload)`.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` when `frame.len() < ETHERNET_HEADER_LEN`.
    pub fn parse(frame: &[u8]) -> Result<(Self, &[u8])> {
        if frame.len() < ETHERNET_HEADER_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        let header = Self {
            dst_mac: MacAddr::new([frame[0], frame[1], frame[2], frame[3], frame[4], frame[5]]),
            src_mac: MacAddr::new([frame[6], frame[7], frame[8], frame[9], frame[10], frame[11]]),
            ethertype: u16::from_be_bytes([frame[12], frame[13]]),
        };
        Ok((header, &frame[ETHERNET_HEADER_LEN..]))
    }

    /// Encodes this Ethernet II header into the first 14 bytes of `out`.
    ///
    /// Returns `Ok(ETHERNET_HEADER_LEN)` on success, or `Err(Status::BUFFER_TOO_SMALL)` when
    /// `out.len() < ETHERNET_HEADER_LEN`.
    pub fn encode(&self, out: &mut [u8]) -> Result<usize> {
        if out.len() < ETHERNET_HEADER_LEN {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        out[0..6].copy_from_slice(&self.dst_mac.octets());
        out[6..12].copy_from_slice(&self.src_mac.octets());
        out[12..14].copy_from_slice(&self.ethertype.to_be_bytes());
        Ok(ETHERNET_HEADER_LEN)
    }
}

/// Parsed RFC 791 IPv4 header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Ipv4Header {
    /// Differentiated Services Code Point and Explicit Congestion Notification octet.
    pub dscp_ecn: u8,
    /// Total IPv4 packet length in bytes (header plus payload).
    pub total_len: u16,
    /// Datagram identification field.
    pub identification: u16,
    /// Combined 3-bit flags and 13-bit fragment offset field.
    pub flags_frag_offset: u16,
    /// Time-To-Live hop limit.
    pub ttl: u8,
    /// Encapsulated upper-layer protocol number (for example [`IP_PROTO_UDP`]).
    pub protocol: u8,
    /// RFC 1071 IPv4 header checksum as parsed from the wire (`0` prior to encoding).
    pub header_checksum: u16,
    /// Source IPv4 address.
    pub src_ip: Ipv4Addr,
    /// Destination IPv4 address.
    pub dst_ip: Ipv4Addr,
    /// Parsed IPv4 header length in bytes (`IHL * 4`, at least [`IPV4_MIN_HEADER_LEN`]).
    pub header_len: usize,
}

impl Ipv4Header {
    /// Constructs a 20-byte IPv4 header for `payload_len` bytes of upper-layer payload.
    ///
    /// Sets `ttl` to [`IPV4_DEFAULT_TTL`], `flags_frag_offset` to `0x4000` (DF), `header_len` to
    /// [`IPV4_MIN_HEADER_LEN`], and `header_checksum` to `0`. Returns
    /// `Err(Status::INVALID_ARGUMENT)` when `IPV4_MIN_HEADER_LEN + payload_len` exceeds
    /// `u16::MAX`.
    pub const fn new(
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        protocol: u8,
        payload_len: u16,
    ) -> Result<Self> {
        let Some(total_len) = (IPV4_MIN_HEADER_LEN as u16).checked_add(payload_len) else {
            return Err(Status::INVALID_ARGUMENT);
        };
        Ok(Self {
            dscp_ecn: 0,
            total_len,
            identification: 0,
            flags_frag_offset: IPV4_FLAGS_DF,
            ttl: IPV4_DEFAULT_TTL,
            protocol,
            header_checksum: 0,
            src_ip,
            dst_ip,
            header_len: IPV4_MIN_HEADER_LEN,
        })
    }

    /// Parses and validates an untrusted RFC 791 IPv4 packet and returns `(header, payload)`.
    ///
    /// Rejects truncated packets, non-IPv4 versions, invalid header lengths (`IHL < 5` or past
    /// packet bounds), inconsistent `total_len`, and invalid RFC 1071 header checksums with
    /// `Err(Status::INVALID_ARGUMENT)`. Trims any trailing Ethernet padding beyond `total_len`.
    pub fn parse(packet: &[u8]) -> Result<(Self, &[u8])> {
        if packet.len() < IPV4_MIN_HEADER_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        if (packet[0] >> 4) != 4 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let ihl_bytes = ((packet[0] & 0x0F) as usize) * 4;
        if ihl_bytes < IPV4_MIN_HEADER_LEN || ihl_bytes > packet.len() {
            return Err(Status::INVALID_ARGUMENT);
        }
        let total_len_u16 = u16::from_be_bytes([packet[2], packet[3]]);
        let total_len = total_len_u16 as usize;
        if total_len < ihl_bytes || total_len > packet.len() {
            return Err(Status::INVALID_ARGUMENT);
        }
        if !verify_internet_checksum(&packet[..ihl_bytes]) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let header = Self {
            dscp_ecn: packet[1],
            total_len: total_len_u16,
            identification: u16::from_be_bytes([packet[4], packet[5]]),
            flags_frag_offset: u16::from_be_bytes([packet[6], packet[7]]),
            ttl: packet[8],
            protocol: packet[9],
            header_checksum: u16::from_be_bytes([packet[10], packet[11]]),
            src_ip: Ipv4Addr::new(packet[12], packet[13], packet[14], packet[15]),
            dst_ip: Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]),
            header_len: ihl_bytes,
        };
        Ok((header, &packet[ihl_bytes..total_len]))
    }

    /// Encodes a 20-byte IPv4 header (`version = 4`, `IHL = 5`) with an RFC 1071 checksum into
    /// `out`.
    ///
    /// Returns `Ok(IPV4_MIN_HEADER_LEN)` on success, `Err(Status::INVALID_ARGUMENT)` when
    /// `self.total_len < IPV4_MIN_HEADER_LEN`, or `Err(Status::BUFFER_TOO_SMALL)` when
    /// `out.len() < IPV4_MIN_HEADER_LEN`.
    pub fn encode(&self, out: &mut [u8]) -> Result<usize> {
        if (self.total_len as usize) < IPV4_MIN_HEADER_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        if out.len() < IPV4_MIN_HEADER_LEN {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        out[0] = 0x45;
        out[1] = self.dscp_ecn;
        out[2..4].copy_from_slice(&self.total_len.to_be_bytes());
        out[4..6].copy_from_slice(&self.identification.to_be_bytes());
        out[6..8].copy_from_slice(&self.flags_frag_offset.to_be_bytes());
        out[8] = self.ttl;
        out[9] = self.protocol;
        out[10] = 0;
        out[11] = 0;
        out[12..16].copy_from_slice(&self.src_ip.octets());
        out[16..20].copy_from_slice(&self.dst_ip.octets());
        let csum = internet_checksum(&out[..IPV4_MIN_HEADER_LEN]).to_be_bytes();
        out[10] = csum[0];
        out[11] = csum[1];
        Ok(IPV4_MIN_HEADER_LEN)
    }
}

/// Parsed 8-byte RFC 768 UDP header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UdpHeader {
    /// Source UDP port.
    pub src_port: u16,
    /// Destination UDP port.
    pub dst_port: u16,
    /// Total UDP segment length in bytes (header plus payload).
    pub length: u16,
    /// UDP checksum as carried on the wire (`0` means no checksum was computed).
    pub checksum: u16,
}

/// Computes the raw RFC 1071 one's-complement checksum over the IPv4 UDP pseudo-header and
/// `udp_segment` without the RFC 768 `0x0000 -> 0xFFFF` remapping.
const fn ipv4_udp_checksum_raw(src_ip: Ipv4Addr, dst_ip: Ipv4Addr, udp_segment: &[u8]) -> u16 {
    let s = src_ip.octets();
    let d = dst_ip.octets();
    let udp_len = udp_segment.len() as u16;

    let mut sum: u32 = 0;
    sum += u16::from_be_bytes([s[0], s[1]]) as u32;
    sum += u16::from_be_bytes([s[2], s[3]]) as u32;
    sum += u16::from_be_bytes([d[0], d[1]]) as u32;
    sum += u16::from_be_bytes([d[2], d[3]]) as u32;
    sum += IP_PROTO_UDP as u32;
    sum += udp_len as u32;

    let mut i = 0;
    while i + 1 < udp_segment.len() {
        let word = u16::from_be_bytes([udp_segment[i], udp_segment[i + 1]]) as u32;
        sum += word;
        if sum >= 0xFFFF_0000 {
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        i += 2;
    }
    if i < udp_segment.len() {
        let word = u16::from_be_bytes([udp_segment[i], 0]) as u32;
        sum += word;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

/// Computes the RFC 768 / RFC 1071 IPv4 UDP checksum over the IPv4 pseudo-header and
/// `udp_segment`.
///
/// Sums the IPv4 pseudo-header (`src_ip`, `dst_ip`, `[0, 17]`, `udp_len`) with `udp_segment`
/// using one's-complement arithmetic. Per RFC 768, a computed checksum of `0x0000` is returned as
/// `0xFFFF`.
pub const fn ipv4_udp_checksum(src_ip: Ipv4Addr, dst_ip: Ipv4Addr, udp_segment: &[u8]) -> u16 {
    let csum = ipv4_udp_checksum_raw(src_ip, dst_ip, udp_segment);
    if csum == 0 { 0xFFFF } else { csum }
}

/// Parses and validates an untrusted RFC 768 UDP segment carried in an IPv4 packet.
///
/// Rejects truncated segments, inconsistent UDP lengths (`length < 8` or `length > segment.len()`),
/// and invalid non-zero UDP checksums with `Err(Status::INVALID_ARGUMENT)`. Per RFC 768, a wire
/// checksum of `0` indicates no checksum was computed and is accepted.
pub fn parse_udp_ipv4(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    segment: &[u8],
) -> Result<(UdpHeader, &[u8])> {
    if segment.len() < UDP_HEADER_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    let src_port = u16::from_be_bytes([segment[0], segment[1]]);
    let dst_port = u16::from_be_bytes([segment[2], segment[3]]);
    let length_u16 = u16::from_be_bytes([segment[4], segment[5]]);
    let checksum = u16::from_be_bytes([segment[6], segment[7]]);
    let length = length_u16 as usize;
    if length < UDP_HEADER_LEN || length > segment.len() {
        return Err(Status::INVALID_ARGUMENT);
    }
    if checksum != 0 && ipv4_udp_checksum_raw(src_ip, dst_ip, &segment[..length]) != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    let header = UdpHeader {
        src_port,
        dst_port,
        length: length_u16,
        checksum,
    };
    Ok((header, &segment[UDP_HEADER_LEN..length]))
}

/// Encodes an RFC 768 UDP header and `payload` into `out` with an RFC 768 IPv4 checksum.
///
/// Returns `Ok(UDP_HEADER_LEN + payload.len())` on success, `Err(Status::INVALID_ARGUMENT)` when
/// `UDP_HEADER_LEN + payload.len()` exceeds `u16::MAX`, or `Err(Status::BUFFER_TOO_SMALL)` when
/// `out.len() < UDP_HEADER_LEN + payload.len()`.
pub fn encode_udp_ipv4(
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    payload: &[u8],
    out: &mut [u8],
) -> Result<usize> {
    let Some(total_len) = UDP_HEADER_LEN.checked_add(payload.len()) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    if total_len > u16::MAX as usize {
        return Err(Status::INVALID_ARGUMENT);
    }
    if out.len() < total_len {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    let len_u16 = total_len as u16;
    out[0..2].copy_from_slice(&src_port.to_be_bytes());
    out[2..4].copy_from_slice(&dst_port.to_be_bytes());
    out[4..6].copy_from_slice(&len_u16.to_be_bytes());
    out[6] = 0;
    out[7] = 0;
    out[UDP_HEADER_LEN..total_len].copy_from_slice(payload);
    let csum = ipv4_udp_checksum(src_ip, dst_ip, &out[..total_len]).to_be_bytes();
    out[6] = csum[0];
    out[7] = csum[1];
    Ok(total_len)
}

/// Parsed Ethernet II, IPv4, and UDP headers with a borrowed slice of the UDP payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ParsedUdpFrame<'a> {
    /// Parsed Ethernet II header.
    pub eth: EthernetHeader,
    /// Parsed RFC 791 IPv4 header.
    pub ipv4: Ipv4Header,
    /// Parsed RFC 768 UDP header.
    pub udp: UdpHeader,
    /// Borrowed UDP payload trimmed to the validated wire lengths.
    pub payload: &'a [u8],
}

/// Parses and validates an untrusted raw Ethernet II + IPv4 + UDP frame.
///
/// Returns `Err(Status::NOT_SUPPORTED)` when `ethertype != ETHERTYPE_IPV4` or
/// `protocol != IP_PROTO_UDP`, and `Err(Status::INVALID_ARGUMENT)` for truncated frames, invalid
/// lengths, or bad IPv4/UDP checksums.
pub fn parse_eth_ipv4_udp(frame: &[u8]) -> Result<ParsedUdpFrame<'_>> {
    let (eth, eth_payload) = EthernetHeader::parse(frame)?;
    if eth.ethertype != ETHERTYPE_IPV4 {
        return Err(Status::NOT_SUPPORTED);
    }
    let (ipv4, ip_payload) = Ipv4Header::parse(eth_payload)?;
    if ipv4.protocol != IP_PROTO_UDP {
        return Err(Status::NOT_SUPPORTED);
    }
    let (udp, payload) = parse_udp_ipv4(ipv4.src_ip, ipv4.dst_ip, ip_payload)?;
    Ok(ParsedUdpFrame {
        eth,
        ipv4,
        udp,
        payload,
    })
}

/// Addressing and IPv4 header parameters for building a raw Ethernet II + IPv4 + UDP frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UdpFrameParams {
    /// Source Ethernet MAC address.
    pub src_mac: MacAddr,
    /// Destination Ethernet MAC address.
    pub dst_mac: MacAddr,
    /// Source IPv4 address.
    pub src_ip: Ipv4Addr,
    /// Destination IPv4 address.
    pub dst_ip: Ipv4Addr,
    /// Source UDP port.
    pub src_port: u16,
    /// Destination UDP port.
    pub dst_port: u16,
    /// IPv4 Time-To-Live hop limit.
    pub ttl: u8,
    /// IPv4 datagram identification field.
    pub identification: u16,
}

impl UdpFrameParams {
    /// Constructs UDP frame parameters with [`IPV4_DEFAULT_TTL`] and `identification = 0`.
    pub const fn new(
        src_mac: MacAddr,
        dst_mac: MacAddr,
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        src_port: u16,
        dst_port: u16,
    ) -> Self {
        Self {
            src_mac,
            dst_mac,
            src_ip,
            dst_ip,
            src_port,
            dst_port,
            ttl: IPV4_DEFAULT_TTL,
            identification: 0,
        }
    }
}

/// Encodes an Ethernet II + IPv4 + UDP frame carrying `payload` directly into `out`.
///
/// Writes the 14-byte Ethernet II header (`ETHERTYPE_IPV4`), 20-byte IPv4 header with RFC 1071
/// header checksum, 8-byte UDP header with RFC 768 IPv4 pseudo-header checksum, and `payload`.
/// Returns `Ok(ETH_IPV4_UDP_HEADER_LEN + payload.len())` on success,
/// `Err(Status::INVALID_ARGUMENT)` when the resulting IPv4 packet would exceed `u16::MAX` bytes,
/// or `Err(Status::BUFFER_TOO_SMALL)` when `out` cannot hold the complete frame.
pub fn build_eth_ipv4_udp(
    params: &UdpFrameParams,
    payload: &[u8],
    out: &mut [u8],
) -> Result<usize> {
    let Some(udp_len) = UDP_HEADER_LEN.checked_add(payload.len()) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    if udp_len > (u16::MAX as usize - IPV4_MIN_HEADER_LEN) {
        return Err(Status::INVALID_ARGUMENT);
    }
    let Some(frame_len) = ETH_IPV4_UDP_HEADER_LEN.checked_add(payload.len()) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    if out.len() < frame_len {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    let eth = EthernetHeader {
        dst_mac: params.dst_mac,
        src_mac: params.src_mac,
        ethertype: ETHERTYPE_IPV4,
    };
    eth.encode(&mut out[..ETHERNET_HEADER_LEN])?;

    let ip_end = ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN;
    let mut ipv4 = Ipv4Header::new(params.src_ip, params.dst_ip, IP_PROTO_UDP, udp_len as u16)?;
    ipv4.ttl = params.ttl;
    ipv4.identification = params.identification;
    ipv4.encode(&mut out[ETHERNET_HEADER_LEN..ip_end])?;

    encode_udp_ipv4(
        params.src_ip,
        params.dst_ip,
        params.src_port,
        params.dst_port,
        payload,
        &mut out[ip_end..frame_len],
    )?;

    Ok(frame_len)
}

/// Encodes Ethernet II, IPv4, and UDP headers in place around a payload already written at
/// `out[ETH_IPV4_UDP_HEADER_LEN..ETH_IPV4_UDP_HEADER_LEN + payload_len]`.
pub(crate) fn encode_eth_ipv4_udp_in_place(
    params: &UdpFrameParams,
    payload_len: usize,
    out: &mut [u8],
) -> Result<usize> {
    let Some(udp_len) = UDP_HEADER_LEN.checked_add(payload_len) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    if udp_len > (u16::MAX as usize - IPV4_MIN_HEADER_LEN) {
        return Err(Status::INVALID_ARGUMENT);
    }
    let Some(frame_len) = ETH_IPV4_UDP_HEADER_LEN.checked_add(payload_len) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    if out.len() < frame_len {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    let eth = EthernetHeader {
        dst_mac: params.dst_mac,
        src_mac: params.src_mac,
        ethertype: ETHERTYPE_IPV4,
    };
    eth.encode(&mut out[..ETHERNET_HEADER_LEN])?;

    let ip_end = ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN;
    let mut ipv4 = Ipv4Header::new(params.src_ip, params.dst_ip, IP_PROTO_UDP, udp_len as u16)?;
    ipv4.ttl = params.ttl;
    ipv4.identification = params.identification;
    ipv4.encode(&mut out[ETHERNET_HEADER_LEN..ip_end])?;

    let udp_len_u16 = udp_len as u16;
    out[ip_end..ip_end + 2].copy_from_slice(&params.src_port.to_be_bytes());
    out[ip_end + 2..ip_end + 4].copy_from_slice(&params.dst_port.to_be_bytes());
    out[ip_end + 4..ip_end + 6].copy_from_slice(&udp_len_u16.to_be_bytes());
    out[ip_end + 6] = 0;
    out[ip_end + 7] = 0;

    let csum =
        ipv4_udp_checksum(params.src_ip, params.dst_ip, &out[ip_end..frame_len]).to_be_bytes();
    out[ip_end + 6] = csum[0];
    out[ip_end + 7] = csum[1];

    Ok(frame_len)
}

/// Encodes an Ethernet II + IPv4 frame carrying an arbitrary IPv4 `payload` (such as ICMPv4).
///
/// Writes the 14-byte Ethernet II header (`ETHERTYPE_IPV4`), 20-byte IPv4 header with RFC 1071
/// header checksum, and `payload` into `out`. Returns
/// `Ok(ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + payload.len())` on success,
/// `Err(Status::INVALID_ARGUMENT)` when the resulting IPv4 packet would exceed `u16::MAX` bytes,
/// or `Err(Status::BUFFER_TOO_SMALL)` when `out` cannot hold the complete frame.
#[allow(clippy::too_many_arguments)]
pub fn build_eth_ipv4_packet(
    src_mac: MacAddr,
    dst_mac: MacAddr,
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    protocol: u8,
    ttl: u8,
    identification: u16,
    payload: &[u8],
    out: &mut [u8],
) -> Result<usize> {
    if payload.len() > (u16::MAX as usize - IPV4_MIN_HEADER_LEN) {
        return Err(Status::INVALID_ARGUMENT);
    }
    let header_len = ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN;
    let Some(frame_len) = header_len.checked_add(payload.len()) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    if out.len() < frame_len {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    let eth = EthernetHeader {
        dst_mac,
        src_mac,
        ethertype: ETHERTYPE_IPV4,
    };
    eth.encode(&mut out[..ETHERNET_HEADER_LEN])?;

    let mut ipv4 = Ipv4Header::new(src_ip, dst_ip, protocol, payload.len() as u16)?;
    ipv4.ttl = ttl;
    ipv4.identification = identification;
    ipv4.encode(&mut out[ETHERNET_HEADER_LEN..header_len])?;

    out[header_len..frame_len].copy_from_slice(payload);
    Ok(frame_len)
}

/// Encodes a 42-byte Ethernet II + RFC 826 ARP frame into `out`.
///
/// Writes a 14-byte Ethernet II header (`ethertype = ETHERTYPE_ARP`) followed by the 28-byte ARP
/// packet. Returns `Ok(ETHERNET_HEADER_LEN + ARP_PACKET_LEN)` (`42`) on success, or
/// `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < 42`.
pub fn build_eth_arp_frame(
    src_mac: MacAddr,
    dst_mac: MacAddr,
    arp: &ArpPacket,
    out: &mut [u8],
) -> Result<usize> {
    let frame_len = ETHERNET_HEADER_LEN + ARP_PACKET_LEN;
    if out.len() < frame_len {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    let eth = EthernetHeader {
        dst_mac,
        src_mac,
        ethertype: ETHERTYPE_ARP,
    };
    eth.encode(&mut out[..ETHERNET_HEADER_LEN])?;

    let mut arp_buf = [0u8; ARP_PACKET_LEN];
    arp.encode(&mut arp_buf);
    out[ETHERNET_HEADER_LEN..frame_len].copy_from_slice(&arp_buf);
    Ok(frame_len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::icmp::{
        ICMPV4_HEADER_LEN, ICMPV4_TYPE_ECHO_REPLY, ICMPV4_TYPE_ECHO_REQUEST, IP_PROTO_ICMPV4,
        handle_icmpv4_echo_request,
    };

    #[test]
    fn constants_and_const_constructors() {
        let eth_len = ETHERNET_HEADER_LEN;
        let ethertype_ipv4 = ETHERTYPE_IPV4;
        let ipv4_min = IPV4_MIN_HEADER_LEN;
        let default_ttl = IPV4_DEFAULT_TTL;
        let proto_udp = IP_PROTO_UDP;
        let udp_len = UDP_HEADER_LEN;
        let combined = ETH_IPV4_UDP_HEADER_LEN;

        assert_eq!(eth_len, 14);
        assert_eq!(ethertype_ipv4, 0x0800);
        assert_eq!(ipv4_min, 20);
        assert_eq!(default_ttl, 64);
        assert_eq!(proto_udp, 17);
        assert_eq!(udp_len, 8);
        assert_eq!(combined, 42);

        const SRC_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        const DST_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
        const SRC_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 1);
        const DST_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 2);

        const CONST_IP: Result<Ipv4Header> = Ipv4Header::new(SRC_IP, DST_IP, IP_PROTO_UDP, 16);
        const CONST_IP_MAX: Result<Ipv4Header> =
            Ipv4Header::new(SRC_IP, DST_IP, IP_PROTO_UDP, u16::MAX - 20);
        const CONST_IP_OVERFLOW: Result<Ipv4Header> =
            Ipv4Header::new(SRC_IP, DST_IP, IP_PROTO_UDP, u16::MAX - 19);
        const CONST_PARAMS: UdpFrameParams =
            UdpFrameParams::new(SRC_MAC, DST_MAC, SRC_IP, DST_IP, 1234, 5678);
        const CONST_MCAST: Option<MacAddr> = multicast_mac_for_ipv4(Ipv4Addr::new(224, 0, 0, 251));

        let hdr = CONST_IP.unwrap();
        assert_eq!(hdr.dscp_ecn, 0);
        assert_eq!(hdr.total_len, 36);
        assert_eq!(hdr.identification, 0);
        assert_eq!(hdr.flags_frag_offset, 0x4000);
        assert_eq!(hdr.ttl, IPV4_DEFAULT_TTL);
        assert_eq!(hdr.protocol, IP_PROTO_UDP);
        assert_eq!(hdr.header_checksum, 0);
        assert_eq!(hdr.src_ip, SRC_IP);
        assert_eq!(hdr.dst_ip, DST_IP);
        assert_eq!(hdr.header_len, 20);

        let max_hdr = CONST_IP_MAX.unwrap();
        assert_eq!(max_hdr.total_len, u16::MAX);
        let overflow = CONST_IP_OVERFLOW;
        assert_eq!(overflow, Err(Status::INVALID_ARGUMENT));

        let params = CONST_PARAMS;
        assert_eq!(params.ttl, IPV4_DEFAULT_TTL);
        assert_eq!(params.identification, 0);
        assert_eq!(params.src_port, 1234);
        assert_eq!(params.dst_port, 5678);

        let mcast = CONST_MCAST;
        assert_eq!(
            mcast,
            Some(MacAddr::new([0x01, 0x00, 0x5E, 0x00, 0x00, 0xFB]))
        );
    }

    #[test]
    fn multicast_mac_derivation_rfc1112() {
        // mDNS 224.0.0.251 -> 01:00:5e:00:00:fb
        assert_eq!(
            multicast_mac_for_ipv4(Ipv4Addr::new(224, 0, 0, 251)),
            Some(MacAddr::new([0x01, 0x00, 0x5E, 0x00, 0x00, 0xFB]))
        );
        // All-hosts 224.0.0.1 -> 01:00:5e:00:00:01
        assert_eq!(
            multicast_mac_for_ipv4(Ipv4Addr::new(224, 0, 0, 1)),
            Some(MacAddr::new([0x01, 0x00, 0x5E, 0x00, 0x00, 0x01]))
        );
        // Upper bound 239.255.255.250 masks the top bit of octet 1 (0xFF & 0x7F == 0x7F)
        assert_eq!(
            multicast_mac_for_ipv4(Ipv4Addr::new(239, 255, 255, 250)),
            Some(MacAddr::new([0x01, 0x00, 0x5E, 0x7F, 0xFF, 0xFA]))
        );
        // Bit 7 of octet 1 is cleared (0x80 & 0x7F == 0x00)
        assert_eq!(
            multicast_mac_for_ipv4(Ipv4Addr::new(224, 128, 1, 2)),
            Some(MacAddr::new([0x01, 0x00, 0x5E, 0x00, 0x01, 0x02]))
        );

        // Non-multicast addresses outside 224.0.0.0/4 return None
        assert_eq!(multicast_mac_for_ipv4(Ipv4Addr::UNSPECIFIED), None);
        assert_eq!(multicast_mac_for_ipv4(Ipv4Addr::new(10, 42, 1, 1)), None);
        assert_eq!(multicast_mac_for_ipv4(Ipv4Addr::new(192, 168, 1, 1)), None);
        assert_eq!(
            multicast_mac_for_ipv4(Ipv4Addr::new(223, 255, 255, 255)),
            None
        );
        assert_eq!(multicast_mac_for_ipv4(Ipv4Addr::new(240, 0, 0, 0)), None);
        assert_eq!(
            multicast_mac_for_ipv4(Ipv4Addr::new(255, 255, 255, 255)),
            None
        );
    }

    #[test]
    fn eth_ipv4_udp_roundtrip_empty_odd_and_even_payloads() {
        let src_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let dst_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
        let src_ip = Ipv4Addr::new(192, 168, 1, 1);
        let dst_ip = Ipv4Addr::new(192, 168, 1, 2);

        let payloads: [&[u8]; 3] = [b"", b"abc", b"lemnos-frame-test!"];
        for (idx, payload) in payloads.into_iter().enumerate() {
            let mut params = UdpFrameParams::new(src_mac, dst_mac, src_ip, dst_ip, 10000, 5353);
            params.ttl = 32;
            params.identification = 0x1000 + idx as u16;

            let mut buf = [0xCCu8; 128];
            let frame_len = build_eth_ipv4_udp(&params, payload, &mut buf).unwrap();
            assert_eq!(frame_len, ETH_IPV4_UDP_HEADER_LEN + payload.len());
            assert!(verify_internet_checksum(
                &buf[ETHERNET_HEADER_LEN..ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN]
            ));

            let parsed = parse_eth_ipv4_udp(&buf[..frame_len]).unwrap();
            assert_eq!(
                parsed.eth,
                EthernetHeader {
                    dst_mac,
                    src_mac,
                    ethertype: ETHERTYPE_IPV4,
                }
            );
            assert_eq!(parsed.ipv4.dscp_ecn, 0);
            assert_eq!(
                parsed.ipv4.total_len,
                (IPV4_MIN_HEADER_LEN + UDP_HEADER_LEN + payload.len()) as u16
            );
            assert_eq!(parsed.ipv4.identification, params.identification);
            assert_eq!(parsed.ipv4.flags_frag_offset, 0x4000);
            assert_eq!(parsed.ipv4.ttl, 32);
            assert_eq!(parsed.ipv4.protocol, IP_PROTO_UDP);
            assert_eq!(parsed.ipv4.src_ip, src_ip);
            assert_eq!(parsed.ipv4.dst_ip, dst_ip);
            assert_eq!(parsed.ipv4.header_len, IPV4_MIN_HEADER_LEN);
            assert_eq!(parsed.udp.src_port, 10000);
            assert_eq!(parsed.udp.dst_port, 5353);
            assert_eq!(parsed.udp.length, (UDP_HEADER_LEN + payload.len()) as u16);
            assert_ne!(parsed.udp.checksum, 0);
            assert_eq!(parsed.payload, payload);

            // Hand-verified RFC 768 checksum for odd payload b"abc"
            if payload == b"abc" {
                assert_eq!(parsed.udp.checksum, 0x7C28);
            }
        }

        // RFC 768 zero-to-0xFFFF checksum remap: sum of pseudo-header (0x0019) + header (0xFFDE +
        // 0x0000 + 0x0008) = 0xFFFF -> raw checksum 0x0000 -> encoded as 0xFFFF and verified.
        let mut zero_remap_seg = [0u8; UDP_HEADER_LEN];
        let seg_len = encode_udp_ipv4(
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::UNSPECIFIED,
            0xFFDE,
            0,
            &[],
            &mut zero_remap_seg,
        )
        .unwrap();
        assert_eq!(seg_len, UDP_HEADER_LEN);
        let (udp_hdr, udp_payload) = parse_udp_ipv4(
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::UNSPECIFIED,
            &zero_remap_seg,
        )
        .unwrap();
        assert_eq!(udp_hdr.checksum, 0xFFFF);
        assert_eq!(udp_payload, b"");

        // Incoming UDP segment with checksum == 0 (checksum disabled per RFC 768) is accepted.
        let mut no_csum_frame = [0u8; 64];
        let params = UdpFrameParams::new(src_mac, dst_mac, src_ip, dst_ip, 5000, 5001);
        let len = build_eth_ipv4_udp(&params, b"no-csum", &mut no_csum_frame).unwrap();
        no_csum_frame[ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + 6] = 0;
        no_csum_frame[ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + 7] = 0;
        let parsed_no_csum = parse_eth_ipv4_udp(&no_csum_frame[..len]).unwrap();
        assert_eq!(parsed_no_csum.udp.checksum, 0);
        assert_eq!(parsed_no_csum.payload, b"no-csum");
    }

    #[test]
    fn ethernet_trailing_padding_trimmed_by_ipv4_total_len() {
        let src_mac = MacAddr::new([0x02, 0x01, 0x02, 0x03, 0x04, 0x05]);
        let dst_mac = MacAddr::new([0x02, 0x06, 0x07, 0x08, 0x09, 0x0A]);
        let src_ip = Ipv4Addr::new(10, 42, 1, 1);
        let dst_ip = Ipv4Addr::new(10, 42, 1, 2);
        let params = UdpFrameParams::new(src_mac, dst_mac, src_ip, dst_ip, 67, 68);

        // Minimum Ethernet frame without FCS is 60 bytes; 44-byte UDP frame gets 16 bytes of
        // trailing zero padding on the wire.
        let mut padded_frame = [0u8; 60];
        let used = build_eth_ipv4_udp(&params, b"hi", &mut padded_frame).unwrap();
        assert_eq!(used, 44);

        let parsed = parse_eth_ipv4_udp(&padded_frame).unwrap();
        assert_eq!(parsed.ipv4.total_len, 30);
        assert_eq!(parsed.udp.length, 10);
        assert_eq!(parsed.payload, b"hi");

        // Non-zero trailing bytes after IPv4 total_len are also trimmed cleanly.
        padded_frame[used..].fill(0xA5);
        let parsed_garbage = parse_eth_ipv4_udp(&padded_frame).unwrap();
        assert_eq!(parsed_garbage.payload, b"hi");
    }

    #[test]
    fn ipv4_header_with_options_ihl_gt_5() {
        let src_mac = MacAddr::new([0x02, 0x10, 0x20, 0x30, 0x40, 0x50]);
        let dst_mac = MacAddr::new([0x02, 0x60, 0x70, 0x80, 0x90, 0xA0]);
        let src_ip = Ipv4Addr::new(169, 254, 10, 1);
        let dst_ip = Ipv4Addr::new(169, 254, 10, 2);

        let mut udp_buf = [0u8; 32];
        let udp_len = encode_udp_ipv4(src_ip, dst_ip, 4000, 4001, b"opts", &mut udp_buf).unwrap();
        assert_eq!(udp_len, 12);

        let ihl_bytes = 24usize; // IHL = 6 (20-byte base + 4-byte NOP options)
        let ip_total_len = (ihl_bytes + udp_len) as u16;
        let frame_len = ETHERNET_HEADER_LEN + ihl_bytes + udp_len;
        let mut frame = [0u8; 64];

        let eth = EthernetHeader {
            dst_mac,
            src_mac,
            ethertype: ETHERTYPE_IPV4,
        };
        eth.encode(&mut frame[..ETHERNET_HEADER_LEN]).unwrap();

        let ip = &mut frame[ETHERNET_HEADER_LEN..ETHERNET_HEADER_LEN + ihl_bytes + udp_len];
        ip[0] = 0x46; // Version = 4, IHL = 6
        ip[1] = 0x00;
        ip[2..4].copy_from_slice(&ip_total_len.to_be_bytes());
        ip[4..6].copy_from_slice(&0x0042u16.to_be_bytes());
        ip[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
        ip[8] = IPV4_DEFAULT_TTL;
        ip[9] = IP_PROTO_UDP;
        ip[10] = 0;
        ip[11] = 0;
        ip[12..16].copy_from_slice(&src_ip.octets());
        ip[16..20].copy_from_slice(&dst_ip.octets());
        ip[20..24].copy_from_slice(&[1, 1, 1, 1]); // Four NOP options
        let csum = internet_checksum(&ip[..ihl_bytes]).to_be_bytes();
        ip[10] = csum[0];
        ip[11] = csum[1];
        ip[ihl_bytes..ihl_bytes + udp_len].copy_from_slice(&udp_buf[..udp_len]);

        let parsed = parse_eth_ipv4_udp(&frame[..frame_len]).unwrap();
        assert_eq!(parsed.ipv4.header_len, 24);
        assert_eq!(parsed.ipv4.total_len, 36);
        assert_eq!(parsed.ipv4.identification, 0x0042);
        assert_eq!(parsed.udp.src_port, 4000);
        assert_eq!(parsed.udp.dst_port, 4001);
        assert_eq!(parsed.payload, b"opts");

        // Corrupting a byte inside the IPv4 option words must fail header checksum verification.
        frame[ETHERNET_HEADER_LEN + 22] ^= 0x01;
        assert_eq!(
            parse_eth_ipv4_udp(&frame[..frame_len]),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn fail_closed_rejections() {
        let src_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let dst_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
        let src_ip = Ipv4Addr::new(192, 168, 50, 10);
        let dst_ip = Ipv4Addr::new(192, 168, 50, 1);
        let params = UdpFrameParams::new(src_mac, dst_mac, src_ip, dst_ip, 5353, 5353);

        let mut valid_frame = [0u8; 64];
        let valid_len = build_eth_ipv4_udp(&params, b"hello", &mut valid_frame).unwrap();
        let valid_ip = &valid_frame[ETHERNET_HEADER_LEN..valid_len];
        let valid_udp = &valid_frame[ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN..valid_len];

        // EthernetHeader parse/encode bounds
        for short_len in 0..ETHERNET_HEADER_LEN {
            assert_eq!(
                EthernetHeader::parse(&valid_frame[..short_len]),
                Err(Status::INVALID_ARGUMENT)
            );
            let mut small = [0u8; ETHERNET_HEADER_LEN];
            let eth = EthernetHeader {
                dst_mac,
                src_mac,
                ethertype: ETHERTYPE_IPV4,
            };
            assert_eq!(
                eth.encode(&mut small[..short_len]),
                Err(Status::BUFFER_TOO_SMALL)
            );
        }

        // Ipv4Header parse rejections: truncated
        for short_len in 0..IPV4_MIN_HEADER_LEN {
            assert_eq!(
                Ipv4Header::parse(&valid_ip[..short_len]),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Bad IPv4 version (version = 6, with recomputed checksum)
        let mut bad_ver = [0u8; 40];
        bad_ver[..valid_ip.len()].copy_from_slice(valid_ip);
        bad_ver[0] = 0x65;
        bad_ver[10] = 0;
        bad_ver[11] = 0;
        let c = internet_checksum(&bad_ver[..20]).to_be_bytes();
        bad_ver[10] = c[0];
        bad_ver[11] = c[1];
        assert_eq!(
            Ipv4Header::parse(&bad_ver[..valid_ip.len()]),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad IHL (< 5)
        let mut bad_ihl_low = [0u8; 40];
        bad_ihl_low[..valid_ip.len()].copy_from_slice(valid_ip);
        bad_ihl_low[0] = 0x44;
        assert_eq!(
            Ipv4Header::parse(&bad_ihl_low[..valid_ip.len()]),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad IHL (> packet length)
        let mut bad_ihl_high = [0u8; 40];
        bad_ihl_high[..valid_ip.len()].copy_from_slice(valid_ip);
        bad_ihl_high[0] = 0x4F; // 60 bytes > 33 bytes
        assert_eq!(
            Ipv4Header::parse(&bad_ihl_high[..valid_ip.len()]),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad total_len (< ihl_bytes)
        let mut bad_tot_low = [0u8; 40];
        bad_tot_low[..valid_ip.len()].copy_from_slice(valid_ip);
        bad_tot_low[2..4].copy_from_slice(&19u16.to_be_bytes());
        bad_tot_low[10] = 0;
        bad_tot_low[11] = 0;
        let c = internet_checksum(&bad_tot_low[..20]).to_be_bytes();
        bad_tot_low[10] = c[0];
        bad_tot_low[11] = c[1];
        assert_eq!(
            Ipv4Header::parse(&bad_tot_low[..valid_ip.len()]),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad total_len (> packet.len())
        let mut bad_tot_high = [0u8; 40];
        bad_tot_high[..valid_ip.len()].copy_from_slice(valid_ip);
        bad_tot_high[2..4].copy_from_slice(&((valid_ip.len() + 1) as u16).to_be_bytes());
        bad_tot_high[10] = 0;
        bad_tot_high[11] = 0;
        let c = internet_checksum(&bad_tot_high[..20]).to_be_bytes();
        bad_tot_high[10] = c[0];
        bad_tot_high[11] = c[1];
        assert_eq!(
            Ipv4Header::parse(&bad_tot_high[..valid_ip.len()]),
            Err(Status::INVALID_ARGUMENT)
        );

        // Corrupted IPv4 header checksum
        let mut bad_ip_csum = [0u8; 40];
        bad_ip_csum[..valid_ip.len()].copy_from_slice(valid_ip);
        bad_ip_csum[8] ^= 0x01;
        assert_eq!(
            Ipv4Header::parse(&bad_ip_csum[..valid_ip.len()]),
            Err(Status::INVALID_ARGUMENT)
        );

        // Ipv4Header::encode rejections
        let mut hdr = Ipv4Header::new(src_ip, dst_ip, IP_PROTO_UDP, 5).unwrap();
        let mut small_ip_out = [0u8; IPV4_MIN_HEADER_LEN - 1];
        assert_eq!(hdr.encode(&mut small_ip_out), Err(Status::BUFFER_TOO_SMALL));
        hdr.total_len = 19;
        let mut ok_ip_out = [0u8; IPV4_MIN_HEADER_LEN];
        assert_eq!(hdr.encode(&mut ok_ip_out), Err(Status::INVALID_ARGUMENT));

        // UDP parse rejections: truncated
        for short_len in 0..UDP_HEADER_LEN {
            assert_eq!(
                parse_udp_ipv4(src_ip, dst_ip, &valid_udp[..short_len]),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // UDP length < 8
        let mut bad_udp_low = [0u8; 32];
        bad_udp_low[..valid_udp.len()].copy_from_slice(valid_udp);
        bad_udp_low[4..6].copy_from_slice(&7u16.to_be_bytes());
        assert_eq!(
            parse_udp_ipv4(src_ip, dst_ip, &bad_udp_low[..valid_udp.len()]),
            Err(Status::INVALID_ARGUMENT)
        );

        // UDP length > segment.len()
        let mut bad_udp_high = [0u8; 32];
        bad_udp_high[..valid_udp.len()].copy_from_slice(valid_udp);
        bad_udp_high[4..6].copy_from_slice(&((valid_udp.len() + 1) as u16).to_be_bytes());
        assert_eq!(
            parse_udp_ipv4(src_ip, dst_ip, &bad_udp_high[..valid_udp.len()]),
            Err(Status::INVALID_ARGUMENT)
        );

        // Corrupted UDP payload byte and wrong IPv4 pseudo-header address
        let mut bad_udp_csum = [0u8; 32];
        bad_udp_csum[..valid_udp.len()].copy_from_slice(valid_udp);
        bad_udp_csum[UDP_HEADER_LEN] ^= 0x01;
        assert_eq!(
            parse_udp_ipv4(src_ip, dst_ip, &bad_udp_csum[..valid_udp.len()]),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            parse_udp_ipv4(Ipv4Addr::new(192, 168, 50, 11), dst_ip, valid_udp),
            Err(Status::INVALID_ARGUMENT)
        );

        // Corrupted UDP checksum set to 0xFFFF when true checksum is not 0xFFFF
        let mut bad_udp_ffff = [0u8; 32];
        bad_udp_ffff[..valid_udp.len()].copy_from_slice(valid_udp);
        bad_udp_ffff[6] = 0xFF;
        bad_udp_ffff[7] = 0xFF;
        assert_eq!(
            parse_udp_ipv4(src_ip, dst_ip, &bad_udp_ffff[..valid_udp.len()]),
            Err(Status::INVALID_ARGUMENT)
        );

        // UDP encode small buffer
        let mut small_udp_out = [0u8; UDP_HEADER_LEN + 4];
        assert_eq!(
            encode_udp_ipv4(src_ip, dst_ip, 5353, 5353, b"hello", &mut small_udp_out),
            Err(Status::BUFFER_TOO_SMALL)
        );

        // parse_eth_ipv4_udp: non-IPv4 EtherType -> NOT_SUPPORTED
        let mut non_ipv4 = valid_frame;
        non_ipv4[12..14].copy_from_slice(&0x86DDu16.to_be_bytes());
        assert_eq!(
            parse_eth_ipv4_udp(&non_ipv4[..valid_len]),
            Err(Status::NOT_SUPPORTED)
        );

        // parse_eth_ipv4_udp: non-UDP protocol -> NOT_SUPPORTED
        let mut non_udp = valid_frame;
        non_udp[ETHERNET_HEADER_LEN + 9] = 6; // TCP
        non_udp[ETHERNET_HEADER_LEN + 10] = 0;
        non_udp[ETHERNET_HEADER_LEN + 11] = 0;
        let c = internet_checksum(&non_udp[ETHERNET_HEADER_LEN..ETHERNET_HEADER_LEN + 20])
            .to_be_bytes();
        non_udp[ETHERNET_HEADER_LEN + 10] = c[0];
        non_udp[ETHERNET_HEADER_LEN + 11] = c[1];
        assert_eq!(
            parse_eth_ipv4_udp(&non_udp[..valid_len]),
            Err(Status::NOT_SUPPORTED)
        );

        // parse_eth_ipv4_udp: corrupted UDP checksum inside Ethernet frame -> INVALID_ARGUMENT
        let mut bad_frame_udp = valid_frame;
        bad_frame_udp[valid_len - 1] ^= 0x80;
        assert_eq!(
            parse_eth_ipv4_udp(&bad_frame_udp[..valid_len]),
            Err(Status::INVALID_ARGUMENT)
        );

        // Builders reject small output buffers without mutating output
        let mut sentinel = [0x5Au8; ETH_IPV4_UDP_HEADER_LEN + 4];
        assert_eq!(
            build_eth_ipv4_udp(&params, b"hello", &mut sentinel),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(sentinel, [0x5Au8; ETH_IPV4_UDP_HEADER_LEN + 4]);

        let mut small_ip_frame = [0x5Au8; ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + 3];
        assert_eq!(
            build_eth_ipv4_packet(
                src_mac,
                dst_mac,
                src_ip,
                dst_ip,
                IP_PROTO_ICMPV4,
                IPV4_DEFAULT_TTL,
                1,
                b"1234",
                &mut small_ip_frame,
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(
            small_ip_frame,
            [0x5Au8; ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + 3]
        );

        let arp = ArpPacket::probe(src_mac, src_ip);
        let mut small_arp_frame = [0x5Au8; ETHERNET_HEADER_LEN + ARP_PACKET_LEN - 1];
        assert_eq!(
            build_eth_arp_frame(src_mac, MacAddr::BROADCAST, &arp, &mut small_arp_frame),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(
            small_arp_frame,
            [0x5Au8; ETHERNET_HEADER_LEN + ARP_PACKET_LEN - 1]
        );
    }

    #[test]
    fn arp_and_icmpv4_raw_framing() {
        let local_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
        let local_ip = Ipv4Addr::new(169, 254, 42, 7);
        let peer_ip = Ipv4Addr::new(169, 254, 42, 9);

        // ARP frame build and parse
        let arp_probe = ArpPacket::probe(local_mac, local_ip);
        let mut arp_frame = [0xEEu8; 64];
        let arp_len =
            build_eth_arp_frame(local_mac, MacAddr::BROADCAST, &arp_probe, &mut arp_frame).unwrap();
        assert_eq!(arp_len, ETHERNET_HEADER_LEN + ARP_PACKET_LEN);
        assert_eq!(arp_len, 42);

        let (arp_eth, arp_body) = EthernetHeader::parse(&arp_frame[..arp_len]).unwrap();
        assert_eq!(arp_eth.dst_mac, MacAddr::BROADCAST);
        assert_eq!(arp_eth.src_mac, local_mac);
        assert_eq!(arp_eth.ethertype, ETHERTYPE_ARP);
        assert_eq!(ArpPacket::parse(arp_body), Ok(arp_probe));
        assert_eq!(
            parse_eth_ipv4_udp(&arp_frame[..arp_len]),
            Err(Status::NOT_SUPPORTED)
        );

        // ICMPv4 Echo Request framing, response handling, and Echo Reply re-framing
        let mut icmp_req = [0u8; 32];
        let icmp_len = ICMPV4_HEADER_LEN + 5;
        icmp_req[0] = ICMPV4_TYPE_ECHO_REQUEST;
        icmp_req[1] = 0;
        icmp_req[4..6].copy_from_slice(&0xBEEFu16.to_be_bytes());
        icmp_req[6..8].copy_from_slice(&0x0009u16.to_be_bytes());
        icmp_req[ICMPV4_HEADER_LEN..icmp_len].copy_from_slice(b"ping!");
        let req_csum = internet_checksum(&icmp_req[..icmp_len]).to_be_bytes();
        icmp_req[2] = req_csum[0];
        icmp_req[3] = req_csum[1];

        let mut req_frame = [0u8; 128];
        let req_frame_len = build_eth_ipv4_packet(
            peer_mac,
            local_mac,
            peer_ip,
            local_ip,
            IP_PROTO_ICMPV4,
            48,
            0x2222,
            &icmp_req[..icmp_len],
            &mut req_frame,
        )
        .unwrap();
        assert_eq!(
            req_frame_len,
            ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + icmp_len
        );
        assert_eq!(
            parse_eth_ipv4_udp(&req_frame[..req_frame_len]),
            Err(Status::NOT_SUPPORTED)
        );

        let (eth, ip_bytes) = EthernetHeader::parse(&req_frame[..req_frame_len]).unwrap();
        assert_eq!(eth.ethertype, ETHERTYPE_IPV4);
        let (ipv4, icmp_bytes) = Ipv4Header::parse(ip_bytes).unwrap();
        assert_eq!(ipv4.protocol, IP_PROTO_ICMPV4);
        assert_eq!(ipv4.ttl, 48);
        assert_eq!(ipv4.identification, 0x2222);
        assert_eq!(ipv4.src_ip, peer_ip);
        assert_eq!(ipv4.dst_ip, local_ip);
        assert_eq!(icmp_bytes, &icmp_req[..icmp_len]);

        let mut icmp_reply = [0u8; 32];
        let echo_info = handle_icmpv4_echo_request(icmp_bytes, &mut icmp_reply).unwrap();
        assert_eq!(echo_info.identifier, 0xBEEF);
        assert_eq!(echo_info.sequence, 0x0009);
        assert_eq!(icmp_reply[0], ICMPV4_TYPE_ECHO_REPLY);

        let mut reply_frame = [0u8; 128];
        let reply_frame_len = build_eth_ipv4_packet(
            local_mac,
            peer_mac,
            local_ip,
            peer_ip,
            IP_PROTO_ICMPV4,
            IPV4_DEFAULT_TTL,
            0x2223,
            &icmp_reply[..echo_info.packet_len],
            &mut reply_frame,
        )
        .unwrap();
        let (reply_eth, reply_ip_bytes) =
            EthernetHeader::parse(&reply_frame[..reply_frame_len]).unwrap();
        assert_eq!(reply_eth.dst_mac, peer_mac);
        assert_eq!(reply_eth.src_mac, local_mac);
        let (reply_ipv4, reply_icmp) = Ipv4Header::parse(reply_ip_bytes).unwrap();
        assert_eq!(reply_ipv4.protocol, IP_PROTO_ICMPV4);
        assert_eq!(reply_ipv4.src_ip, local_ip);
        assert_eq!(reply_ipv4.dst_ip, peer_ip);
        assert_eq!(reply_icmp[0], ICMPV4_TYPE_ECHO_REPLY);
        assert!(verify_internet_checksum(reply_icmp));
        assert_eq!(&reply_icmp[ICMPV4_HEADER_LEN..], b"ping!");
    }
}
