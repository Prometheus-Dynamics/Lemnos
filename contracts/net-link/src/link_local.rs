//! Zero-allocation `#![no_std]` RFC 3927 IPv4 link-local address selector and RFC 826 ARP codec.
//!
//! Selects deterministic link-local addresses inside `169.254.1.0..=169.254.254.255` from a
//! hardware MAC address, steps to a distinct candidate on address conflict, and parses or encodes
//! 28-byte Ethernet/IPv4 ARP probes, announcements, and replies without heap allocation,
//! floating-point math, 64-bit division, or `unsafe` code.

use crate::{Ipv4Addr, Ipv4Config, MacAddr};
use lemnos_core::{Result, Status};

/// First IPv4 octet of the RFC 3927 link-local subnet (`169.254.0.0/16`).
pub const LINK_LOCAL_OCTET_0: u8 = 169;

/// Second IPv4 octet of the RFC 3927 link-local subnet (`169.254.0.0/16`).
pub const LINK_LOCAL_OCTET_1: u8 = 254;

/// CIDR prefix length for IPv4 link-local addresses (`/16`).
pub const LINK_LOCAL_PREFIX_LEN: u8 = 16;

/// Subnet mask for IPv4 link-local addresses (`255.255.0.0`).
pub const LINK_LOCAL_SUBNET_MASK: Ipv4Addr = Ipv4Addr::new(255, 255, 0, 0);

/// Number of usable RFC 3927 §2.1 link-local addresses (`169.254.1.0..=169.254.254.255`).
///
/// Excludes the reserved first (`169.254.0.0/24`) and last (`169.254.255.0/24`) blocks.
pub const LINK_LOCAL_POOL_SIZE: u32 = 254 * 256;

/// IEEE 802 EtherType for Address Resolution Protocol frames (`0x0806`).
pub const ETHERTYPE_ARP: u16 = 0x0806;

/// Wire length in bytes of an Ethernet/IPv4 ARP packet (RFC 826).
pub const ARP_PACKET_LEN: usize = 28;

/// ARP hardware type (`HTYPE`) for Ethernet (`1`).
pub const ARP_HTYPE_ETHERNET: u16 = 1;

/// ARP protocol type (`PTYPE`) for IPv4 (`0x0800`).
pub const ARP_PTYPE_IPV4: u16 = 0x0800;

/// ARP hardware address length (`HLEN`) for Ethernet MAC addresses (`6`).
pub const ARP_HLEN_ETHERNET: u8 = 6;

/// ARP protocol address length (`PLEN`) for IPv4 addresses (`4`).
pub const ARP_PLEN_IPV4: u8 = 4;

/// Returns `true` when `addr` is a usable RFC 3927 §2.1 IPv4 link-local address.
///
/// Accepts `169.254.1.0..=169.254.254.255` and rejects the reserved `169.254.0.x` and
/// `169.254.255.x` blocks.
pub const fn is_ipv4_link_local(addr: Ipv4Addr) -> bool {
    addr.0[0] == LINK_LOCAL_OCTET_0
        && addr.0[1] == LINK_LOCAL_OCTET_1
        && matches!(addr.0[2], 1..=254)
}

const fn mac_eq(a: MacAddr, b: MacAddr) -> bool {
    a.0[0] == b.0[0]
        && a.0[1] == b.0[1]
        && a.0[2] == b.0[2]
        && a.0[3] == b.0[3]
        && a.0[4] == b.0[4]
        && a.0[5] == b.0[5]
}

const fn ipv4_eq(a: Ipv4Addr, b: Ipv4Addr) -> bool {
    a.to_u32() == b.to_u32()
}

const fn ip_from_state(state: u32) -> Ipv4Addr {
    let idx = state % LINK_LOCAL_POOL_SIZE;
    let octet2 = ((idx >> 8) as u8) + 1;
    let octet3 = (idx & 0xFF) as u8;
    Ipv4Addr::new(LINK_LOCAL_OCTET_0, LINK_LOCAL_OCTET_1, octet2, octet3)
}

/// ARP operation code (`OPER`, RFC 826).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum ArpOpcode {
    /// ARP request (`1`).
    Request = 1,
    /// ARP reply (`2`).
    Reply = 2,
}

impl ArpOpcode {
    /// Decodes a raw big-endian 16-bit ARP operation code.
    pub const fn from_u16(v: u16) -> Option<Self> {
        match v {
            1 => Some(Self::Request),
            2 => Some(Self::Reply),
            _ => None,
        }
    }
}

