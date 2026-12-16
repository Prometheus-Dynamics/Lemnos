//! Zero-allocation `#![no_std]` Wake-on-LAN (WoL) magic packet codec and detector.
//!
//! Encodes and validates AMD Magic Packet frames carried over raw Layer 2 Ethernet II
//! (EtherType `0x0842`) or IPv4 UDP (port `9` or `7`), with optional 4-byte or 6-byte SecureOn
//! passwords checked in constant time. Uses no heap allocation, floating-point math, 64-bit
//! division, or `unsafe` code.

use crate::frame::{
    ETH_IPV4_UDP_HEADER_LEN, ETHERNET_HEADER_LEN, ETHERTYPE_IPV4, EthernetHeader, UdpFrameParams,
    build_eth_ipv4_udp, parse_eth_ipv4_udp,
};
use crate::{Ipv4Addr, MacAddr};
use lemnos_core::{Result, Status};

/// IEEE 802 EtherType for Layer 2 Wake-on-LAN magic packets (`0x0842`).
pub const ETHERTYPE_WOL: u16 = 0x0842;

/// Standard UDP destination port for Wake-on-LAN magic packets (`9`, discard).
pub const WOL_UDP_PORT: u16 = 9;

/// Alternate UDP destination port commonly used for Wake-on-LAN magic packets (`7`, echo).
pub const WOL_ALT_UDP_PORT: u16 = 7;

/// Length in bytes of the leading synchronization stream (`6 x 0xFF`).
pub const WOL_SYNC_LEN: usize = 6;

/// Number of consecutive copies of the 6-byte target MAC address in a magic payload.
pub const WOL_MAC_REPETITIONS: usize = 16;

/// Length in bytes of a base Wake-on-LAN magic payload without a SecureOn password (`102`).
pub const WOL_MAGIC_LEN: usize = WOL_SYNC_LEN + WOL_MAC_REPETITIONS * 6;

/// Length in bytes of a 4-byte SecureOn password.
pub const WOL_SECUREON_LEN_4: usize = 4;

/// Length in bytes of a 6-byte SecureOn password.
pub const WOL_SECUREON_LEN_6: usize = 6;

/// Wire length in bytes of a Layer 2 Wake-on-LAN Ethernet II frame without SecureOn (`116`).
pub const WOL_L2_FRAME_LEN: usize = ETHERNET_HEADER_LEN + WOL_MAGIC_LEN;

/// Maximum wire length in bytes of a Layer 2 Wake-on-LAN frame with 6-byte SecureOn (`122`).
pub const WOL_L2_MAX_FRAME_LEN: usize = WOL_L2_FRAME_LEN + WOL_SECUREON_LEN_6;

/// Wire length in bytes of an IPv4 UDP Wake-on-LAN frame without SecureOn (`144`).
pub const WOL_UDP_FRAME_LEN: usize = ETH_IPV4_UDP_HEADER_LEN + WOL_MAGIC_LEN;

/// Maximum wire length in bytes of an IPv4 UDP Wake-on-LAN frame with 6-byte SecureOn (`150`).
pub const WOL_UDP_MAX_FRAME_LEN: usize = WOL_UDP_FRAME_LEN + WOL_SECUREON_LEN_6;

/// IPv4 flags/fragment mask covering the More Fragments (`MF`) bit and 13-bit fragment offset.
const IPV4_FRAG_MASK: u16 = 0x3FFF;

/// Optional 4-byte or 6-byte SecureOn password appended to a Wake-on-LAN magic payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum WolPassword {
    /// No SecureOn password.
    #[default]
    None,
    /// Four-byte SecureOn password.
    Len4([u8; WOL_SECUREON_LEN_4]),
    /// Six-byte SecureOn password.
    Len6([u8; WOL_SECUREON_LEN_6]),
}

impl WolPassword {
    /// Returns the wire length in bytes (`0`, `4`, or `6`).
    pub const fn len(self) -> usize {
        match self {
            Self::None => 0,
            Self::Len4(_) => WOL_SECUREON_LEN_4,
            Self::Len6(_) => WOL_SECUREON_LEN_6,
        }
    }

    /// Returns `true` when no SecureOn password is present.
    pub const fn is_empty(self) -> bool {
        matches!(self, Self::None)
    }

    /// Returns the password bytes as a slice (empty for [`WolPassword::None`]).
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::None => &[],
            Self::Len4(bytes) => bytes,
            Self::Len6(bytes) => bytes,
        }
    }

    /// Compares two SecureOn passwords in constant time over their byte contents.
    pub const fn ct_eq(self, other: Self) -> bool {
        match (self, other) {
            (Self::None, Self::None) => true,
            (Self::Len4(a), Self::Len4(b)) => {
                let mut diff = 0u8;
                let mut i = 0;
                while i < WOL_SECUREON_LEN_4 {
                    diff |= a[i] ^ b[i];
                    i += 1;
                }
                diff == 0
            }
            (Self::Len6(a), Self::Len6(b)) => {
                let mut diff = 0u8;
                let mut i = 0;
                while i < WOL_SECUREON_LEN_6 {
                    diff |= a[i] ^ b[i];
                    i += 1;
                }
                diff == 0
            }
            _ => false,
        }
    }
}

/// Wire transport that carried a Wake-on-LAN magic packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WolTransport {
    /// Raw Layer 2 Ethernet II frame using EtherType `0x0842`.
    EtherType,
    /// IPv4 UDP datagram targeting `dst_port`.
    Udp {
        /// Destination UDP port that carried the magic payload.
        dst_port: u16,
    },
}

