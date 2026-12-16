//! Zero-allocation `#![no_std]` plug-and-play USB CDC-NCM Ethernet link manager.
//!
//! [`UsbNcmAutoLink`] wraps [`StaticLinkResponder`] around a deterministic `/30` point-to-point
//! [`UsbNcmIdentity`], runs a built-in RFC 2131 single-client DHCPv4 server that strictly omits
//! Option 3 (Router) and Option 6 (DNS) so a connected host does not lose its default route or
//! DNS resolver, tracks the host lease lifecycle ([`HostLeaseState`]), accumulates RX/TX frame
//! and byte counters, and serves ARP, ICMPv4 Echo, `.local` mDNS/DNS-SD, SNTPv4, and application
//! UDP forwarding without heap allocation, floating-point math, 64-bit division, or `unsafe` code.

use crate::frame::{ETH_IPV4_UDP_HEADER_LEN, parse_eth_ipv4_udp};
use crate::mdns::{MdnsAnnouncePhase, MdnsAnnounceScheduler, MdnsServiceConfig};
use crate::responder::{ResponderAction, StaticLinkResponder};
use crate::{
    DEFAULT_DHCPV4_LEASE_SECS, DHCPV4_CLIENT_PORT, DHCPV4_HEADER_LEN, DHCPV4_MAGIC_COOKIE,
    DHCPV4_SERVER_PORT, Dhcpv4MessageType, Dhcpv4OfferConfig, Ipv4Addr, Ipv4Config, LinkFlapStats,
    LinkState, LinkTransport, MacAddr, NetLinkCounters, NetLinkSnapshot, UsbNcmIdentity,
};
use lemnos_core::Result;

/// Limited IPv4 broadcast address (`255.255.255.255`).
const IPV4_BROADCAST: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 255);

/// Default USB 2.0 High-Speed link rate in megabits per second (`480` Mbps).
const USB_NCM_DEFAULT_SPEED_MBPS: u16 = 480;

/// Host DHCPv4 lease lifecycle state tracked by [`UsbNcmAutoLink`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostLeaseState {
    /// USB-NCM link is up or down and the host has not yet requested a lease.
    Unassigned,
    /// Sent `DHCPOFFER` for `identity.host_ip`.
    Offered {
        /// Host hardware MAC address extracted from BOOTP `chaddr`.
        host_mac: MacAddr,
        /// Monotonic timestamp in milliseconds when `DHCPOFFER` was sent.
        offered_at_ms: u64,
    },
    /// Sent `DHCPACK` committing `identity.host_ip` to the host.
    Active {
        /// Host hardware MAC address extracted from BOOTP `chaddr`.
        host_mac: MacAddr,
        /// Monotonic timestamp in milliseconds when `DHCPACK` was sent.
        leased_at_ms: u64,
        /// Monotonic expiration timestamp in milliseconds.
        expires_at_ms: u64,
    },
}

/// Zero-allocation USB CDC-NCM point-to-point Ethernet link manager.
///
/// Couples a deterministic [`UsbNcmIdentity`] with an embedded [`StaticLinkResponder`] configured
/// for single-client DHCPv4 without default router (Option 3) or DNS server (Option 6) options.
/// Also handles ARP, ICMPv4 Echo, optional `.local` mDNS/DNS-SD (with [`MdnsAnnounceScheduler`]),
/// optional SNTPv4, and application UDP forwarding while tracking [`HostLeaseState`] and
/// [`LinkFlapStats`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbNcmAutoLink<'a> {
    identity: UsbNcmIdentity,
    link_up: bool,
    lease_state: HostLeaseState,
    dhcp_config: Dhcpv4OfferConfig,
    speed_mbps: u16,
    flap_stats: LinkFlapStats,
    mdns_scheduler: Option<MdnsAnnounceScheduler<'a>>,
    responder: StaticLinkResponder<'a>,
}

const fn build_dhcp_config(identity: &UsbNcmIdentity, lease_secs: u32) -> Dhcpv4OfferConfig {
    let subnet_mask = match Ipv4Addr::netmask_from_prefix(identity.prefix_len) {
        Ok(mask) => mask,
        Err(_) => Ipv4Addr::new(255, 255, 255, 252),
    };
    Dhcpv4OfferConfig {
        server_ip: identity.device_ip,
        offered_ip: identity.host_ip,
        subnet_mask,
        router: None,
        dns: None,
        lease_secs,
    }
}

impl<'a> UsbNcmAutoLink<'a> {
    /// Creates a new USB CDC-NCM link manager in the down state with zeroed counters and a
    /// built-in DHCPv4 server configured with `router: None` and `dns: None`.
    pub const fn new(identity: UsbNcmIdentity) -> Self {
        let dhcp_config = build_dhcp_config(&identity, DEFAULT_DHCPV4_LEASE_SECS);
        let responder = StaticLinkResponder::new(identity.device_mac, identity.device_ip)
            .with_dhcp(dhcp_config);
        Self {
            identity,
            link_up: false,
            lease_state: HostLeaseState::Unassigned,
            dhcp_config,
            speed_mbps: USB_NCM_DEFAULT_SPEED_MBPS,
            flap_stats: LinkFlapStats::new(),
            mdns_scheduler: None,
            responder,
        }
    }

    /// Derives a deterministic [`UsbNcmIdentity`] from `efuse_mac` and constructs a link manager.
    pub const fn from_efuse_mac(efuse_mac: [u8; 6]) -> Self {
        Self::new(UsbNcmIdentity::from_efuse_mac(efuse_mac))
    }

