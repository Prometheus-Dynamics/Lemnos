//! Zero-allocation `#![no_std]` static-IPv4 L2 Ethernet II link responder.
//!
//! [`StaticLinkResponder`] combines the crate's ARP, ICMPv4 Echo, DHCPv4, mDNS/DNS-SD, and SNTPv4
//! codecs behind a single Ethernet II frame entry point
//! ([`StaticLinkResponder::handle_ethernet_frame`]) and forwards remaining unicast, broadcast, or
//! multicast UDP datagrams to the caller without heap allocation, floating-point math, 64-bit
//! division, or `unsafe` code.

use crate::frame::{
    ETH_IPV4_UDP_HEADER_LEN, ETHERNET_HEADER_LEN, ETHERTYPE_IPV4, EthernetHeader, IP_PROTO_UDP,
    IPV4_MIN_HEADER_LEN, Ipv4Header, UDP_HEADER_LEN, UdpFrameParams, build_eth_arp_frame,
    build_eth_ipv4_udp, encode_eth_ipv4_udp_in_place, multicast_mac_for_ipv4, parse_udp_ipv4,
};
use crate::icmp::{IP_PROTO_ICMPV4, handle_icmpv4_echo_request};
use crate::link_local::{ARP_PACKET_LEN, ArpAction, ArpPacket, ETHERTYPE_ARP, handle_arp_for_ipv4};
use crate::mdns::{
    MDNS_MULTICAST_IPV4, MDNS_PORT, MdnsServiceConfig, build_mdns_announcement, handle_mdns_query,
};
use crate::sntp::{NtpTimestamp, SNTP_PACKET_LEN, SNTP_PORT, handle_sntp_client_request};
use crate::{
    DHCPV4_CLIENT_PORT, DHCPV4_MIN_REPLY_LEN, DHCPV4_SERVER_PORT, Dhcpv4OfferConfig, Ipv4Addr,
    MacAddr, UsbNcmIdentity, handle_dhcpv4_request,
};
use core::ops::Range;
use lemnos_core::{Result, Status};

/// Limited IPv4 broadcast address (`255.255.255.255`).
const IPV4_BROADCAST: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 255);

/// IPv4 Time-To-Live required for RFC 6762 §11 mDNS frames (`255`).
const MDNS_IPV4_TTL: u8 = 255;

/// RFC 1112 Ethernet multicast MAC address for `224.0.0.251` (`01:00:5e:00:00:fb`).
const MDNS_MULTICAST_MAC: MacAddr = match multicast_mac_for_ipv4(MDNS_MULTICAST_IPV4) {
    Some(mac) => mac,
    None => MacAddr::ZERO,
};

/// Outcome of processing an incoming Ethernet II frame with [`StaticLinkResponder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResponderAction {
    /// Frame was not handled and requires no reply or forwarding.
    Ignored,
    /// Complete L2 Ethernet II reply frame written into `reply_buf[..len]`.
    Reply(usize),
    /// ARP conflict: another station is claiming the responder's local IPv4 address.
    Conflict {
        /// Hardware MAC address of the conflicting peer.
        peer_mac: MacAddr,
    },
    /// Application UDP datagram addressed to this link, carrying payload slice bounds in
    /// `incoming`.
    ForwardUdp {
        /// Source Ethernet MAC address.
        src_mac: MacAddr,
        /// Source IPv4 address.
        src_ip: Ipv4Addr,
        /// Source UDP port.
        src_port: u16,
        /// Destination UDP port.
        dst_port: u16,
        /// Byte range of the validated UDP payload inside `incoming`.
        payload_range: Range<usize>,
    },
}

/// Saturating reply and malformed-frame counters maintained by [`StaticLinkResponder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ResponderStats {
    /// Total ARP reply frames emitted.
    pub arp_replies_sent: u32,
    /// Total ICMPv4 Echo Reply frames emitted.
    pub icmp_echo_replies_sent: u32,
    /// Total SNTPv4 server reply frames emitted.
    pub sntp_replies_sent: u32,
    /// Total malformed Ethernet, ARP, IPv4, ICMPv4, or UDP frames rejected.
    pub malformed_frames: u32,
}

impl ResponderStats {
    /// Returns zeroed counters usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            arp_replies_sent: 0,
            icmp_echo_replies_sent: 0,
            sntp_replies_sent: 0,
            malformed_frames: 0,
        }
    }
}

/// Zero-allocation L2 Ethernet II protocol responder for a static-IPv4 network link.
///
/// Handles ARP (including address conflict detection), ICMPv4 Echo, optional single-client
/// DHCPv4, optional mDNS/DNS-SD, and optional SNTPv4 replies directly into caller-provided frame
/// buffers, while forwarding other unicast, broadcast, and multicast UDP payloads to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticLinkResponder<'a> {
    /// Local hardware MAC address.
    pub mac: MacAddr,
    /// Local static IPv4 address.
    pub ipv4: Ipv4Addr,
    /// Optional single-client DHCPv4 offer configuration.
    pub dhcp: Option<Dhcpv4OfferConfig>,
    /// Optional mDNS and DNS-SD service advertisement configuration.
    pub mdns: Option<MdnsServiceConfig<'a>>,
    /// Optional SNTPv4 server stratum (`1..=15`) enabling UDP/123 replies.
    pub sntp_stratum: Option<u8>,
    /// Four-octet SNTPv4 reference clock identifier (defaults to `*b"LOCL"`).
    pub sntp_ref_id: [u8; 4],
    next_ip_id: u16,
    stats: ResponderStats,
}

struct IpPacketContext<'p> {
    incoming_len: usize,
    src_mac: MacAddr,
    ipv4: Ipv4Header,
    payload: &'p [u8],
}

#[derive(Clone, Copy)]
struct UdpMeta {
    src_mac: MacAddr,
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
}

impl<'a> StaticLinkResponder<'a> {
    /// Creates a responder for `(mac, ipv4)` with ARP and ICMPv4 Echo enabled and optional
    /// DHCPv4, mDNS, and SNTPv4 services disabled.
    pub const fn new(mac: MacAddr, ipv4: Ipv4Addr) -> Self {
        Self {
            mac,
            ipv4,
            dhcp: None,
            mdns: None,
            sntp_stratum: None,
            sntp_ref_id: *b"LOCL",
            next_ip_id: 1,
            stats: ResponderStats::zero(),
        }
    }

    /// Creates a responder pre-configured for a point-to-point [`UsbNcmIdentity`] with its
    /// matching single-client DHCPv4 offer enabled.
    pub const fn from_usb_ncm(id: &UsbNcmIdentity) -> Self {
        Self {
            mac: id.device_mac,
            ipv4: id.device_ip,
            dhcp: Some(Dhcpv4OfferConfig::from_usb_ncm(id)),
            mdns: None,
            sntp_stratum: None,
            sntp_ref_id: *b"LOCL",
            next_ip_id: 1,
            stats: ResponderStats::zero(),
        }
    }

    /// Enables the single-client DHCPv4 responder on UDP port 67.
    pub const fn with_dhcp(mut self, cfg: Dhcpv4OfferConfig) -> Self {
        self.dhcp = Some(cfg);
        self
    }

    /// Enables the mDNS/DNS-SD responder on UDP port 5353.
    pub const fn with_mdns(mut self, cfg: MdnsServiceConfig<'a>) -> Self {
        self.mdns = Some(cfg);
        self
    }

    /// Enables the SNTPv4 server responder on UDP port 123 with `stratum` and `ref_id`.
    pub const fn with_sntp(mut self, stratum: u8, ref_id: [u8; 4]) -> Self {
        self.sntp_stratum = Some(stratum);
        self.sntp_ref_id = ref_id;
        self
    }

