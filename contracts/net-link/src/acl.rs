//! Zero-allocation `#![no_std]` fail-closed network access control filter.
//!
//! Evaluates raw Ethernet II, ARP, LLDP, Wake-on-LAN, Layer 2 PTPv2, and IPv4 (ICMPv4, IGMP, TCP,
//! UDP) frames against ordered source CIDR rules, built-in private-LAN predicates (RFC 1918,
//! RFC 3927, RFC 1122), and an optional TCP/UDP destination port allowlist without heap
//! allocation, floating-point math, 64-bit division, or `unsafe` code.

use crate::Ipv4Addr;
use crate::frame::{
    ETHERNET_HEADER_LEN, ETHERTYPE_IPV4, IP_PROTO_UDP, IPV4_MIN_HEADER_LEN, UDP_HEADER_LEN,
};
use crate::icmp::{ICMPV4_HEADER_LEN, IP_PROTO_ICMPV4, verify_internet_checksum};
use crate::igmp::{IGMP_PACKET_LEN, IP_PROTO_IGMP};
use crate::link_local::{ARP_PACKET_LEN, ETHERTYPE_ARP};
use crate::lldp::{ETHERTYPE_LLDP, LLDP_MIN_FRAME_LEN};
use crate::ptp::{ETHERTYPE_PTP, PTP_L2_MIN_FRAME_LEN};
use crate::wol::{ETHERTYPE_WOL, WOL_L2_FRAME_LEN};
use lemnos_core::{Result, Status};

/// Default inline rule capacity for [`NetAclFilter`].
pub const DEFAULT_ACL_MAX_RULES: usize = 16;

/// Inline destination port allowlist capacity for [`NetAclFilter`].
pub const DEFAULT_ACL_MAX_ALLOWED_PORTS: usize = 16;

/// IPv4 protocol number for Transmission Control Protocol (`6`, IANA / RFC 9293).
pub const IP_PROTO_TCP: u8 = 6;

/// Minimum length in bytes of a TCP header without options (`data offset = 5`).
pub const TCP_MIN_HEADER_LEN: usize = 20;

/// IPv4 flags/fragment mask covering the More Fragments (`MF`) bit and 13-bit fragment offset.
const IPV4_FRAG_MASK: u16 = 0x3FFF;

/// Returns `true` when `ip` belongs to an RFC 1918 private IPv4 block
/// (`10.0.0.0/8`, `172.16.0.0/12`, or `192.168.0.0/16`).
pub const fn is_rfc1918(ip: Ipv4Addr) -> bool {
    let b = ip.octets();
    b[0] == 10 || (b[0] == 172 && (b[1] & 0xF0) == 16) || (b[0] == 192 && b[1] == 168)
}

/// Returns `true` when `ip` belongs to the RFC 3927 IPv4 link-local block (`169.254.0.0/16`).
pub const fn is_link_local_ipv4(ip: Ipv4Addr) -> bool {
    let b = ip.octets();
    b[0] == 169 && b[1] == 254
}

/// Returns `true` when `ip` belongs to the RFC 1122 IPv4 loopback block (`127.0.0.0/8`).
pub const fn is_loopback_ipv4(ip: Ipv4Addr) -> bool {
    ip.octets()[0] == 127
}

/// Returns `true` when `ip` is RFC 1918 private, RFC 3927 link-local, or RFC 1122 loopback.
pub const fn is_private_or_link_local(ip: Ipv4Addr) -> bool {
    is_rfc1918(ip) || is_link_local_ipv4(ip) || is_loopback_ipv4(ip)
}

/// IPv4 CIDR network block (`network/prefix_len`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Ipv4Cidr {
    /// Canonical network address with host bits cleared.
    pub network: Ipv4Addr,
    /// Prefix length in bits (`0..=32`).
    pub prefix_len: u8,
}

impl Ipv4Cidr {
    /// Wildcard CIDR block matching every IPv4 address (`0.0.0.0/0`).
    pub const ANY: Self = Self {
        network: Ipv4Addr::UNSPECIFIED,
        prefix_len: 0,
    };

    /// Creates a canonical CIDR block, capping `prefix_len` at `32` and clearing host bits.
    pub const fn new(network: Ipv4Addr, prefix_len: u8) -> Self {
        let clamped = if prefix_len > 32 { 32 } else { prefix_len };
        let mask = if clamped == 0 {
            0
        } else {
            !0u32 << (32 - clamped)
        };
        Self {
            network: Ipv4Addr::from_u32(network.to_u32() & mask),
            prefix_len: clamped,
        }
    }

    /// Creates a single-host `/32` CIDR block matching only `ip`.
    pub const fn host(ip: Ipv4Addr) -> Self {
        Self {
            network: ip,
            prefix_len: 32,
        }
    }

    /// Returns the big-endian 32-bit network mask for this CIDR prefix length.
    pub const fn mask(self) -> u32 {
        if self.prefix_len == 0 {
            0
        } else if self.prefix_len >= 32 {
            u32::MAX
        } else {
            !0u32 << (32 - self.prefix_len)
        }
    }

    /// Returns `true` when `ip` falls inside this CIDR block.
    pub const fn matches(self, ip: Ipv4Addr) -> bool {
        let m = self.mask();
        (ip.to_u32() & m) == (self.network.to_u32() & m)
    }
}

/// Policy action taken when an ACL rule matches or when falling back to the default policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AclAction {
    /// Permit the packet or frame.
    Allow,
    /// Reject the packet or frame.
    Deny,
}

/// Transport protocol selector for ACL rules and port allowlist entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AclProto {
    /// Match any IPv4 protocol number.
    Any,
    /// Match ICMPv4 (`IP_PROTO_ICMPV4`).
    Icmp,
    /// Match IGMP (`IP_PROTO_IGMP`).
    Igmp,
    /// Match TCP (`IP_PROTO_TCP`).
    Tcp,
    /// Match UDP (`IP_PROTO_UDP`).
    Udp,
}

impl AclProto {
    /// Returns `true` when this selector matches the IPv4 protocol number `ip_proto`.
    pub const fn matches_ip_proto(self, ip_proto: u8) -> bool {
        match self {
            Self::Any => true,
            Self::Icmp => ip_proto == IP_PROTO_ICMPV4,
            Self::Igmp => ip_proto == IP_PROTO_IGMP,
            Self::Tcp => ip_proto == IP_PROTO_TCP,
            Self::Udp => ip_proto == IP_PROTO_UDP,
        }
    }
}

/// Ordered source CIDR, protocol, and optional destination port ACL rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AclRule {
    /// Source IPv4 CIDR block matched by this rule.
    pub cidr: Ipv4Cidr,
    /// IPv4 transport protocol selector.
    pub proto: AclProto,
    /// Optional destination port (`None` matches any port; `Some(p)` matches TCP/UDP port `p`).
    pub dst_port: Option<u16>,
    /// Policy action applied when this rule matches.
    pub action: AclAction,
}

impl AclRule {
    /// Constructs an [`AclAction::Allow`] rule.
    pub const fn allow(cidr: Ipv4Cidr, proto: AclProto, dst_port: Option<u16>) -> Self {
        Self {
            cidr,
            proto,
            dst_port,
            action: AclAction::Allow,
        }
    }

    /// Constructs an [`AclAction::Deny`] rule.
    pub const fn deny(cidr: Ipv4Cidr, proto: AclProto, dst_port: Option<u16>) -> Self {
        Self {
            cidr,
            proto,
            dst_port,
            action: AclAction::Deny,
        }
    }

    const fn matches(&self, src_ip: Ipv4Addr, ip_proto: u8, dst_port: Option<u16>) -> bool {
        if !self.cidr.matches(src_ip) || !self.proto.matches_ip_proto(ip_proto) {
            return false;
        }
        match (self.dst_port, dst_port) {
            (None, _) => true,
            (Some(expected), Some(actual)) => expected == actual,
            (Some(_), None) => false,
        }
    }
}

/// Evaluation decision returned by [`NetAclFilter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AclDecision {
    /// Packet or frame is permitted.
    Allow,
    /// Denied by IP/CIDR policy, private-LAN gate, ARP deny, or fail-closed default.
    DenyIp,
    /// Denied by a port-specific deny rule or the destination port allowlist.
    DenyPort,
    /// Denied because the frame was truncated, malformed, fragmented, or unsupported.
    DenyMalformed,
}

impl AclDecision {
    /// Returns `true` when this decision is [`AclDecision::Allow`].
    pub const fn is_allowed(self) -> bool {
        matches!(self, Self::Allow)
    }
}