/// Validated Wake-on-LAN magic packet parsed from a Layer 2 or IPv4 UDP Ethernet frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WolMagicPacket {
    /// Target Ethernet MAC address repeated 16 times in the magic payload.
    pub target_mac: MacAddr,
    /// Optional 4-byte or 6-byte SecureOn password carried after the MAC repetitions.
    pub password: WolPassword,
    /// Transport framing that carried this packet.
    pub transport: WolTransport,
    /// Source Ethernet MAC address of the wake sender.
    pub src_mac: MacAddr,
    /// Source IPv4 address when carried over UDP, or `None` for Layer 2 EtherType `0x0842`.
    pub src_ip: Option<Ipv4Addr>,
}

const fn is_valid_target_mac(mac: MacAddr) -> bool {
    let b = mac.octets();
    let is_zero = b[0] == 0 && b[1] == 0 && b[2] == 0 && b[3] == 0 && b[4] == 0 && b[5] == 0;
    let is_bcast = b[0] == 0xFF
        && b[1] == 0xFF
        && b[2] == 0xFF
        && b[3] == 0xFF
        && b[4] == 0xFF
        && b[5] == 0xFF;
    !is_zero && !is_bcast
}

/// Encodes a Wake-on-LAN magic payload (`6 x 0xFF`, `16 x target_mac`, optional SecureOn) into
/// `out`.
///
/// Rejects [`MacAddr::ZERO`] and [`MacAddr::BROADCAST`] with `Err(Status::INVALID_ARGUMENT)` and
/// buffers shorter than `WOL_MAGIC_LEN + password.len()` with `Err(Status::BUFFER_TOO_SMALL)`.
pub fn build_wol_magic_payload(
    target_mac: MacAddr,
    password: WolPassword,
    out: &mut [u8],
) -> Result<usize> {
    if !is_valid_target_mac(target_mac) {
        return Err(Status::INVALID_ARGUMENT);
    }
    let needed = WOL_MAGIC_LEN + password.len();
    if out.len() < needed {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    out[..WOL_SYNC_LEN].fill(0xFF);
    let mac_bytes = target_mac.octets();
    for i in 0..WOL_MAC_REPETITIONS {
        let start = WOL_SYNC_LEN + i * 6;
        out[start..start + 6].copy_from_slice(&mac_bytes);
    }
    let pw = password.as_slice();
    if !pw.is_empty() {
        out[WOL_MAGIC_LEN..needed].copy_from_slice(pw);
    }
    Ok(needed)
}

/// Encodes a Layer 2 Wake-on-LAN Ethernet II frame (`dst = ff:ff:ff:ff:ff:ff`,
/// `ethertype = 0x0842`) into `out`.
///
/// Rejects [`MacAddr::ZERO`] and [`MacAddr::BROADCAST`] as `target_mac` with
/// `Err(Status::INVALID_ARGUMENT)` and buffers shorter than `WOL_L2_FRAME_LEN + password.len()`
/// with `Err(Status::BUFFER_TOO_SMALL)`.
pub fn build_wol_l2_frame(
    src_mac: MacAddr,
    target_mac: MacAddr,
    password: WolPassword,
    out: &mut [u8],
) -> Result<usize> {
    if !is_valid_target_mac(target_mac) {
        return Err(Status::INVALID_ARGUMENT);
    }
    let needed = WOL_L2_FRAME_LEN + password.len();
    if out.len() < needed {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    let eth = EthernetHeader {
        dst_mac: MacAddr::BROADCAST,
        src_mac,
        ethertype: ETHERTYPE_WOL,
    };
    eth.encode(&mut out[..ETHERNET_HEADER_LEN])?;
    let payload_len =
        build_wol_magic_payload(target_mac, password, &mut out[ETHERNET_HEADER_LEN..needed])?;
    Ok(ETHERNET_HEADER_LEN + payload_len)
}

/// Encodes an Ethernet II + IPv4 + UDP Wake-on-LAN magic packet frame into `out`.
///
/// Rejects `dst_port == 0` or invalid `target_mac` ([`MacAddr::ZERO`] or [`MacAddr::BROADCAST`])
/// with `Err(Status::INVALID_ARGUMENT)`, and buffers shorter than
/// `WOL_UDP_FRAME_LEN + password.len()` with `Err(Status::BUFFER_TOO_SMALL)`.
#[allow(clippy::too_many_arguments)]
pub fn build_wol_udp_frame(
    src_mac: MacAddr,
    dst_mac: MacAddr,
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    dst_port: u16,
    target_mac: MacAddr,
    password: WolPassword,
    out: &mut [u8],
) -> Result<usize> {
    if dst_port == 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    let mut payload = [0u8; WOL_MAGIC_LEN + WOL_SECUREON_LEN_6];
    let payload_len = build_wol_magic_payload(target_mac, password, &mut payload)?;

    let mut params = UdpFrameParams::new(src_mac, dst_mac, src_ip, dst_ip, dst_port, dst_port);
    params.identification = ETHERTYPE_WOL;
    build_eth_ipv4_udp(&params, &payload[..payload_len], out)
}

/// Validates and parses an untrusted Wake-on-LAN magic payload.
///
/// Requires an exact length of `102`, `106`, or `108` bytes, six leading `0xFF` sync bytes, 16
/// identical copies of a non-zero, non-broadcast target MAC address, and 0, 4, or 6 trailing
/// SecureOn bytes. Returns `Err(Status::INVALID_ARGUMENT)` on any mismatch.
pub fn parse_wol_magic_payload(payload: &[u8]) -> Result<(MacAddr, WolPassword)> {
    let password = match payload.len() {
        WOL_MAGIC_LEN => WolPassword::None,
        len if len == WOL_MAGIC_LEN + WOL_SECUREON_LEN_4 => {
            let tail = &payload[WOL_MAGIC_LEN..];
            WolPassword::Len4([tail[0], tail[1], tail[2], tail[3]])
        }
        len if len == WOL_MAGIC_LEN + WOL_SECUREON_LEN_6 => {
            let tail = &payload[WOL_MAGIC_LEN..];
            WolPassword::Len6([tail[0], tail[1], tail[2], tail[3], tail[4], tail[5]])
        }
        _ => return Err(Status::INVALID_ARGUMENT),
    };

    for &b in &payload[..WOL_SYNC_LEN] {
        if b != 0xFF {
            return Err(Status::INVALID_ARGUMENT);
        }
    }

    let first = [
        payload[WOL_SYNC_LEN],
        payload[WOL_SYNC_LEN + 1],
        payload[WOL_SYNC_LEN + 2],
        payload[WOL_SYNC_LEN + 3],
        payload[WOL_SYNC_LEN + 4],
        payload[WOL_SYNC_LEN + 5],
    ];
    let target_mac = MacAddr::new(first);
    if !is_valid_target_mac(target_mac) {
        return Err(Status::INVALID_ARGUMENT);
    }

    for i in 1..WOL_MAC_REPETITIONS {
        let start = WOL_SYNC_LEN + i * 6;
        if payload[start..start + 6] != first {
            return Err(Status::INVALID_ARGUMENT);
        }
    }

    Ok((target_mac, password))
}

/// Parses an untrusted Ethernet II frame carrying a Layer 2 (`0x0842`) or IPv4 UDP (port `9` or
/// `7`) Wake-on-LAN magic packet.
///
/// Rejects truncated frames, other EtherTypes, non-UDP IPv4 packets, IPv4 fragments, bad
/// IPv4/UDP checksums, non-WoL UDP ports, and malformed magic payloads with
/// `Err(Status::INVALID_ARGUMENT)`.
pub fn parse_wol_magic_packet(frame: &[u8]) -> Result<WolMagicPacket> {
    let (eth, eth_payload) = EthernetHeader::parse(frame)?;
    match eth.ethertype {
        ETHERTYPE_WOL => {
            let (target_mac, password) = parse_wol_magic_payload(eth_payload)?;
            Ok(WolMagicPacket {
                target_mac,
                password,
                transport: WolTransport::EtherType,
                src_mac: eth.src_mac,
                src_ip: None,
            })
        }
        ETHERTYPE_IPV4 => {
            let parsed = parse_eth_ipv4_udp(frame).map_err(|_| Status::INVALID_ARGUMENT)?;
            if (parsed.ipv4.flags_frag_offset & IPV4_FRAG_MASK) != 0 {
                return Err(Status::INVALID_ARGUMENT);
            }
            if parsed.udp.dst_port != WOL_UDP_PORT && parsed.udp.dst_port != WOL_ALT_UDP_PORT {
                return Err(Status::INVALID_ARGUMENT);
            }
            let (target_mac, password) = parse_wol_magic_payload(parsed.payload)?;
            Ok(WolMagicPacket {
                target_mac,
                password,
                transport: WolTransport::Udp {
                    dst_port: parsed.udp.dst_port,
                },
                src_mac: parsed.eth.src_mac,
                src_ip: Some(parsed.ipv4.src_ip),
            })
        }
        _ => Err(Status::INVALID_ARGUMENT),
    }
}

/// Parses an untrusted Ethernet II frame carrying a Layer 2 (`0x0842`) or IPv4 UDP (explicit
/// `udp_port`) Wake-on-LAN magic packet.
///
/// Rejects `udp_port == 0` and any malformed or non-matching frame with
/// `Err(Status::INVALID_ARGUMENT)`.
pub fn parse_wol_magic_packet_with_port(frame: &[u8], udp_port: u16) -> Result<WolMagicPacket> {
    if udp_port == 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    let (eth, eth_payload) = EthernetHeader::parse(frame)?;
    match eth.ethertype {
        ETHERTYPE_WOL => {
            let (target_mac, password) = parse_wol_magic_payload(eth_payload)?;
            Ok(WolMagicPacket {
                target_mac,
                password,
                transport: WolTransport::EtherType,
                src_mac: eth.src_mac,
                src_ip: None,
            })
        }
        ETHERTYPE_IPV4 => {
            let parsed = parse_eth_ipv4_udp(frame).map_err(|_| Status::INVALID_ARGUMENT)?;
            if (parsed.ipv4.flags_frag_offset & IPV4_FRAG_MASK) != 0 {
                return Err(Status::INVALID_ARGUMENT);
            }
            if parsed.udp.dst_port != udp_port {
                return Err(Status::INVALID_ARGUMENT);
            }
            let (target_mac, password) = parse_wol_magic_payload(parsed.payload)?;
            Ok(WolMagicPacket {
                target_mac,
                password,
                transport: WolTransport::Udp {
                    dst_port: parsed.udp.dst_port,
                },
                src_mac: parsed.eth.src_mac,
                src_ip: Some(parsed.ipv4.src_ip),
            })
        }
        _ => Err(Status::INVALID_ARGUMENT),
    }
}

/// Saturating receive and validation counters maintained by [`WolDetector`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct WolStats {
    /// Total Wake-on-LAN magic packets accepted across Layer 2 and UDP transports.
    pub wakes_matched: u32,
    /// Layer 2 EtherType `0x0842` magic packets accepted.
    pub l2_wakes_matched: u32,
    /// IPv4 UDP magic packets accepted.
    pub udp_wakes_matched: u32,
    /// Valid magic packets rejected because `target_mac` did not match `local_mac`.
    pub rejected_target_mismatch: u32,
    /// Matching-target magic packets rejected because the SecureOn password did not match.
    pub rejected_bad_password: u32,
    /// EtherType `0x0842` frames or UDP frames to `udp_port` rejected as malformed payloads.
    pub rejected_malformed: u32,
}

impl WolStats {
    /// Returns zeroed counters usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            wakes_matched: 0,
            l2_wakes_matched: 0,
            udp_wakes_matched: 0,
            rejected_target_mismatch: 0,
            rejected_bad_password: 0,
            rejected_malformed: 0,
        }
    }
}