    /// Returns `true` when the SNTPv4 server responder is enabled.
    pub const fn is_sntp_enabled(&self) -> bool {
        self.sntp_stratum.is_some()
    }

    /// Returns a snapshot of cumulative saturating responder counters.
    pub const fn stats(&self) -> ResponderStats {
        self.stats
    }

    /// Resets cumulative responder counters to zero without altering configuration.
    pub fn reset_stats(&mut self) {
        self.stats = ResponderStats::zero();
    }

    pub(crate) fn record_malformed(&mut self) {
        self.stats.malformed_frames = self.stats.malformed_frames.saturating_add(1);
    }

    /// Processes an untrusted incoming Ethernet II frame and writes any L2 reply into `reply_buf`.
    ///
    /// Ignores malformed frames, own-MAC echoes, frames targeting unrelated unicast MAC or IPv4
    /// addresses, and replies that do not fit into `reply_buf`. Never panics or allocates.
    pub fn handle_ethernet_frame(
        &mut self,
        incoming: &[u8],
        now_unix_us: u64,
        reply_buf: &mut [u8],
    ) -> ResponderAction {
        let Ok((eth, eth_payload)) = EthernetHeader::parse(incoming) else {
            self.record_malformed();
            return ResponderAction::Ignored;
        };
        if eth.src_mac == self.mac {
            return ResponderAction::Ignored;
        }
        if eth.dst_mac != self.mac
            && eth.dst_mac != MacAddr::BROADCAST
            && !eth.dst_mac.is_multicast()
        {
            return ResponderAction::Ignored;
        }

        match eth.ethertype {
            ETHERTYPE_ARP => self.handle_arp(eth.src_mac, eth_payload, reply_buf),
            ETHERTYPE_IPV4 => {
                self.handle_ipv4(incoming.len(), &eth, eth_payload, now_unix_us, reply_buf)
            }
            _ => ResponderAction::Ignored,
        }
    }