/// Saturating packet inspection counters maintained by [`NetAclFilter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct AclStats {
    /// Total packets or frames evaluated.
    pub inspected: u32,
    /// Total packets or frames allowed.
    pub allowed: u32,
    /// Total packets or frames denied for IP, CIDR, ARP, or default policy reasons.
    pub denied_ip: u32,
    /// Total packets or frames denied for destination port policy reasons.
    pub denied_port: u32,
    /// Total frames denied for malformed headers, IPv4 fragments, or unknown EtherTypes.
    pub denied_malformed: u32,
}

impl AclStats {
    /// Returns zeroed counters usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            inspected: 0,
            allowed: 0,
            denied_ip: 0,
            denied_port: 0,
            denied_malformed: 0,
        }
    }

    /// Returns `denied_ip + denied_port + denied_malformed` using saturating arithmetic.
    pub const fn total_denied(&self) -> u32 {
        self.denied_ip
            .saturating_add(self.denied_port)
            .saturating_add(self.denied_malformed)
    }
}

/// Allowed `(protocol, destination_port)` entry stored in [`NetAclFilter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PortAllowEntry {
    /// Allowed transport protocol ([`AclProto::Tcp`] or [`AclProto::Udp`]).
    pub proto: AclProto,
    /// Allowed destination port number.
    pub port: u16,
}

/// Fixed-capacity zero-allocation fail-closed Ethernet/IPv4 access control filter.
///
/// Evaluation precedence for IPv4 packets:
/// 1. Explicit rules in insertion order (first match wins). A matching `Deny` rule returns
///    [`AclDecision::DenyPort`] when `dst_port` is `Some(_)`, or [`AclDecision::DenyIp`]
///    otherwise.
/// 2. Private-LAN gate: when enabled, any source IPv4 outside RFC 1918, RFC 3927 link-local,
///    and RFC 1122 loopback is denied with [`AclDecision::DenyIp`].
/// 3. ICMPv4/IGMP policy: when `allow_icmp` is enabled, ICMPv4 packets are allowed; when
///    `allow_igmp` is enabled, IGMP packets are allowed.
/// 4. TCP/UDP port allowlist: when enabled, TCP and UDP packets must match an entry in the
///    allowlist or are denied with [`AclDecision::DenyPort`].
/// 5. Fallback to `default_action` ([`AclAction::Deny`] yields [`AclDecision::DenyIp`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetAclFilter<const MAX_RULES: usize = DEFAULT_ACL_MAX_RULES> {
    rules: [Option<AclRule>; MAX_RULES],
    rule_count: usize,
    port_allowlist: [Option<PortAllowEntry>; DEFAULT_ACL_MAX_ALLOWED_PORTS],
    port_allow_count: usize,
    enforce_port_allowlist: bool,
    default_action: AclAction,
    require_private_or_link_local: bool,
    allow_arp: bool,
    allow_icmp: bool,
    allow_igmp: bool,
    allow_lldp: bool,
    allow_wol: bool,
    allow_ptp: bool,
    stats: AclStats,
}

impl<const MAX_RULES: usize> NetAclFilter<MAX_RULES> {
    /// Creates a fail-closed filter with default deny, ARP allowed, and ICMP/IGMP/LLDP/WoL/PTPv2
    /// disabled.
    ///
    /// No explicit rules or port allowlist entries are installed, and the private-LAN gate is
    /// disabled until enabled via [`Self::with_private_lan_only`].
    pub const fn new() -> Self {
        Self {
            rules: [None; MAX_RULES],
            rule_count: 0,
            port_allowlist: [None; DEFAULT_ACL_MAX_ALLOWED_PORTS],
            port_allow_count: 0,
            enforce_port_allowlist: false,
            default_action: AclAction::Deny,
            require_private_or_link_local: false,
            allow_arp: true,
            allow_icmp: false,
            allow_igmp: false,
            allow_lldp: false,
            allow_wol: false,
            allow_ptp: false,
            stats: AclStats::zero(),
        }
    }

    /// Creates a fail-closed private-LAN filter.
    ///
    /// Permits ARP, LLDP, Layer 2 Wake-on-LAN, Layer 2 PTPv2, and private-LAN ICMPv4/IGMP, denies
    /// non-private/non-link-local/non-loopback source IPv4 addresses with [`AclDecision::DenyIp`],
    /// enforces the TCP/UDP port allowlist (denying all TCP/UDP ports with
    /// [`AclDecision::DenyPort`] until explicitly allowed via [`Self::allow_udp_port`] or
    /// [`Self::allow_tcp_port`]), and denies other IPv4 protocols with [`AclDecision::DenyIp`].
    pub const fn lan_only() -> Self {
        Self {
            rules: [None; MAX_RULES],
            rule_count: 0,
            port_allowlist: [None; DEFAULT_ACL_MAX_ALLOWED_PORTS],
            port_allow_count: 0,
            enforce_port_allowlist: true,
            default_action: AclAction::Deny,
            require_private_or_link_local: true,
            allow_arp: true,
            allow_icmp: true,
            allow_igmp: true,
            allow_lldp: true,
            allow_wol: true,
            allow_ptp: true,
            stats: AclStats::zero(),
        }
    }

    /// Sets the fallback action applied when no earlier rule or policy matches.
    pub const fn with_default_action(mut self, action: AclAction) -> Self {
        self.default_action = action;
        self
    }

    /// Enables or disables the private-LAN source IPv4 gate (RFC 1918, RFC 3927, RFC 1122).
    pub const fn with_private_lan_only(mut self, enabled: bool) -> Self {
        self.require_private_or_link_local = enabled;
        self
    }

    /// Sets whether valid Ethernet ARP frames are permitted.
    pub const fn with_allow_arp(mut self, allow: bool) -> Self {
        self.allow_arp = allow;
        self
    }

    /// Sets whether ICMPv4 packets passing earlier checks are permitted.
    pub const fn with_allow_icmp(mut self, allow: bool) -> Self {
        self.allow_icmp = allow;
        self
    }

    /// Sets whether IGMP packets passing earlier checks are permitted.
    pub const fn with_allow_igmp(mut self, allow: bool) -> Self {
        self.allow_igmp = allow;
        self
    }

    /// Sets whether valid Ethernet LLDP frames are permitted.
    pub const fn with_allow_lldp(mut self, allow: bool) -> Self {
        self.allow_lldp = allow;
        self
    }

    /// Sets whether valid Layer 2 Ethernet Wake-on-LAN frames (`0x0842`) are permitted.
    pub const fn with_allow_wol(mut self, allow: bool) -> Self {
        self.allow_wol = allow;
        self
    }

    /// Sets whether valid Layer 2 Ethernet PTPv2 frames (`0x88F7`) are permitted.
    pub const fn with_allow_ptp(mut self, allow: bool) -> Self {
        self.allow_ptp = allow;
        self
    }

    /// Enables or disables enforcement of the TCP/UDP destination port allowlist.
    pub const fn with_enforce_port_allowlist(mut self, enabled: bool) -> Self {
        self.enforce_port_allowlist = enabled;
        self
    }

    /// Appends an explicit ACL rule evaluated in insertion order.
    ///
    /// Returns `Err(Status::NO_MEMORY)` when all `MAX_RULES` slots are occupied.
    pub fn add_rule(&mut self, rule: AclRule) -> Result<()> {
        if self.rule_count >= MAX_RULES {
            return Err(Status::NO_MEMORY);
        }
        self.rules[self.rule_count] = Some(rule);
        self.rule_count += 1;
        Ok(())
    }

    /// Removes all explicit ACL rules.
    pub fn clear_rules(&mut self) {
        self.rules = [None; MAX_RULES];
        self.rule_count = 0;
    }

    /// Returns the number of installed explicit ACL rules.
    pub const fn rule_count(&self) -> usize {
        self.rule_count
    }

    /// Adds a UDP destination port to the allowlist and enables port allowlist enforcement.
    ///
    /// Deduplicates existing entries. Returns `Err(Status::INVALID_ARGUMENT)` when `port == 0`,
    /// or `Err(Status::NO_MEMORY)` when all [`DEFAULT_ACL_MAX_ALLOWED_PORTS`] slots are full.
    pub fn allow_udp_port(&mut self, port: u16) -> Result<()> {
        self.allow_port(AclProto::Udp, port)
    }