/// Zero-allocation fail-closed Wake-on-LAN RX detector for a single node MAC address.
///
/// Inspects incoming Ethernet II frames for Layer 2 (`0x0842`) and IPv4 UDP (`udp_port`, default
/// `9`) magic packets targeting `local_mac`, with optional constant-time SecureOn password
/// checking. Non-WoL traffic (ARP, LLDP, ICMPv4, TCP, or UDP to other ports) is ignored silently
/// without incrementing rejection counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WolDetector {
    local_mac: MacAddr,
    required_password: WolPassword,
    accept_l2: bool,
    accept_udp: bool,
    udp_port: u16,
    enabled: bool,
    stats: WolStats,
}

impl WolDetector {
    /// Creates an enabled detector for `local_mac` accepting Layer 2 (`0x0842`) and UDP port `9`
    /// magic packets with no SecureOn password requirement.
    pub const fn new(local_mac: MacAddr) -> Self {
        Self {
            local_mac,
            required_password: WolPassword::None,
            accept_l2: true,
            accept_udp: true,
            udp_port: WOL_UDP_PORT,
            enabled: true,
            stats: WolStats::zero(),
        }
    }

    /// Configures an optional SecureOn password required on accepted magic packets.
    pub const fn with_password(mut self, password: WolPassword) -> Self {
        self.required_password = password;
        self
    }