/// Parsed Ethernet/IPv4 ARP packet (RFC 826).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ArpPacket {
    /// Operation code (`Request` or `Reply`).
    pub opcode: ArpOpcode,
    /// Sender Ethernet hardware address (`SHA`).
    pub sender_mac: MacAddr,
    /// Sender IPv4 protocol address (`SPA`).
    pub sender_ip: Ipv4Addr,
    /// Target Ethernet hardware address (`THA`).
    pub target_mac: MacAddr,
    /// Target IPv4 protocol address (`TPA`).
    pub target_ip: Ipv4Addr,
}

impl ArpPacket {
    /// Constructs an RFC 3927 §2.1.1 ARP probe for `target_ip`.
    ///
    /// Sets `sender_ip` to `0.0.0.0` and `target_mac` to `00:00:00:00:00:00`.
    pub const fn probe(sender_mac: MacAddr, target_ip: Ipv4Addr) -> Self {
        Self {
            opcode: ArpOpcode::Request,
            sender_mac,
            sender_ip: Ipv4Addr::UNSPECIFIED,
            target_mac: MacAddr::ZERO,
            target_ip,
        }
    }

    /// Constructs an RFC 3927 §2.4 ARP announcement for `local_ip`.
    ///
    /// Sets both `sender_ip` and `target_ip` to `local_ip` and `target_mac` to
    /// `00:00:00:00:00:00`.
    pub const fn announce(sender_mac: MacAddr, local_ip: Ipv4Addr) -> Self {
        Self {
            opcode: ArpOpcode::Request,
            sender_mac,
            sender_ip: local_ip,
            target_mac: MacAddr::ZERO,
            target_ip: local_ip,
        }
    }

    /// Constructs an ARP reply carrying the sender and target hardware/IPv4 addresses.
    pub const fn reply(
        sender_mac: MacAddr,
        sender_ip: Ipv4Addr,
        target_mac: MacAddr,
        target_ip: Ipv4Addr,
    ) -> Self {
        Self {
            opcode: ArpOpcode::Reply,
            sender_mac,
            sender_ip,
            target_mac,
            target_ip,
        }
    }

    /// Returns `true` when this packet is an RFC 3927 ARP probe.
    ///
    /// An ARP probe is an ARP request with `sender_ip == 0.0.0.0` and a specified `target_ip`.
    pub const fn is_probe(self) -> bool {
        matches!(self.opcode, ArpOpcode::Request)
            && self.sender_ip.is_unspecified()
            && !self.target_ip.is_unspecified()
    }

    /// Returns `true` when this packet is an RFC 3927 ARP announcement.
    ///
    /// An ARP announcement is an ARP request whose `sender_ip` and `target_ip` are equal and
    /// non-zero.
    pub const fn is_announcement(self) -> bool {
        matches!(self.opcode, ArpOpcode::Request)
            && !self.sender_ip.is_unspecified()
            && ipv4_eq(self.sender_ip, self.target_ip)
    }

    /// Parses an untrusted Ethernet/IPv4 ARP packet from `bytes`.
    ///
    /// Accepts trailing Ethernet padding beyond [`ARP_PACKET_LEN`]. Returns
    /// `Err(Status::INVALID_ARGUMENT)` when `bytes` is shorter than 28 bytes or when `HTYPE`,
    /// `PTYPE`, `HLEN`, `PLEN`, or `OPER` is unsupported.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < ARP_PACKET_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }

        let htype = u16::from_be_bytes([bytes[0], bytes[1]]);
        let ptype = u16::from_be_bytes([bytes[2], bytes[3]]);
        let hlen = bytes[4];
        let plen = bytes[5];
        let oper = u16::from_be_bytes([bytes[6], bytes[7]]);

        if htype != ARP_HTYPE_ETHERNET
            || ptype != ARP_PTYPE_IPV4
            || hlen != ARP_HLEN_ETHERNET
            || plen != ARP_PLEN_IPV4
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        let Some(opcode) = ArpOpcode::from_u16(oper) else {
            return Err(Status::INVALID_ARGUMENT);
        };