    /// Adds a TCP destination port to the allowlist and enables port allowlist enforcement.
    ///
    /// Deduplicates existing entries. Returns `Err(Status::INVALID_ARGUMENT)` when `port == 0`,
    /// or `Err(Status::NO_MEMORY)` when all [`DEFAULT_ACL_MAX_ALLOWED_PORTS`] slots are full.
    pub fn allow_tcp_port(&mut self, port: u16) -> Result<()> {
        self.allow_port(AclProto::Tcp, port)
    }

    fn allow_port(&mut self, proto: AclProto, port: u16) -> Result<()> {
        if port == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        for entry in self.port_allowlist[..self.port_allow_count]
            .iter()
            .flatten()
        {
            if entry.proto == proto && entry.port == port {
                self.enforce_port_allowlist = true;
                return Ok(());
            }
        }
        if self.port_allow_count >= DEFAULT_ACL_MAX_ALLOWED_PORTS {
            return Err(Status::NO_MEMORY);
        }
        self.port_allowlist[self.port_allow_count] = Some(PortAllowEntry { proto, port });
        self.port_allow_count += 1;
        self.enforce_port_allowlist = true;
        Ok(())
    }

    /// Clears all entries from the TCP/UDP destination port allowlist.
    ///
    /// Preserves the current `enforce_port_allowlist` setting so an enforcing filter remains
    /// fail-closed.
    pub fn clear_port_allowlist(&mut self) {
        self.port_allowlist = [None; DEFAULT_ACL_MAX_ALLOWED_PORTS];
        self.port_allow_count = 0;
    }

    /// Returns a snapshot of the saturating inspection counters.
    pub const fn stats(&self) -> AclStats {
        self.stats
    }

    /// Resets all inspection counters to zero.
    pub fn reset_stats(&mut self) {
        self.stats = AclStats::zero();
    }

    fn record(&mut self, decision: AclDecision) -> AclDecision {
        self.stats.inspected = self.stats.inspected.saturating_add(1);
        match decision {
            AclDecision::Allow => {
                self.stats.allowed = self.stats.allowed.saturating_add(1);
            }
            AclDecision::DenyIp => {
                self.stats.denied_ip = self.stats.denied_ip.saturating_add(1);
            }
            AclDecision::DenyPort => {
                self.stats.denied_port = self.stats.denied_port.saturating_add(1);
            }
            AclDecision::DenyMalformed => {
                self.stats.denied_malformed = self.stats.denied_malformed.saturating_add(1);
            }
        }
        decision
    }

    fn is_port_allowed(&self, ip_proto: u8, dst_port: Option<u16>) -> bool {
        let Some(port) = dst_port else {
            return false;
        };
        for entry in self.port_allowlist[..self.port_allow_count]
            .iter()
            .flatten()
        {
            if entry.proto.matches_ip_proto(ip_proto) && entry.port == port {
                return true;
            }
        }
        false
    }

    /// Evaluates a parsed IPv4 packet tuple `(src_ip, ip_proto, dst_port)` and updates stats.
    pub fn evaluate_ipv4(
        &mut self,
        src_ip: Ipv4Addr,
        ip_proto: u8,
        dst_port: Option<u16>,
    ) -> AclDecision {
        for rule in self.rules[..self.rule_count].iter().flatten() {
            if rule.matches(src_ip, ip_proto, dst_port) {
                let decision = match rule.action {
                    AclAction::Allow => AclDecision::Allow,
                    AclAction::Deny => {
                        if rule.dst_port.is_some() {
                            AclDecision::DenyPort
                        } else {
                            AclDecision::DenyIp
                        }
                    }
                };
                return self.record(decision);
            }
        }

        if self.require_private_or_link_local && !is_private_or_link_local(src_ip) {
            return self.record(AclDecision::DenyIp);
        }

        if ip_proto == IP_PROTO_ICMPV4 && self.allow_icmp {
            return self.record(AclDecision::Allow);
        }

        if ip_proto == IP_PROTO_IGMP && self.allow_igmp {
            return self.record(AclDecision::Allow);
        }

        if (ip_proto == IP_PROTO_UDP || ip_proto == IP_PROTO_TCP) && self.enforce_port_allowlist {
            let decision = if self.is_port_allowed(ip_proto, dst_port) {
                AclDecision::Allow
            } else {
                AclDecision::DenyPort
            };
            return self.record(decision);
        }

        let decision = match self.default_action {
            AclAction::Allow => AclDecision::Allow,
            AclAction::Deny => AclDecision::DenyIp,
        };
        self.record(decision)
    }

    /// Parses an untrusted Ethernet II frame fail-closed and evaluates it against this ACL.
    ///
    /// Rejects truncated frames, unknown EtherTypes, invalid IPv4 versions or header lengths,
    /// bad IPv4 header checksums, IPv4 fragments (`MF` or non-zero fragment offset), and
    /// truncated ICMPv4/TCP/UDP headers with [`AclDecision::DenyMalformed`].
    pub fn evaluate_ethernet_frame(&mut self, frame: &[u8]) -> AclDecision {
        if frame.len() < ETHERNET_HEADER_LEN {
            return self.record(AclDecision::DenyMalformed);
        }

        let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
        let eth_payload = &frame[ETHERNET_HEADER_LEN..];

        match ethertype {
            ETHERTYPE_ARP => {
                if eth_payload.len() < ARP_PACKET_LEN {
                    return self.record(AclDecision::DenyMalformed);
                }
                let decision = if self.allow_arp {
                    AclDecision::Allow
                } else {
                    AclDecision::DenyIp
                };
                self.record(decision)
            }
            ETHERTYPE_LLDP => {
                if frame.len() < LLDP_MIN_FRAME_LEN {
                    return self.record(AclDecision::DenyMalformed);
                }
                let decision = if self.allow_lldp {
                    AclDecision::Allow
                } else {
                    AclDecision::DenyIp
                };
                self.record(decision)
            }
            ETHERTYPE_WOL => {
                if frame.len() < WOL_L2_FRAME_LEN {
                    return self.record(AclDecision::DenyMalformed);
                }
                let decision = if self.allow_wol {
                    AclDecision::Allow
                } else {
                    AclDecision::DenyIp
                };
                self.record(decision)
            }
            ETHERTYPE_PTP => {
                if frame.len() < PTP_L2_MIN_FRAME_LEN {
                    return self.record(AclDecision::DenyMalformed);
                }
                let decision = if self.allow_ptp {
                    AclDecision::Allow
                } else {
                    AclDecision::DenyIp
                };
                self.record(decision)
            }
            ETHERTYPE_IPV4 => {
                if eth_payload.len() < IPV4_MIN_HEADER_LEN {
                    return self.record(AclDecision::DenyMalformed);
                }
                if (eth_payload[0] >> 4) != 4 {
                    return self.record(AclDecision::DenyMalformed);
                }
                let ihl_bytes = usize::from(eth_payload[0] & 0x0F) * 4;
                if ihl_bytes < IPV4_MIN_HEADER_LEN || ihl_bytes > eth_payload.len() {
                    return self.record(AclDecision::DenyMalformed);
                }
                let total_len = usize::from(u16::from_be_bytes([eth_payload[2], eth_payload[3]]));
                if total_len < ihl_bytes || total_len > eth_payload.len() {
                    return self.record(AclDecision::DenyMalformed);
                }
                if !verify_internet_checksum(&eth_payload[..ihl_bytes]) {
                    return self.record(AclDecision::DenyMalformed);
                }
                let flags_frag = u16::from_be_bytes([eth_payload[6], eth_payload[7]]);
                if (flags_frag & IPV4_FRAG_MASK) != 0 {
                    return self.record(AclDecision::DenyMalformed);
                }

                let proto = eth_payload[9];
                let src_ip = Ipv4Addr::new(
                    eth_payload[12],
                    eth_payload[13],
                    eth_payload[14],
                    eth_payload[15],
                );
                let l4 = &eth_payload[ihl_bytes..total_len];

                let dst_port = match proto {
                    IP_PROTO_UDP => {
                        if l4.len() < UDP_HEADER_LEN {
                            return self.record(AclDecision::DenyMalformed);
                        }
                        let udp_len = usize::from(u16::from_be_bytes([l4[4], l4[5]]));
                        if udp_len < UDP_HEADER_LEN || udp_len > l4.len() {
                            return self.record(AclDecision::DenyMalformed);
                        }
                        Some(u16::from_be_bytes([l4[2], l4[3]]))
                    }
                    IP_PROTO_TCP => {
                        if l4.len() < TCP_MIN_HEADER_LEN {
                            return self.record(AclDecision::DenyMalformed);
                        }
                        let data_offset_bytes = usize::from(l4[12] >> 4) * 4;
                        if data_offset_bytes < TCP_MIN_HEADER_LEN || data_offset_bytes > l4.len() {
                            return self.record(AclDecision::DenyMalformed);
                        }
                        Some(u16::from_be_bytes([l4[2], l4[3]]))
                    }
                    IP_PROTO_ICMPV4 => {
                        if l4.len() < ICMPV4_HEADER_LEN {
                            return self.record(AclDecision::DenyMalformed);
                        }
                        None
                    }
                    IP_PROTO_IGMP => {
                        if l4.len() < IGMP_PACKET_LEN {
                            return self.record(AclDecision::DenyMalformed);
                        }
                        None
                    }
                    _ => None,
                };

                self.evaluate_ipv4(src_ip, proto, dst_port)
            }
            _ => self.record(AclDecision::DenyMalformed),
        }
    }