    /// Sets whether Layer 2 EtherType `0x0842` magic packets are inspected.
    pub const fn with_accept_l2(mut self, accept: bool) -> Self {
        self.accept_l2 = accept;
        self
    }

    /// Sets whether IPv4 UDP magic packets are inspected.
    pub const fn with_accept_udp(mut self, accept: bool) -> Self {
        self.accept_udp = accept;
        self
    }

    /// Sets the UDP destination port monitored for magic packets (`0` falls back to `9`).
    pub const fn with_udp_port(mut self, port: u16) -> Self {
        self.udp_port = if port == 0 { WOL_UDP_PORT } else { port };
        self
    }

    /// Sets whether wake detection starts enabled.
    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Enables or disables wake detection at runtime.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Updates or clears the required SecureOn password at runtime.
    pub fn set_password(&mut self, password: WolPassword) {
        self.required_password = password;
    }

    /// Returns `true` when wake detection is enabled.
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Returns `true` when Layer 2 EtherType `0x0842` detection is enabled.
    pub const fn accepts_l2(&self) -> bool {
        self.accept_l2
    }

    /// Returns `true` when IPv4 UDP detection is enabled.
    pub const fn accepts_udp(&self) -> bool {
        self.accept_udp
    }

    /// Returns the local target MAC address matched by this detector.
    pub const fn local_mac(&self) -> MacAddr {
        self.local_mac
    }

    /// Returns the required SecureOn password (`WolPassword::None` means no password required).
    pub const fn required_password(&self) -> WolPassword {
        self.required_password
    }

    /// Returns the monitored UDP destination port.
    pub const fn udp_port(&self) -> u16 {
        self.udp_port
    }

    /// Returns a snapshot of the cumulative wake and rejection counters.
    pub const fn stats(&self) -> WolStats {
        self.stats
    }

    /// Resets all counters to zero without altering detector settings.
    pub fn reset_stats(&mut self) {
        self.stats = WolStats::zero();
    }