    /// Builds an unsolicited gratuitous mDNS announcement Ethernet II + IPv4 + UDP frame into
    /// `out` targeting `224.0.0.251:5353` (`01:00:5e:00:00:fb`, IPv4 TTL `255`).
    ///
    /// Returns `Err(Status::FAILED_PRECONDITION)` when [`Self::mdns`] is `None`,
    /// `Err(Status::INVALID_ARGUMENT)` when the mDNS configuration is invalid, or
    /// `Err(Status::BUFFER_TOO_SMALL)` when `out` cannot hold the complete frame.
    pub fn build_mdns_announcement_frame(&mut self, out: &mut [u8]) -> Result<usize> {
        let Some(mdns_cfg) = self.mdns else {
            return Err(Status::FAILED_PRECONDITION);
        };
        mdns_cfg.validate()?;
        if out.len() <= ETH_IPV4_UDP_HEADER_LEN {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        let mdns_len = build_mdns_announcement(&mdns_cfg, &mut out[ETH_IPV4_UDP_HEADER_LEN..])?;
        let mut params = UdpFrameParams::new(
            self.mac,
            MDNS_MULTICAST_MAC,
            self.ipv4,
            MDNS_MULTICAST_IPV4,
            MDNS_PORT,
            MDNS_PORT,
        );
        params.ttl = MDNS_IPV4_TTL;
        params.identification = self.alloc_ip_id();
        encode_eth_ipv4_udp_in_place(&params, mdns_len, out)
    }

    /// Builds a 42-byte broadcast gratuitous ARP announcement Ethernet II frame into `out`.
    ///
    /// Returns `Ok(42)` on success, `Err(Status::INVALID_ARGUMENT)` when `self.ipv4` is
    /// `0.0.0.0`, or `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < 42`.
    pub fn build_arp_announcement_frame(&self, out: &mut [u8]) -> Result<usize> {
        if self.ipv4.is_unspecified() {
            return Err(Status::INVALID_ARGUMENT);
        }
        let arp = ArpPacket::announce(self.mac, self.ipv4);
        build_eth_arp_frame(self.mac, MacAddr::BROADCAST, &arp, out)
    }

    fn alloc_ip_id(&mut self) -> u16 {
        let id = self.next_ip_id;
        self.next_ip_id = self.next_ip_id.wrapping_add(1);
        if self.next_ip_id == 0 {
            self.next_ip_id = 1;
        }
        id
    }

    fn handle_arp(
        &mut self,
        peer_eth_mac: MacAddr,
        eth_payload: &[u8],
        reply_buf: &mut [u8],
    ) -> ResponderAction {
        let mut arp_reply = [0u8; ARP_PACKET_LEN];
        match handle_arp_for_ipv4(self.mac, self.ipv4, eth_payload, &mut arp_reply) {
            Ok(ArpAction::Conflict { peer_mac }) => ResponderAction::Conflict { peer_mac },
            Ok(ArpAction::Reply(pkt)) => {
                match build_eth_arp_frame(self.mac, peer_eth_mac, &pkt, reply_buf) {
                    Ok(n) => {
                        self.stats.arp_replies_sent = self.stats.arp_replies_sent.saturating_add(1);
                        ResponderAction::Reply(n)
                    }
                    Err(_) => ResponderAction::Ignored,
                }
            }
            Ok(ArpAction::Ignore) => ResponderAction::Ignored,
            Err(_) => {
                self.record_malformed();
                ResponderAction::Ignored
            }
        }
    }

    fn handle_ipv4(
        &mut self,
        incoming_len: usize,
        eth: &EthernetHeader,
        eth_payload: &[u8],
        now_unix_us: u64,
        reply_buf: &mut [u8],
    ) -> ResponderAction {
        let Ok((ipv4, ipv4_payload)) = Ipv4Header::parse(eth_payload) else {
            self.record_malformed();
            return ResponderAction::Ignored;
        };
        match ipv4.protocol {
            IP_PROTO_ICMPV4 => self.handle_icmpv4(eth.src_mac, &ipv4, ipv4_payload, reply_buf),
            IP_PROTO_UDP => {
                let ctx = IpPacketContext {
                    incoming_len,
                    src_mac: eth.src_mac,
                    ipv4,
                    payload: ipv4_payload,
                };
                self.handle_udp(&ctx, now_unix_us, reply_buf)
            }
            _ => ResponderAction::Ignored,
        }
    }

    fn handle_icmpv4(
        &mut self,
        peer_mac: MacAddr,
        ipv4: &Ipv4Header,
        ipv4_payload: &[u8],
        reply_buf: &mut [u8],
    ) -> ResponderAction {
        if ipv4.dst_ip != self.ipv4 {
            return ResponderAction::Ignored;
        }
        let ip_end = ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN;
        let Some(needed) = ip_end.checked_add(ipv4_payload.len()) else {
            return ResponderAction::Ignored;
        };
        if reply_buf.len() < needed {
            return ResponderAction::Ignored;
        }
        let info = match handle_icmpv4_echo_request(ipv4_payload, &mut reply_buf[ip_end..]) {
            Ok(info) => info,
            Err(Status::INVALID_ARGUMENT) => {
                self.record_malformed();
                return ResponderAction::Ignored;
            }
            Err(_) => return ResponderAction::Ignored,
        };
        let Ok(payload_len_u16) = u16::try_from(info.packet_len) else {
            return ResponderAction::Ignored;
        };
        let Ok(mut reply_ip) =
            Ipv4Header::new(self.ipv4, ipv4.src_ip, IP_PROTO_ICMPV4, payload_len_u16)
        else {
            return ResponderAction::Ignored;
        };
        let Some(frame_len) = ip_end.checked_add(info.packet_len) else {
            return ResponderAction::Ignored;
        };
        reply_ip.identification = self.alloc_ip_id();
        let reply_eth = EthernetHeader {
            dst_mac: peer_mac,
            src_mac: self.mac,
            ethertype: ETHERTYPE_IPV4,
        };
        if reply_eth
            .encode(&mut reply_buf[..ETHERNET_HEADER_LEN])
            .is_err()
            || reply_ip
                .encode(&mut reply_buf[ETHERNET_HEADER_LEN..ip_end])
                .is_err()
        {
            return ResponderAction::Ignored;
        }
        self.stats.icmp_echo_replies_sent = self.stats.icmp_echo_replies_sent.saturating_add(1);
        ResponderAction::Reply(frame_len)
    }

    fn handle_udp(
        &mut self,
        ctx: &IpPacketContext<'_>,
        now_unix_us: u64,
        reply_buf: &mut [u8],
    ) -> ResponderAction {
        let Ok((udp, udp_payload)) = parse_udp_ipv4(ctx.ipv4.src_ip, ctx.ipv4.dst_ip, ctx.payload)
        else {
            self.record_malformed();
            return ResponderAction::Ignored;
        };
        let Some(ipv4_payload_offset) = ETHERNET_HEADER_LEN.checked_add(ctx.ipv4.header_len) else {
            return ResponderAction::Ignored;
        };
        let Some(payload_start) = ipv4_payload_offset.checked_add(UDP_HEADER_LEN) else {
            return ResponderAction::Ignored;
        };
        let Some(payload_end) = payload_start.checked_add(udp_payload.len()) else {
            return ResponderAction::Ignored;
        };
        if payload_end > ctx.incoming_len {
            return ResponderAction::Ignored;
        }

        let meta = UdpMeta {
            src_mac: ctx.src_mac,
            src_ip: ctx.ipv4.src_ip,
            dst_ip: ctx.ipv4.dst_ip,
            src_port: udp.src_port,
            dst_port: udp.dst_port,
        };

        match udp.dst_port {
            DHCPV4_SERVER_PORT => {
                if let Some(dhcp_cfg) = self.dhcp {
                    return self.handle_dhcp_udp(&meta, udp_payload, &dhcp_cfg, reply_buf);
                }
            }
            MDNS_PORT => {
                if let Some(mdns_cfg) = self.mdns {
                    return self.handle_mdns_udp(&meta, udp_payload, &mdns_cfg, reply_buf);
                }
            }
            SNTP_PORT => {
                if let Some(stratum) = self.sntp_stratum {
                    return self.handle_sntp_udp(
                        &meta,
                        udp_payload,
                        stratum,
                        now_unix_us,
                        reply_buf,
                    );
                }
            }
            _ => {}
        }

        let dst_ip = ctx.ipv4.dst_ip;
        if dst_ip == self.ipv4 || dst_ip == IPV4_BROADCAST || (dst_ip.octets()[0] & 0xF0) == 0xE0 {
            ResponderAction::ForwardUdp {
                src_mac: meta.src_mac,
                src_ip: meta.src_ip,
                src_port: meta.src_port,
                dst_port: meta.dst_port,
                payload_range: payload_start..payload_end,
            }
        } else {
            ResponderAction::Ignored
        }
    }

    fn handle_dhcp_udp(
        &mut self,
        meta: &UdpMeta,
        udp_payload: &[u8],
        dhcp_cfg: &Dhcpv4OfferConfig,
        reply_buf: &mut [u8],
    ) -> ResponderAction {
        if meta.dst_ip != IPV4_BROADCAST && meta.dst_ip != self.ipv4 {
            return ResponderAction::Ignored;
        }
        let mut dhcp_buf = [0u8; DHCPV4_MIN_REPLY_LEN];
        let Ok(info) = handle_dhcpv4_request(dhcp_cfg, udp_payload, &mut dhcp_buf) else {
            return ResponderAction::Ignored;
        };
        if info.reply_len > dhcp_buf.len() {
            return ResponderAction::Ignored;
        }
        let (dst_mac, dst_ip) = if info.broadcast || meta.src_ip.is_unspecified() {
            (MacAddr::BROADCAST, IPV4_BROADCAST)
        } else {
            (meta.src_mac, meta.src_ip)
        };
        let mut params = UdpFrameParams::new(
            self.mac,
            dst_mac,
            self.ipv4,
            dst_ip,
            DHCPV4_SERVER_PORT,
            DHCPV4_CLIENT_PORT,
        );
        params.identification = self.alloc_ip_id();
        match build_eth_ipv4_udp(&params, &dhcp_buf[..info.reply_len], reply_buf) {
            Ok(len) => ResponderAction::Reply(len),
            Err(_) => ResponderAction::Ignored,
        }
    }

    fn handle_mdns_udp(
        &mut self,
        meta: &UdpMeta,
        udp_payload: &[u8],
        mdns_cfg: &MdnsServiceConfig<'_>,
        reply_buf: &mut [u8],
    ) -> ResponderAction {
        if meta.dst_ip != MDNS_MULTICAST_IPV4 && meta.dst_ip != self.ipv4 {
            return ResponderAction::Ignored;
        }
        if reply_buf.len() <= ETH_IPV4_UDP_HEADER_LEN {
            return ResponderAction::Ignored;
        }
        let Ok(Some(mdns_len)) = handle_mdns_query(
            mdns_cfg,
            udp_payload,
            &mut reply_buf[ETH_IPV4_UDP_HEADER_LEN..],
        ) else {
            return ResponderAction::Ignored;
        };
        let (dst_mac, dst_ip, dst_port) = if meta.dst_ip == MDNS_MULTICAST_IPV4 {
            (MDNS_MULTICAST_MAC, MDNS_MULTICAST_IPV4, MDNS_PORT)
        } else {
            (meta.src_mac, meta.src_ip, meta.src_port)
        };
        let mut params =
            UdpFrameParams::new(self.mac, dst_mac, self.ipv4, dst_ip, MDNS_PORT, dst_port);
        params.ttl = MDNS_IPV4_TTL;
        params.identification = self.alloc_ip_id();
        match encode_eth_ipv4_udp_in_place(&params, mdns_len, reply_buf) {
            Ok(len) => ResponderAction::Reply(len),
            Err(_) => ResponderAction::Ignored,
        }
    }

    fn handle_sntp_udp(
        &mut self,
        meta: &UdpMeta,
        udp_payload: &[u8],
        stratum: u8,
        now_unix_us: u64,
        reply_buf: &mut [u8],
    ) -> ResponderAction {
        if meta.dst_ip != self.ipv4 {
            return ResponderAction::Ignored;
        }
        let Ok(ts) = NtpTimestamp::from_unix_us(now_unix_us) else {
            return ResponderAction::Ignored;
        };
        let mut sntp_buf = [0u8; SNTP_PACKET_LEN];
        if handle_sntp_client_request(
            udp_payload,
            ts,
            ts,
            stratum,
            self.sntp_ref_id,
            &mut sntp_buf,
        )
        .is_err()
        {
            return ResponderAction::Ignored;
        }
        let mut params = UdpFrameParams::new(
            self.mac,
            meta.src_mac,
            self.ipv4,
            meta.src_ip,
            SNTP_PORT,
            meta.src_port,
        );
        params.identification = self.alloc_ip_id();
        match build_eth_ipv4_udp(&params, &sntp_buf, reply_buf) {
            Ok(len) => {
                self.stats.sntp_replies_sent = self.stats.sntp_replies_sent.saturating_add(1);
                ResponderAction::Reply(len)
            }
            Err(_) => ResponderAction::Ignored,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{
        IPV4_DEFAULT_TTL, build_eth_ipv4_packet, encode_udp_ipv4, parse_eth_ipv4_udp,
    };
    use crate::icmp::{
        ICMPV4_HEADER_LEN, ICMPV4_TYPE_ECHO_REPLY, ICMPV4_TYPE_ECHO_REQUEST, internet_checksum,
        verify_internet_checksum,
    };
    use crate::link_local::ArpOpcode;
    use crate::mdns::{DNS_CLASS_IN, DNS_TYPE_A, DNS_TYPE_PTR};
    use crate::sntp::{SntpPacket, parse_sntp_server_reply};
    use crate::{DHCPV4_HEADER_LEN, DHCPV4_MAGIC_COOKIE};

    fn build_icmp_echo_request(id: u16, seq: u16, payload: &[u8], out: &mut [u8]) -> usize {
        let len = ICMPV4_HEADER_LEN + payload.len();
        out[0] = ICMPV4_TYPE_ECHO_REQUEST;
        out[1] = 0;
        out[2] = 0;
        out[3] = 0;
        out[4..6].copy_from_slice(&id.to_be_bytes());
        out[6..8].copy_from_slice(&seq.to_be_bytes());
        out[ICMPV4_HEADER_LEN..len].copy_from_slice(payload);
        let csum = internet_checksum(&out[..len]).to_be_bytes();
        out[2] = csum[0];
        out[3] = csum[1];
        len
    }

    fn build_dhcp_packet(
        xid: u32,
        flags: u16,
        client_mac: MacAddr,
        options: &[u8],
        out: &mut [u8; DHCPV4_MIN_REPLY_LEN],
    ) -> usize {
        out.fill(0);
        out[0] = 1; // BOOTREQUEST
        out[1] = 1; // Ethernet
        out[2] = 6; // MAC len
        out[4..8].copy_from_slice(&xid.to_be_bytes());
        out[10..12].copy_from_slice(&flags.to_be_bytes());
        out[28..34].copy_from_slice(&client_mac.octets());
        out[236..240].copy_from_slice(&DHCPV4_MAGIC_COOKIE);
        let len = DHCPV4_HEADER_LEN + options.len();
        out[DHCPV4_HEADER_LEN..len].copy_from_slice(options);
        len
    }

    fn build_mdns_query_bytes(labels: &[&[u8]], qtype: u16, out: &mut [u8]) -> usize {
        out[..12].fill(0);
        out[5] = 1; // QDCOUNT = 1
        let mut pos = 12;
        for label in labels {
            out[pos] = label.len() as u8;
            pos += 1;
            out[pos..pos + label.len()].copy_from_slice(label);
            pos += label.len();
        }
        out[pos] = 0;
        pos += 1;
        out[pos..pos + 2].copy_from_slice(&qtype.to_be_bytes());
        out[pos + 2..pos + 4].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());
        pos + 4
    }

    #[test]
    fn const_constructors_and_builders() {
        const DEV_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        const DEV_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 1);
        const OFFER_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 2);
        const DHCP_CFG: Dhcpv4OfferConfig = Dhcpv4OfferConfig::new(
            DEV_IP,
            OFFER_IP,
            Ipv4Addr::new(255, 255, 255, 252),
            Some(DEV_IP),
            3600,
        );
        const MDNS_CFG: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-334455", "_http._tcp", 80, DEV_IP);
        const BASE: StaticLinkResponder<'static> = StaticLinkResponder::new(DEV_MAC, DEV_IP);
        const FULL: StaticLinkResponder<'static> = StaticLinkResponder::new(DEV_MAC, DEV_IP)
            .with_dhcp(DHCP_CFG)
            .with_mdns(MDNS_CFG)
            .with_sntp(2, *b"GPS\0");
        const USB_ID: UsbNcmIdentity =
            UsbNcmIdentity::from_efuse_mac([0x10, 0x22, 0x33, 0x0A, 0xBC, 0xDE]);
        const FROM_USB: StaticLinkResponder<'static> = StaticLinkResponder::from_usb_ncm(&USB_ID);

        let base = BASE;
        assert_eq!(base.mac, DEV_MAC);
        assert_eq!(base.ipv4, DEV_IP);
        assert_eq!(base.dhcp, None);
        assert_eq!(base.mdns, None);
        assert_eq!(base.sntp_stratum, None);
        assert!(!base.is_sntp_enabled());
        assert_eq!(base.sntp_ref_id, *b"LOCL");
        assert_eq!(base.stats(), ResponderStats::zero());

        let full = FULL;
        assert_eq!(full.dhcp, Some(DHCP_CFG));
        assert_eq!(full.mdns, Some(MDNS_CFG));
        assert_eq!(full.sntp_stratum, Some(2));
        assert!(full.is_sntp_enabled());
        assert_eq!(full.sntp_ref_id, *b"GPS\0");

        let from_usb = FROM_USB;
        assert_eq!(from_usb.mac, USB_ID.device_mac);
        assert_eq!(from_usb.ipv4, USB_ID.device_ip);
        assert_eq!(
            from_usb.dhcp,
            Some(Dhcpv4OfferConfig::from_usb_ncm(&USB_ID))
        );

        let mdns_mac = MDNS_MULTICAST_MAC;
        assert_eq!(mdns_mac, MacAddr::new([0x01, 0x00, 0x5E, 0x00, 0x00, 0xFB]));
    }