    /// Evaluates `frame` and returns `true` only when the decision is [`AclDecision::Allow`].
    pub fn is_allowed(&mut self, frame: &[u8]) -> bool {
        self.evaluate_ethernet_frame(frame).is_allowed()
    }
}

impl<const MAX_RULES: usize> Default for NetAclFilter<MAX_RULES> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MacAddr;
    use crate::frame::{
        IPV4_DEFAULT_TTL, UdpFrameParams, build_eth_arp_frame, build_eth_ipv4_packet,
        build_eth_ipv4_udp,
    };
    use crate::icmp::{ICMPV4_TYPE_ECHO_REQUEST, internet_checksum};
    use crate::link_local::{ArpOpcode, ArpPacket};

    const SRC_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    const DST_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
    const DST_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 1);

    fn make_udp_frame(src_ip: Ipv4Addr, dst_port: u16, payload: &[u8], out: &mut [u8]) -> usize {
        let params = UdpFrameParams::new(SRC_MAC, DST_MAC, src_ip, DST_IP, 40_000, dst_port);
        build_eth_ipv4_udp(&params, payload, out).unwrap()
    }

    fn make_tcp_frame(
        src_ip: Ipv4Addr,
        dst_port: u16,
        data_offset_words: u8,
        payload: &[u8],
        out: &mut [u8],
    ) -> usize {
        let mut tcp = [0u8; 64];
        let hdr_len = usize::from(data_offset_words) * 4;
        let tcp_len = hdr_len + payload.len();
        tcp[0..2].copy_from_slice(&50_000u16.to_be_bytes());
        tcp[2..4].copy_from_slice(&dst_port.to_be_bytes());
        tcp[12] = data_offset_words << 4;
        tcp[13] = 0x02;
        tcp[hdr_len..tcp_len].copy_from_slice(payload);
        build_eth_ipv4_packet(
            SRC_MAC,
            DST_MAC,
            src_ip,
            DST_IP,
            IP_PROTO_TCP,
            IPV4_DEFAULT_TTL,
            0x0010,
            &tcp[..tcp_len],
            out,
        )
        .unwrap()
    }

    fn make_icmp_frame(src_ip: Ipv4Addr, out: &mut [u8]) -> usize {
        let mut icmp = [0u8; 16];
        let icmp_len = ICMPV4_HEADER_LEN + 4;
        icmp[0] = ICMPV4_TYPE_ECHO_REQUEST;
        icmp[4..6].copy_from_slice(&0x1234u16.to_be_bytes());
        icmp[6..8].copy_from_slice(&0x0001u16.to_be_bytes());
        icmp[ICMPV4_HEADER_LEN..icmp_len].copy_from_slice(b"ping");
        let csum = internet_checksum(&icmp[..icmp_len]).to_be_bytes();
        icmp[2] = csum[0];
        icmp[3] = csum[1];
        build_eth_ipv4_packet(
            SRC_MAC,
            DST_MAC,
            src_ip,
            DST_IP,
            IP_PROTO_ICMPV4,
            IPV4_DEFAULT_TTL,
            0x0020,
            &icmp[..icmp_len],
            out,
        )
        .unwrap()
    }

    fn make_arp_frame(sender_ip: Ipv4Addr, out: &mut [u8]) -> usize {
        let arp = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: SRC_MAC,
            sender_ip,
            target_mac: MacAddr::ZERO,
            target_ip: DST_IP,
        };
        build_eth_arp_frame(SRC_MAC, MacAddr::BROADCAST, &arp, out).unwrap()
    }

    #[test]
    fn ipv4_private_lan_predicates_boundaries() {
        // RFC 1918: 10.0.0.0/8
        assert!(!is_rfc1918(Ipv4Addr::new(9, 255, 255, 255)));
        assert!(is_rfc1918(Ipv4Addr::new(10, 0, 0, 0)));
        assert!(is_rfc1918(Ipv4Addr::new(10, 42, 1, 2)));
        assert!(is_rfc1918(Ipv4Addr::new(10, 255, 255, 255)));
        assert!(!is_rfc1918(Ipv4Addr::new(11, 0, 0, 0)));

        // RFC 1918: 172.16.0.0/12
        assert!(!is_rfc1918(Ipv4Addr::new(172, 15, 255, 255)));
        assert!(is_rfc1918(Ipv4Addr::new(172, 16, 0, 0)));
        assert!(is_rfc1918(Ipv4Addr::new(172, 24, 10, 5)));
        assert!(is_rfc1918(Ipv4Addr::new(172, 31, 255, 255)));
        assert!(!is_rfc1918(Ipv4Addr::new(172, 32, 0, 0)));

        // RFC 1918: 192.168.0.0/16
        assert!(!is_rfc1918(Ipv4Addr::new(192, 167, 255, 255)));
        assert!(is_rfc1918(Ipv4Addr::new(192, 168, 0, 0)));
        assert!(is_rfc1918(Ipv4Addr::new(192, 168, 255, 255)));
        assert!(!is_rfc1918(Ipv4Addr::new(192, 169, 0, 0)));

        // RFC 3927 link-local: 169.254.0.0/16
        assert!(!is_link_local_ipv4(Ipv4Addr::new(169, 253, 255, 255)));
        assert!(is_link_local_ipv4(Ipv4Addr::new(169, 254, 0, 0)));
        assert!(is_link_local_ipv4(Ipv4Addr::new(169, 254, 12, 34)));
        assert!(is_link_local_ipv4(Ipv4Addr::new(169, 254, 255, 255)));
        assert!(!is_link_local_ipv4(Ipv4Addr::new(169, 255, 0, 0)));

        // RFC 1122 loopback: 127.0.0.0/8
        assert!(!is_loopback_ipv4(Ipv4Addr::new(126, 255, 255, 255)));
        assert!(is_loopback_ipv4(Ipv4Addr::new(127, 0, 0, 0)));
        assert!(is_loopback_ipv4(Ipv4Addr::LOOPBACK));
        assert!(is_loopback_ipv4(Ipv4Addr::new(127, 255, 255, 255)));
        assert!(!is_loopback_ipv4(Ipv4Addr::new(128, 0, 0, 0)));

        // Combined predicate
        assert!(is_private_or_link_local(Ipv4Addr::new(10, 0, 0, 1)));
        assert!(is_private_or_link_local(Ipv4Addr::new(172, 16, 0, 1)));
        assert!(is_private_or_link_local(Ipv4Addr::new(172, 31, 255, 254)));
        assert!(is_private_or_link_local(Ipv4Addr::new(192, 168, 1, 10)));
        assert!(is_private_or_link_local(Ipv4Addr::new(169, 254, 1, 2)));
        assert!(is_private_or_link_local(Ipv4Addr::LOOPBACK));

        // Public, unspecified, multicast, broadcast are rejected
        for ip in [
            Ipv4Addr::new(8, 8, 8, 8),
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(224, 0, 0, 1),
            Ipv4Addr::new(255, 255, 255, 255),
            Ipv4Addr::new(172, 15, 255, 255),
            Ipv4Addr::new(172, 32, 0, 0),
        ] {
            assert!(!is_rfc1918(ip));
            assert!(!is_link_local_ipv4(ip));
            assert!(!is_loopback_ipv4(ip));
            assert!(!is_private_or_link_local(ip));
        }

        // Const evaluation check
        const CONST_PRIV: bool = is_private_or_link_local(Ipv4Addr::new(192, 168, 10, 5));
        const CONST_PUB: bool = is_private_or_link_local(Ipv4Addr::new(8, 8, 8, 8));
        let priv_ok = CONST_PRIV;
        let pub_ok = CONST_PUB;
        assert!(priv_ok);
        assert!(!pub_ok);
    }

    #[test]
    fn ipv4_cidr_matching_across_prefix_lengths() {
        // /0 matches all
        assert_eq!(Ipv4Cidr::ANY.mask(), 0);
        assert!(Ipv4Cidr::ANY.matches(Ipv4Addr::UNSPECIFIED));
        assert!(Ipv4Cidr::ANY.matches(Ipv4Addr::new(8, 8, 8, 8)));
        assert!(Ipv4Cidr::ANY.matches(Ipv4Addr::new(255, 255, 255, 255)));

        // /8 masks host bits
        let c8 = Ipv4Cidr::new(Ipv4Addr::new(10, 99, 88, 77), 8);
        assert_eq!(c8.network, Ipv4Addr::new(10, 0, 0, 0));
        assert_eq!(c8.prefix_len, 8);
        assert_eq!(c8.mask(), 0xFF00_0000);
        assert!(c8.matches(Ipv4Addr::new(10, 0, 0, 0)));
        assert!(c8.matches(Ipv4Addr::new(10, 255, 255, 255)));
        assert!(!c8.matches(Ipv4Addr::new(11, 0, 0, 0)));

        // /12
        let c12 = Ipv4Cidr::new(Ipv4Addr::new(172, 20, 1, 2), 12);
        assert_eq!(c12.network, Ipv4Addr::new(172, 16, 0, 0));
        assert_eq!(c12.mask(), 0xFFF0_0000);
        assert!(!c12.matches(Ipv4Addr::new(172, 15, 255, 255)));
        assert!(c12.matches(Ipv4Addr::new(172, 16, 0, 0)));
        assert!(c12.matches(Ipv4Addr::new(172, 31, 255, 255)));
        assert!(!c12.matches(Ipv4Addr::new(172, 32, 0, 0)));

        // /16
        let c16 = Ipv4Cidr::new(Ipv4Addr::new(192, 168, 42, 9), 16);
        assert_eq!(c16.network, Ipv4Addr::new(192, 168, 0, 0));
        assert_eq!(c16.mask(), 0xFFFF_0000);
        assert!(c16.matches(Ipv4Addr::new(192, 168, 255, 1)));
        assert!(!c16.matches(Ipv4Addr::new(192, 169, 0, 1)));

        // /24
        let c24 = Ipv4Cidr::new(Ipv4Addr::new(192, 168, 1, 200), 24);
        assert_eq!(c24.network, Ipv4Addr::new(192, 168, 1, 0));
        assert_eq!(c24.mask(), 0xFFFF_FF00);
        assert!(c24.matches(Ipv4Addr::new(192, 168, 1, 0)));
        assert!(c24.matches(Ipv4Addr::new(192, 168, 1, 255)));
        assert!(!c24.matches(Ipv4Addr::new(192, 168, 2, 1)));

        // /32 and prefix clamping > 32
        let host = Ipv4Cidr::host(Ipv4Addr::new(10, 42, 1, 2));
        assert_eq!(host.mask(), u32::MAX);
        assert!(host.matches(Ipv4Addr::new(10, 42, 1, 2)));
        assert!(!host.matches(Ipv4Addr::new(10, 42, 1, 3)));

        let clamped = Ipv4Cidr::new(Ipv4Addr::new(10, 42, 1, 2), 64);
        assert_eq!(clamped, host);

        // Unmasked literal struct still matches cleanly
        let raw = Ipv4Cidr {
            network: Ipv4Addr::new(10, 1, 2, 3),
            prefix_len: 8,
        };
        assert!(raw.matches(Ipv4Addr::new(10, 200, 100, 50)));
        assert!(!raw.matches(Ipv4Addr::new(11, 1, 2, 3)));
    }

    #[test]
    fn fail_closed_new_and_lan_only_const_constructors() {
        const FILTER_NEW: NetAclFilter = NetAclFilter::new();
        const FILTER_LAN: NetAclFilter = NetAclFilter::lan_only();

        let mut f_new = FILTER_NEW;
        assert_eq!(f_new.rule_count(), 0);

        let mut arp_buf = [0u8; 64];
        let arp_len = make_arp_frame(Ipv4Addr::new(192, 168, 1, 20), &mut arp_buf);
        let mut icmp_lan_buf = [0u8; 96];
        let icmp_lan_len = make_icmp_frame(Ipv4Addr::new(192, 168, 1, 20), &mut icmp_lan_buf);
        let mut icmp_pub_buf = [0u8; 96];
        let icmp_pub_len = make_icmp_frame(Ipv4Addr::new(8, 8, 8, 8), &mut icmp_pub_buf);
        let mut udp_lan_buf = [0u8; 96];
        let udp_lan_len =
            make_udp_frame(Ipv4Addr::new(192, 168, 1, 20), 53, b"q", &mut udp_lan_buf);
        let mut tcp_lan_buf = [0u8; 96];
        let tcp_lan_len =
            make_tcp_frame(Ipv4Addr::new(10, 0, 0, 5), 443, 5, b"hi", &mut tcp_lan_buf);
        let mut gre_lan_buf = [0u8; 96];
        let gre_lan_len = build_eth_ipv4_packet(
            SRC_MAC,
            DST_MAC,
            Ipv4Addr::new(192, 168, 1, 20),
            DST_IP,
            47,
            IPV4_DEFAULT_TTL,
            1,
            b"gre-body",
            &mut gre_lan_buf,
        )
        .unwrap();

        // NetAclFilter::new() allows ARP by default, denies ICMP/UDP/TCP fail-closed.
        assert_eq!(
            f_new.evaluate_ethernet_frame(&arp_buf[..arp_len]),
            AclDecision::Allow
        );
        assert_eq!(
            f_new.evaluate_ethernet_frame(&icmp_lan_buf[..icmp_lan_len]),
            AclDecision::DenyIp
        );
        assert_eq!(
            f_new.evaluate_ethernet_frame(&udp_lan_buf[..udp_lan_len]),
            AclDecision::DenyIp
        );
        assert_eq!(
            f_new.evaluate_ethernet_frame(&tcp_lan_buf[..tcp_lan_len]),
            AclDecision::DenyIp
        );

        // NetAclFilter::lan_only() allows ARP and private ICMP, denies public IP (DenyIp),
        // denies TCP/UDP until ports are added (DenyPort), and denies other protocols (DenyIp).
        let mut f_lan = FILTER_LAN;
        assert_eq!(
            f_lan.evaluate_ethernet_frame(&arp_buf[..arp_len]),
            AclDecision::Allow
        );
        assert_eq!(
            f_lan.evaluate_ethernet_frame(&icmp_lan_buf[..icmp_lan_len]),
            AclDecision::Allow
        );
        assert_eq!(
            f_lan.evaluate_ethernet_frame(&icmp_pub_buf[..icmp_pub_len]),
            AclDecision::DenyIp
        );
        assert_eq!(
            f_lan.evaluate_ethernet_frame(&udp_lan_buf[..udp_lan_len]),
            AclDecision::DenyPort
        );
        assert_eq!(
            f_lan.evaluate_ethernet_frame(&tcp_lan_buf[..tcp_lan_len]),
            AclDecision::DenyPort
        );
        assert_eq!(
            f_lan.evaluate_ethernet_frame(&gre_lan_buf[..gre_lan_len]),
            AclDecision::DenyIp
        );
    }

    #[test]
    fn cidr_rules_precedence_and_capacity_limit() {
        let mut acl: NetAclFilter<2> = NetAclFilter::new();
        let blocked_host = Ipv4Addr::new(192, 168, 1, 99);
        let allowed_host = Ipv4Addr::new(192, 168, 1, 50);

        acl.add_rule(AclRule::deny(
            Ipv4Cidr::host(blocked_host),
            AclProto::Any,
            None,
        ))
        .unwrap();
        acl.add_rule(AclRule::allow(
            Ipv4Cidr::new(Ipv4Addr::new(192, 168, 1, 0), 24),
            AclProto::Udp,
            Some(5800),
        ))
        .unwrap();
        assert_eq!(acl.rule_count(), 2);

        // Capacity exhausted
        assert_eq!(
            acl.add_rule(AclRule::allow(Ipv4Cidr::ANY, AclProto::Icmp, None)),
            Err(Status::NO_MEMORY)
        );

        assert_eq!(
            acl.evaluate_ipv4(blocked_host, IP_PROTO_UDP, Some(5800)),
            AclDecision::DenyIp
        );
        assert_eq!(
            acl.evaluate_ipv4(allowed_host, IP_PROTO_UDP, Some(5800)),
            AclDecision::Allow
        );
        assert_eq!(
            acl.evaluate_ipv4(allowed_host, IP_PROTO_UDP, Some(5801)),
            AclDecision::DenyIp
        );
        assert_eq!(
            acl.evaluate_ipv4(allowed_host, IP_PROTO_TCP, Some(5800)),
            AclDecision::DenyIp
        );

        // Port-specific deny rule produces DenyPort
        acl.clear_rules();
        assert_eq!(acl.rule_count(), 0);
        acl.add_rule(AclRule::deny(Ipv4Cidr::ANY, AclProto::Tcp, Some(23)))
            .unwrap();
        assert_eq!(
            acl.evaluate_ipv4(allowed_host, IP_PROTO_TCP, Some(23)),
            AclDecision::DenyPort
        );
    }

    #[test]
    fn port_allowlist_and_precedence_with_lan_only() {
        let mut acl: NetAclFilter = NetAclFilter::lan_only();

        // Port 0 is invalid
        assert_eq!(acl.allow_udp_port(0), Err(Status::INVALID_ARGUMENT));
        assert_eq!(acl.allow_tcp_port(0), Err(Status::INVALID_ARGUMENT));

        acl.allow_udp_port(5353).unwrap();
        // Deduplication does not fail or consume a second slot
        acl.allow_udp_port(5353).unwrap();
        acl.allow_tcp_port(80).unwrap();

        // Explicit deny on one LAN peer, explicit allow on one public peer
        let bad_lan = Ipv4Addr::new(192, 168, 1, 99);
        let good_lan = Ipv4Addr::new(192, 168, 1, 42);
        let good_pub = Ipv4Addr::new(203, 0, 113, 10);
        let bad_pub = Ipv4Addr::new(8, 8, 8, 8);

        acl.add_rule(AclRule::deny(Ipv4Cidr::host(bad_lan), AclProto::Any, None))
            .unwrap();
        acl.add_rule(AclRule::allow(
            Ipv4Cidr::host(good_pub),
            AclProto::Udp,
            Some(53),
        ))
        .unwrap();

        let mut buf = [0u8; 128];

        // Allowed LAN UDP 5353 and TCP 80
        let n = make_udp_frame(good_lan, 5353, b"mdns", &mut buf);
        assert_eq!(acl.evaluate_ethernet_frame(&buf[..n]), AclDecision::Allow);
        let n = make_tcp_frame(good_lan, 80, 5, b"GET /", &mut buf);
        assert_eq!(acl.evaluate_ethernet_frame(&buf[..n]), AclDecision::Allow);

        // Protocol separation: TCP 5353 and UDP 80 are denied by port
        let n = make_tcp_frame(good_lan, 5353, 5, b"", &mut buf);
        assert_eq!(
            acl.evaluate_ethernet_frame(&buf[..n]),
            AclDecision::DenyPort
        );
        let n = make_udp_frame(good_lan, 80, b"", &mut buf);
        assert_eq!(
            acl.evaluate_ethernet_frame(&buf[..n]),
            AclDecision::DenyPort
        );

        // Public IP to allowlisted port is denied by private-LAN gate (DenyIp)
        let n = make_udp_frame(bad_pub, 5353, b"pub", &mut buf);
        assert_eq!(acl.evaluate_ethernet_frame(&buf[..n]), AclDecision::DenyIp);

        // Explicit CIDR deny blocks LAN peer before allowlist
        let n = make_udp_frame(bad_lan, 5353, b"blocked", &mut buf);
        assert_eq!(acl.evaluate_ethernet_frame(&buf[..n]), AclDecision::DenyIp);

        // Explicit CIDR allow permits whitelisted public peer on UDP 53
        let n = make_udp_frame(good_pub, 53, b"dns", &mut buf);
        assert_eq!(acl.evaluate_ethernet_frame(&buf[..n]), AclDecision::Allow);

        // Filling all port allowlist slots hits NO_SPACE
        let mut full_acl: NetAclFilter = NetAclFilter::lan_only();
        for p in 1..=(DEFAULT_ACL_MAX_ALLOWED_PORTS as u16) {
            full_acl.allow_udp_port(1000 + p).unwrap();
        }
        assert_eq!(full_acl.allow_udp_port(9999), Err(Status::NO_MEMORY));
        // Duplicate of existing entry still succeeds when full
        full_acl.allow_udp_port(1001).unwrap();
        full_acl.clear_port_allowlist();
        assert_eq!(
            full_acl.evaluate_ipv4(good_lan, IP_PROTO_UDP, Some(1001)),
            AclDecision::DenyPort
        );
    }

    #[test]
    fn malformed_frames_fail_closed() {
        let mut acl: NetAclFilter = NetAclFilter::lan_only();
        acl.allow_udp_port(5800).unwrap();
        acl.allow_tcp_port(8080).unwrap();
        let src = Ipv4Addr::new(192, 168, 1, 10);

        // Truncated Ethernet (< 14 bytes)
        assert_eq!(acl.evaluate_ethernet_frame(&[]), AclDecision::DenyMalformed);
        assert_eq!(
            acl.evaluate_ethernet_frame(&[0u8; 13]),
            AclDecision::DenyMalformed
        );

        // Unknown EtherType (IPv6 0x86DD)
        let mut unknown_eth = [0u8; 64];
        unknown_eth[12..14].copy_from_slice(&0x86DDu16.to_be_bytes());
        assert_eq!(
            acl.evaluate_ethernet_frame(&unknown_eth),
            AclDecision::DenyMalformed
        );

        // Truncated ARP (< 42 bytes)
        let mut arp_buf = [0u8; 64];
        let arp_len = make_arp_frame(src, &mut arp_buf);
        assert_eq!(
            acl.evaluate_ethernet_frame(&arp_buf[..arp_len - 1]),
            AclDecision::DenyMalformed
        );

        // Truncated IPv4 (< 20 bytes after Ethernet)
        let mut short_ip = [0u8; ETHERNET_HEADER_LEN + 19];
        short_ip[12..14].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        assert_eq!(
            acl.evaluate_ethernet_frame(&short_ip),
            AclDecision::DenyMalformed
        );

        // Build valid UDP frame as template for corruption tests
        let mut valid_udp = [0u8; 128];
        let valid_udp_len = make_udp_frame(src, 5800, b"payload", &mut valid_udp);
        assert_eq!(
            acl.evaluate_ethernet_frame(&valid_udp[..valid_udp_len]),
            AclDecision::Allow
        );

        // Trailing Ethernet padding beyond IPv4 total_len is accepted
        assert_eq!(
            acl.evaluate_ethernet_frame(&valid_udp[..60]),
            AclDecision::Allow
        );

        // Bad IPv4 version (version = 6)
        let mut bad_ver = valid_udp;
        bad_ver[ETHERNET_HEADER_LEN] = 0x65;
        assert_eq!(
            acl.evaluate_ethernet_frame(&bad_ver[..valid_udp_len]),
            AclDecision::DenyMalformed
        );

        // Bad IPv4 IHL (< 5)
        let mut bad_ihl = valid_udp;
        bad_ihl[ETHERNET_HEADER_LEN] = 0x44;
        assert_eq!(
            acl.evaluate_ethernet_frame(&bad_ihl[..valid_udp_len]),
            AclDecision::DenyMalformed
        );

        // Bad IPv4 checksum
        let mut bad_csum = valid_udp;
        bad_csum[ETHERNET_HEADER_LEN + 10] ^= 0xFF;
        assert_eq!(
            acl.evaluate_ethernet_frame(&bad_csum[..valid_udp_len]),
            AclDecision::DenyMalformed
        );

        // IPv4 total_len exceeding frame length
        assert_eq!(
            acl.evaluate_ethernet_frame(&valid_udp[..valid_udp_len - 1]),
            AclDecision::DenyMalformed
        );

        // IPv4 fragmented packet (MF = 1) with valid recomputed checksum -> DenyMalformed
        let mut frag_mf = valid_udp;
        frag_mf[ETHERNET_HEADER_LEN + 6..ETHERNET_HEADER_LEN + 8]
            .copy_from_slice(&0x2000u16.to_be_bytes());
        frag_mf[ETHERNET_HEADER_LEN + 10] = 0;
        frag_mf[ETHERNET_HEADER_LEN + 11] = 0;
        let csum = internet_checksum(
            &frag_mf[ETHERNET_HEADER_LEN..ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN],
        )
        .to_be_bytes();
        frag_mf[ETHERNET_HEADER_LEN + 10] = csum[0];
        frag_mf[ETHERNET_HEADER_LEN + 11] = csum[1];
        assert_eq!(
            acl.evaluate_ethernet_frame(&frag_mf[..valid_udp_len]),
            AclDecision::DenyMalformed
        );

        // IPv4 non-zero fragment offset with valid checksum -> DenyMalformed
        let mut frag_off = valid_udp;
        frag_off[ETHERNET_HEADER_LEN + 6..ETHERNET_HEADER_LEN + 8]
            .copy_from_slice(&0x0008u16.to_be_bytes());
        frag_off[ETHERNET_HEADER_LEN + 10] = 0;
        frag_off[ETHERNET_HEADER_LEN + 11] = 0;
        let csum = internet_checksum(
            &frag_off[ETHERNET_HEADER_LEN..ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN],
        )
        .to_be_bytes();
        frag_off[ETHERNET_HEADER_LEN + 10] = csum[0];
        frag_off[ETHERNET_HEADER_LEN + 11] = csum[1];
        assert_eq!(
            acl.evaluate_ethernet_frame(&frag_off[..valid_udp_len]),
            AclDecision::DenyMalformed
        );

        // Truncated UDP (< 8 bytes L4)
        let mut trunc_udp = [0u8; 64];
        let trunc_udp_len = build_eth_ipv4_packet(
            SRC_MAC,
            DST_MAC,
            src,
            DST_IP,
            IP_PROTO_UDP,
            IPV4_DEFAULT_TTL,
            1,
            &[0u8; 7],
            &mut trunc_udp,
        )
        .unwrap();
        assert_eq!(
            acl.evaluate_ethernet_frame(&trunc_udp[..trunc_udp_len]),
            AclDecision::DenyMalformed
        );

        // UDP header with udp_len < 8
        let mut bad_udp_len = [0u8; 64];
        let bad_udp_l4 = [0x10, 0x00, 0x16, 0xA8, 0x00, 0x04, 0x00, 0x00];
        let bad_udp_frame_len = build_eth_ipv4_packet(
            SRC_MAC,
            DST_MAC,
            src,
            DST_IP,
            IP_PROTO_UDP,
            IPV4_DEFAULT_TTL,
            2,
            &bad_udp_l4,
            &mut bad_udp_len,
        )
        .unwrap();
        assert_eq!(
            acl.evaluate_ethernet_frame(&bad_udp_len[..bad_udp_frame_len]),
            AclDecision::DenyMalformed
        );

        // Truncated TCP (< 20 bytes L4)
        let mut trunc_tcp = [0u8; 64];
        let trunc_tcp_len = build_eth_ipv4_packet(
            SRC_MAC,
            DST_MAC,
            src,
            DST_IP,
            IP_PROTO_TCP,
            IPV4_DEFAULT_TTL,
            3,
            &[0u8; 19],
            &mut trunc_tcp,
        )
        .unwrap();
        assert_eq!(
            acl.evaluate_ethernet_frame(&trunc_tcp[..trunc_tcp_len]),
            AclDecision::DenyMalformed
        );

        // TCP header with invalid data offset (< 5 -> 16 bytes)
        let mut bad_tcp_doff = [0u8; 96];
        let bad_tcp_len = make_tcp_frame(src, 8080, 5, b"ok", &mut bad_tcp_doff);
        bad_tcp_doff[ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + 12] = 0x40;
        assert_eq!(
            acl.evaluate_ethernet_frame(&bad_tcp_doff[..bad_tcp_len]),
            AclDecision::DenyMalformed
        );

        // TCP header with data offset exceeding L4 length (offset = 8 -> 32 bytes > 22 bytes)
        let mut over_tcp_doff = [0u8; 96];
        let over_tcp_len = make_tcp_frame(src, 8080, 5, b"ok", &mut over_tcp_doff);
        over_tcp_doff[ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + 12] = 0x80;
        assert_eq!(
            acl.evaluate_ethernet_frame(&over_tcp_doff[..over_tcp_len]),
            AclDecision::DenyMalformed
        );

        // Truncated ICMP (< 8 bytes L4)
        let mut trunc_icmp = [0u8; 64];
        let trunc_icmp_len = build_eth_ipv4_packet(
            SRC_MAC,
            DST_MAC,
            src,
            DST_IP,
            IP_PROTO_ICMPV4,
            IPV4_DEFAULT_TTL,
            4,
            &[0u8; 7],
            &mut trunc_icmp,
        )
        .unwrap();
        assert_eq!(
            acl.evaluate_ethernet_frame(&trunc_icmp[..trunc_icmp_len]),
            AclDecision::DenyMalformed
        );

        // IPv4 with options (IHL = 6 -> 24-byte header) carrying valid UDP on allowed port
        let mut opt_frame = [0u8; 64];
        opt_frame[0..6].copy_from_slice(&DST_MAC.octets());
        opt_frame[6..12].copy_from_slice(&SRC_MAC.octets());
        opt_frame[12..14].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        let ip = &mut opt_frame[ETHERNET_HEADER_LEN..];
        ip[0] = 0x46; // IPv4, IHL = 6 (24 bytes)
        ip[2..4].copy_from_slice(&32u16.to_be_bytes()); // 24-byte IP + 8-byte UDP
        ip[6..8].copy_from_slice(&0x4000u16.to_be_bytes()); // DF
        ip[8] = 64;
        ip[9] = IP_PROTO_UDP;
        ip[12..16].copy_from_slice(&src.octets());
        ip[16..20].copy_from_slice(&DST_IP.octets());
        // 4 bytes of NOP options at ip[20..24]
        ip[20..24].copy_from_slice(&[1, 1, 1, 1]);
        let opt_csum = internet_checksum(&ip[..24]).to_be_bytes();
        ip[10] = opt_csum[0];
        ip[11] = opt_csum[1];
        // 8-byte UDP header at ip[24..32], dst_port = 5800
        ip[24..26].copy_from_slice(&40_000u16.to_be_bytes());
        ip[26..28].copy_from_slice(&5800u16.to_be_bytes());
        ip[28..30].copy_from_slice(&8u16.to_be_bytes());
        assert_eq!(
            acl.evaluate_ethernet_frame(&opt_frame[..ETHERNET_HEADER_LEN + 32]),
            AclDecision::Allow
        );
    }

    #[test]
    fn arp_icmp_toggles_and_exact_stats_counters() {
        let mut acl: NetAclFilter = NetAclFilter::lan_only()
            .with_allow_arp(false)
            .with_allow_icmp(false);
        acl.allow_udp_port(5800).unwrap();

        let lan = Ipv4Addr::new(192, 168, 1, 25);
        let pub_ip = Ipv4Addr::new(1, 1, 1, 1);

        let mut arp = [0u8; 64];
        let arp_len = make_arp_frame(lan, &mut arp);
        let mut icmp = [0u8; 96];
        let icmp_len = make_icmp_frame(lan, &mut icmp);
        let mut udp_ok = [0u8; 96];
        let udp_ok_len = make_udp_frame(lan, 5800, b"ok", &mut udp_ok);
        let mut udp_bad_port = [0u8; 96];
        let udp_bad_port_len = make_udp_frame(lan, 9999, b"no", &mut udp_bad_port);
        let mut udp_pub = [0u8; 96];
        let udp_pub_len = make_udp_frame(pub_ip, 5800, b"ext", &mut udp_pub);

        assert!(!acl.is_allowed(&arp[..arp_len])); // DenyIp (ARP disabled)
        assert!(!acl.is_allowed(&icmp[..icmp_len])); // DenyIp (ICMP disabled)
        assert!(acl.is_allowed(&udp_ok[..udp_ok_len])); // Allow
        assert!(!acl.is_allowed(&udp_bad_port[..udp_bad_port_len])); // DenyPort
        assert!(!acl.is_allowed(&udp_pub[..udp_pub_len])); // DenyIp (public IP)
        assert!(!acl.is_allowed(&[0u8; 5])); // DenyMalformed

        let stats = acl.stats();
        assert_eq!(stats.inspected, 6);
        assert_eq!(stats.allowed, 1);
        assert_eq!(stats.denied_ip, 3);
        assert_eq!(stats.denied_port, 1);
        assert_eq!(stats.denied_malformed, 1);
        assert_eq!(stats.total_denied(), 5);

        acl.reset_stats();
        assert_eq!(acl.stats(), AclStats::zero());

        // Enabling ICMP on NetAclFilter::new() allows ICMP while still denying UDP
        let mut icmp_only: NetAclFilter = NetAclFilter::new().with_allow_icmp(true);
        assert!(icmp_only.is_allowed(&icmp[..icmp_len]));
        assert!(!icmp_only.is_allowed(&udp_ok[..udp_ok_len]));
        assert_eq!(icmp_only.stats().allowed, 1);
        assert_eq!(icmp_only.stats().denied_ip, 1);

        // IGMP toggle and explicit AclProto::Igmp rule + truncated IGMP malformed check.
        assert!(AclProto::Igmp.matches_ip_proto(IP_PROTO_IGMP));
        assert!(!AclProto::Igmp.matches_ip_proto(IP_PROTO_ICMPV4));
        let mut igmp_toggle: NetAclFilter = NetAclFilter::lan_only().with_allow_igmp(false);
        assert_eq!(
            igmp_toggle.evaluate_ipv4(lan, IP_PROTO_IGMP, None),
            AclDecision::DenyIp
        );
        let mut igmp_lan: NetAclFilter = NetAclFilter::lan_only();
        assert_eq!(
            igmp_lan.evaluate_ipv4(lan, IP_PROTO_IGMP, None),
            AclDecision::Allow
        );
        assert_eq!(
            igmp_lan.evaluate_ipv4(pub_ip, IP_PROTO_IGMP, None),
            AclDecision::DenyIp
        );
        let mut trunc_igmp = [0u8; 64];
        let trunc_len = build_eth_ipv4_packet(
            SRC_MAC,
            DST_MAC,
            lan,
            DST_IP,
            IP_PROTO_IGMP,
            1,
            0x0030,
            &[0x11, 0x00, 0x00, 0x00],
            &mut trunc_igmp,
        )
        .unwrap();
        assert_eq!(
            igmp_lan.evaluate_ethernet_frame(&trunc_igmp[..trunc_len]),
            AclDecision::DenyMalformed
        );

        // LLDP policy: new() denies LLDP fail-closed, lan_only() permits LLDP,
        // with_allow_lldp toggles both, and frames shorter than LLDP_MIN_FRAME_LEN fail closed.
        let mut lldp_buf = [0u8; 128];
        let lldp_len = crate::lldp::build_lldp_frame(
            SRC_MAC,
            Some("Gi0/1"),
            120,
            Some("sw-poe-01"),
            None,
            Some(lan),
            1,
            &mut lldp_buf,
        )
        .unwrap();

        let mut f_new: NetAclFilter = NetAclFilter::new();
        assert_eq!(
            f_new.evaluate_ethernet_frame(&lldp_buf[..lldp_len]),
            AclDecision::DenyIp
        );
        let mut f_new_lldp: NetAclFilter = NetAclFilter::new().with_allow_lldp(true);
        assert_eq!(
            f_new_lldp.evaluate_ethernet_frame(&lldp_buf[..lldp_len]),
            AclDecision::Allow
        );
        let mut f_lan: NetAclFilter = NetAclFilter::lan_only();
        assert_eq!(
            f_lan.evaluate_ethernet_frame(&lldp_buf[..lldp_len]),
            AclDecision::Allow
        );
        let mut f_lan_no_lldp: NetAclFilter = NetAclFilter::lan_only().with_allow_lldp(false);
        assert_eq!(
            f_lan_no_lldp.evaluate_ethernet_frame(&lldp_buf[..lldp_len]),
            AclDecision::DenyIp
        );
        assert_eq!(
            f_lan.evaluate_ethernet_frame(&lldp_buf[..LLDP_MIN_FRAME_LEN - 1]),
            AclDecision::DenyMalformed
        );
        assert_eq!(
            f_lan_no_lldp.evaluate_ethernet_frame(&lldp_buf[..LLDP_MIN_FRAME_LEN - 1]),
            AclDecision::DenyMalformed
        );

        // Layer 2 Wake-on-LAN (0x0842) policy: new() denies fail-closed, lan_only() permits,
        // with_allow_wol toggles both, and frames shorter than WOL_L2_FRAME_LEN fail closed.
        let mut wol_buf = [0u8; crate::wol::WOL_L2_MAX_FRAME_LEN];
        let wol_len = crate::wol::build_wol_l2_frame(
            SRC_MAC,
            DST_MAC,
            crate::wol::WolPassword::None,
            &mut wol_buf,
        )
        .unwrap();

        let mut f_new_wol_default: NetAclFilter = NetAclFilter::new();
        assert_eq!(
            f_new_wol_default.evaluate_ethernet_frame(&wol_buf[..wol_len]),
            AclDecision::DenyIp
        );
        let mut f_new_wol_allow: NetAclFilter = NetAclFilter::new().with_allow_wol(true);
        assert_eq!(
            f_new_wol_allow.evaluate_ethernet_frame(&wol_buf[..wol_len]),
            AclDecision::Allow
        );
        let mut f_lan_wol: NetAclFilter = NetAclFilter::lan_only();
        assert_eq!(
            f_lan_wol.evaluate_ethernet_frame(&wol_buf[..wol_len]),
            AclDecision::Allow
        );
        let mut f_lan_no_wol: NetAclFilter = NetAclFilter::lan_only().with_allow_wol(false);
        assert_eq!(
            f_lan_no_wol.evaluate_ethernet_frame(&wol_buf[..wol_len]),
            AclDecision::DenyIp
        );
        assert_eq!(
            f_lan_wol.evaluate_ethernet_frame(&wol_buf[..WOL_L2_FRAME_LEN - 1]),
            AclDecision::DenyMalformed
        );
        assert_eq!(
            f_lan_no_wol.evaluate_ethernet_frame(&wol_buf[..WOL_L2_FRAME_LEN - 1]),
            AclDecision::DenyMalformed
        );

        // Layer 2 PTPv2 (0x88F7) policy: new() denies fail-closed, lan_only() permits,
        // with_allow_ptp toggles both, and frames shorter than PTP_L2_MIN_FRAME_LEN fail closed.
        let ptp_msg = crate::ptp::PtpMessage::Sync {
            header: crate::ptp::PtpHeader::new(
                crate::ptp::PtpMessageType::Sync,
                0,
                crate::ptp::PtpPortIdentity::from_mac(SRC_MAC, 1),
                1,
            ),
            origin_timestamp: crate::ptp::PtpTimestamp::ZERO,
        };
        let mut ptp_buf = [0u8; crate::ptp::PTP_L2_EVENT_FRAME_LEN];
        let ptp_len = crate::ptp::build_ptp_l2_frame(
            SRC_MAC,
            crate::ptp::PTP_L2_MULTICAST_MAC,
            &ptp_msg,
            &mut ptp_buf,
        )
        .unwrap();

        let mut f_new_ptp_default: NetAclFilter = NetAclFilter::new();
        assert_eq!(
            f_new_ptp_default.evaluate_ethernet_frame(&ptp_buf[..ptp_len]),
            AclDecision::DenyIp
        );
        let mut f_new_ptp_allow: NetAclFilter = NetAclFilter::new().with_allow_ptp(true);
        assert_eq!(
            f_new_ptp_allow.evaluate_ethernet_frame(&ptp_buf[..ptp_len]),
            AclDecision::Allow
        );
        let mut f_lan_ptp: NetAclFilter = NetAclFilter::lan_only();
        assert_eq!(
            f_lan_ptp.evaluate_ethernet_frame(&ptp_buf[..ptp_len]),
            AclDecision::Allow
        );
        let mut f_lan_no_ptp: NetAclFilter = NetAclFilter::lan_only().with_allow_ptp(false);
        assert_eq!(
            f_lan_no_ptp.evaluate_ethernet_frame(&ptp_buf[..ptp_len]),
            AclDecision::DenyIp
        );
        assert_eq!(
            f_lan_ptp.evaluate_ethernet_frame(&ptp_buf[..PTP_L2_MIN_FRAME_LEN - 1]),
            AclDecision::DenyMalformed
        );
        assert_eq!(
            f_lan_no_ptp.evaluate_ethernet_frame(&ptp_buf[..PTP_L2_MIN_FRAME_LEN - 1]),
            AclDecision::DenyMalformed
        );
    }
}