        Ok(Self {
            opcode,
            sender_mac: MacAddr::new([
                bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13],
            ]),
            sender_ip: Ipv4Addr::new(bytes[14], bytes[15], bytes[16], bytes[17]),
            target_mac: MacAddr::new([
                bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
            ]),
            target_ip: Ipv4Addr::new(bytes[24], bytes[25], bytes[26], bytes[27]),
        })
    }

    /// Encodes this packet as a 28-byte big-endian Ethernet/IPv4 ARP payload into `out`.
    pub fn encode(&self, out: &mut [u8; ARP_PACKET_LEN]) {
        out[0..2].copy_from_slice(&ARP_HTYPE_ETHERNET.to_be_bytes());
        out[2..4].copy_from_slice(&ARP_PTYPE_IPV4.to_be_bytes());
        out[4] = ARP_HLEN_ETHERNET;
        out[5] = ARP_PLEN_IPV4;
        out[6..8].copy_from_slice(&(self.opcode as u16).to_be_bytes());
        out[8..14].copy_from_slice(&self.sender_mac.octets());
        out[14..18].copy_from_slice(&self.sender_ip.octets());
        out[18..24].copy_from_slice(&self.target_mac.octets());
        out[24..28].copy_from_slice(&self.target_ip.octets());
    }
}

/// Outcome of processing an incoming ARP packet for an active local IPv4 address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArpAction {
    /// No response is needed and no address conflict was detected.
    Ignore,
    /// An ARP reply has been encoded into the caller's output buffer.
    Reply(ArpPacket),
    /// Another host is claiming the local IPv4 address.
    Conflict {
        /// Hardware MAC address of the conflicting peer.
        peer_mac: MacAddr,
    },
}

/// Checks whether `packet` signals an RFC 3927 §2.2.1 address conflict for `candidate_ip`.
///
/// Ignores echoed frames sent by `local_mac` and ignores unspecified candidate addresses.
/// Returns `true` when another host claims `candidate_ip` as its `sender_ip` or sends a
/// simultaneous ARP probe targeting `candidate_ip`.
pub const fn detect_link_local_conflict(
    local_mac: MacAddr,
    candidate_ip: Ipv4Addr,
    packet: &ArpPacket,
) -> bool {
    if candidate_ip.is_unspecified() || mac_eq(packet.sender_mac, local_mac) {
        return false;
    }
    ipv4_eq(packet.sender_ip, candidate_ip)
        || (packet.is_probe() && ipv4_eq(packet.target_ip, candidate_ip))
}

/// Processes an untrusted ARP payload for an active `(local_mac, local_ip)` pair.
///
/// Rejects `0.0.0.0` as `local_ip` and rejects malformed ARP payloads with
/// `Err(Status::INVALID_ARGUMENT)`. Ignores packets sent by `local_mac`. Reports
/// [`ArpAction::Conflict`] when another host uses `local_ip` as its `sender_ip`. Encodes an
/// ARP reply into `reply_buf` and returns [`ArpAction::Reply`] for ARP requests targeting
/// `local_ip`.
pub fn handle_arp_for_ipv4(
    local_mac: MacAddr,
    local_ip: Ipv4Addr,
    incoming: &[u8],
    reply_buf: &mut [u8; ARP_PACKET_LEN],
) -> Result<ArpAction> {
    if local_ip.is_unspecified() {
        return Err(Status::INVALID_ARGUMENT);
    }

    let pkt = ArpPacket::parse(incoming)?;
    if pkt.sender_mac == local_mac {
        return Ok(ArpAction::Ignore);
    }
    if pkt.sender_ip == local_ip {
        return Ok(ArpAction::Conflict {
            peer_mac: pkt.sender_mac,
        });
    }
    if pkt.opcode == ArpOpcode::Request && pkt.target_ip == local_ip {
        let reply = ArpPacket::reply(local_mac, local_ip, pkt.sender_mac, pkt.sender_ip);
        reply.encode(reply_buf);
        return Ok(ArpAction::Reply(reply));
    }

    Ok(ArpAction::Ignore)
}

/// Deterministic RFC 3927 IPv4 link-local candidate selector with conflict stepping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LinkLocalFallback {
    mac: MacAddr,
    state: u32,
    current: Ipv4Addr,
    conflicts: u16,
}