    #[test]
    fn arp_request_conflict_and_own_echo() {
        let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
        let dev_ip = Ipv4Addr::new(10, 42, 7, 1);
        let peer_ip = Ipv4Addr::new(10, 42, 7, 2);
        let mut responder = StaticLinkResponder::new(dev_mac, dev_ip);

        // ARP Request targeting dev_ip -> 42-byte Ethernet + ARP Reply.
        let req = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: peer_mac,
            sender_ip: peer_ip,
            target_mac: MacAddr::ZERO,
            target_ip: dev_ip,
        };
        let mut in_frame = [0u8; 64];
        let in_len =
            build_eth_arp_frame(peer_mac, MacAddr::BROADCAST, &req, &mut in_frame).unwrap();
        let mut reply_buf = [0u8; 64];

        let action = responder.handle_ethernet_frame(&in_frame[..in_len], 0, &mut reply_buf);
        assert_eq!(action, ResponderAction::Reply(42));

        let (eth, arp_body) = EthernetHeader::parse(&reply_buf[..42]).unwrap();
        assert_eq!(eth.dst_mac, peer_mac);
        assert_eq!(eth.src_mac, dev_mac);
        assert_eq!(eth.ethertype, ETHERTYPE_ARP);
        assert_eq!(
            ArpPacket::parse(arp_body).unwrap(),
            ArpPacket::reply(dev_mac, dev_ip, peer_mac, peer_ip)
        );

        // Too-small reply buffer fails cleanly to Ignored.
        let mut tiny_buf = [0u8; 41];
        assert_eq!(
            responder.handle_ethernet_frame(&in_frame[..in_len], 0, &mut tiny_buf),
            ResponderAction::Ignored
        );

        // ARP Conflict when another station claims dev_ip.
        let conflict_pkt = ArpPacket::announce(peer_mac, dev_ip);
        build_eth_arp_frame(peer_mac, MacAddr::BROADCAST, &conflict_pkt, &mut in_frame).unwrap();
        assert_eq!(
            responder.handle_ethernet_frame(&in_frame[..in_len], 0, &mut reply_buf),
            ResponderAction::Conflict { peer_mac }
        );