    /// Inspects one untrusted Ethernet II frame and returns `Some(WolMagicPacket)` on a valid wake
    /// match.
    ///
    /// Non-WoL Ethernet frames, non-UDP IPv4 packets, IPv4 fragments, and UDP packets targeting
    /// ports other than `self.udp_port` return `None` silently without updating counters.
    pub fn handle_ethernet_frame(&mut self, frame: &[u8]) -> Option<WolMagicPacket> {
        if !self.enabled {
            return None;
        }
        let Ok((eth, eth_payload)) = EthernetHeader::parse(frame) else {
            return None;
        };

        let packet = match eth.ethertype {
            ETHERTYPE_WOL => {
                if !self.accept_l2 {
                    return None;
                }
                match parse_wol_magic_payload(eth_payload) {
                    Ok((target_mac, password)) => WolMagicPacket {
                        target_mac,
                        password,
                        transport: WolTransport::EtherType,
                        src_mac: eth.src_mac,
                        src_ip: None,
                    },
                    Err(_) => {
                        self.stats.rejected_malformed =
                            self.stats.rejected_malformed.saturating_add(1);
                        return None;
                    }
                }
            }
            ETHERTYPE_IPV4 => {
                if !self.accept_udp {
                    return None;
                }
                let Ok(parsed) = parse_eth_ipv4_udp(frame) else {
                    return None;
                };
                if (parsed.ipv4.flags_frag_offset & IPV4_FRAG_MASK) != 0 {
                    return None;
                }
                if parsed.udp.dst_port != self.udp_port {
                    return None;
                }
                match parse_wol_magic_payload(parsed.payload) {
                    Ok((target_mac, password)) => WolMagicPacket {
                        target_mac,
                        password,
                        transport: WolTransport::Udp {
                            dst_port: parsed.udp.dst_port,
                        },
                        src_mac: parsed.eth.src_mac,
                        src_ip: Some(parsed.ipv4.src_ip),
                    },
                    Err(_) => {
                        self.stats.rejected_malformed =
                            self.stats.rejected_malformed.saturating_add(1);
                        return None;
                    }
                }
            }
            _ => return None,
        };

        if packet.target_mac != self.local_mac {
            self.stats.rejected_target_mismatch =
                self.stats.rejected_target_mismatch.saturating_add(1);
            return None;
        }

        if !self.required_password.is_empty() && !self.required_password.ct_eq(packet.password) {
            self.stats.rejected_bad_password = self.stats.rejected_bad_password.saturating_add(1);
            return None;
        }

        self.stats.wakes_matched = self.stats.wakes_matched.saturating_add(1);
        match packet.transport {
            WolTransport::EtherType => {
                self.stats.l2_wakes_matched = self.stats.l2_wakes_matched.saturating_add(1);
            }
            WolTransport::Udp { .. } => {
                self.stats.udp_wakes_matched = self.stats.udp_wakes_matched.saturating_add(1);
            }
        }
        Some(packet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{
        IPV4_DEFAULT_TTL, IPV4_MIN_HEADER_LEN, build_eth_arp_frame, build_eth_ipv4_packet,
    };
    use crate::icmp::{
        ICMPV4_HEADER_LEN, ICMPV4_TYPE_ECHO_REQUEST, IP_PROTO_ICMPV4, internet_checksum,
    };
    use crate::link_local::{ArpOpcode, ArpPacket};

    const TARGET_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    const OTHER_MAC: MacAddr = MacAddr::new([0x02, 0x99, 0x88, 0x77, 0x66, 0x55]);
    const SENDER_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
    const SENDER_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 10);
    const BCAST_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 255);
    const PW4: WolPassword = WolPassword::Len4([0x12, 0x34, 0x56, 0x78]);
    const PW6: WolPassword = WolPassword::Len6([0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE]);

    #[test]
    fn const_constructors_and_password_ct_eq() {
        const DET: WolDetector = WolDetector::new(TARGET_MAC)
            .with_password(PW6)
            .with_accept_l2(true)
            .with_accept_udp(true)
            .with_udp_port(0)
            .with_enabled(true);
        const STATS: WolStats = DET.stats();
        const PORT: u16 = DET.udp_port();
        const EQ_SAME: bool = PW6.ct_eq(PW6);
        const EQ_DIFF: bool = PW6.ct_eq(WolPassword::Len6([0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFF]));
        const EQ_LEN_MISMATCH: bool = PW4.ct_eq(PW6);
        const EQ_NONE: bool = WolPassword::None.ct_eq(WolPassword::None);

        let det = DET;
        let port = PORT;
        let stats = STATS;
        let eq_same = EQ_SAME;
        let eq_diff = EQ_DIFF;
        let eq_len_mismatch = EQ_LEN_MISMATCH;
        let eq_none = EQ_NONE;
        assert_eq!(det.local_mac(), TARGET_MAC);
        assert_eq!(det.required_password(), PW6);
        assert!(det.accepts_l2());
        assert!(det.accepts_udp());
        assert!(det.is_enabled());
        assert_eq!(port, WOL_UDP_PORT);
        assert_eq!(stats, WolStats::zero());

        assert!(eq_same);
        assert!(!eq_diff);
        assert!(!eq_len_mismatch);
        assert!(eq_none);
        assert!(!WolPassword::None.ct_eq(PW4));
        assert!(!PW4.ct_eq(WolPassword::Len4([0x12, 0x34, 0x56, 0x79])));
        assert!(PW4.ct_eq(PW4));

        assert_eq!(WolPassword::None.len(), 0);
        assert!(WolPassword::None.is_empty());
        assert_eq!(WolPassword::None.as_slice(), &[]);
        assert_eq!(PW4.len(), 4);
        assert!(!PW4.is_empty());
        assert_eq!(PW4.as_slice(), &[0x12, 0x34, 0x56, 0x78]);
        assert_eq!(PW6.len(), 6);
        assert!(!PW6.is_empty());
        assert_eq!(PW6.as_slice(), &[0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE]);

        assert_eq!(WOL_MAGIC_LEN, 102);
        assert_eq!(WOL_L2_FRAME_LEN, 116);
        assert_eq!(WOL_L2_MAX_FRAME_LEN, 122);
        assert_eq!(WOL_UDP_FRAME_LEN, 144);
        assert_eq!(WOL_UDP_MAX_FRAME_LEN, 150);
    }