impl LinkLocalFallback {
    /// Seeds a deterministic link-local address selector from `mac` using 32-bit FNV-1a.
    pub const fn from_mac(mac: MacAddr) -> Self {
        let octets = mac.octets();
        let mut h: u32 = 0x811C_9DC5;
        let mut i = 0;
        while i < 6 {
            h ^= octets[i] as u32;
            h = h.wrapping_mul(0x0100_0193);
            i += 1;
        }
        let state = h ^ (h >> 16);
        let current = ip_from_state(state);
        Self {
            mac,
            state,
            current,
            conflicts: 0,
        }
    }

    /// Returns the local hardware MAC address.
    pub const fn mac(self) -> MacAddr {
        self.mac
    }

    /// Returns the currently selected IPv4 link-local address.
    pub const fn current_ip(self) -> Ipv4Addr {
        self.current
    }

    /// Returns the saturating count of recorded address conflicts.
    pub const fn conflict_count(self) -> u16 {
        self.conflicts
    }

    /// Returns a static `/16` [`Ipv4Config`] for the current link-local address.
    pub const fn ipv4_config(self) -> Ipv4Config {
        Ipv4Config::Static {
            addr: self.current,
            prefix_len: LINK_LOCAL_PREFIX_LEN,
            gateway: None,
            dns: None,
        }
    }

    /// Advances to a distinct RFC 3927 link-local candidate after a conflict and returns it.
    pub fn next_candidate_on_conflict(&mut self) -> Ipv4Addr {
        self.state = self
            .state
            .wrapping_mul(1_664_525)
            .wrapping_add(1_013_904_223);
        let mut candidate = ip_from_state(self.state);
        if candidate == self.current {
            self.state = self
                .state
                .wrapping_mul(1_664_525)
                .wrapping_add(1_013_904_223);
            candidate = ip_from_state(self.state);
        }
        self.conflicts = self.conflicts.saturating_add(1);
        self.current = candidate;
        self.current
    }

    /// Builds and encodes an ARP probe for the current candidate address.
    pub fn build_arp_probe(&self, out: &mut [u8; ARP_PACKET_LEN]) -> ArpPacket {
        let pkt = ArpPacket::probe(self.mac, self.current);
        pkt.encode(out);
        pkt
    }

    /// Builds and encodes an ARP announcement for the current candidate address.
    pub fn build_arp_announce(&self, out: &mut [u8; ARP_PACKET_LEN]) -> ArpPacket {
        let pkt = ArpPacket::announce(self.mac, self.current);
        pkt.encode(out);
        pkt
    }