        // Own MAC echo is ignored.
        let own_pkt = ArpPacket::announce(dev_mac, dev_ip);
        build_eth_arp_frame(dev_mac, MacAddr::BROADCAST, &own_pkt, &mut in_frame).unwrap();
        assert_eq!(
            responder.handle_ethernet_frame(&in_frame[..in_len], 0, &mut reply_buf),
            ResponderAction::Ignored
        );

        // Unrelated target IP is ignored.
        let other_req = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: peer_mac,
            sender_ip: peer_ip,
            target_mac: MacAddr::ZERO,
            target_ip: Ipv4Addr::new(10, 42, 7, 99),
        };
        build_eth_arp_frame(peer_mac, MacAddr::BROADCAST, &other_req, &mut in_frame).unwrap();
        assert_eq!(
            responder.handle_ethernet_frame(&in_frame[..in_len], 0, &mut reply_buf),
            ResponderAction::Ignored
        );
    }

    #[test]
    fn icmpv4_echo_request_reply_roundtrip() {
        let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
        let dev_ip = Ipv4Addr::new(10, 42, 7, 1);
        let peer_ip = Ipv4Addr::new(10, 42, 7, 2);
        let mut responder = StaticLinkResponder::new(dev_mac, dev_ip);

        let payload = b"lemnos-ping!";
        let mut icmp_req = [0u8; 32];
        let icmp_len = build_icmp_echo_request(0x1234, 0x0007, payload, &mut icmp_req);

        let mut in_frame = [0u8; 128];
        let in_len = build_eth_ipv4_packet(
            peer_mac,
            dev_mac,
            peer_ip,
            dev_ip,
            IP_PROTO_ICMPV4,
            IPV4_DEFAULT_TTL,
            0x0042,
            &icmp_req[..icmp_len],
            &mut in_frame,
        )
        .unwrap();

        let mut reply_buf = [0u8; 128];
        let action = responder.handle_ethernet_frame(&in_frame[..in_len], 0, &mut reply_buf);
        let expected_len = ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + icmp_len;
        assert_eq!(action, ResponderAction::Reply(expected_len));

        let (eth, ip_bytes) = EthernetHeader::parse(&reply_buf[..expected_len]).unwrap();
        assert_eq!(eth.dst_mac, peer_mac);
        assert_eq!(eth.src_mac, dev_mac);
        assert_eq!(eth.ethertype, ETHERTYPE_IPV4);

        let (ipv4, icmp_reply) = Ipv4Header::parse(ip_bytes).unwrap();
        assert_eq!(ipv4.src_ip, dev_ip);
        assert_eq!(ipv4.dst_ip, peer_ip);
        assert_eq!(ipv4.protocol, IP_PROTO_ICMPV4);
        assert_eq!(ipv4.ttl, IPV4_DEFAULT_TTL);
        assert_eq!(ipv4.identification, 1);
        assert_eq!(icmp_reply.len(), icmp_len);
        assert_eq!(icmp_reply[0], ICMPV4_TYPE_ECHO_REPLY);
        assert_eq!(icmp_reply[1], 0);
        assert_eq!(u16::from_be_bytes([icmp_reply[4], icmp_reply[5]]), 0x1234);
        assert_eq!(u16::from_be_bytes([icmp_reply[6], icmp_reply[7]]), 0x0007);
        assert!(verify_internet_checksum(icmp_reply));
        assert_eq!(&icmp_reply[ICMPV4_HEADER_LEN..], payload);

        // Reply buffer one byte too short is ignored without panicking.
        assert_eq!(
            responder.handle_ethernet_frame(
                &in_frame[..in_len],
                0,
                &mut reply_buf[..expected_len - 1]
            ),
            ResponderAction::Ignored
        );

        // Wrong destination IP is ignored.
        let wrong_ip_len = build_eth_ipv4_packet(
            peer_mac,
            dev_mac,
            peer_ip,
            Ipv4Addr::new(10, 42, 7, 99),
            IP_PROTO_ICMPV4,
            IPV4_DEFAULT_TTL,
            0x0043,
            &icmp_req[..icmp_len],
            &mut in_frame,
        )
        .unwrap();
        assert_eq!(
            responder.handle_ethernet_frame(&in_frame[..wrong_ip_len], 0, &mut reply_buf),
            ResponderAction::Ignored
        );
    }

    #[test]
    fn dhcpv4_discover_and_request_broadcast_and_unicast() {
        let id = UsbNcmIdentity::from_efuse_mac([0x10, 0x22, 0x33, 0x0A, 0xBC, 0xDE]);
        let s = id.device_ip.octets();
        let h = id.host_ip.octets();
        let mut responder = StaticLinkResponder::from_usb_ncm(&id);

        // 1. Broadcast DHCPDISCOVER from 0.0.0.0 -> Broadcast DHCPOFFER.
        let mut dhcp_req = [0u8; DHCPV4_MIN_REPLY_LEN];
        let disc_len = build_dhcp_packet(
            0x1122_3344,
            0x8000,
            id.host_mac,
            &[53, 1, 1, 255],
            &mut dhcp_req,
        );
        let mut in_frame = [0u8; 512];
        let disc_params = UdpFrameParams::new(
            id.host_mac,
            MacAddr::BROADCAST,
            Ipv4Addr::UNSPECIFIED,
            IPV4_BROADCAST,
            DHCPV4_CLIENT_PORT,
            DHCPV4_SERVER_PORT,
        );
        let in_len =
            build_eth_ipv4_udp(&disc_params, &dhcp_req[..disc_len], &mut in_frame).unwrap();

        let mut reply_buf = [0u8; 512];
        let action = responder.handle_ethernet_frame(&in_frame[..in_len], 0, &mut reply_buf);
        let expected_len = ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN;
        assert_eq!(action, ResponderAction::Reply(expected_len));

        let parsed = parse_eth_ipv4_udp(&reply_buf[..expected_len]).unwrap();
        assert_eq!(parsed.eth.dst_mac, MacAddr::BROADCAST);
        assert_eq!(parsed.eth.src_mac, id.device_mac);
        assert_eq!(parsed.ipv4.src_ip, id.device_ip);
        assert_eq!(parsed.ipv4.dst_ip, IPV4_BROADCAST);
        assert_eq!(parsed.udp.src_port, DHCPV4_SERVER_PORT);
        assert_eq!(parsed.udp.dst_port, DHCPV4_CLIENT_PORT);
        assert_eq!(parsed.payload.len(), DHCPV4_MIN_REPLY_LEN);
        assert_eq!(parsed.payload[0], 2); // BOOTREPLY
        assert_eq!(&parsed.payload[4..8], &0x1122_3344u32.to_be_bytes());
        assert_eq!(&parsed.payload[16..20], &h);
        assert_eq!(&parsed.payload[20..24], &s);
        assert_eq!(&parsed.payload[240..243], &[53, 1, 2]); // DHCPOFFER

        // 2. Unicast DHCPREQUEST renewal -> Unicast DHCPACK.
        let req_opts = [
            53u8, 1, 3, 54, 4, s[0], s[1], s[2], s[3], 50, 4, h[0], h[1], h[2], h[3], 255,
        ];
        let req_len = build_dhcp_packet(0x5566_7788, 0x0000, id.host_mac, &req_opts, &mut dhcp_req);
        let unicast_params = UdpFrameParams::new(
            id.host_mac,
            id.device_mac,
            id.host_ip,
            id.device_ip,
            DHCPV4_CLIENT_PORT,
            DHCPV4_SERVER_PORT,
        );
        let in_len =
            build_eth_ipv4_udp(&unicast_params, &dhcp_req[..req_len], &mut in_frame).unwrap();

        let action = responder.handle_ethernet_frame(&in_frame[..in_len], 0, &mut reply_buf);
        assert_eq!(action, ResponderAction::Reply(expected_len));

        let parsed = parse_eth_ipv4_udp(&reply_buf[..expected_len]).unwrap();
        assert_eq!(parsed.eth.dst_mac, id.host_mac);
        assert_eq!(parsed.eth.src_mac, id.device_mac);
        assert_eq!(parsed.ipv4.src_ip, id.device_ip);
        assert_eq!(parsed.ipv4.dst_ip, id.host_ip);
        assert_eq!(parsed.udp.src_port, DHCPV4_SERVER_PORT);
        assert_eq!(parsed.udp.dst_port, DHCPV4_CLIENT_PORT);
        assert_eq!(&parsed.payload[4..8], &0x5566_7788u32.to_be_bytes());
        assert_eq!(&parsed.payload[16..20], &h);
        assert_eq!(&parsed.payload[240..243], &[53, 1, 5]); // DHCPACK

        // 3. Broadcast-flagged DHCPREQUEST with non-zero src_ip still replies to broadcast.
        let bcast_req_len =
            build_dhcp_packet(0x99AA_BBCC, 0x8000, id.host_mac, &req_opts, &mut dhcp_req);
        let in_len =
            build_eth_ipv4_udp(&unicast_params, &dhcp_req[..bcast_req_len], &mut in_frame).unwrap();
        assert_eq!(
            responder.handle_ethernet_frame(&in_frame[..in_len], 0, &mut reply_buf),
            ResponderAction::Reply(expected_len)
        );
        let parsed = parse_eth_ipv4_udp(&reply_buf[..expected_len]).unwrap();
        assert_eq!(parsed.eth.dst_mac, MacAddr::BROADCAST);
        assert_eq!(parsed.ipv4.dst_ip, IPV4_BROADCAST);
    }

    #[test]
    fn mdns_queries_and_announcements_and_arp_announcement() {
        let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
        let dev_ip = Ipv4Addr::new(10, 42, 7, 1);
        let peer_ip = Ipv4Addr::new(10, 42, 7, 2);

        let mut no_mdns = StaticLinkResponder::new(dev_mac, dev_ip);
        let mut out_buf = [0u8; 512];
        assert_eq!(
            no_mdns.build_mdns_announcement_frame(&mut out_buf),
            Err(Status::FAILED_PRECONDITION)
        );

        let mdns_cfg = MdnsServiceConfig::new("node-334455", "_http._tcp", 80, dev_ip)
            .with_txt(&["path=/", "ver=1"]);
        let mut responder = StaticLinkResponder::new(dev_mac, dev_ip).with_mdns(mdns_cfg);

        // 1. Multicast .local A query -> multicast response with TTL=255.
        let mut q_buf = [0u8; 64];
        let q_len = build_mdns_query_bytes(&[b"node-334455", b"local"], DNS_TYPE_A, &mut q_buf);
        let mcast_params = UdpFrameParams::new(
            peer_mac,
            MDNS_MULTICAST_MAC,
            peer_ip,
            MDNS_MULTICAST_IPV4,
            MDNS_PORT,
            MDNS_PORT,
        );
        let mut in_frame = [0u8; 256];
        let in_len = build_eth_ipv4_udp(&mcast_params, &q_buf[..q_len], &mut in_frame).unwrap();

        let ResponderAction::Reply(reply_len) =
            responder.handle_ethernet_frame(&in_frame[..in_len], 0, &mut out_buf)
        else {
            panic!("expected mDNS A reply");
        };
        let parsed = parse_eth_ipv4_udp(&out_buf[..reply_len]).unwrap();
        assert_eq!(parsed.eth.dst_mac, MDNS_MULTICAST_MAC);
        assert_eq!(parsed.eth.src_mac, dev_mac);
        assert_eq!(parsed.ipv4.src_ip, dev_ip);
        assert_eq!(parsed.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
        assert_eq!(parsed.ipv4.ttl, MDNS_IPV4_TTL);
        assert_eq!(parsed.udp.src_port, MDNS_PORT);
        assert_eq!(parsed.udp.dst_port, MDNS_PORT);
        assert_eq!(
            u16::from_be_bytes([parsed.payload[2], parsed.payload[3]]),
            0x8400
        );
        assert_eq!(
            u16::from_be_bytes([parsed.payload[6], parsed.payload[7]]),
            1
        );
        assert_eq!(
            &parsed.payload[parsed.payload.len() - 4..],
            &dev_ip.octets()
        );

        // 2. Multicast PTR query -> multicast response with 1 answer + 3 additional records.
        let ptr_len =
            build_mdns_query_bytes(&[b"_http", b"_tcp", b"local"], DNS_TYPE_PTR, &mut q_buf);
        let in_len = build_eth_ipv4_udp(&mcast_params, &q_buf[..ptr_len], &mut in_frame).unwrap();
        let ResponderAction::Reply(ptr_reply_len) =
            responder.handle_ethernet_frame(&in_frame[..in_len], 0, &mut out_buf)
        else {
            panic!("expected mDNS PTR reply");
        };
        let parsed_ptr = parse_eth_ipv4_udp(&out_buf[..ptr_reply_len]).unwrap();
        assert_eq!(parsed_ptr.ipv4.ttl, MDNS_IPV4_TTL);
        assert_eq!(parsed_ptr.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
        assert_eq!(
            u16::from_be_bytes([parsed_ptr.payload[6], parsed_ptr.payload[7]]),
            1
        );
        assert_eq!(
            u16::from_be_bytes([parsed_ptr.payload[10], parsed_ptr.payload[11]]),
            3
        );

        // 3. Unicast mDNS query -> unicast response to peer's source port with TTL=255.
        let unicast_params =
            UdpFrameParams::new(peer_mac, dev_mac, peer_ip, dev_ip, 50123, MDNS_PORT);
        let in_len = build_eth_ipv4_udp(&unicast_params, &q_buf[..q_len], &mut in_frame).unwrap();
        let ResponderAction::Reply(uni_reply_len) =
            responder.handle_ethernet_frame(&in_frame[..in_len], 0, &mut out_buf)
        else {
            panic!("expected unicast mDNS reply");
        };
        let parsed_uni = parse_eth_ipv4_udp(&out_buf[..uni_reply_len]).unwrap();
        assert_eq!(parsed_uni.eth.dst_mac, peer_mac);
        assert_eq!(parsed_uni.ipv4.dst_ip, peer_ip);
        assert_eq!(parsed_uni.ipv4.ttl, MDNS_IPV4_TTL);
        assert_eq!(parsed_uni.udp.src_port, MDNS_PORT);
        assert_eq!(parsed_uni.udp.dst_port, 50123);

        // 4. Unmatched mDNS hostname is ignored.
        let other_len = build_mdns_query_bytes(&[b"other-host", b"local"], DNS_TYPE_A, &mut q_buf);
        let in_len = build_eth_ipv4_udp(&mcast_params, &q_buf[..other_len], &mut in_frame).unwrap();
        assert_eq!(
            responder.handle_ethernet_frame(&in_frame[..in_len], 0, &mut out_buf),
            ResponderAction::Ignored
        );

        // 5. build_mdns_announcement_frame builds valid multicast announcement frame.
        assert_eq!(
            responder.build_mdns_announcement_frame(&mut out_buf[..ETH_IPV4_UDP_HEADER_LEN]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        let ann_len = responder
            .build_mdns_announcement_frame(&mut out_buf)
            .unwrap();
        let parsed_ann = parse_eth_ipv4_udp(&out_buf[..ann_len]).unwrap();
        assert_eq!(parsed_ann.eth.dst_mac, MDNS_MULTICAST_MAC);
        assert_eq!(parsed_ann.eth.src_mac, dev_mac);
        assert_eq!(parsed_ann.ipv4.src_ip, dev_ip);
        assert_eq!(parsed_ann.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
        assert_eq!(parsed_ann.ipv4.ttl, MDNS_IPV4_TTL);
        assert_eq!(parsed_ann.udp.src_port, MDNS_PORT);
        assert_eq!(parsed_ann.udp.dst_port, MDNS_PORT);
        assert_eq!(
            u16::from_be_bytes([parsed_ann.payload[6], parsed_ann.payload[7]]),
            4
        );

        // 6. build_arp_announcement_frame builds valid 42-byte gratuitous ARP announcement.
        assert_eq!(
            responder.build_arp_announcement_frame(&mut out_buf[..41]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        let arp_ann_len = responder
            .build_arp_announcement_frame(&mut out_buf)
            .unwrap();
        assert_eq!(arp_ann_len, 42);
        let (arp_eth, arp_body) = EthernetHeader::parse(&out_buf[..arp_ann_len]).unwrap();
        assert_eq!(arp_eth.dst_mac, MacAddr::BROADCAST);
        assert_eq!(arp_eth.src_mac, dev_mac);
        assert_eq!(arp_eth.ethertype, ETHERTYPE_ARP);
        let arp_pkt = ArpPacket::parse(arp_body).unwrap();
        assert!(arp_pkt.is_announcement());
        assert_eq!(arp_pkt.sender_mac, dev_mac);
        assert_eq!(arp_pkt.sender_ip, dev_ip);
        assert_eq!(arp_pkt.target_ip, dev_ip);

        // Unspecified IPv4 fails ARP announcement validation.
        let unspec = StaticLinkResponder::new(dev_mac, Ipv4Addr::UNSPECIFIED);
        assert_eq!(
            unspec.build_arp_announcement_frame(&mut out_buf),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn sntp_client_request_reply_and_sample_parse() {
        let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
        let dev_ip = Ipv4Addr::new(10, 42, 7, 1);
        let peer_ip = Ipv4Addr::new(10, 42, 7, 2);

        let mut responder = StaticLinkResponder::new(dev_mac, dev_ip).with_sntp(2, *b"LOCL");

        let t1 = NtpTimestamp::from_unix_us(1_764_315_142_000_000).unwrap();
        let server_now_us = 1_764_315_142_002_500u64;
        let t4 = NtpTimestamp::from_unix_us(1_764_315_142_000_600).unwrap();

        let mut sntp_req = [0u8; SNTP_PACKET_LEN];
        SntpPacket::client_request(t1).encode(&mut sntp_req);

        let params = UdpFrameParams::new(peer_mac, dev_mac, peer_ip, dev_ip, 51234, SNTP_PORT);
        let mut in_frame = [0u8; 128];
        let in_len = build_eth_ipv4_udp(&params, &sntp_req, &mut in_frame).unwrap();

        let mut reply_buf = [0u8; 128];
        let action =
            responder.handle_ethernet_frame(&in_frame[..in_len], server_now_us, &mut reply_buf);
        let expected_len = ETH_IPV4_UDP_HEADER_LEN + SNTP_PACKET_LEN;
        assert_eq!(action, ResponderAction::Reply(expected_len));

        let parsed = parse_eth_ipv4_udp(&reply_buf[..expected_len]).unwrap();
        assert_eq!(parsed.eth.dst_mac, peer_mac);
        assert_eq!(parsed.eth.src_mac, dev_mac);
        assert_eq!(parsed.ipv4.src_ip, dev_ip);
        assert_eq!(parsed.ipv4.dst_ip, peer_ip);
        assert_eq!(parsed.udp.src_port, SNTP_PORT);
        assert_eq!(parsed.udp.dst_port, 51234);

        let sample = parse_sntp_server_reply(parsed.payload, t1, t4).unwrap();
        assert_eq!(sample.offset_us, 2_200);
        assert_eq!(sample.rtt_us, 600);
        assert_eq!(sample.stratum, 2);
        assert_eq!(sample.leap, 0);
        assert_eq!(sample.server_time_us, Some(server_now_us));

        // Broadcast SNTP request is ignored when SNTP is enabled.
        let bcast_params = UdpFrameParams::new(
            peer_mac,
            MacAddr::BROADCAST,
            peer_ip,
            IPV4_BROADCAST,
            51234,
            SNTP_PORT,
        );
        let in_len = build_eth_ipv4_udp(&bcast_params, &sntp_req, &mut in_frame).unwrap();
        assert_eq!(
            responder.handle_ethernet_frame(&in_frame[..in_len], server_now_us, &mut reply_buf),
            ResponderAction::Ignored
        );
    }

    #[test]
    fn application_udp_forwarding_unicast_broadcast_multicast_and_options() {
        let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
        let dev_ip = Ipv4Addr::new(10, 42, 7, 1);
        let peer_ip = Ipv4Addr::new(10, 42, 7, 2);
        let mut responder = StaticLinkResponder::new(dev_mac, dev_ip);
        let mut reply_buf = [0u8; 64];

        // 1. Unicast UDP to application port 5800 with trailing Ethernet padding.
        let app_payload = b"telemetry-42";
        let uni_params = UdpFrameParams::new(peer_mac, dev_mac, peer_ip, dev_ip, 40001, 5800);
        let mut padded_frame = [0xA5u8; 64];
        let used = build_eth_ipv4_udp(&uni_params, app_payload, &mut padded_frame).unwrap();
        assert_eq!(used, ETH_IPV4_UDP_HEADER_LEN + app_payload.len());

        let action = responder.handle_ethernet_frame(&padded_frame, 0, &mut reply_buf);
        assert_eq!(
            action,
            ResponderAction::ForwardUdp {
                src_mac: peer_mac,
                src_ip: peer_ip,
                src_port: 40001,
                dst_port: 5800,
                payload_range: ETH_IPV4_UDP_HEADER_LEN..ETH_IPV4_UDP_HEADER_LEN + app_payload.len(),
            }
        );
        if let ResponderAction::ForwardUdp { payload_range, .. } = action {
            assert_eq!(&padded_frame[payload_range], app_payload);
        }

        // 2. Broadcast UDP to port 5801.
        let bcast_params = UdpFrameParams::new(
            peer_mac,
            MacAddr::BROADCAST,
            peer_ip,
            IPV4_BROADCAST,
            40002,
            5801,
        );
        let mut frame = [0u8; 128];
        let len = build_eth_ipv4_udp(&bcast_params, b"bcast", &mut frame).unwrap();
        assert_eq!(
            responder.handle_ethernet_frame(&frame[..len], 0, &mut reply_buf),
            ResponderAction::ForwardUdp {
                src_mac: peer_mac,
                src_ip: peer_ip,
                src_port: 40002,
                dst_port: 5801,
                payload_range: ETH_IPV4_UDP_HEADER_LEN..ETH_IPV4_UDP_HEADER_LEN + 5,
            }
        );

        // 3. Multicast UDP to 239.0.1.2:5802.
        let mcast_ip = Ipv4Addr::new(239, 0, 1, 2);
        let mcast_mac = multicast_mac_for_ipv4(mcast_ip).unwrap();
        let mcast_params = UdpFrameParams::new(peer_mac, mcast_mac, peer_ip, mcast_ip, 40003, 5802);
        let len = build_eth_ipv4_udp(&mcast_params, b"mcast", &mut frame).unwrap();
        assert_eq!(
            responder.handle_ethernet_frame(&frame[..len], 0, &mut reply_buf),
            ResponderAction::ForwardUdp {
                src_mac: peer_mac,
                src_ip: peer_ip,
                src_port: 40003,
                dst_port: 5802,
                payload_range: ETH_IPV4_UDP_HEADER_LEN..ETH_IPV4_UDP_HEADER_LEN + 5,
            }
        );

        // 4. Unicast UDP carried inside an IPv4 packet with 4 bytes of options (IHL = 6).
        let mut udp_seg = [0u8; 32];
        let udp_len =
            encode_udp_ipv4(peer_ip, dev_ip, 40004, 5803, b"opts!", &mut udp_seg).unwrap();
        let ihl_bytes = 24usize;
        let ip_total_len = (ihl_bytes + udp_len) as u16;
        let opt_frame_len = ETHERNET_HEADER_LEN + ihl_bytes + udp_len;
        let mut opt_frame = [0u8; 96];
        EthernetHeader {
            dst_mac: dev_mac,
            src_mac: peer_mac,
            ethertype: ETHERTYPE_IPV4,
        }
        .encode(&mut opt_frame[..ETHERNET_HEADER_LEN])
        .unwrap();
        let ip = &mut opt_frame[ETHERNET_HEADER_LEN..opt_frame_len];
        ip[0] = 0x46; // Version = 4, IHL = 6
        ip[1] = 0;
        ip[2..4].copy_from_slice(&ip_total_len.to_be_bytes());
        ip[4..6].copy_from_slice(&0x0010u16.to_be_bytes());
        ip[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
        ip[8] = IPV4_DEFAULT_TTL;
        ip[9] = IP_PROTO_UDP;
        ip[10..12].fill(0);
        ip[12..16].copy_from_slice(&peer_ip.octets());
        ip[16..20].copy_from_slice(&dev_ip.octets());
        ip[20..24].copy_from_slice(&[1, 1, 1, 1]); // NOP options
        let ip_csum = internet_checksum(&ip[..ihl_bytes]).to_be_bytes();
        ip[10] = ip_csum[0];
        ip[11] = ip_csum[1];
        ip[ihl_bytes..ihl_bytes + udp_len].copy_from_slice(&udp_seg[..udp_len]);

        let expected_start = ETHERNET_HEADER_LEN + ihl_bytes + UDP_HEADER_LEN;
        let opt_action =
            responder.handle_ethernet_frame(&opt_frame[..opt_frame_len], 0, &mut reply_buf);
        assert_eq!(
            opt_action,
            ResponderAction::ForwardUdp {
                src_mac: peer_mac,
                src_ip: peer_ip,
                src_port: 40004,
                dst_port: 5803,
                payload_range: expected_start..expected_start + 5,
            }
        );
        if let ResponderAction::ForwardUdp { payload_range, .. } = opt_action {
            assert_eq!(&opt_frame[payload_range], b"opts!");
        }
    }

    #[test]
    fn malformed_truncated_foreign_mac_wrong_ip_and_unknown_proto_ignored() {
        let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
        let foreign_mac = MacAddr::new([0x02, 0xDE, 0xAD, 0xBE, 0xEF, 0x01]);
        let dev_ip = Ipv4Addr::new(10, 42, 7, 1);
        let peer_ip = Ipv4Addr::new(10, 42, 7, 2);
        let foreign_ip = Ipv4Addr::new(10, 42, 7, 99);

        let mut responder = StaticLinkResponder::new(dev_mac, dev_ip);
        let mut reply_buf = [0u8; 256];

        // 1. Empty and truncated Ethernet frames.
        assert_eq!(
            responder.handle_ethernet_frame(&[], 0, &mut reply_buf),
            ResponderAction::Ignored
        );
        assert_eq!(
            responder.handle_ethernet_frame(&[0u8; 13], 0, &mut reply_buf),
            ResponderAction::Ignored
        );

        // 2. Unsupported EtherType (IPv6 0x86DD).
        let mut ipv6_frame = [0u8; 64];
        EthernetHeader {
            dst_mac: dev_mac,
            src_mac: peer_mac,
            ethertype: 0x86DD,
        }
        .encode(&mut ipv6_frame[..ETHERNET_HEADER_LEN])
        .unwrap();
        assert_eq!(
            responder.handle_ethernet_frame(&ipv6_frame, 0, &mut reply_buf),
            ResponderAction::Ignored
        );

        // 3. Foreign unicast destination MAC.
        let mut frame = [0u8; 128];
        let foreign_mac_params =
            UdpFrameParams::new(peer_mac, foreign_mac, peer_ip, dev_ip, 5000, 5800);
        let len = build_eth_ipv4_udp(&foreign_mac_params, b"hi", &mut frame).unwrap();
        assert_eq!(
            responder.handle_ethernet_frame(&frame[..len], 0, &mut reply_buf),
            ResponderAction::Ignored
        );

        // 4. Own source MAC echo on UDP.
        let echo_params = UdpFrameParams::new(dev_mac, dev_mac, dev_ip, dev_ip, 5000, 5800);
        let len = build_eth_ipv4_udp(&echo_params, b"echo", &mut frame).unwrap();
        assert_eq!(
            responder.handle_ethernet_frame(&frame[..len], 0, &mut reply_buf),
            ResponderAction::Ignored
        );

        // 5. Foreign unicast destination IP.
        let wrong_ip_params =
            UdpFrameParams::new(peer_mac, dev_mac, peer_ip, foreign_ip, 5000, 5800);
        let len = build_eth_ipv4_udp(&wrong_ip_params, b"nope", &mut frame).unwrap();
        assert_eq!(
            responder.handle_ethernet_frame(&frame[..len], 0, &mut reply_buf),
            ResponderAction::Ignored
        );

        // 6. Corrupted IPv4 header checksum.
        let valid_params = UdpFrameParams::new(peer_mac, dev_mac, peer_ip, dev_ip, 5000, 5800);
        let len = build_eth_ipv4_udp(&valid_params, b"good", &mut frame).unwrap();
        let mut bad_ip_csum = frame;
        bad_ip_csum[ETHERNET_HEADER_LEN + 10] ^= 0xFF;
        assert_eq!(
            responder.handle_ethernet_frame(&bad_ip_csum[..len], 0, &mut reply_buf),
            ResponderAction::Ignored
        );

        // 7. Corrupted UDP checksum (flip a payload bit while keeping checksum non-zero).
        let mut bad_udp_csum = frame;
        bad_udp_csum[ETH_IPV4_UDP_HEADER_LEN] ^= 0x01;
        assert_eq!(
            responder.handle_ethernet_frame(&bad_udp_csum[..len], 0, &mut reply_buf),
            ResponderAction::Ignored
        );

        // 8. Unsupported IPv4 protocol (TCP = 6).
        let tcp_len = build_eth_ipv4_packet(
            peer_mac,
            dev_mac,
            peer_ip,
            dev_ip,
            6,
            IPV4_DEFAULT_TTL,
            0x0001,
            &[0u8; 20],
            &mut frame,
        )
        .unwrap();
        assert_eq!(
            responder.handle_ethernet_frame(&frame[..tcp_len], 0, &mut reply_buf),
            ResponderAction::Ignored
        );
    }
}