    #[test]
    fn payload_build_parse_and_fail_closed_validation() {
        let mut buf = [0u8; WOL_MAGIC_LEN + WOL_SECUREON_LEN_6];

        for (pw, expected_len) in [
            (WolPassword::None, WOL_MAGIC_LEN),
            (PW4, WOL_MAGIC_LEN + WOL_SECUREON_LEN_4),
            (PW6, WOL_MAGIC_LEN + WOL_SECUREON_LEN_6),
        ] {
            let n = build_wol_magic_payload(TARGET_MAC, pw, &mut buf).unwrap();
            assert_eq!(n, expected_len);
            assert_eq!(&buf[..WOL_SYNC_LEN], &[0xFF; WOL_SYNC_LEN]);
            assert_eq!(parse_wol_magic_payload(&buf[..n]), Ok((TARGET_MAC, pw)));
        }

        // Invalid target MACs rejected on build.
        assert_eq!(
            build_wol_magic_payload(MacAddr::ZERO, WolPassword::None, &mut buf),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_wol_magic_payload(MacAddr::BROADCAST, WolPassword::None, &mut buf),
            Err(Status::INVALID_ARGUMENT)
        );

        // Buffer too small rejected.
        assert_eq!(
            build_wol_magic_payload(TARGET_MAC, WolPassword::None, &mut buf[..WOL_MAGIC_LEN - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(
            build_wol_magic_payload(TARGET_MAC, PW6, &mut buf[..WOL_MAGIC_LEN + 5]),
            Err(Status::BUFFER_TOO_SMALL)
        );

        // Bad payload lengths rejected fail-closed.
        let mut valid = [0u8; WOL_MAGIC_LEN + 8];
        let _ = build_wol_magic_payload(TARGET_MAC, PW6, &mut valid).unwrap();
        for bad_len in [0, 6, 101, 103, 104, 105, 107, 109, 110] {
            assert_eq!(
                parse_wol_magic_payload(&valid[..bad_len]),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Corrupted sync byte rejected.
        let mut bad_sync = [0u8; WOL_MAGIC_LEN];
        let _ = build_wol_magic_payload(TARGET_MAC, WolPassword::None, &mut bad_sync).unwrap();
        bad_sync[3] = 0xFE;
        assert_eq!(
            parse_wol_magic_payload(&bad_sync),
            Err(Status::INVALID_ARGUMENT)
        );

        // Corrupted byte in 16th MAC repetition rejected.
        let mut bad_rep = [0u8; WOL_MAGIC_LEN];
        let _ = build_wol_magic_payload(TARGET_MAC, WolPassword::None, &mut bad_rep).unwrap();
        bad_rep[WOL_MAGIC_LEN - 1] ^= 0x01;
        assert_eq!(
            parse_wol_magic_payload(&bad_rep),
            Err(Status::INVALID_ARGUMENT)
        );

        // Zero and broadcast target MAC payloads rejected on parse.
        let mut zero_payload = [0u8; WOL_MAGIC_LEN];
        zero_payload[..WOL_SYNC_LEN].fill(0xFF);
        assert_eq!(
            parse_wol_magic_payload(&zero_payload),
            Err(Status::INVALID_ARGUMENT)
        );
        let bcast_payload = [0xFFu8; WOL_MAGIC_LEN];
        assert_eq!(
            parse_wol_magic_payload(&bcast_payload),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn l2_and_udp_frame_roundtrip_and_malformed_rejection() {
        let mut l2_buf = [0u8; WOL_L2_MAX_FRAME_LEN];
        let l2_len = build_wol_l2_frame(SENDER_MAC, TARGET_MAC, PW6, &mut l2_buf).unwrap();
        assert_eq!(l2_len, WOL_L2_MAX_FRAME_LEN);
        let parsed_l2 = parse_wol_magic_packet(&l2_buf[..l2_len]).unwrap();
        assert_eq!(
            parsed_l2,
            WolMagicPacket {
                target_mac: TARGET_MAC,
                password: PW6,
                transport: WolTransport::EtherType,
                src_mac: SENDER_MAC,
                src_ip: None,
            }
        );

        // L2 build error cases.
        assert_eq!(
            build_wol_l2_frame(SENDER_MAC, MacAddr::ZERO, WolPassword::None, &mut l2_buf),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_wol_l2_frame(
                SENDER_MAC,
                TARGET_MAC,
                WolPassword::None,
                &mut l2_buf[..WOL_L2_FRAME_LEN - 1]
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );

        // UDP port 9 and alternate port 7 round-trip.
        let mut udp_buf = [0u8; WOL_UDP_MAX_FRAME_LEN];
        let udp9_len = build_wol_udp_frame(
            SENDER_MAC,
            MacAddr::BROADCAST,
            SENDER_IP,
            BCAST_IP,
            WOL_UDP_PORT,
            TARGET_MAC,
            PW4,
            &mut udp_buf,
        )
        .unwrap();
        assert_eq!(udp9_len, WOL_UDP_FRAME_LEN + WOL_SECUREON_LEN_4);
        assert_eq!(
            parse_wol_magic_packet(&udp_buf[..udp9_len]),
            Ok(WolMagicPacket {
                target_mac: TARGET_MAC,
                password: PW4,
                transport: WolTransport::Udp {
                    dst_port: WOL_UDP_PORT,
                },
                src_mac: SENDER_MAC,
                src_ip: Some(SENDER_IP),
            })
        );

        let udp7_len = build_wol_udp_frame(
            SENDER_MAC,
            MacAddr::BROADCAST,
            SENDER_IP,
            BCAST_IP,
            WOL_ALT_UDP_PORT,
            TARGET_MAC,
            WolPassword::None,
            &mut udp_buf,
        )
        .unwrap();
        assert_eq!(udp7_len, WOL_UDP_FRAME_LEN);
        assert_eq!(
            parse_wol_magic_packet(&udp_buf[..udp7_len]),
            Ok(WolMagicPacket {
                target_mac: TARGET_MAC,
                password: WolPassword::None,
                transport: WolTransport::Udp {
                    dst_port: WOL_ALT_UDP_PORT,
                },
                src_mac: SENDER_MAC,
                src_ip: Some(SENDER_IP),
            })
        );

        // Custom UDP port rejected by default parser, accepted by *_with_port.
        let custom_len = build_wol_udp_frame(
            SENDER_MAC,
            MacAddr::BROADCAST,
            SENDER_IP,
            BCAST_IP,
            40_000,
            TARGET_MAC,
            WolPassword::None,
            &mut udp_buf,
        )
        .unwrap();
        assert_eq!(
            parse_wol_magic_packet(&udp_buf[..custom_len]),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            parse_wol_magic_packet_with_port(&udp_buf[..custom_len], 0),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            parse_wol_magic_packet_with_port(&udp_buf[..custom_len], 40_000),
            Ok(WolMagicPacket {
                target_mac: TARGET_MAC,
                password: WolPassword::None,
                transport: WolTransport::Udp { dst_port: 40_000 },
                src_mac: SENDER_MAC,
                src_ip: Some(SENDER_IP),
            })
        );

        // Port 0 rejected on build.
        assert_eq!(
            build_wol_udp_frame(
                SENDER_MAC,
                MacAddr::BROADCAST,
                SENDER_IP,
                BCAST_IP,
                0,
                TARGET_MAC,
                WolPassword::None,
                &mut udp_buf,
            ),
            Err(Status::INVALID_ARGUMENT)
        );

        // Fragmented IPv4 UDP WoL frame rejected even with valid IPv4 header checksum.
        let mut frag_buf = [0u8; WOL_UDP_FRAME_LEN];
        let frag_len = build_wol_udp_frame(
            SENDER_MAC,
            MacAddr::BROADCAST,
            SENDER_IP,
            BCAST_IP,
            WOL_UDP_PORT,
            TARGET_MAC,
            WolPassword::None,
            &mut frag_buf,
        )
        .unwrap();
        frag_buf[ETHERNET_HEADER_LEN + 6..ETHERNET_HEADER_LEN + 8]
            .copy_from_slice(&0x2000u16.to_be_bytes());
        frag_buf[ETHERNET_HEADER_LEN + 10] = 0;
        frag_buf[ETHERNET_HEADER_LEN + 11] = 0;
        let csum = internet_checksum(
            &frag_buf[ETHERNET_HEADER_LEN..ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN],
        )
        .to_be_bytes();
        frag_buf[ETHERNET_HEADER_LEN + 10] = csum[0];
        frag_buf[ETHERNET_HEADER_LEN + 11] = csum[1];
        assert_eq!(
            parse_wol_magic_packet(&frag_buf[..frag_len]),
            Err(Status::INVALID_ARGUMENT)
        );

        // Corrupted UDP checksum rejected.
        let mut bad_udp = [0u8; WOL_UDP_FRAME_LEN];
        let bad_udp_len = build_wol_udp_frame(
            SENDER_MAC,
            MacAddr::BROADCAST,
            SENDER_IP,
            BCAST_IP,
            WOL_UDP_PORT,
            TARGET_MAC,
            WolPassword::None,
            &mut bad_udp,
        )
        .unwrap();
        bad_udp[ETH_IPV4_UDP_HEADER_LEN - 1] ^= 0xFF;
        assert_eq!(
            parse_wol_magic_packet(&bad_udp[..bad_udp_len]),
            Err(Status::INVALID_ARGUMENT)
        );

        // Non-WoL EtherType rejected.
        let mut arp_buf = [0u8; 64];
        let arp = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: SENDER_MAC,
            sender_ip: SENDER_IP,
            target_mac: MacAddr::ZERO,
            target_ip: BCAST_IP,
        };
        let arp_len =
            build_eth_arp_frame(SENDER_MAC, MacAddr::BROADCAST, &arp, &mut arp_buf).unwrap();
        assert_eq!(
            parse_wol_magic_packet(&arp_buf[..arp_len]),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn detector_filtering_stats_password_and_silent_non_wol_ignore() {
        let mut det = WolDetector::new(TARGET_MAC);
        let mut l2_buf = [0u8; WOL_L2_MAX_FRAME_LEN];
        let mut udp_buf = [0u8; WOL_UDP_MAX_FRAME_LEN];
        let mut other_buf = [0u8; 160];

        // 1. Without required password, both passwordless and SecureOn packets wake.
        let l2_len =
            build_wol_l2_frame(SENDER_MAC, TARGET_MAC, WolPassword::None, &mut l2_buf).unwrap();
        let pkt1 = det.handle_ethernet_frame(&l2_buf[..l2_len]).unwrap();
        assert_eq!(pkt1.transport, WolTransport::EtherType);
        assert_eq!(pkt1.src_mac, SENDER_MAC);
        assert_eq!(pkt1.src_ip, None);

        let udp_len = build_wol_udp_frame(
            SENDER_MAC,
            MacAddr::BROADCAST,
            SENDER_IP,
            BCAST_IP,
            WOL_UDP_PORT,
            TARGET_MAC,
            PW4,
            &mut udp_buf,
        )
        .unwrap();
        let pkt2 = det.handle_ethernet_frame(&udp_buf[..udp_len]).unwrap();
        assert_eq!(
            pkt2.transport,
            WolTransport::Udp {
                dst_port: WOL_UDP_PORT
            }
        );
        assert_eq!(pkt2.src_ip, Some(SENDER_IP));
        assert_eq!(pkt2.password, PW4);

        // 2. Non-WoL frames (ARP, ICMPv4, UDP to other port, truncated) are silently ignored.
        let arp = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: SENDER_MAC,
            sender_ip: SENDER_IP,
            target_mac: MacAddr::ZERO,
            target_ip: BCAST_IP,
        };
        let arp_len =
            build_eth_arp_frame(SENDER_MAC, MacAddr::BROADCAST, &arp, &mut other_buf).unwrap();
        assert_eq!(det.handle_ethernet_frame(&other_buf[..arp_len]), None);

        let mut icmp = [0u8; ICMPV4_HEADER_LEN + 4];
        icmp[0] = ICMPV4_TYPE_ECHO_REQUEST;
        let csum = internet_checksum(&icmp).to_be_bytes();
        icmp[2] = csum[0];
        icmp[3] = csum[1];
        let icmp_len = build_eth_ipv4_packet(
            SENDER_MAC,
            TARGET_MAC,
            SENDER_IP,
            BCAST_IP,
            IP_PROTO_ICMPV4,
            IPV4_DEFAULT_TTL,
            1,
            &icmp,
            &mut other_buf,
        )
        .unwrap();
        assert_eq!(det.handle_ethernet_frame(&other_buf[..icmp_len]), None);

        let app_params =
            UdpFrameParams::new(SENDER_MAC, TARGET_MAC, SENDER_IP, BCAST_IP, 40_000, 5_800);
        let app_len = build_eth_ipv4_udp(&app_params, b"not-wol", &mut other_buf).unwrap();
        assert_eq!(det.handle_ethernet_frame(&other_buf[..app_len]), None);
        assert_eq!(det.handle_ethernet_frame(&[0u8; 8]), None);

        assert_eq!(
            det.stats(),
            WolStats {
                wakes_matched: 2,
                l2_wakes_matched: 1,
                udp_wakes_matched: 1,
                rejected_target_mismatch: 0,
                rejected_bad_password: 0,
                rejected_malformed: 0,
            }
        );

        // 3. Target mismatch increments rejected_target_mismatch.
        let wrong_target_len =
            build_wol_l2_frame(SENDER_MAC, OTHER_MAC, WolPassword::None, &mut l2_buf).unwrap();
        assert_eq!(det.handle_ethernet_frame(&l2_buf[..wrong_target_len]), None);
        assert_eq!(det.stats().rejected_target_mismatch, 1);

        // 4. Malformed L2 0x0842 and malformed UDP port 9 increment rejected_malformed.
        let mut bad_l2 = [0u8; 32];
        bad_l2[12..14].copy_from_slice(&ETHERTYPE_WOL.to_be_bytes());
        assert_eq!(det.handle_ethernet_frame(&bad_l2), None);

        let bad_udp_params = UdpFrameParams::new(
            SENDER_MAC,
            MacAddr::BROADCAST,
            SENDER_IP,
            BCAST_IP,
            40_001,
            WOL_UDP_PORT,
        );
        let bad_udp_len =
            build_eth_ipv4_udp(&bad_udp_params, b"bad-magic", &mut other_buf).unwrap();
        assert_eq!(det.handle_ethernet_frame(&other_buf[..bad_udp_len]), None);
        assert_eq!(det.stats().rejected_malformed, 2);

        // 5. Require 6-byte SecureOn password -> rejects missing/wrong, accepts exact match.
        det.set_password(PW6);
        assert_eq!(det.handle_ethernet_frame(&udp_buf[..udp_len]), None);
        assert_eq!(det.stats().rejected_bad_password, 1);

        let bad_pw6 = WolPassword::Len6([0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0x00]);
        let bad_pw_len = build_wol_l2_frame(SENDER_MAC, TARGET_MAC, bad_pw6, &mut l2_buf).unwrap();
        assert_eq!(det.handle_ethernet_frame(&l2_buf[..bad_pw_len]), None);
        assert_eq!(det.stats().rejected_bad_password, 2);

        let good_pw_len = build_wol_l2_frame(SENDER_MAC, TARGET_MAC, PW6, &mut l2_buf).unwrap();
        assert!(det.handle_ethernet_frame(&l2_buf[..good_pw_len]).is_some());
        assert_eq!(det.stats().wakes_matched, 3);
        assert_eq!(det.stats().l2_wakes_matched, 2);

        // 6. Disabling detector ignores everything without altering stats.
        let snap = det.stats();
        det.set_enabled(false);
        assert!(!det.is_enabled());
        assert_eq!(det.handle_ethernet_frame(&l2_buf[..good_pw_len]), None);
        assert_eq!(det.stats(), snap);

        // 7. Transport toggles and custom port.
        let mut udp_only = WolDetector::new(TARGET_MAC)
            .with_accept_l2(false)
            .with_udp_port(WOL_ALT_UDP_PORT);
        assert_eq!(udp_only.handle_ethernet_frame(&l2_buf[..good_pw_len]), None);
        let alt_len = build_wol_udp_frame(
            SENDER_MAC,
            MacAddr::BROADCAST,
            SENDER_IP,
            BCAST_IP,
            WOL_ALT_UDP_PORT,
            TARGET_MAC,
            WolPassword::None,
            &mut udp_buf,
        )
        .unwrap();
        assert!(
            udp_only
                .handle_ethernet_frame(&udp_buf[..alt_len])
                .is_some()
        );
        assert_eq!(udp_only.stats().udp_wakes_matched, 1);

        let mut l2_only = WolDetector::new(TARGET_MAC).with_accept_udp(false);
        assert_eq!(l2_only.handle_ethernet_frame(&udp_buf[..alt_len]), None);
        l2_only.reset_stats();
        assert_eq!(l2_only.stats(), WolStats::zero());
    }
}