    /// Returns `true` when `packet` conflicts with the current candidate address.
    pub const fn is_conflict(&self, packet: &ArpPacket) -> bool {
        detect_link_local_conflict(self.mac, self.current, packet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_and_link_local_range_bounds() {
        let oct0 = LINK_LOCAL_OCTET_0;
        let oct1 = LINK_LOCAL_OCTET_1;
        let prefix = LINK_LOCAL_PREFIX_LEN;
        let mask = LINK_LOCAL_SUBNET_MASK;
        let pool = LINK_LOCAL_POOL_SIZE;
        let ethertype = ETHERTYPE_ARP;
        let pkt_len = ARP_PACKET_LEN;
        let htype = ARP_HTYPE_ETHERNET;
        let ptype = ARP_PTYPE_IPV4;
        let hlen = ARP_HLEN_ETHERNET;
        let plen = ARP_PLEN_IPV4;

        assert_eq!(oct0, 169);
        assert_eq!(oct1, 254);
        assert_eq!(prefix, 16);
        assert_eq!(mask, Ipv4Addr::new(255, 255, 0, 0));
        assert_eq!(Ipv4Addr::netmask_from_prefix(prefix), Ok(mask));
        assert_eq!(pool, 65_024);
        assert_eq!(ethertype, 0x0806);
        assert_eq!(pkt_len, 28);
        assert_eq!(htype, 1);
        assert_eq!(ptype, 0x0800);
        assert_eq!(hlen, 6);
        assert_eq!(plen, 4);

        // RFC 3927 §2.1 valid range boundaries
        assert!(is_ipv4_link_local(Ipv4Addr::new(169, 254, 1, 0)));
        assert!(is_ipv4_link_local(Ipv4Addr::new(169, 254, 1, 255)));
        assert!(is_ipv4_link_local(Ipv4Addr::new(169, 254, 127, 42)));
        assert!(is_ipv4_link_local(Ipv4Addr::new(169, 254, 254, 0)));
        assert!(is_ipv4_link_local(Ipv4Addr::new(169, 254, 254, 255)));

        // Reserved first/last /24 blocks and non-link-local prefixes
        assert!(!is_ipv4_link_local(Ipv4Addr::new(169, 254, 0, 0)));
        assert!(!is_ipv4_link_local(Ipv4Addr::new(169, 254, 0, 1)));
        assert!(!is_ipv4_link_local(Ipv4Addr::new(169, 254, 0, 255)));
        assert!(!is_ipv4_link_local(Ipv4Addr::new(169, 254, 255, 0)));
        assert!(!is_ipv4_link_local(Ipv4Addr::new(169, 254, 255, 254)));
        assert!(!is_ipv4_link_local(Ipv4Addr::new(169, 254, 255, 255)));
        assert!(!is_ipv4_link_local(Ipv4Addr::new(169, 253, 1, 1)));
        assert!(!is_ipv4_link_local(Ipv4Addr::new(169, 255, 1, 1)));
        assert!(!is_ipv4_link_local(Ipv4Addr::new(10, 42, 1, 1)));
        assert!(!is_ipv4_link_local(Ipv4Addr::UNSPECIFIED));

        // Verify const evaluation of selector and packet constructors
        const CONST_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        const CONST_FB: LinkLocalFallback = LinkLocalFallback::from_mac(CONST_MAC);
        const CONST_IP: Ipv4Addr = CONST_FB.current_ip();
        const CONST_VALID: bool = is_ipv4_link_local(CONST_IP);
        const CONST_CFG: Ipv4Config = CONST_FB.ipv4_config();
        const CONST_PROBE: ArpPacket = ArpPacket::probe(CONST_MAC, CONST_IP);
        const CONST_PROBE_FLAG: bool = CONST_PROBE.is_probe();
        const CONST_ANNOUNCE: ArpPacket = ArpPacket::announce(CONST_MAC, CONST_IP);
        const CONST_ANNOUNCE_FLAG: bool = CONST_ANNOUNCE.is_announcement();
        const CONST_SELF_CONFLICT: bool = CONST_FB.is_conflict(&CONST_PROBE);

        let const_valid = CONST_VALID;
        let const_cfg = CONST_CFG;
        let const_probe_flag = CONST_PROBE_FLAG;
        let const_announce_flag = CONST_ANNOUNCE_FLAG;
        let const_self_conflict = CONST_SELF_CONFLICT;
        assert!(const_valid);
        assert_eq!(const_cfg.validate(), Ok(const_cfg));
        assert!(const_probe_flag);
        assert!(const_announce_flag);
        assert!(!const_self_conflict);
    }

    #[test]
    fn fallback_determinism_range_and_conflict_stepping() {
        let macs = [
            MacAddr::new([0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
            MacAddr::new([0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]),
            MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]),
            MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x02]),
            MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]),
            MacAddr::new([0x10, 0x22, 0x33, 0x0A, 0xBC, 0xDE]),
            MacAddr::new([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]),
            MacAddr::new([0x48, 0x57, 0x02, 0x99, 0x88, 0x77]),
        ];

        for mac in macs {
            let a = LinkLocalFallback::from_mac(mac);
            let b = LinkLocalFallback::from_mac(mac);
            assert_eq!(a, b);
            assert_eq!(a.mac(), mac);
            assert_eq!(a.conflict_count(), 0);

            let initial = a.current_ip();
            assert!(is_ipv4_link_local(initial));
            assert_eq!(
                a.ipv4_config(),
                Ipv4Config::Static {
                    addr: initial,
                    prefix_len: LINK_LOCAL_PREFIX_LEN,
                    gateway: None,
                    dns: None,
                }
            );
            assert_eq!(a.ipv4_config().validate(), Ok(a.ipv4_config()));

            let mut fb = a;
            let mut prev = initial;
            for step in 1u16..=32 {
                let next = fb.next_candidate_on_conflict();
                assert!(is_ipv4_link_local(next));
                assert_ne!(next, prev);
                assert_eq!(fb.current_ip(), next);
                assert_eq!(fb.conflict_count(), step);
                assert_eq!(
                    fb.ipv4_config(),
                    Ipv4Config::Static {
                        addr: next,
                        prefix_len: LINK_LOCAL_PREFIX_LEN,
                        gateway: None,
                        dns: None,
                    }
                );
                prev = next;
            }
        }

        // Consecutive MAC addresses select distinct starting link-local addresses
        let ip1 = LinkLocalFallback::from_mac(macs[2]).current_ip();
        let ip2 = LinkLocalFallback::from_mac(macs[3]).current_ip();
        assert_ne!(ip1, ip2);
    }

    #[test]
    fn arp_packet_encode_parse_roundtrip() {
        let local_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
        let local_ip = Ipv4Addr::new(169, 254, 42, 7);
        let peer_ip = Ipv4Addr::new(169, 254, 42, 9);

        // Probe round-trip and exact wire layout
        let probe = ArpPacket::probe(local_mac, local_ip);
        assert_eq!(probe.opcode, ArpOpcode::Request);
        assert_eq!(probe.sender_mac, local_mac);
        assert_eq!(probe.sender_ip, Ipv4Addr::UNSPECIFIED);
        assert_eq!(probe.target_mac, MacAddr::ZERO);
        assert_eq!(probe.target_ip, local_ip);
        assert!(probe.is_probe());
        assert!(!probe.is_announcement());

        let mut buf = [0xAAu8; ARP_PACKET_LEN];
        probe.encode(&mut buf);
        assert_eq!(&buf[0..2], &[0x00, 0x01]);
        assert_eq!(&buf[2..4], &[0x08, 0x00]);
        assert_eq!(buf[4], 6);
        assert_eq!(buf[5], 4);
        assert_eq!(&buf[6..8], &[0x00, 0x01]);
        assert_eq!(&buf[8..14], &local_mac.octets());
        assert_eq!(&buf[14..18], &[0, 0, 0, 0]);
        assert_eq!(&buf[18..24], &[0, 0, 0, 0, 0, 0]);
        assert_eq!(&buf[24..28], &local_ip.octets());
        assert_eq!(ArpPacket::parse(&buf), Ok(probe));

        // Trailing Ethernet frame padding is accepted
        let mut padded = [0u8; 46];
        padded[..ARP_PACKET_LEN].copy_from_slice(&buf);
        assert_eq!(ArpPacket::parse(&padded), Ok(probe));

        // Announce round-trip
        let announce = ArpPacket::announce(local_mac, local_ip);
        assert_eq!(announce.opcode, ArpOpcode::Request);
        assert_eq!(announce.sender_ip, local_ip);
        assert_eq!(announce.target_mac, MacAddr::ZERO);
        assert_eq!(announce.target_ip, local_ip);
        assert!(!announce.is_probe());
        assert!(announce.is_announcement());
        announce.encode(&mut buf);
        assert_eq!(ArpPacket::parse(&buf), Ok(announce));

        // Reply round-trip
        let reply = ArpPacket::reply(local_mac, local_ip, peer_mac, peer_ip);
        assert_eq!(reply.opcode, ArpOpcode::Reply);
        assert!(!reply.is_probe());
        assert!(!reply.is_announcement());
        reply.encode(&mut buf);
        assert_eq!(&buf[6..8], &[0x00, 0x02]);
        assert_eq!(ArpPacket::parse(&buf), Ok(reply));

        // Normal ARP Request is neither probe nor announcement
        let normal_req = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: peer_mac,
            sender_ip: peer_ip,
            target_mac: MacAddr::ZERO,
            target_ip: local_ip,
        };
        assert!(!normal_req.is_probe());
        assert!(!normal_req.is_announcement());

        // Fallback probe/announce builders write matching wire packets
        let fb = LinkLocalFallback::from_mac(local_mac);
        let built_probe = fb.build_arp_probe(&mut buf);
        assert_eq!(ArpPacket::parse(&buf), Ok(built_probe));
        assert!(built_probe.is_probe());
        assert_eq!(built_probe.target_ip, fb.current_ip());

        let built_ann = fb.build_arp_announce(&mut buf);
        assert_eq!(ArpPacket::parse(&buf), Ok(built_ann));
        assert!(built_ann.is_announcement());
        assert_eq!(built_ann.sender_ip, fb.current_ip());
        assert_eq!(built_ann.target_ip, fb.current_ip());
    }

    #[test]
    fn arp_packet_parse_rejects_malformed_inputs() {
        assert_eq!(ArpOpcode::from_u16(0), None);
        assert_eq!(ArpOpcode::from_u16(1), Some(ArpOpcode::Request));
        assert_eq!(ArpOpcode::from_u16(2), Some(ArpOpcode::Reply));
        assert_eq!(ArpOpcode::from_u16(3), None);

        let base_pkt = ArpPacket::probe(
            MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]),
            Ipv4Addr::new(169, 254, 10, 20),
        );
        let mut valid = [0u8; ARP_PACKET_LEN];
        base_pkt.encode(&mut valid);

        // Truncated packets
        assert_eq!(ArpPacket::parse(&[]), Err(Status::INVALID_ARGUMENT));
        assert_eq!(
            ArpPacket::parse(&valid[..ARP_PACKET_LEN - 1]),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad HTYPE
        let mut bad = valid;
        bad[0..2].copy_from_slice(&2u16.to_be_bytes());
        assert_eq!(ArpPacket::parse(&bad), Err(Status::INVALID_ARGUMENT));

        // Bad PTYPE (IPv6 EtherType instead of IPv4)
        let mut bad = valid;
        bad[2..4].copy_from_slice(&0x86DDu16.to_be_bytes());
        assert_eq!(ArpPacket::parse(&bad), Err(Status::INVALID_ARGUMENT));

        // Bad HLEN
        let mut bad = valid;
        bad[4] = 8;
        assert_eq!(ArpPacket::parse(&bad), Err(Status::INVALID_ARGUMENT));

        // Bad PLEN
        let mut bad = valid;
        bad[5] = 16;
        assert_eq!(ArpPacket::parse(&bad), Err(Status::INVALID_ARGUMENT));

        // Invalid OPER (0 and 3)
        let mut bad = valid;
        bad[6..8].copy_from_slice(&0u16.to_be_bytes());
        assert_eq!(ArpPacket::parse(&bad), Err(Status::INVALID_ARGUMENT));

        let mut bad = valid;
        bad[6..8].copy_from_slice(&3u16.to_be_bytes());
        assert_eq!(ArpPacket::parse(&bad), Err(Status::INVALID_ARGUMENT));
    }

    #[test]
    fn handle_arp_for_ipv4_replies_conflicts_and_ignores() {
        let local_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
        let local_ip = Ipv4Addr::new(169, 254, 12, 34);
        let peer_ip = Ipv4Addr::new(169, 254, 12, 99);
        let other_ip = Ipv4Addr::new(169, 254, 12, 100);

        let mut in_buf = [0u8; ARP_PACKET_LEN];
        let mut reply_buf = [0u8; ARP_PACKET_LEN];

        // Normal ARP Request targeting local_ip -> Reply
        let req = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: peer_mac,
            sender_ip: peer_ip,
            target_mac: MacAddr::ZERO,
            target_ip: local_ip,
        };
        req.encode(&mut in_buf);

        let expected_reply = ArpPacket::reply(local_mac, local_ip, peer_mac, peer_ip);
        let action = handle_arp_for_ipv4(local_mac, local_ip, &in_buf, &mut reply_buf).unwrap();
        assert_eq!(action, ArpAction::Reply(expected_reply));
        assert_eq!(ArpPacket::parse(&reply_buf), Ok(expected_reply));

        // Peer ARP Probe targeting our active local_ip -> Reply to defend active address
        let peer_probe = ArpPacket::probe(peer_mac, local_ip);
        peer_probe.encode(&mut in_buf);
        let expected_defend =
            ArpPacket::reply(local_mac, local_ip, peer_mac, Ipv4Addr::UNSPECIFIED);
        let action = handle_arp_for_ipv4(local_mac, local_ip, &in_buf, &mut reply_buf).unwrap();
        assert_eq!(action, ArpAction::Reply(expected_defend));
        assert_eq!(ArpPacket::parse(&reply_buf), Ok(expected_defend));

        // Peer claiming our local_ip as sender_ip -> Conflict
        let peer_announce = ArpPacket::announce(peer_mac, local_ip);
        peer_announce.encode(&mut in_buf);
        assert_eq!(
            handle_arp_for_ipv4(local_mac, local_ip, &in_buf, &mut reply_buf),
            Ok(ArpAction::Conflict { peer_mac })
        );

        let peer_reply_conflict = ArpPacket::reply(peer_mac, local_ip, local_mac, peer_ip);
        peer_reply_conflict.encode(&mut in_buf);
        assert_eq!(
            handle_arp_for_ipv4(local_mac, local_ip, &in_buf, &mut reply_buf),
            Ok(ArpAction::Conflict { peer_mac })
        );

        // Own MAC echo -> Ignore
        let own_announce = ArpPacket::announce(local_mac, local_ip);
        own_announce.encode(&mut in_buf);
        assert_eq!(
            handle_arp_for_ipv4(local_mac, local_ip, &in_buf, &mut reply_buf),
            Ok(ArpAction::Ignore)
        );

        // Unrelated target IP -> Ignore
        let unrelated = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: peer_mac,
            sender_ip: peer_ip,
            target_mac: MacAddr::ZERO,
            target_ip: other_ip,
        };
        unrelated.encode(&mut in_buf);
        assert_eq!(
            handle_arp_for_ipv4(local_mac, local_ip, &in_buf, &mut reply_buf),
            Ok(ArpAction::Ignore)
        );

        // Unrelated ARP Reply -> Ignore
        let unrelated_reply = ArpPacket::reply(peer_mac, peer_ip, local_mac, local_ip);
        unrelated_reply.encode(&mut in_buf);
        assert_eq!(
            handle_arp_for_ipv4(local_mac, local_ip, &in_buf, &mut reply_buf),
            Ok(ArpAction::Ignore)
        );

        // Rejects unspecified local_ip
        req.encode(&mut in_buf);
        assert_eq!(
            handle_arp_for_ipv4(local_mac, Ipv4Addr::UNSPECIFIED, &in_buf, &mut reply_buf),
            Err(Status::INVALID_ARGUMENT)
        );

        // Rejects truncated input
        assert_eq!(
            handle_arp_for_ipv4(local_mac, local_ip, &in_buf[..10], &mut reply_buf),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn detect_link_local_conflict_rfc3927_rules() {
        let local_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let peer_mac = MacAddr::new([0x02, 0x99, 0x88, 0x77, 0x66, 0x55]);
        let fb = LinkLocalFallback::from_mac(local_mac);
        let candidate = fb.current_ip();
        let other_ip = Ipv4Addr::new(169, 254, 1, 1);
        let distinct_other = if other_ip == candidate {
            Ipv4Addr::new(169, 254, 1, 2)
        } else {
            other_ip
        };

        // 1. Active owner claiming candidate via ARP reply or announcement
        let peer_reply = ArpPacket::reply(peer_mac, candidate, local_mac, Ipv4Addr::UNSPECIFIED);
        assert!(detect_link_local_conflict(
            local_mac,
            candidate,
            &peer_reply
        ));
        assert!(fb.is_conflict(&peer_reply));

        let peer_announce = ArpPacket::announce(peer_mac, candidate);
        assert!(detect_link_local_conflict(
            local_mac,
            candidate,
            &peer_announce
        ));
        assert!(fb.is_conflict(&peer_announce));

        // 2. Simultaneous ARP probe for the same candidate (RFC 3927 §2.2.1)
        let peer_probe = ArpPacket::probe(peer_mac, candidate);
        assert!(detect_link_local_conflict(
            local_mac,
            candidate,
            &peer_probe
        ));
        assert!(fb.is_conflict(&peer_probe));

        // 3. Own echo is never a conflict (probe or announcement)
        let own_probe = ArpPacket::probe(local_mac, candidate);
        assert!(!detect_link_local_conflict(
            local_mac, candidate, &own_probe
        ));
        assert!(!fb.is_conflict(&own_probe));

        let own_announce = ArpPacket::announce(local_mac, candidate);
        assert!(!detect_link_local_conflict(
            local_mac,
            candidate,
            &own_announce
        ));
        assert!(!fb.is_conflict(&own_announce));

        // 4. Non-probe request from another host asking who has candidate (sender_ip != candidate)
        let normal_lookup = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: peer_mac,
            sender_ip: distinct_other,
            target_mac: MacAddr::ZERO,
            target_ip: candidate,
        };
        assert!(!detect_link_local_conflict(
            local_mac,
            candidate,
            &normal_lookup
        ));
        assert!(!fb.is_conflict(&normal_lookup));

        // 5. Probe targeting a different IP is not a conflict
        let other_probe = ArpPacket::probe(peer_mac, distinct_other);
        assert!(!detect_link_local_conflict(
            local_mac,
            candidate,
            &other_probe
        ));
        assert!(!fb.is_conflict(&other_probe));

        // 6. Unspecified candidate never triggers a false conflict on a probe
        assert!(!detect_link_local_conflict(
            local_mac,
            Ipv4Addr::UNSPECIFIED,
            &peer_probe
        ));
    }
}