    /// Enables `.local` mDNS and DNS-SD advertisement for `hostname`, `service_type`, `port`, and
    /// `txt`, bound to `self.identity.device_ip`, and attaches an [`MdnsAnnounceScheduler`].
    pub const fn with_mdns_service(
        mut self,
        hostname: &'a str,
        service_type: &'a str,
        port: u16,
        txt: &'a [&'a str],
    ) -> Self {
        let cfg = MdnsServiceConfig::new(hostname, service_type, port, self.identity.device_ip)
            .with_txt(txt);
        self.responder = self.responder.with_mdns(cfg);
        self.mdns_scheduler = Some(MdnsAnnounceScheduler::new(self.identity.device_mac, cfg));
        self
    }

    /// Attaches an [`MdnsServiceConfig`] and [`MdnsAnnounceScheduler`], overriding `cfg.ipv4` with
    /// `self.identity.device_ip` so mDNS always advertises the USB-NCM device endpoint address.
    pub const fn with_mdns(mut self, mut cfg: MdnsServiceConfig<'a>) -> Self {
        cfg.ipv4 = self.identity.device_ip;
        self.responder = self.responder.with_mdns(cfg);
        self.mdns_scheduler = Some(MdnsAnnounceScheduler::new(self.identity.device_mac, cfg));
        self
    }

    /// Configures the steady-state mDNS announcement refresh interval in milliseconds when mDNS is
    /// enabled (no-op if neither [`Self::with_mdns`] nor [`Self::with_mdns_service`] was called).
    pub const fn with_mdns_refresh_interval_ms(mut self, interval_ms: u64) -> Self {
        if let Some(sched) = self.mdns_scheduler {
            self.mdns_scheduler = Some(sched.with_refresh_interval_ms(interval_ms));
        }
        self
    }

    /// Enables the SNTPv4 server on the embedded responder with `stratum` and `ref_id`.
    pub const fn with_sntp(mut self, stratum: u8, ref_id: [u8; 4]) -> Self {
        self.responder = self.responder.with_sntp(stratum, ref_id);
        self
    }

    /// Configures the DHCPv4 lease duration in seconds (clamped to at least `1`), updating the
    /// embedded responder while strictly preserving `router: None` and `dns: None`.
    pub const fn with_lease_secs(mut self, lease_secs: u32) -> Self {
        let clamped = if lease_secs == 0 { 1 } else { lease_secs };
        self.dhcp_config = build_dhcp_config(&self.identity, clamped);
        self.responder = self.responder.with_dhcp(self.dhcp_config);
        self
    }

    /// Configures the nominal USB link speed reported in [`Self::to_net_link_snapshot`] when the
    /// link is up (defaults to `480` Mbps for USB 2.0 High-Speed; set `12` for Full-Speed).
    pub const fn with_speed_mbps(mut self, speed_mbps: u16) -> Self {
        self.speed_mbps = speed_mbps;
        self
    }

    /// Updates the USB CDC-NCM carrier state at timestamp `0`.
    ///
    /// Delegates to [`Self::set_link_up_at`]`(up, 0)`. Transitioning down clears `link_up`, resets
    /// the host lease state to [`HostLeaseState::Unassigned`], and queues an mDNS `TTL = 0`
    /// goodbye if previously announced. Calling `set_link_up(true)` when already up is idempotent.
    pub fn set_link_up(&mut self, up: bool) {
        self.set_link_up_at(up, 0);
    }

    /// Updates the USB CDC-NCM carrier state at monotonic timestamp `now_ms`.
    ///
    /// Records carrier transitions and uptime in [`Self::flap_stats`], notifies the embedded
    /// [`MdnsAnnounceScheduler`] with `on_ipv4_ready(self.identity.device_ip, now_ms)` on
    /// down-to-up or `on_link_down(now_ms)` on link-down, and resets [`HostLeaseState`] to
    /// [`HostLeaseState::Unassigned`] when transitioning down.
    pub fn set_link_up_at(&mut self, up: bool, now_ms: u64) {
        self.flap_stats.record_state(up, now_ms);
        if !up {
            self.link_up = false;
            self.lease_state = HostLeaseState::Unassigned;
            if let Some(sched) = self.mdns_scheduler.as_mut() {
                sched.on_link_down(now_ms);
            }
            return;
        }
        if self.link_up {
            return;
        }
        self.link_up = true;
        if let Some(sched) = self.mdns_scheduler.as_mut() {
            sched.on_ipv4_ready(self.identity.device_ip, now_ms);
        }
    }

    /// Initiates graceful mDNS shutdown at monotonic timestamp `now_ms`.
    ///
    /// When mDNS is enabled and an announcement was previously transmitted, queues an RFC 6762
    /// §10.1 `TTL = 0` goodbye frame for emission by [`Self::poll_tx`] while keeping `link_up`
    /// intact until the caller drains [`Self::poll_tx`] or calls
    /// [`Self::set_link_up_at`]`(false, _)`.
    pub fn shutdown(&mut self, now_ms: u64) {
        if let Some(sched) = self.mdns_scheduler.as_mut() {
            sched.on_shutdown(now_ms);
        }
    }

    /// Advances the embedded [`MdnsAnnounceScheduler`] and encodes any due multicast Ethernet II
    /// frame into `reply_buf`.
    ///
    /// Queued RFC 6762 §10.1 `TTL = 0` goodbye frames are emitted even when `!self.is_link_up()`
    /// so callers can drain graceful goodbye packets on link-down. Records emitted frames in
    /// [`Self::flap_stats`] / [`Self::counters`] and returns `Some(len)`.
    pub fn poll_tx(&mut self, now_ms: u64, reply_buf: &mut [u8]) -> Option<usize> {
        let sched = self.mdns_scheduler.as_mut()?;
        if !self.link_up && sched.phase() != MdnsAnnouncePhase::GoodbyePending {
            return None;
        }
        let (_, len) = sched.poll_tx(now_ms, reply_buf)?;
        self.flap_stats
            .record_tx(u32::try_from(len).unwrap_or(u32::MAX));
        Some(len)
    }

    /// Returns the earliest monotonic timestamp in milliseconds at which [`Self::poll_tx`] has
    /// scheduled work, or `u64::MAX` when idle or when the link is down with no goodbye pending.
    pub const fn next_action_ms(&self) -> u64 {
        match &self.mdns_scheduler {
            Some(sched) => {
                if !self.link_up && !matches!(sched.phase(), MdnsAnnouncePhase::GoodbyePending) {
                    u64::MAX
                } else {
                    sched.next_action_ms()
                }
            }
            None => u64::MAX,
        }
    }

    /// Returns the deterministic USB CDC-NCM link identity.
    pub const fn identity(&self) -> UsbNcmIdentity {
        self.identity
    }

    /// Returns `true` when the USB CDC-NCM link is up.
    pub const fn is_link_up(&self) -> bool {
        self.link_up
    }

    /// Returns the current host DHCPv4 lease state.
    pub const fn lease_state(&self) -> HostLeaseState {
        self.lease_state
    }

    /// Returns `true` when the host holds an active DHCPv4 lease that has not expired at `now_ms`.
    pub const fn is_host_leased(&self, now_ms: u64) -> bool {
        match self.lease_state {
            HostLeaseState::Active { expires_at_ms, .. } => now_ms < expires_at_ms,
            HostLeaseState::Unassigned | HostLeaseState::Offered { .. } => false,
        }
    }

    /// Returns the accumulated transmit and receive traffic counters.
    pub const fn counters(&self) -> NetLinkCounters {
        self.flap_stats.counters
    }

    /// Resets all transmit and receive traffic counters to zero.
    pub fn reset_counters(&mut self) {
        self.flap_stats.counters = NetLinkCounters::zero();
    }

    /// Returns a shared reference to the accumulated link-flap, uptime, and traffic statistics.
    pub const fn flap_stats(&self) -> &LinkFlapStats {
        &self.flap_stats
    }

    /// Returns a shared reference to the embedded mDNS announcement scheduler when mDNS is
    /// configured.
    pub const fn mdns_scheduler(&self) -> Option<&MdnsAnnounceScheduler<'a>> {
        self.mdns_scheduler.as_ref()
    }

    /// Returns a shared reference to the embedded [`StaticLinkResponder`].
    pub const fn responder(&self) -> &StaticLinkResponder<'a> {
        &self.responder
    }

    /// Returns a mutable reference to the embedded [`StaticLinkResponder`].
    pub const fn responder_mut(&mut self) -> &mut StaticLinkResponder<'a> {
        &mut self.responder
    }

    /// Returns the active DHCPv4 server configuration (`router: None`, `dns: None`).
    pub const fn dhcp_config(&self) -> Dhcpv4OfferConfig {
        self.dhcp_config
    }

    /// Processes an untrusted incoming Ethernet II frame and writes any L2 reply into `reply_buf`.
    ///
    /// Returns [`ResponderAction::Ignored`] immediately when the link is down. Otherwise updates
    /// RX/TX counters, tracks `DHCPOFFER`, `DHCPACK`, `DHCPNAK`, and `DHCPRELEASE` transitions in
    /// [`HostLeaseState`], and handles ARP, ICMPv4 Echo, DHCPv4, `.local` mDNS/DNS-SD, SNTPv4,
    /// and application UDP forwarding through the embedded [`StaticLinkResponder`].
    pub fn handle_ethernet_frame(
        &mut self,
        incoming: &[u8],
        now_unix_us: u64,
        now_ms: u64,
        reply_buf: &mut [u8],
    ) -> ResponderAction {
        if !self.link_up {
            return ResponderAction::Ignored;
        }

        self.flap_stats
            .record_rx(u32::try_from(incoming.len()).unwrap_or(u32::MAX));

        let action = self
            .responder
            .handle_ethernet_frame(incoming, now_unix_us, reply_buf);

        match action {
            ResponderAction::Reply(len) => {
                self.flap_stats
                    .record_tx(u32::try_from(len).unwrap_or(u32::MAX));
                if len <= reply_buf.len() {
                    self.inspect_dhcp_reply(&reply_buf[..len], now_ms);
                }
            }
            ResponderAction::Ignored => {
                self.maybe_handle_dhcp_release(incoming);
            }
            ResponderAction::Conflict { .. } | ResponderAction::ForwardUdp { .. } => {}
        }

        action
    }

    /// Builds an unsolicited gratuitous mDNS announcement Ethernet II frame into `reply_buf` and
    /// records it in the TX traffic counters on success.
    pub fn build_mdns_announcement(&mut self, reply_buf: &mut [u8]) -> Result<usize> {
        let len = self.responder.build_mdns_announcement_frame(reply_buf)?;
        self.flap_stats
            .record_tx(u32::try_from(len).unwrap_or(u32::MAX));
        Ok(len)
    }

    /// Builds a 42-byte broadcast gratuitous ARP announcement Ethernet II frame into `reply_buf`
    /// and records it in the TX traffic counters on success.
    pub fn build_arp_announcement(&mut self, reply_buf: &mut [u8]) -> Result<usize> {
        let len = self.responder.build_arp_announcement_frame(reply_buf)?;
        self.flap_stats
            .record_tx(u32::try_from(len).unwrap_or(u32::MAX));
        Ok(len)
    }

    /// Builds a [`NetLinkSnapshot`] for registry telemetry and link reporting.
    pub const fn to_net_link_snapshot(&self, id: &'static str) -> NetLinkSnapshot {
        let state = if self.link_up {
            LinkState::Up
        } else {
            LinkState::Down
        };
        let speed_mbps = if self.link_up { self.speed_mbps } else { 0 };
        NetLinkSnapshot {
            id,
            transport: LinkTransport::UsbCdcNcm,
            state,
            mac: Some(self.identity.device_mac.octets()),
            speed_mbps,
            full_duplex: self.link_up,
            ipv4: Some(self.identity.device_ip),
            prefix_len: self.identity.prefix_len,
            gateway: None,
            config: Ipv4Config::Static {
                addr: self.identity.device_ip,
                prefix_len: self.identity.prefix_len,
                gateway: None,
                dns: None,
            },
            counters: self.flap_stats.counters,
        }
    }

    fn inspect_dhcp_reply(&mut self, reply_frame: &[u8], now_ms: u64) {
        if reply_frame.len() < ETH_IPV4_UDP_HEADER_LEN + DHCPV4_HEADER_LEN {
            return;
        }
        let Ok(parsed) = parse_eth_ipv4_udp(reply_frame) else {
            return;
        };
        if parsed.udp.src_port != DHCPV4_SERVER_PORT || parsed.udp.dst_port != DHCPV4_CLIENT_PORT {
            return;
        }
        let Some(meta) = parse_dhcpv4_meta(parsed.payload) else {
            return;
        };
        if meta.op != 2 {
            return;
        }

        match meta.msg_type {
            Some(Dhcpv4MessageType::Offer) => {
                self.lease_state = HostLeaseState::Offered {
                    host_mac: meta.client_mac,
                    offered_at_ms: now_ms,
                };
            }
            Some(Dhcpv4MessageType::Ack) => {
                let lease_secs = meta.lease_secs.unwrap_or(self.dhcp_config.lease_secs);
                let lease_ms = u64::from(lease_secs).saturating_mul(1_000);
                self.lease_state = HostLeaseState::Active {
                    host_mac: meta.client_mac,
                    leased_at_ms: now_ms,
                    expires_at_ms: now_ms.saturating_add(lease_ms),
                };
            }
            Some(Dhcpv4MessageType::Nak) => {
                self.lease_state = HostLeaseState::Unassigned;
            }
            _ => {}
        }
    }

    fn maybe_handle_dhcp_release(&mut self, incoming: &[u8]) {
        if incoming.len() < ETH_IPV4_UDP_HEADER_LEN + DHCPV4_HEADER_LEN {
            return;
        }
        let Ok(parsed) = parse_eth_ipv4_udp(incoming) else {
            return;
        };
        if parsed.eth.src_mac == self.identity.device_mac {
            return;
        }
        if parsed.eth.dst_mac != self.identity.device_mac
            && parsed.eth.dst_mac != MacAddr::BROADCAST
            && !parsed.eth.dst_mac.is_multicast()
        {
            return;
        }
        if parsed.ipv4.dst_ip != self.identity.device_ip && parsed.ipv4.dst_ip != IPV4_BROADCAST {
            return;
        }
        if parsed.udp.src_port != DHCPV4_CLIENT_PORT || parsed.udp.dst_port != DHCPV4_SERVER_PORT {
            return;
        }
        let Some(meta) = parse_dhcpv4_meta(parsed.payload) else {
            return;
        };
        if meta.op != 1 || meta.msg_type != Some(Dhcpv4MessageType::Release) {
            return;
        }

        let server_matches = match meta.server_id {
            Some(sid) => sid == self.dhcp_config.server_ip,
            None => parsed.ipv4.dst_ip == self.dhcp_config.server_ip,
        };
        if !server_matches {
            return;
        }

        let ip_matches = if !meta.ciaddr.is_unspecified() {
            meta.ciaddr == self.dhcp_config.offered_ip
        } else if let Some(req_ip) = meta.requested_ip {
            req_ip == self.dhcp_config.offered_ip
        } else {
            parsed.ipv4.src_ip == self.dhcp_config.offered_ip
        };
        if ip_matches {
            self.lease_state = HostLeaseState::Unassigned;
        }
    }
}

struct ParsedDhcpv4Meta {
    op: u8,
    ciaddr: Ipv4Addr,
    client_mac: MacAddr,
    msg_type: Option<Dhcpv4MessageType>,
    server_id: Option<Ipv4Addr>,
    requested_ip: Option<Ipv4Addr>,
    lease_secs: Option<u32>,
}

fn parse_dhcpv4_meta(payload: &[u8]) -> Option<ParsedDhcpv4Meta> {
    if payload.len() < DHCPV4_HEADER_LEN {
        return None;
    }
    if payload[1] != 1 || payload[2] != 6 {
        return None;
    }
    if payload[236..240] != DHCPV4_MAGIC_COOKIE {
        return None;
    }

    let op = payload[0];
    let ciaddr = Ipv4Addr::new(payload[12], payload[13], payload[14], payload[15]);
    let client_mac = MacAddr::new([
        payload[28],
        payload[29],
        payload[30],
        payload[31],
        payload[32],
        payload[33],
    ]);

    let mut msg_type = None;
    let mut server_id = None;
    let mut requested_ip = None;
    let mut lease_secs = None;

    let mut pos = DHCPV4_HEADER_LEN;
    while pos < payload.len() {
        let code = payload[pos];
        if code == 0 {
            pos += 1;
            continue;
        }
        if code == 255 {
            break;
        }
        let len_idx = pos.checked_add(1)?;
        if len_idx >= payload.len() {
            return None;
        }
        let opt_len = payload[len_idx] as usize;
        let val_start = pos.checked_add(2)?;
        let end = val_start.checked_add(opt_len)?;
        if end > payload.len() {
            return None;
        }

        match code {
            53 => {
                if opt_len != 1 {
                    return None;
                }
                msg_type = Some(Dhcpv4MessageType::from_u8(payload[val_start])?);
            }
            54 => {
                if opt_len != 4 {
                    return None;
                }
                server_id = Some(Ipv4Addr::new(
                    payload[val_start],
                    payload[val_start + 1],
                    payload[val_start + 2],
                    payload[val_start + 3],
                ));
            }
            50 => {
                if opt_len != 4 {
                    return None;
                }
                requested_ip = Some(Ipv4Addr::new(
                    payload[val_start],
                    payload[val_start + 1],
                    payload[val_start + 2],
                    payload[val_start + 3],
                ));
            }
            51 => {
                if opt_len != 4 {
                    return None;
                }
                lease_secs = Some(u32::from_be_bytes([
                    payload[val_start],
                    payload[val_start + 1],
                    payload[val_start + 2],
                    payload[val_start + 3],
                ]));
            }
            _ => {}
        }

        pos = end;
    }

    Some(ParsedDhcpv4Meta {
        op,
        ciaddr,
        client_mac,
        msg_type,
        server_id,
        requested_ip,
        lease_secs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DHCPV4_MIN_REPLY_LEN;
    use crate::frame::{
        ETHERNET_HEADER_LEN, ETHERTYPE_IPV4, EthernetHeader, IPV4_DEFAULT_TTL, IPV4_MIN_HEADER_LEN,
        Ipv4Header, UdpFrameParams, build_eth_arp_frame, build_eth_ipv4_packet, build_eth_ipv4_udp,
        multicast_mac_for_ipv4,
    };
    use crate::icmp::{
        ICMPV4_HEADER_LEN, ICMPV4_TYPE_ECHO_REPLY, ICMPV4_TYPE_ECHO_REQUEST, IP_PROTO_ICMPV4,
        internet_checksum, verify_internet_checksum,
    };
    use crate::link_local::{ARP_PACKET_LEN, ArpOpcode, ArpPacket, ETHERTYPE_ARP};
    use crate::mdns::{
        DNS_CLASS_IN, DNS_TYPE_A, DNS_TYPE_PTR, DNS_TYPE_SRV, DNS_TYPE_TXT,
        MDNS_ANNOUNCE_BURST_INTERVALS_MS, MDNS_DEFAULT_TTL_SECS, MDNS_HEADER_LEN,
        MDNS_MULTICAST_IPV4, MDNS_PORT,
    };
    use crate::sntp::{
        NtpTimestamp, SNTP_PACKET_LEN, SNTP_PORT, SntpPacket, parse_sntp_server_reply,
    };
    use lemnos_contract_mcu_registry::{
        DeviceClass, DeviceDescriptor, DeviceHealth, McuDeviceRegistry, MetricKey,
    };

    const TEST_EFUSE_MAC: [u8; 6] = [0x10, 0x22, 0x33, 0x0A, 0xBC, 0xDE];

    fn build_dhcp_client_packet(
        xid: u32,
        flags: u16,
        ciaddr: Ipv4Addr,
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
        out[12..16].copy_from_slice(&ciaddr.octets());
        out[28..34].copy_from_slice(&client_mac.octets());
        out[236..240].copy_from_slice(&DHCPV4_MAGIC_COOKIE);
        let len = DHCPV4_HEADER_LEN + options.len();
        out[DHCPV4_HEADER_LEN..len].copy_from_slice(options);
        len
    }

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

    struct ObservedDhcpOptions {
        msg_type: Option<u8>,
        server_id: Option<Ipv4Addr>,
        lease_secs: Option<u32>,
        subnet_mask: Option<Ipv4Addr>,
        has_router_opt3: bool,
        has_dns_opt6: bool,
        saw_end: bool,
    }

    fn scan_dhcp_reply_options(payload: &[u8]) -> ObservedDhcpOptions {
        assert!(payload.len() >= DHCPV4_HEADER_LEN);
        assert_eq!(payload[0], 2); // BOOTREPLY
        assert_eq!(payload[236..240], DHCPV4_MAGIC_COOKIE);

        let mut obs = ObservedDhcpOptions {
            msg_type: None,
            server_id: None,
            lease_secs: None,
            subnet_mask: None,
            has_router_opt3: false,
            has_dns_opt6: false,
            saw_end: false,
        };

        let mut pos = DHCPV4_HEADER_LEN;
        while pos < payload.len() {
            let code = payload[pos];
            if code == 0 {
                pos += 1;
                continue;
            }
            if code == 255 {
                obs.saw_end = true;
                break;
            }
            let opt_len = payload[pos + 1] as usize;
            let val = &payload[pos + 2..pos + 2 + opt_len];
            match code {
                1 => {
                    assert_eq!(opt_len, 4);
                    obs.subnet_mask = Some(Ipv4Addr::new(val[0], val[1], val[2], val[3]));
                }
                3 => obs.has_router_opt3 = true,
                6 => obs.has_dns_opt6 = true,
                51 => {
                    assert_eq!(opt_len, 4);
                    obs.lease_secs = Some(u32::from_be_bytes([val[0], val[1], val[2], val[3]]));
                }
                53 => {
                    assert_eq!(opt_len, 1);
                    obs.msg_type = Some(val[0]);
                }
                54 => {
                    assert_eq!(opt_len, 4);
                    obs.server_id = Some(Ipv4Addr::new(val[0], val[1], val[2], val[3]));
                }
                _ => {}
            }
            pos += 2 + opt_len;
        }

        obs
    }

    #[test]
    fn const_constructors_and_no_router_dns_invariant() {
        const ID: UsbNcmIdentity = UsbNcmIdentity::from_efuse_mac(TEST_EFUSE_MAC);
        const BASE: UsbNcmAutoLink<'static> = UsbNcmAutoLink::new(ID);
        const FROM_EFUSE: UsbNcmAutoLink<'static> = UsbNcmAutoLink::from_efuse_mac(TEST_EFUSE_MAC);
        const TXT: &[&str] = &["path=/", "proto=ncm"];
        const FULL: UsbNcmAutoLink<'static> = UsbNcmAutoLink::from_efuse_mac(TEST_EFUSE_MAC)
            .with_mdns_service("node-0abcde", "_http._tcp", 80, TXT)
            .with_sntp(2, *b"LOCL")
            .with_lease_secs(900)
            .with_speed_mbps(12);
        const CLAMPED: UsbNcmAutoLink<'static> =
            UsbNcmAutoLink::from_efuse_mac(TEST_EFUSE_MAC).with_lease_secs(0);
        const OVERRIDDEN_MDNS: UsbNcmAutoLink<'static> =
            UsbNcmAutoLink::from_efuse_mac(TEST_EFUSE_MAC).with_mdns(MdnsServiceConfig::new(
                "node-0abcde",
                "_http._tcp",
                8080,
                Ipv4Addr::new(192, 168, 1, 99),
            ));

        let base = BASE;
        let from_efuse = FROM_EFUSE;
        assert_eq!(base, from_efuse);
        assert_eq!(base.identity(), ID);
        assert!(!base.is_link_up());
        assert_eq!(base.lease_state(), HostLeaseState::Unassigned);
        assert!(!base.is_host_leased(0));
        assert_eq!(base.counters(), NetLinkCounters::zero());

        let cfg = base.dhcp_config();
        assert_eq!(cfg.server_ip, ID.device_ip);
        assert_eq!(cfg.offered_ip, ID.host_ip);
        assert_eq!(cfg.subnet_mask, Ipv4Addr::new(255, 255, 255, 252));
        assert_eq!(cfg.router, None);
        assert_eq!(cfg.dns, None);
        assert_eq!(cfg.lease_secs, DEFAULT_DHCPV4_LEASE_SECS);
        assert_eq!(base.responder().dhcp, Some(cfg));

        let full = FULL;
        assert_eq!(full.dhcp_config().router, None);
        assert_eq!(full.dhcp_config().dns, None);
        assert_eq!(full.dhcp_config().lease_secs, 900);
        assert_eq!(full.responder().dhcp, Some(full.dhcp_config()));
        assert_eq!(full.responder().sntp_stratum, Some(2));
        assert_eq!(full.responder().sntp_ref_id, *b"LOCL");
        let mdns = full.responder().mdns.unwrap();
        assert_eq!(mdns.hostname, "node-0abcde");
        assert_eq!(mdns.service_type, "_http._tcp");
        assert_eq!(mdns.port, 80);
        assert_eq!(mdns.ipv4, ID.device_ip);
        assert_eq!(mdns.txt, TXT);

        let clamped = CLAMPED;
        assert_eq!(clamped.dhcp_config().lease_secs, 1);
        assert_eq!(clamped.dhcp_config().router, None);
        assert_eq!(clamped.dhcp_config().dns, None);

        let overridden = OVERRIDDEN_MDNS;
        assert_eq!(overridden.responder().mdns.unwrap().ipv4, ID.device_ip);
        assert_eq!(overridden.responder().mdns.unwrap().port, 8080);

        let mut mutable = FULL;
        assert_eq!(mutable.responder_mut().ipv4, ID.device_ip);
    }

    #[test]
    fn link_down_ignores_frames_and_resets_lease_state() {
        let mut link = UsbNcmAutoLink::from_efuse_mac(TEST_EFUSE_MAC).with_lease_secs(300);
        let id = link.identity();
        let host_mac = id.host_mac;

        // Build an ARP request and a DHCP DISCOVER + REQUEST.
        let arp_req = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: host_mac,
            sender_ip: id.host_ip,
            target_mac: MacAddr::ZERO,
            target_ip: id.device_ip,
        };
        let mut arp_frame = [0u8; 64];
        let arp_len =
            build_eth_arp_frame(host_mac, MacAddr::BROADCAST, &arp_req, &mut arp_frame).unwrap();
        let mut reply_buf = [0u8; 512];

        // Link down ignores frames and leaves counters zero.
        assert_eq!(
            link.handle_ethernet_frame(&arp_frame[..arp_len], 0, 100, &mut reply_buf),
            ResponderAction::Ignored
        );
        assert_eq!(link.counters(), NetLinkCounters::zero());

        // Bring link up and lease the host IP via DISCOVER -> REQUEST.
        link.set_link_up(true);
        assert!(link.is_link_up());

        let mut dhcp_pkt = [0u8; DHCPV4_MIN_REPLY_LEN];
        let mut dhcp_frame = [0u8; 512];
        let bcast_params = UdpFrameParams::new(
            host_mac,
            MacAddr::BROADCAST,
            Ipv4Addr::UNSPECIFIED,
            IPV4_BROADCAST,
            DHCPV4_CLIENT_PORT,
            DHCPV4_SERVER_PORT,
        );

        let disc_len = build_dhcp_client_packet(
            0x0102_0304,
            0x8000,
            Ipv4Addr::UNSPECIFIED,
            host_mac,
            &[53, 1, 1, 255],
            &mut dhcp_pkt,
        );
        let disc_frame_len =
            build_eth_ipv4_udp(&bcast_params, &dhcp_pkt[..disc_len], &mut dhcp_frame).unwrap();
        assert!(matches!(
            link.handle_ethernet_frame(&dhcp_frame[..disc_frame_len], 0, 1_000, &mut reply_buf),
            ResponderAction::Reply(_)
        ));
        assert_eq!(
            link.lease_state(),
            HostLeaseState::Offered {
                host_mac,
                offered_at_ms: 1_000,
            }
        );

        let s = id.device_ip.octets();
        let h = id.host_ip.octets();
        let req_opts = [
            53, 1, 3, 54, 4, s[0], s[1], s[2], s[3], 50, 4, h[0], h[1], h[2], h[3], 255,
        ];
        let req_len = build_dhcp_client_packet(
            0x0102_0304,
            0x8000,
            Ipv4Addr::UNSPECIFIED,
            host_mac,
            &req_opts,
            &mut dhcp_pkt,
        );
        let req_frame_len =
            build_eth_ipv4_udp(&bcast_params, &dhcp_pkt[..req_len], &mut dhcp_frame).unwrap();
        assert!(matches!(
            link.handle_ethernet_frame(&dhcp_frame[..req_frame_len], 0, 2_000, &mut reply_buf),
            ResponderAction::Reply(_)
        ));
        assert!(link.is_host_leased(2_000));

        // Idempotent set_link_up(true) keeps active lease intact.
        link.set_link_up(true);
        assert!(link.is_link_up());
        assert!(link.is_host_leased(2_000));

        // Link down resets lease_state to Unassigned and ignores subsequent frames.
        link.set_link_up(false);
        assert!(!link.is_link_up());
        assert_eq!(link.lease_state(), HostLeaseState::Unassigned);
        assert!(!link.is_host_leased(2_000));

        let counters_before = link.counters();
        assert_eq!(
            link.handle_ethernet_frame(&arp_frame[..arp_len], 0, 3_000, &mut reply_buf),
            ResponderAction::Ignored
        );
        assert_eq!(link.counters(), counters_before);
    }

    #[test]
    fn dhcpv4_handshake_omits_router_and_dns_and_tracks_lease_lifecycle() {
        let mut link = UsbNcmAutoLink::from_efuse_mac(TEST_EFUSE_MAC).with_lease_secs(600);
        link.set_link_up(true);
        let id = link.identity();
        let host_mac = id.host_mac;
        let s = id.device_ip.octets();
        let h = id.host_ip.octets();

        let bcast_params = UdpFrameParams::new(
            host_mac,
            MacAddr::BROADCAST,
            Ipv4Addr::UNSPECIFIED,
            IPV4_BROADCAST,
            DHCPV4_CLIENT_PORT,
            DHCPV4_SERVER_PORT,
        );

        let mut dhcp_pkt = [0u8; DHCPV4_MIN_REPLY_LEN];
        let mut in_frame = [0u8; 512];
        let mut reply_buf = [0u8; 512];

        // 1. DISCOVER -> OFFER
        let disc_len = build_dhcp_client_packet(
            0xDEAD_BEEF,
            0x8000,
            Ipv4Addr::UNSPECIFIED,
            host_mac,
            &[53, 1, 1, 255],
            &mut dhcp_pkt,
        );
        let disc_frame_len =
            build_eth_ipv4_udp(&bcast_params, &dhcp_pkt[..disc_len], &mut in_frame).unwrap();
        let ResponderAction::Reply(offer_frame_len) =
            link.handle_ethernet_frame(&in_frame[..disc_frame_len], 0, 10_000, &mut reply_buf)
        else {
            panic!("expected DHCPOFFER reply");
        };

        let parsed_offer = parse_eth_ipv4_udp(&reply_buf[..offer_frame_len]).unwrap();
        assert_eq!(parsed_offer.udp.src_port, DHCPV4_SERVER_PORT);
        assert_eq!(parsed_offer.udp.dst_port, DHCPV4_CLIENT_PORT);
        assert_eq!(&parsed_offer.payload[16..20], &h);
        assert_eq!(&parsed_offer.payload[20..24], &s);

        let offer_opts = scan_dhcp_reply_options(parsed_offer.payload);
        assert!(offer_opts.saw_end);
        assert_eq!(offer_opts.msg_type, Some(Dhcpv4MessageType::Offer as u8));
        assert_eq!(offer_opts.server_id, Some(id.device_ip));
        assert_eq!(offer_opts.lease_secs, Some(600));
        assert_eq!(
            offer_opts.subnet_mask,
            Some(Ipv4Addr::new(255, 255, 255, 252))
        );
        assert!(
            !offer_opts.has_router_opt3,
            "DHCPOFFER must strictly omit Option 3 (Router)"
        );
        assert!(
            !offer_opts.has_dns_opt6,
            "DHCPOFFER must strictly omit Option 6 (DNS)"
        );

        assert_eq!(
            link.lease_state(),
            HostLeaseState::Offered {
                host_mac,
                offered_at_ms: 10_000,
            }
        );
        assert!(!link.is_host_leased(10_000));

        // 2. REQUEST -> ACK
        let req_opts = [
            53, 1, 3, 54, 4, s[0], s[1], s[2], s[3], 50, 4, h[0], h[1], h[2], h[3], 255,
        ];
        let req_len = build_dhcp_client_packet(
            0xDEAD_BEEF,
            0x8000,
            Ipv4Addr::UNSPECIFIED,
            host_mac,
            &req_opts,
            &mut dhcp_pkt,
        );
        let req_frame_len =
            build_eth_ipv4_udp(&bcast_params, &dhcp_pkt[..req_len], &mut in_frame).unwrap();
        let ResponderAction::Reply(ack_frame_len) =
            link.handle_ethernet_frame(&in_frame[..req_frame_len], 0, 10_500, &mut reply_buf)
        else {
            panic!("expected DHCPACK reply");
        };

        let parsed_ack = parse_eth_ipv4_udp(&reply_buf[..ack_frame_len]).unwrap();
        assert_eq!(parsed_ack.udp.src_port, DHCPV4_SERVER_PORT);
        assert_eq!(parsed_ack.udp.dst_port, DHCPV4_CLIENT_PORT);
        assert_eq!(&parsed_ack.payload[16..20], &h);
        assert_eq!(&parsed_ack.payload[20..24], &s);

        let ack_opts = scan_dhcp_reply_options(parsed_ack.payload);
        assert!(ack_opts.saw_end);
        assert_eq!(ack_opts.msg_type, Some(Dhcpv4MessageType::Ack as u8));
        assert_eq!(ack_opts.server_id, Some(id.device_ip));
        assert_eq!(ack_opts.lease_secs, Some(600));
        assert_eq!(
            ack_opts.subnet_mask,
            Some(Ipv4Addr::new(255, 255, 255, 252))
        );
        assert!(
            !ack_opts.has_router_opt3,
            "DHCPACK must strictly omit Option 3 (Router)"
        );
        assert!(
            !ack_opts.has_dns_opt6,
            "DHCPACK must strictly omit Option 6 (DNS)"
        );

        assert_eq!(
            link.lease_state(),
            HostLeaseState::Active {
                host_mac,
                leased_at_ms: 10_500,
                expires_at_ms: 610_500,
            }
        );
        assert!(link.is_host_leased(10_500));
        assert!(link.is_host_leased(610_499));
        assert!(!link.is_host_leased(610_500));
        assert!(!link.is_host_leased(700_000));

        // 3. DHCPRELEASE targeting wrong server IP does NOT clear active lease.
        let wrong_srv_rel_opts = [53, 1, 7, 54, 4, 192, 168, 99, 1, 255];
        let rel_len = build_dhcp_client_packet(
            0x1111_2222,
            0,
            id.host_ip,
            host_mac,
            &wrong_srv_rel_opts,
            &mut dhcp_pkt,
        );
        let unicast_params = UdpFrameParams::new(
            host_mac,
            id.device_mac,
            id.host_ip,
            id.device_ip,
            DHCPV4_CLIENT_PORT,
            DHCPV4_SERVER_PORT,
        );
        let rel_frame_len =
            build_eth_ipv4_udp(&unicast_params, &dhcp_pkt[..rel_len], &mut in_frame).unwrap();
        assert_eq!(
            link.handle_ethernet_frame(&in_frame[..rel_frame_len], 0, 20_000, &mut reply_buf),
            ResponderAction::Ignored
        );
        assert!(link.is_host_leased(20_000));

        // 4. DHCPRELEASE targeting wrong offered IP does NOT clear active lease.
        let valid_rel_opts = [53, 1, 7, 54, 4, s[0], s[1], s[2], s[3], 255];
        let wrong_ip_rel_len = build_dhcp_client_packet(
            0x1111_2223,
            0,
            Ipv4Addr::new(10, 42, 1, 99),
            host_mac,
            &valid_rel_opts,
            &mut dhcp_pkt,
        );
        let wrong_ip_frame_len = build_eth_ipv4_udp(
            &unicast_params,
            &dhcp_pkt[..wrong_ip_rel_len],
            &mut in_frame,
        )
        .unwrap();
        assert_eq!(
            link.handle_ethernet_frame(&in_frame[..wrong_ip_frame_len], 0, 21_000, &mut reply_buf),
            ResponderAction::Ignored
        );
        assert!(link.is_host_leased(21_000));

        // 5. Valid DHCPRELEASE matching server IP and offered IP clears lease to Unassigned.
        let good_rel_len = build_dhcp_client_packet(
            0x1111_2224,
            0,
            id.host_ip,
            host_mac,
            &valid_rel_opts,
            &mut dhcp_pkt,
        );
        let good_rel_frame_len =
            build_eth_ipv4_udp(&unicast_params, &dhcp_pkt[..good_rel_len], &mut in_frame).unwrap();
        assert_eq!(
            link.handle_ethernet_frame(&in_frame[..good_rel_frame_len], 0, 22_000, &mut reply_buf),
            ResponderAction::Ignored
        );
        assert_eq!(link.lease_state(), HostLeaseState::Unassigned);
        assert!(!link.is_host_leased(22_000));

        // 6. Malformed frames are ignored; re-acquire Active lease and verify DHCPNAK resets it.
        assert_eq!(
            link.handle_ethernet_frame(&in_frame[..0], 0, 23_000, &mut reply_buf),
            ResponderAction::Ignored
        );
        let req_frame_len =
            build_eth_ipv4_udp(&bcast_params, &dhcp_pkt[..0], &mut in_frame).unwrap();
        assert_eq!(
            link.handle_ethernet_frame(&in_frame[..req_frame_len], 0, 23_500, &mut reply_buf),
            ResponderAction::Ignored
        );

        let re_req_len = build_dhcp_client_packet(
            0xCAFE_BABE,
            0x8000,
            Ipv4Addr::UNSPECIFIED,
            host_mac,
            &req_opts,
            &mut dhcp_pkt,
        );
        let re_req_frame_len =
            build_eth_ipv4_udp(&bcast_params, &dhcp_pkt[..re_req_len], &mut in_frame).unwrap();
        assert!(matches!(
            link.handle_ethernet_frame(&in_frame[..re_req_frame_len], 0, 24_000, &mut reply_buf),
            ResponderAction::Reply(_)
        ));
        assert!(link.is_host_leased(24_000));

        let bad_req_opts = [
            53, 1, 3, 54, 4, s[0], s[1], s[2], s[3], 50, 4, 192, 168, 1, 55, 255,
        ];
        let bad_req_len = build_dhcp_client_packet(
            0xCAFE_BABF,
            0x8000,
            Ipv4Addr::UNSPECIFIED,
            host_mac,
            &bad_req_opts,
            &mut dhcp_pkt,
        );
        let bad_req_frame_len =
            build_eth_ipv4_udp(&bcast_params, &dhcp_pkt[..bad_req_len], &mut in_frame).unwrap();
        let ResponderAction::Reply(nak_len) =
            link.handle_ethernet_frame(&in_frame[..bad_req_frame_len], 0, 25_000, &mut reply_buf)
        else {
            panic!("expected DHCPNAK reply");
        };
        let parsed_nak = parse_eth_ipv4_udp(&reply_buf[..nak_len]).unwrap();
        let nak_opts = scan_dhcp_reply_options(parsed_nak.payload);
        assert_eq!(nak_opts.msg_type, Some(Dhcpv4MessageType::Nak as u8));
        assert_eq!(link.lease_state(), HostLeaseState::Unassigned);
        assert!(!link.is_host_leased(25_000));
    }

    #[test]
    fn full_l2_protocol_coverage_arp_icmp_mdns_sntp_and_udp_forward() {
        let mut link = UsbNcmAutoLink::from_efuse_mac(TEST_EFUSE_MAC)
            .with_mdns_service("node-0abcde", "_http._tcp", 80, &["path=/", "ver=1"])
            .with_sntp(2, *b"LOCL");
        link.set_link_up(true);

        let id = link.identity();
        let dev_mac = id.device_mac;
        let host_mac = id.host_mac;
        let dev_ip = id.device_ip;
        let host_ip = id.host_ip;
        let mcast_mac = multicast_mac_for_ipv4(MDNS_MULTICAST_IPV4).unwrap();

        let mut in_frame = [0u8; 512];
        let mut reply_buf = [0u8; 512];

        // 1. Gratuitous ARP announcement.
        let arp_ann_len = link.build_arp_announcement(&mut reply_buf).unwrap();
        assert_eq!(arp_ann_len, ETHERNET_HEADER_LEN + ARP_PACKET_LEN);
        let (ann_eth, ann_arp) = EthernetHeader::parse(&reply_buf[..arp_ann_len]).unwrap();
        assert_eq!(ann_eth.src_mac, dev_mac);
        assert_eq!(ann_eth.dst_mac, MacAddr::BROADCAST);
        assert_eq!(ann_eth.ethertype, ETHERTYPE_ARP);
        assert_eq!(
            ArpPacket::parse(ann_arp).unwrap(),
            ArpPacket::announce(dev_mac, dev_ip)
        );

        // 2. ARP Request -> Reply.
        let arp_req = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: host_mac,
            sender_ip: host_ip,
            target_mac: MacAddr::ZERO,
            target_ip: dev_ip,
        };
        let arp_in_len =
            build_eth_arp_frame(host_mac, MacAddr::BROADCAST, &arp_req, &mut in_frame).unwrap();
        assert_eq!(
            link.handle_ethernet_frame(&in_frame[..arp_in_len], 0, 100, &mut reply_buf),
            ResponderAction::Reply(42)
        );
        let (_eth, arp_body) = EthernetHeader::parse(&reply_buf[..42]).unwrap();
        assert_eq!(
            ArpPacket::parse(arp_body).unwrap(),
            ArpPacket::reply(dev_mac, dev_ip, host_mac, host_ip)
        );

        // 3. ICMPv4 Echo Request -> Reply.
        let mut icmp_req = [0u8; 32];
        let icmp_len = build_icmp_echo_request(0x4242, 0x0003, b"ncm-ping", &mut icmp_req);
        let icmp_in_len = build_eth_ipv4_packet(
            host_mac,
            dev_mac,
            host_ip,
            dev_ip,
            IP_PROTO_ICMPV4,
            IPV4_DEFAULT_TTL,
            0x0009,
            &icmp_req[..icmp_len],
            &mut in_frame,
        )
        .unwrap();
        let expected_icmp_frame = ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + icmp_len;
        assert_eq!(
            link.handle_ethernet_frame(&in_frame[..icmp_in_len], 0, 200, &mut reply_buf),
            ResponderAction::Reply(expected_icmp_frame)
        );
        let (icmp_eth, ip_bytes) =
            EthernetHeader::parse(&reply_buf[..expected_icmp_frame]).unwrap();
        assert_eq!(icmp_eth.ethertype, ETHERTYPE_IPV4);
        let (icmp_ip, icmp_reply) = Ipv4Header::parse(ip_bytes).unwrap();
        assert_eq!(icmp_ip.src_ip, dev_ip);
        assert_eq!(icmp_ip.dst_ip, host_ip);
        assert_eq!(icmp_reply[0], ICMPV4_TYPE_ECHO_REPLY);
        assert!(verify_internet_checksum(icmp_reply));
        assert_eq!(&icmp_reply[ICMPV4_HEADER_LEN..], b"ncm-ping");

        // 4. mDNS A, SRV, and PTR queries + gratuitous announcement.
        let mdns_params = UdpFrameParams::new(
            host_mac,
            mcast_mac,
            host_ip,
            MDNS_MULTICAST_IPV4,
            MDNS_PORT,
            MDNS_PORT,
        );
        let mut q_buf = [0u8; 96];

        // A query for node-0abcde.local.
        let q_a_len = build_mdns_query_bytes(&[b"node-0abcde", b"local"], DNS_TYPE_A, &mut q_buf);
        let f_a_len = build_eth_ipv4_udp(&mdns_params, &q_buf[..q_a_len], &mut in_frame).unwrap();
        let ResponderAction::Reply(r_a_len) =
            link.handle_ethernet_frame(&in_frame[..f_a_len], 0, 300, &mut reply_buf)
        else {
            panic!("expected mDNS A reply");
        };
        let parsed_a = parse_eth_ipv4_udp(&reply_buf[..r_a_len]).unwrap();
        assert_eq!(parsed_a.ipv4.ttl, 255);
        assert_eq!(parsed_a.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
        assert_eq!(
            u16::from_be_bytes([parsed_a.payload[6], parsed_a.payload[7]]),
            1
        );
        assert_eq!(
            &parsed_a.payload[parsed_a.payload.len() - 4..],
            &dev_ip.octets()
        );

        // SRV query for node-0abcde._http._tcp.local.
        let q_srv_len = build_mdns_query_bytes(
            &[b"node-0abcde", b"_http", b"_tcp", b"local"],
            DNS_TYPE_SRV,
            &mut q_buf,
        );
        let f_srv_len =
            build_eth_ipv4_udp(&mdns_params, &q_buf[..q_srv_len], &mut in_frame).unwrap();
        let ResponderAction::Reply(r_srv_len) =
            link.handle_ethernet_frame(&in_frame[..f_srv_len], 0, 310, &mut reply_buf)
        else {
            panic!("expected mDNS SRV reply");
        };
        let parsed_srv = parse_eth_ipv4_udp(&reply_buf[..r_srv_len]).unwrap();
        assert_eq!(parsed_srv.ipv4.ttl, 255);
        assert_eq!(
            u16::from_be_bytes([parsed_srv.payload[6], parsed_srv.payload[7]]),
            1
        );
        assert_eq!(
            u16::from_be_bytes([parsed_srv.payload[10], parsed_srv.payload[11]]),
            1
        );

        // PTR query for _http._tcp.local.
        let q_ptr_len =
            build_mdns_query_bytes(&[b"_http", b"_tcp", b"local"], DNS_TYPE_PTR, &mut q_buf);
        let f_ptr_len =
            build_eth_ipv4_udp(&mdns_params, &q_buf[..q_ptr_len], &mut in_frame).unwrap();
        let ResponderAction::Reply(r_ptr_len) =
            link.handle_ethernet_frame(&in_frame[..f_ptr_len], 0, 320, &mut reply_buf)
        else {
            panic!("expected mDNS PTR reply");
        };
        let parsed_ptr = parse_eth_ipv4_udp(&reply_buf[..r_ptr_len]).unwrap();
        assert_eq!(
            u16::from_be_bytes([parsed_ptr.payload[6], parsed_ptr.payload[7]]),
            1
        );
        assert_eq!(
            u16::from_be_bytes([parsed_ptr.payload[10], parsed_ptr.payload[11]]),
            3
        );

        // Gratuitous mDNS announcement.
        let mdns_ann_len = link.build_mdns_announcement(&mut reply_buf).unwrap();
        let parsed_mdns_ann = parse_eth_ipv4_udp(&reply_buf[..mdns_ann_len]).unwrap();
        assert_eq!(parsed_mdns_ann.ipv4.ttl, 255);
        assert_eq!(parsed_mdns_ann.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
        assert_eq!(
            u16::from_be_bytes([parsed_mdns_ann.payload[6], parsed_mdns_ann.payload[7]]),
            4
        );

        // 5. SNTPv4 request -> reply.
        let t1 = NtpTimestamp::from_unix_us(1_764_315_142_000_000).unwrap();
        let now_unix_us = 1_764_315_142_002_500u64;
        let t4 = NtpTimestamp::from_unix_us(1_764_315_142_000_600).unwrap();
        let mut sntp_req = [0u8; SNTP_PACKET_LEN];
        SntpPacket::client_request(t1).encode(&mut sntp_req);
        let sntp_params = UdpFrameParams::new(host_mac, dev_mac, host_ip, dev_ip, 52000, SNTP_PORT);
        let sntp_in_len = build_eth_ipv4_udp(&sntp_params, &sntp_req, &mut in_frame).unwrap();
        let ResponderAction::Reply(sntp_reply_len) =
            link.handle_ethernet_frame(&in_frame[..sntp_in_len], now_unix_us, 400, &mut reply_buf)
        else {
            panic!("expected SNTPv4 reply");
        };
        let parsed_sntp = parse_eth_ipv4_udp(&reply_buf[..sntp_reply_len]).unwrap();
        let sample = parse_sntp_server_reply(parsed_sntp.payload, t1, t4).unwrap();
        assert_eq!(sample.stratum, 2);
        assert_eq!(sample.offset_us, 2_200);
        assert_eq!(sample.rtt_us, 600);

        // 6. Application UDP forwarding.
        let app_params = UdpFrameParams::new(host_mac, dev_mac, host_ip, dev_ip, 41000, 5800);
        let app_in_len =
            build_eth_ipv4_udp(&app_params, b"telemetry-payload", &mut in_frame).unwrap();
        let app_action =
            link.handle_ethernet_frame(&in_frame[..app_in_len], 0, 500, &mut reply_buf);
        assert_eq!(
            app_action,
            ResponderAction::ForwardUdp {
                src_mac: host_mac,
                src_ip: host_ip,
                src_port: 41000,
                dst_port: 5800,
                payload_range: ETH_IPV4_UDP_HEADER_LEN..ETH_IPV4_UDP_HEADER_LEN + 17,
            }
        );
        if let ResponderAction::ForwardUdp { payload_range, .. } = app_action {
            assert_eq!(&in_frame[payload_range], b"telemetry-payload");
        }
    }

    #[test]
    fn counters_snapshot_and_registry_sync() {
        let mut link = UsbNcmAutoLink::from_efuse_mac(TEST_EFUSE_MAC)
            .with_mdns_service("node-0abcde", "_http._tcp", 80, &[])
            .with_speed_mbps(480);
        let id = link.identity();

        let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
        reg.register(
            DeviceDescriptor::new("usb0", DeviceClass::NetworkPhy, "usb-ncm").with_bus_label("usb"),
        )
        .unwrap();

        // Down snapshot.
        let down_snap = link.to_net_link_snapshot("usb0");
        assert_eq!(down_snap.id, "usb0");
        assert_eq!(down_snap.transport, LinkTransport::UsbCdcNcm);
        assert_eq!(down_snap.state, LinkState::Down);
        assert_eq!(down_snap.mac, Some(id.device_mac.octets()));
        assert_eq!(down_snap.speed_mbps, 0);
        assert!(!down_snap.full_duplex);
        assert_eq!(down_snap.ipv4, Some(id.device_ip));
        assert_eq!(down_snap.prefix_len, id.prefix_len);
        assert_eq!(down_snap.gateway, None);
        assert_eq!(
            down_snap.config,
            Ipv4Config::Static {
                addr: id.device_ip,
                prefix_len: id.prefix_len,
                gateway: None,
                dns: None,
            }
        );
        assert_eq!(down_snap.counters, NetLinkCounters::zero());
        down_snap.sync_to_registry(&mut reg).unwrap();
        let entry = reg.get("usb0").unwrap();
        assert_eq!(entry.health(), DeviceHealth::Offline);
        assert_eq!(entry.metric(MetricKey::LinkUp), Some(0));
        assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(0));
        assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(0));

        // Up + traffic counters.
        link.set_link_up(true);
        let mut in_frame = [0u8; 64];
        let mut reply_buf = [0u8; 512];
        let arp_ann_len = link.build_arp_announcement(&mut reply_buf).unwrap();
        let mdns_ann_len = link.build_mdns_announcement(&mut reply_buf).unwrap();

        let arp_req = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: id.host_mac,
            sender_ip: id.host_ip,
            target_mac: MacAddr::ZERO,
            target_ip: id.device_ip,
        };
        let arp_in_len =
            build_eth_arp_frame(id.host_mac, MacAddr::BROADCAST, &arp_req, &mut in_frame).unwrap();
        let ResponderAction::Reply(arp_reply_len) =
            link.handle_ethernet_frame(&in_frame[..arp_in_len], 0, 10, &mut reply_buf)
        else {
            panic!("expected ARP reply");
        };

        let counters = link.counters();
        assert_eq!(counters.rx_frames, 1);
        assert_eq!(counters.rx_bytes, arp_in_len as u64);
        assert_eq!(counters.tx_frames, 3);
        assert_eq!(
            counters.tx_bytes,
            (arp_ann_len + mdns_ann_len + arp_reply_len) as u64
        );
        assert_eq!(counters.tx_errors, 0);
        assert_eq!(counters.rx_errors, 0);

        let up_snap = link.to_net_link_snapshot("usb0");
        assert_eq!(up_snap.state, LinkState::Up);
        assert_eq!(up_snap.speed_mbps, 480);
        assert!(up_snap.full_duplex);
        assert_eq!(up_snap.counters, counters);
        up_snap.sync_to_registry(&mut reg).unwrap();
        let entry = reg.get("usb0").unwrap();
        assert_eq!(entry.health(), DeviceHealth::Healthy);
        assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
        assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(480));
        assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(1));
        assert_eq!(entry.metric(MetricKey::ErrorCount), Some(0));

        // Reset counters clears accumulated counts.
        link.reset_counters();
        assert_eq!(link.counters(), NetLinkCounters::zero());
        assert_eq!(
            link.to_net_link_snapshot("usb0").counters,
            NetLinkCounters::zero()
        );
    }

    fn skip_dns_name(pkt: &[u8], mut off: usize) -> usize {
        loop {
            let len = pkt[off];
            if len == 0 {
                return off + 1;
            }
            if (len & 0xC0) == 0xC0 {
                return off + 2;
            }
            off += 1 + (len as usize);
        }
    }

    fn assert_mdns_frame_rr_ttl(frame: &[u8], expected_ip: Ipv4Addr, expected_ttl: u32) {
        let parsed = parse_eth_ipv4_udp(frame).unwrap();
        assert_eq!(parsed.ipv4.src_ip, expected_ip);
        assert_eq!(parsed.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
        assert_eq!(parsed.ipv4.ttl, 255);
        assert_eq!(parsed.udp.src_port, MDNS_PORT);
        assert_eq!(parsed.udp.dst_port, MDNS_PORT);

        let pkt = parsed.payload;
        assert!(pkt.len() > MDNS_HEADER_LEN);
        assert_eq!(u16::from_be_bytes([pkt[6], pkt[7]]), 4);

        let mut off = MDNS_HEADER_LEN;
        for expected_type in [DNS_TYPE_PTR, DNS_TYPE_SRV, DNS_TYPE_TXT, DNS_TYPE_A] {
            let next = skip_dns_name(pkt, off);
            let rtype = u16::from_be_bytes([pkt[next], pkt[next + 1]]);
            let ttl =
                u32::from_be_bytes([pkt[next + 4], pkt[next + 5], pkt[next + 6], pkt[next + 7]]);
            let rdlen = u16::from_be_bytes([pkt[next + 8], pkt[next + 9]]) as usize;
            assert_eq!(rtype, expected_type);
            assert_eq!(ttl, expected_ttl);
            if expected_type == DNS_TYPE_A {
                assert_eq!(rdlen, 4);
                assert_eq!(&pkt[next + 10..next + 14], &expected_ip.octets());
            }
            off = next + 10 + rdlen;
        }
        assert_eq!(off, pkt.len());
    }

    #[test]
    fn mdns_scheduler_burst_shutdown_link_down_goodbye_and_flap_stats() {
        const TXT: &[&str] = &["path=/", "proto=ncm"];
        const NO_MDNS: UsbNcmAutoLink<'static> =
            UsbNcmAutoLink::from_efuse_mac(TEST_EFUSE_MAC).with_mdns_refresh_interval_ms(10_000);
        const WITH_MDNS: UsbNcmAutoLink<'static> = UsbNcmAutoLink::from_efuse_mac(TEST_EFUSE_MAC)
            .with_mdns_service("node-0abcde", "_http._tcp", 80, TXT)
            .with_mdns_refresh_interval_ms(15_000);

        let mut no_mdns = NO_MDNS;
        assert!(no_mdns.mdns_scheduler().is_none());
        assert_eq!(no_mdns.next_action_ms(), u64::MAX);
        no_mdns.set_link_up_at(true, 500);
        let mut tx_buf = [0u8; 512];
        assert_eq!(no_mdns.next_action_ms(), u64::MAX);
        assert_eq!(no_mdns.poll_tx(500, &mut tx_buf), None);

        let mut link = WITH_MDNS;
        let id = link.identity();
        assert_eq!(
            link.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::Idle
        );
        assert_eq!(link.next_action_ms(), u64::MAX);
        assert_eq!(link.poll_tx(0, &mut tx_buf), None);
        assert_eq!(link.flap_stats().flap_count(), 0);

        // Link up at t = 1_000 triggers 0 / +1s / +2s / +4s startup burst via poll_tx.
        link.set_link_up_at(true, 1_000);
        assert!(link.is_link_up());
        assert_eq!(link.flap_stats().up_transitions, 1);
        assert_eq!(link.flap_stats().down_transitions, 0);
        assert_eq!(
            link.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::StartupBurst { sent: 0 }
        );

        let mut expected_tx_frames = 0u32;
        let mut expected_tx_bytes = 0u64;
        let mut now_ms = 1_000u64;
        for delta in [
            0,
            MDNS_ANNOUNCE_BURST_INTERVALS_MS[0],
            MDNS_ANNOUNCE_BURST_INTERVALS_MS[1],
            MDNS_ANNOUNCE_BURST_INTERVALS_MS[2],
        ] {
            now_ms += delta;
            assert_eq!(link.next_action_ms(), now_ms);
            let len = link.poll_tx(now_ms, &mut tx_buf).unwrap();
            assert_mdns_frame_rr_ttl(&tx_buf[..len], id.device_ip, MDNS_DEFAULT_TTL_SECS);
            expected_tx_frames += 1;
            expected_tx_bytes += len as u64;
        }
        assert_eq!(
            link.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::SteadyRefresh
        );
        assert_eq!(
            link.mdns_scheduler().unwrap().announced_ip(),
            Some(id.device_ip)
        );
        assert_eq!(link.next_action_ms(), now_ms + 15_000);

        // Steady refresh emits another authoritative announcement after 15_000 ms.
        let refresh_ms = link.next_action_ms();
        let refresh_len = link.poll_tx(refresh_ms, &mut tx_buf).unwrap();
        assert_mdns_frame_rr_ttl(&tx_buf[..refresh_len], id.device_ip, MDNS_DEFAULT_TTL_SECS);
        expected_tx_frames += 1;
        expected_tx_bytes += refresh_len as u64;

        // shutdown(t) queues TTL=0 goodbye while keeping link_up intact.
        let shut_ms = refresh_ms + 500;
        link.shutdown(shut_ms);
        assert!(link.is_link_up());
        assert_eq!(
            link.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::GoodbyePending
        );
        assert_eq!(link.next_action_ms(), shut_ms);

        let shut_gb_len = link.poll_tx(shut_ms, &mut tx_buf).unwrap();
        assert_mdns_frame_rr_ttl(&tx_buf[..shut_gb_len], id.device_ip, 0);
        expected_tx_frames += 1;
        expected_tx_bytes += shut_gb_len as u64;
        assert_eq!(
            link.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::Idle
        );
        assert_eq!(link.next_action_ms(), u64::MAX);
        assert_eq!(link.poll_tx(shut_ms + 10, &mut tx_buf), None);

        // Link down after drained shutdown does not emit a duplicate goodbye.
        let down1_ms = shut_ms + 500;
        link.set_link_up_at(false, down1_ms);
        assert!(!link.is_link_up());
        assert_eq!(link.next_action_ms(), u64::MAX);
        assert_eq!(link.poll_tx(down1_ms, &mut tx_buf), None);

        // Reconnect, announce once, then link-down drains TTL=0 goodbye even when !link_up.
        let up2_ms = down1_ms + 1_000;
        link.set_link_up_at(true, up2_ms);
        let reann_len = link.poll_tx(up2_ms, &mut tx_buf).unwrap();
        assert_mdns_frame_rr_ttl(&tx_buf[..reann_len], id.device_ip, MDNS_DEFAULT_TTL_SECS);
        expected_tx_frames += 1;
        expected_tx_bytes += reann_len as u64;

        let down2_ms = up2_ms + 750;
        link.set_link_up_at(false, down2_ms);
        assert!(!link.is_link_up());
        assert_eq!(
            link.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::GoodbyePending
        );
        assert_eq!(link.next_action_ms(), down2_ms);

        let down_gb_len = link.poll_tx(down2_ms, &mut tx_buf).unwrap();
        assert_mdns_frame_rr_ttl(&tx_buf[..down_gb_len], id.device_ip, 0);
        expected_tx_frames += 1;
        expected_tx_bytes += down_gb_len as u64;
        assert_eq!(
            link.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::Idle
        );
        assert_eq!(link.next_action_ms(), u64::MAX);
        assert_eq!(link.poll_tx(down2_ms + 50, &mut tx_buf), None);

        // Verify flap_stats() and to_net_link_snapshot() match exact counts and uptime.
        assert_eq!(link.flap_stats().up_transitions, 2);
        assert_eq!(link.flap_stats().down_transitions, 2);
        assert_eq!(link.flap_stats().flap_count(), 4);
        assert_eq!(link.flap_stats().current_uptime_ms(down2_ms + 500), 0);
        assert_eq!(
            link.flap_stats().total_uptime_ms(down2_ms + 500),
            (down1_ms - 1_000) + (down2_ms - up2_ms)
        );
        assert_eq!(link.counters().tx_frames, expected_tx_frames);
        assert_eq!(link.counters().tx_bytes, expected_tx_bytes);
        assert_eq!(link.flap_stats().counters, link.counters());

        let snap = link.to_net_link_snapshot("usb0");
        assert_eq!(snap.state, LinkState::Down);
        assert_eq!(snap.counters, link.flap_stats().counters);
    }
}
