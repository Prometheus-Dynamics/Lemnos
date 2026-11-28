//! Zero-allocation `#![no_std]` automatic IPv4 address manager combining RFC 2131 DHCPv4 client,
//! RFC 3927 IPv4 link-local fallback, and [`StaticLinkResponder`].
//!
//! [`AutoIpManager`] coordinates link carrier transitions, DHCPv4 discovery/renewal/expiry,
//! deterministic `169.254.0.0/16` link-local probing with ARP conflict detection, periodic
//! background DHCPv4 retries while link-local is active, and atomic responder/mDNS IPv4 updates
//! without heap allocation, floating-point math, 64-bit division, or `unsafe` code.

use crate::dhcpv4_client::{Dhcpv4ClientState, Dhcpv4ClientStateMachine, Dhcpv4Lease};
use crate::frame::{ETHERTYPE_IPV4, EthernetHeader, IP_PROTO_UDP, Ipv4Header, parse_udp_ipv4};
use crate::link_local::{
    ArpPacket, ETHERTYPE_ARP, LINK_LOCAL_PREFIX_LEN, LinkLocalStateMachine,
    detect_link_local_conflict,
};
use crate::mdns::{MdnsAnnouncePhase, MdnsAnnounceScheduler, MdnsServiceConfig};
use crate::responder::{ResponderAction, ResponderStats, StaticLinkResponder};
use crate::{
    DHCPV4_CLIENT_PORT, DHCPV4_SERVER_PORT, Ipv4Addr, Ipv4Config, LinkFlapStats, LinkState,
    LinkTransport, MacAddr, NetLinkSnapshot,
};

/// Default background DHCPv4 retry interval in milliseconds while using link-local fallback
/// (`60_000` ms).
pub const AUTO_IP_DHCP_RETRY_INTERVAL_MS: u64 = 60_000;

/// Minimum allowed background DHCPv4 retry interval in milliseconds (`1_000` ms).
pub const AUTO_IP_MIN_DHCP_RETRY_INTERVAL_MS: u64 = 1_000;

const fn min_u64(a: u64, b: u64) -> u64 {
    if a < b { a } else { b }
}

/// Active address acquisition and operational mode of [`AutoIpManager`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AutoIpMode {
    /// Link is down; no frames are transmitted or answered.
    LinkDown,
    /// Link is up and attempting to acquire an IPv4 lease via DHCPv4.
    DhcpDiscovering,
    /// Active DHCPv4 lease is committed and synchronized with the link responder.
    DhcpBound(Dhcpv4Lease),
    /// DHCPv4 fell back; probing for an RFC 3927 IPv4 link-local address.
    LinkLocalProbing,
    /// Claimed RFC 3927 IPv4 link-local address is active while retrying DHCPv4 in the background.
    LinkLocalActive(Ipv4Addr),
}

/// Zero-allocation automatic IPv4 address manager uniting [`Dhcpv4ClientStateMachine`],
/// [`LinkLocalStateMachine`], [`StaticLinkResponder`], [`MdnsAnnounceScheduler`], and
/// [`LinkFlapStats`].
///
/// On link-up, the manager attempts RFC 2131 DHCPv4 discovery first. If discovery exhausts its
/// attempts or an active lease expires, it activates RFC 3927 link-local probing and claiming
/// while periodically retrying DHCPv4 in the background. When a DHCPv4 lease is later committed,
/// the manager upgrades atomically to [`AutoIpMode::DhcpBound`] and keeps the responder, mDNS
/// announcement scheduler, and link-flap telemetry synchronized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoIpManager<'a> {
    mac: MacAddr,
    link_up: bool,
    mode: AutoIpMode,
    dhcp: Dhcpv4ClientStateMachine,
    link_local: LinkLocalStateMachine,
    responder: StaticLinkResponder<'a>,
    mdns_scheduler: Option<MdnsAnnounceScheduler<'a>>,
    flap_stats: LinkFlapStats,
    dhcp_retry_interval_ms: u64,
    dhcp_bg_retry_ms: u64,
}

impl<'a> AutoIpManager<'a> {
    /// Creates a new manager in [`AutoIpMode::LinkDown`] with responder IPv4 set to `0.0.0.0`.
    pub const fn new(mac: MacAddr) -> Self {
        Self {
            mac,
            link_up: false,
            mode: AutoIpMode::LinkDown,
            dhcp: Dhcpv4ClientStateMachine::new(mac, 0),
            link_local: LinkLocalStateMachine::new(mac, 0),
            responder: StaticLinkResponder::new(mac, Ipv4Addr::UNSPECIFIED),
            mdns_scheduler: None,
            flap_stats: LinkFlapStats::new(),
            dhcp_retry_interval_ms: AUTO_IP_DHCP_RETRY_INTERVAL_MS,
            dhcp_bg_retry_ms: u64::MAX,
        }
    }

    /// Enables mDNS/DNS-SD on the embedded responder and attaches an [`MdnsAnnounceScheduler`].
    ///
    /// Its `ipv4` field and announcement lifecycle are updated atomically whenever the active
    /// IPv4 address or carrier state changes.
    pub const fn with_mdns(mut self, cfg: MdnsServiceConfig<'a>) -> Self {
        self.responder = self.responder.with_mdns(cfg);
        self.mdns_scheduler = Some(MdnsAnnounceScheduler::new(self.responder.mac, cfg));
        self
    }

    /// Configures the steady-state mDNS announcement refresh interval in milliseconds when mDNS is
    /// enabled (no-op if [`Self::with_mdns`] has not been called).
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

    /// Configures the background DHCPv4 retry interval while operating in link-local mode.
    ///
    /// Values below [`AUTO_IP_MIN_DHCP_RETRY_INTERVAL_MS`] are clamped to
    /// [`AUTO_IP_MIN_DHCP_RETRY_INTERVAL_MS`].
    pub const fn with_dhcp_retry_interval_ms(mut self, interval_ms: u64) -> Self {
        self.dhcp_retry_interval_ms = if interval_ms < AUTO_IP_MIN_DHCP_RETRY_INTERVAL_MS {
            AUTO_IP_MIN_DHCP_RETRY_INTERVAL_MS
        } else {
            interval_ms
        };
        self
    }

    /// Updates the link carrier state at monotonic timestamp `now_ms`.
    ///
    /// - Records carrier transitions and uptime in [`Self::flap_stats`].
    /// - `up == false`: transitions to [`AutoIpMode::LinkDown`], clears responder/mDNS IPv4 to
    ///   `0.0.0.0`, and queues an RFC 6762 §10.1 `TTL = 0` goodbye frame if mDNS previously
    ///   announced an address.
    /// - `false -> true`: restarts DHCPv4 discovery and link-local state at `now_ms`, sets
    ///   [`AutoIpMode::DhcpDiscovering`], and clears responder/mDNS IPv4 to `0.0.0.0`.
    /// - `true -> true`: idempotent no-op.
    pub fn set_link_up(&mut self, up: bool, now_ms: u64) {
        self.flap_stats.record_state(up, now_ms);
        if !up {
            self.link_up = false;
            self.mode = AutoIpMode::LinkDown;
            self.dhcp_bg_retry_ms = u64::MAX;
            self.sync_ip_and_mdns(None, now_ms);
            return;
        }
        if self.link_up {
            return;
        }
        self.link_up = true;
        self.dhcp.restart(now_ms);
        self.link_local = LinkLocalStateMachine::new(self.mac, now_ms);
        self.mode = AutoIpMode::DhcpDiscovering;
        self.dhcp_bg_retry_ms = u64::MAX;
        self.sync_ip_and_mdns(None, now_ms);
    }

    /// Initiates graceful mDNS shutdown at monotonic timestamp `now_ms`.
    ///
    /// When mDNS is enabled and an IPv4 address was previously announced, queues an RFC 6762
    /// §10.1 `TTL = 0` goodbye frame for emission by [`Self::poll_tx`]. Leaves [`Self::is_link_up`]
    /// intact until the caller drains [`Self::poll_tx`] or calls [`Self::set_link_up`]`(false, _)`.
    pub fn shutdown(&mut self, now_ms: u64) {
        if let Some(sched) = self.mdns_scheduler.as_mut() {
            sched.on_shutdown(now_ms);
        }
    }

    /// Returns the local hardware MAC address.
    pub const fn mac(&self) -> MacAddr {
        self.mac
    }

    /// Returns `true` when the link is up.
    pub const fn is_link_up(&self) -> bool {
        self.link_up
    }

    /// Returns the current [`AutoIpMode`].
    pub const fn mode(&self) -> AutoIpMode {
        self.mode
    }

    /// Returns the currently active IPv4 address, or `None` when down, discovering, or probing.
    pub const fn active_ip(&self) -> Option<Ipv4Addr> {
        match self.mode {
            AutoIpMode::DhcpBound(lease) => Some(lease.assigned_ip),
            AutoIpMode::LinkLocalActive(ip) => Some(ip),
            AutoIpMode::LinkDown | AutoIpMode::DhcpDiscovering | AutoIpMode::LinkLocalProbing => {
                None
            }
        }
    }

    /// Returns the current [`Ipv4Config`] corresponding to the active mode.
    pub const fn active_config(&self) -> Ipv4Config {
        match self.mode {
            AutoIpMode::DhcpBound(lease) => lease.ipv4_config(),
            AutoIpMode::LinkLocalActive(_) => self.link_local.ipv4_config(),
            AutoIpMode::LinkDown | AutoIpMode::DhcpDiscovering | AutoIpMode::LinkLocalProbing => {
                Ipv4Config::Dhcp
            }
        }
    }

    /// Returns a shared reference to the embedded DHCPv4 client state machine.
    pub const fn dhcp_client(&self) -> &Dhcpv4ClientStateMachine {
        &self.dhcp
    }

    /// Returns a shared reference to the embedded RFC 3927 link-local state machine.
    pub const fn link_local(&self) -> &LinkLocalStateMachine {
        &self.link_local
    }

    /// Returns a shared reference to the embedded L2 Ethernet link responder.
    pub const fn responder(&self) -> &StaticLinkResponder<'a> {
        &self.responder
    }

    /// Returns a mutable reference to the embedded L2 Ethernet link responder.
    pub fn responder_mut(&mut self) -> &mut StaticLinkResponder<'a> {
        &mut self.responder
    }

    /// Returns `true` when the SNTPv4 server is enabled on the embedded responder.
    pub const fn is_sntp_enabled(&self) -> bool {
        self.responder.is_sntp_enabled()
    }

    /// Returns cumulative saturating reply and error counters from the embedded responder.
    pub const fn responder_stats(&self) -> ResponderStats {
        self.responder.stats()
    }

    /// Returns a shared reference to the embedded mDNS announcement scheduler when mDNS is
    /// configured.
    pub const fn mdns_scheduler(&self) -> Option<&MdnsAnnounceScheduler<'a>> {
        self.mdns_scheduler.as_ref()
    }

    /// Returns a shared reference to the accumulated link-flap, uptime, and traffic statistics.
    pub const fn flap_stats(&self) -> &LinkFlapStats {
        &self.flap_stats
    }

    /// Returns the earliest monotonic timestamp in milliseconds at which [`Self::poll_tx`] has
    /// scheduled work, or `u64::MAX` when idle and down with no goodbye pending.
    pub const fn next_action_ms(&self) -> u64 {
        let (mdns_next, mdns_goodbye_pending) = match &self.mdns_scheduler {
            Some(sched) => (
                sched.next_action_ms(),
                matches!(sched.phase(), MdnsAnnouncePhase::GoodbyePending),
            ),
            None => (u64::MAX, false),
        };
        if !self.link_up {
            return if mdns_goodbye_pending {
                mdns_next
            } else {
                u64::MAX
            };
        }
        let proto_next = match self.mode {
            AutoIpMode::LinkDown => u64::MAX,
            AutoIpMode::DhcpDiscovering | AutoIpMode::DhcpBound(_) => self.dhcp.next_action_ms(),
            AutoIpMode::LinkLocalProbing | AutoIpMode::LinkLocalActive(_) => {
                let ll_next = self.link_local.next_action_ms();
                let dhcp_next = if self.dhcp.is_fallback() {
                    self.dhcp_bg_retry_ms
                } else {
                    self.dhcp.next_action_ms()
                };
                min_u64(ll_next, dhcp_next)
            }
        };
        min_u64(proto_next, mdns_next)
    }

    /// Advances timers and encodes any due mDNS goodbye, DHCPv4, RFC 3927 ARP, or mDNS
    /// announcement frame into `reply_buf`.
    ///
    /// Priority order:
    /// 1. Queued RFC 6762 §10.1 `TTL = 0` mDNS goodbye frame (drained even when `!link_up`).
    /// 2. DHCPv4 or RFC 3927 link-local protocol frames (when `link_up`).
    /// 3. Scheduled mDNS startup burst or steady-state refresh announcements (when `link_up`).
    ///
    /// Returns `Some(len)` after recording TX counters in [`Self::flap_stats`], or `None` when
    /// no transmit is due or `reply_buf` is too small.
    pub fn poll_tx(&mut self, now_ms: u64, reply_buf: &mut [u8]) -> Option<usize> {
        // Priority 1: Drain queued RFC 6762 TTL=0 goodbye frames even when !link_up.
        if let Some(len) = self.poll_mdns_goodbye_tx(now_ms, reply_buf) {
            return Some(self.record_tx_len(len));
        }

        if !self.link_up {
            return None;
        }

        // Priority 2: DHCPv4 and RFC 3927 link-local protocol frames.
        let proto_len = match self.mode {
            AutoIpMode::LinkDown => None,
            AutoIpMode::DhcpDiscovering | AutoIpMode::DhcpBound(_) => {
                if let Some(len) = self.dhcp.poll_tx(now_ms, reply_buf) {
                    self.sync_from_dhcp(now_ms);
                    Some(len)
                } else if self.dhcp.is_fallback() {
                    self.activate_link_local(now_ms);
                    self.poll_mdns_goodbye_tx(now_ms, reply_buf)
                        .or_else(|| self.poll_link_local_tx(now_ms, reply_buf))
                } else {
                    self.sync_from_dhcp(now_ms);
                    None
                }
            }
            AutoIpMode::LinkLocalProbing | AutoIpMode::LinkLocalActive(_) => self
                .poll_link_local_tx(now_ms, reply_buf)
                .or_else(|| self.poll_background_dhcp_tx(now_ms, reply_buf)),
        };
        if let Some(len) = proto_len {
            return Some(self.record_tx_len(len));
        }

        // Priority 3: Scheduled mDNS startup burst or steady-state refresh frames.
        if let Some(len) = self.poll_mdns_tx(now_ms, reply_buf) {
            return Some(self.record_tx_len(len));
        }

        None
    }

    /// Processes an untrusted incoming Ethernet II frame and writes any immediate L2 reply into
    /// `reply_buf`.
    ///
    /// Records RX and TX traffic counters in [`Self::flap_stats`], intercepts DHCPv4 server
    /// replies (`UDP 67 -> 68`) and RFC 3927 link-local ARP conflicts, and delegates
    /// active-address traffic to [`StaticLinkResponder::handle_ethernet_frame`]. Never emits
    /// replies while the link is down or no IPv4 address is active.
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

        let action = self.handle_ethernet_frame_inner(incoming, now_unix_us, now_ms, reply_buf);
        if let ResponderAction::Reply(len) = action {
            self.record_tx_len(len);
        }
        action
    }

    /// Builds a [`NetLinkSnapshot`] reflecting the current link state, active IPv4 address,
    /// subnet prefix length, gateway, provisioning configuration, and traffic counters.
    pub const fn to_net_link_snapshot(
        &self,
        name: &'static str,
        transport: LinkTransport,
        speed_mbps: u16,
        full_duplex: bool,
    ) -> NetLinkSnapshot {
        let state = if self.link_up {
            LinkState::Up
        } else {
            LinkState::Down
        };
        let (ipv4, prefix_len, gateway) = match self.mode {
            AutoIpMode::DhcpBound(lease) => {
                (Some(lease.assigned_ip), lease.prefix_len(), lease.router)
            }
            AutoIpMode::LinkLocalActive(ip) => (Some(ip), LINK_LOCAL_PREFIX_LEN, None),
            AutoIpMode::LinkDown | AutoIpMode::DhcpDiscovering | AutoIpMode::LinkLocalProbing => {
                (None, 0, None)
            }
        };
        NetLinkSnapshot {
            id: name,
            transport,
            state,
            mac: Some(self.mac.octets()),
            speed_mbps,
            full_duplex,
            ipv4,
            prefix_len,
            gateway,
            config: self.active_config(),
            counters: self.flap_stats.counters,
        }
    }

    fn record_tx_len(&mut self, len: usize) -> usize {
        self.flap_stats
            .record_tx(u32::try_from(len).unwrap_or(u32::MAX));
        len
    }

    fn poll_mdns_goodbye_tx(&mut self, now_ms: u64, reply_buf: &mut [u8]) -> Option<usize> {
        let sched = self.mdns_scheduler.as_mut()?;
        if sched.phase() != MdnsAnnouncePhase::GoodbyePending {
            return None;
        }
        let (_, len) = sched.poll_tx(now_ms, reply_buf)?;
        Some(len)
    }

    fn poll_mdns_tx(&mut self, now_ms: u64, reply_buf: &mut [u8]) -> Option<usize> {
        let sched = self.mdns_scheduler.as_mut()?;
        let (_, len) = sched.poll_tx(now_ms, reply_buf)?;
        Some(len)
    }

    fn sync_ip_and_mdns(&mut self, new_ip: Option<Ipv4Addr>, now_ms: u64) {
        let ip = new_ip.unwrap_or(Ipv4Addr::UNSPECIFIED);
        self.responder.mac = self.mac;
        self.responder.ipv4 = ip;
        if let Some(mdns) = self.responder.mdns.as_mut() {
            mdns.ipv4 = ip;
        }
        if let Some(sched) = self.mdns_scheduler.as_mut() {
            match new_ip {
                Some(addr) => sched.on_ipv4_ready(addr, now_ms),
                None => sched.on_link_down(now_ms),
            }
        }
    }

    fn sync_from_dhcp(&mut self, now_ms: u64) {
        let prev_ip = self.active_ip();
        if let Some(lease) = self.dhcp.active_lease() {
            self.mode = AutoIpMode::DhcpBound(lease);
            if prev_ip != Some(lease.assigned_ip) {
                self.sync_ip_and_mdns(Some(lease.assigned_ip), now_ms);
            }
        } else {
            self.mode = AutoIpMode::DhcpDiscovering;
            if prev_ip.is_some() {
                self.sync_ip_and_mdns(None, now_ms);
            }
        }
    }

    fn activate_link_local(&mut self, now_ms: u64) {
        self.link_local = LinkLocalStateMachine::new(self.mac, now_ms);
        self.mode = AutoIpMode::LinkLocalProbing;
        self.dhcp_bg_retry_ms = now_ms.saturating_add(self.dhcp_retry_interval_ms);
        self.sync_ip_and_mdns(None, now_ms);
    }

    fn poll_link_local_tx(&mut self, now_ms: u64, reply_buf: &mut [u8]) -> Option<usize> {
        let prev_ip = self.active_ip();
        let tx_len = self.link_local.poll_tx(now_ms, reply_buf);
        let next_ip = self.link_local.active_ip();
        if let Some(ip) = next_ip {
            self.mode = AutoIpMode::LinkLocalActive(ip);
        } else {
            self.mode = AutoIpMode::LinkLocalProbing;
        }
        if next_ip != prev_ip {
            self.sync_ip_and_mdns(next_ip, now_ms);
        }
        tx_len
    }

    fn poll_background_dhcp_tx(&mut self, now_ms: u64, reply_buf: &mut [u8]) -> Option<usize> {
        if self.dhcp.is_fallback() {
            if now_ms < self.dhcp_bg_retry_ms {
                return None;
            }
            self.dhcp.restart(now_ms);
        }
        if let Some(len) = self.dhcp.poll_tx(now_ms, reply_buf) {
            return Some(len);
        }
        if self.dhcp.is_fallback() {
            self.dhcp_bg_retry_ms = now_ms.saturating_add(self.dhcp_retry_interval_ms);
        }
        None
    }

    fn handle_ethernet_frame_inner(
        &mut self,
        incoming: &[u8],
        now_unix_us: u64,
        now_ms: u64,
        reply_buf: &mut [u8],
    ) -> ResponderAction {
        let Ok((eth, eth_payload)) = EthernetHeader::parse(incoming) else {
            self.responder.record_malformed();
            return ResponderAction::Ignored;
        };
        if eth.src_mac == self.mac {
            return ResponderAction::Ignored;
        }

        if let Some(udp_payload) = extract_dhcp_server_payload(&eth, eth_payload, self.mac) {
            return self.handle_dhcp_reply(now_ms, udp_payload, reply_buf);
        }

        if let Some(peer_mac) = self.check_link_local_arp_conflict(&eth, eth_payload, now_ms) {
            return ResponderAction::Conflict { peer_mac };
        }

        if self.active_ip().is_none() {
            return ResponderAction::Ignored;
        }

        self.responder
            .handle_ethernet_frame(incoming, now_unix_us, reply_buf)
    }

    fn handle_dhcp_reply(
        &mut self,
        now_ms: u64,
        udp_payload: &[u8],
        reply_buf: &mut [u8],
    ) -> ResponderAction {
        match self.dhcp.handle_dhcp_offer_or_ack(now_ms, udp_payload) {
            Ok(Dhcpv4ClientState::Bound(lease)) => {
                self.mode = AutoIpMode::DhcpBound(lease);
                self.dhcp_bg_retry_ms = u64::MAX;
                self.sync_ip_and_mdns(Some(lease.assigned_ip), now_ms);
                ResponderAction::Ignored
            }
            Ok(Dhcpv4ClientState::Requesting { .. }) => {
                if let Some(len) = self.dhcp.poll_tx(now_ms, reply_buf) {
                    ResponderAction::Reply(len)
                } else {
                    ResponderAction::Ignored
                }
            }
            Ok(Dhcpv4ClientState::Init) => {
                if matches!(self.mode, AutoIpMode::DhcpBound(_)) {
                    self.mode = AutoIpMode::DhcpDiscovering;
                    self.sync_ip_and_mdns(None, now_ms);
                }
                ResponderAction::Ignored
            }
            Ok(_) => {
                if let Some(lease) = self.dhcp.active_lease() {
                    self.mode = AutoIpMode::DhcpBound(lease);
                    self.dhcp_bg_retry_ms = u64::MAX;
                    self.sync_ip_and_mdns(Some(lease.assigned_ip), now_ms);
                }
                ResponderAction::Ignored
            }
            Err(_) => ResponderAction::Ignored,
        }
    }

    fn check_link_local_arp_conflict(
        &mut self,
        eth: &EthernetHeader,
        eth_payload: &[u8],
        now_ms: u64,
    ) -> Option<MacAddr> {
        if !matches!(
            self.mode,
            AutoIpMode::LinkLocalProbing | AutoIpMode::LinkLocalActive(_)
        ) {
            return None;
        }
        if eth.ethertype != ETHERTYPE_ARP {
            return None;
        }
        let Ok(arp) = ArpPacket::parse(eth_payload) else {
            return None;
        };
        if !detect_link_local_conflict(self.mac, self.link_local.candidate_ip(), &arp) {
            return None;
        }
        let _ = self.link_local.on_arp_conflict(now_ms);
        self.mode = AutoIpMode::LinkLocalProbing;
        self.sync_ip_and_mdns(None, now_ms);
        Some(arp.sender_mac)
    }
}

fn extract_dhcp_server_payload<'p>(
    eth: &EthernetHeader,
    eth_payload: &'p [u8],
    local_mac: MacAddr,
) -> Option<&'p [u8]> {
    if eth.ethertype != ETHERTYPE_IPV4 {
        return None;
    }
    if eth.dst_mac != local_mac && eth.dst_mac != MacAddr::BROADCAST {
        return None;
    }
    let Ok((ipv4, ip_payload)) = Ipv4Header::parse(eth_payload) else {
        return None;
    };
    if ipv4.protocol != IP_PROTO_UDP {
        return None;
    }
    let Ok((udp, udp_payload)) = parse_udp_ipv4(ipv4.src_ip, ipv4.dst_ip, ip_payload) else {
        return None;
    };
    if udp.src_port == DHCPV4_SERVER_PORT && udp.dst_port == DHCPV4_CLIENT_PORT {
        Some(udp_payload)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dhcpv4_client::DHCPV4_CLIENT_MAX_DISCOVER_ATTEMPTS;
    use crate::frame::{
        ETH_IPV4_UDP_HEADER_LEN, ETHERNET_HEADER_LEN, IPV4_DEFAULT_TTL, UdpFrameParams,
        build_eth_arp_frame, build_eth_ipv4_packet, build_eth_ipv4_udp, multicast_mac_for_ipv4,
        parse_eth_ipv4_udp,
    };
    use crate::icmp::{
        ICMPV4_HEADER_LEN, ICMPV4_TYPE_ECHO_REPLY, ICMPV4_TYPE_ECHO_REQUEST, IP_PROTO_ICMPV4,
        internet_checksum, verify_internet_checksum,
    };
    use crate::link_local::{ARP_PACKET_LEN, ArpOpcode, LinkLocalState, is_ipv4_link_local};
    use crate::mdns::{
        DNS_CLASS_IN, DNS_TYPE_A, DNS_TYPE_PTR, DNS_TYPE_SRV, DNS_TYPE_TXT,
        MDNS_ANNOUNCE_BURST_INTERVALS_MS, MDNS_DEFAULT_TTL_SECS, MDNS_HEADER_LEN,
        MDNS_MULTICAST_IPV4, MDNS_PORT,
    };
    use crate::{
        DHCPV4_HEADER_LEN, DHCPV4_MAGIC_COOKIE, DHCPV4_MIN_REPLY_LEN, Dhcpv4MessageType,
        Dhcpv4OfferConfig, handle_dhcpv4_request,
    };

    const DEV_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    const SERVER_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    const PEER_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02]);
    const SERVER_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 1);
    const OFFERED_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 42);
    const SUBNET_MASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);
    const DNS_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 2);

    fn server_offer_cfg(lease_secs: u32) -> Dhcpv4OfferConfig {
        Dhcpv4OfferConfig::new(
            SERVER_IP,
            OFFERED_IP,
            SUBNET_MASK,
            Some(SERVER_IP),
            lease_secs,
        )
        .with_dns(DNS_IP)
    }

    fn build_dhcp_server_frame(
        server_cfg: &Dhcpv4OfferConfig,
        client_eth_frame: &[u8],
        out: &mut [u8],
    ) -> usize {
        let parsed = parse_eth_ipv4_udp(client_eth_frame).unwrap();
        assert_eq!(parsed.udp.src_port, DHCPV4_CLIENT_PORT);
        assert_eq!(parsed.udp.dst_port, DHCPV4_SERVER_PORT);

        let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];
        let info = handle_dhcpv4_request(server_cfg, parsed.payload, &mut dhcp_reply).unwrap();
        let params = UdpFrameParams::new(
            SERVER_MAC,
            MacAddr::BROADCAST,
            server_cfg.server_ip,
            Ipv4Addr::new(255, 255, 255, 255),
            DHCPV4_SERVER_PORT,
            DHCPV4_CLIENT_PORT,
        );
        build_eth_ipv4_udp(&params, &dhcp_reply[..info.reply_len], out).unwrap()
    }

    fn build_dhcp_nak_frame(
        xid: u32,
        client_mac: MacAddr,
        server_ip: Ipv4Addr,
        out: &mut [u8],
    ) -> usize {
        let mut dhcp = [0u8; DHCPV4_MIN_REPLY_LEN];
        dhcp[0] = 2; // BOOTREPLY
        dhcp[1] = 1; // Ethernet
        dhcp[2] = 6; // MAC len
        dhcp[4..8].copy_from_slice(&xid.to_be_bytes());
        dhcp[28..34].copy_from_slice(&client_mac.octets());
        dhcp[236..240].copy_from_slice(&DHCPV4_MAGIC_COOKIE);
        let s = server_ip.octets();
        let opts = [
            53,
            1,
            Dhcpv4MessageType::Nak as u8,
            54,
            4,
            s[0],
            s[1],
            s[2],
            s[3],
            255,
        ];
        dhcp[DHCPV4_HEADER_LEN..DHCPV4_HEADER_LEN + opts.len()].copy_from_slice(&opts);

        let params = UdpFrameParams::new(
            SERVER_MAC,
            MacAddr::BROADCAST,
            server_ip,
            Ipv4Addr::new(255, 255, 255, 255),
            DHCPV4_SERVER_PORT,
            DHCPV4_CLIENT_PORT,
        );
        build_eth_ipv4_udp(&params, &dhcp, out).unwrap()
    }

    fn build_arp_request_frame(
        sender_mac: MacAddr,
        sender_ip: Ipv4Addr,
        target_ip: Ipv4Addr,
        out: &mut [u8],
    ) -> usize {
        let req = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac,
            sender_ip,
            target_mac: MacAddr::ZERO,
            target_ip,
        };
        build_eth_arp_frame(sender_mac, MacAddr::BROADCAST, &req, out).unwrap()
    }

    fn build_icmp_echo_frame(
        src_mac: MacAddr,
        dst_mac: MacAddr,
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        payload: &[u8],
        out: &mut [u8],
    ) -> usize {
        let mut icmp = [0u8; 64];
        let icmp_len = ICMPV4_HEADER_LEN + payload.len();
        icmp[0] = ICMPV4_TYPE_ECHO_REQUEST;
        icmp[4..6].copy_from_slice(&0x1234u16.to_be_bytes());
        icmp[6..8].copy_from_slice(&0x0001u16.to_be_bytes());
        icmp[ICMPV4_HEADER_LEN..icmp_len].copy_from_slice(payload);
        let csum = internet_checksum(&icmp[..icmp_len]).to_be_bytes();
        icmp[2] = csum[0];
        icmp[3] = csum[1];

        build_eth_ipv4_packet(
            src_mac,
            dst_mac,
            src_ip,
            dst_ip,
            IP_PROTO_ICMPV4,
            IPV4_DEFAULT_TTL,
            0x0042,
            &icmp[..icmp_len],
            out,
        )
        .unwrap()
    }

    fn build_mdns_a_query_frame(
        src_mac: MacAddr,
        src_ip: Ipv4Addr,
        host_label: &[u8],
        out: &mut [u8],
    ) -> usize {
        let mut q = [0u8; 96];
        q[5] = 1; // QDCOUNT = 1
        let mut pos = 12;
        q[pos] = host_label.len() as u8;
        pos += 1;
        q[pos..pos + host_label.len()].copy_from_slice(host_label);
        pos += host_label.len();
        q[pos] = 5;
        pos += 1;
        q[pos..pos + 5].copy_from_slice(b"local");
        pos += 5;
        q[pos] = 0;
        pos += 1;
        q[pos..pos + 2].copy_from_slice(&DNS_TYPE_A.to_be_bytes());
        q[pos + 2..pos + 4].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());
        pos += 4;

        let mcast_mac = multicast_mac_for_ipv4(MDNS_MULTICAST_IPV4).unwrap();
        let params = UdpFrameParams::new(
            src_mac,
            mcast_mac,
            src_ip,
            MDNS_MULTICAST_IPV4,
            MDNS_PORT,
            MDNS_PORT,
        );
        build_eth_ipv4_udp(&params, &q[..pos], out).unwrap()
    }

    fn exhaust_dhcp_to_link_local_probing(mgr: &mut AutoIpManager<'_>, tx_buf: &mut [u8]) -> u64 {
        let mut discovers = 0u8;
        let mut now_ms = mgr.next_action_ms();
        for _ in 0..DHCPV4_CLIENT_MAX_DISCOVER_ATTEMPTS {
            let n = mgr.poll_tx(now_ms, tx_buf).unwrap();
            assert_eq!(n, ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN);
            assert_eq!(mgr.mode(), AutoIpMode::DhcpDiscovering);
            discovers += 1;
            now_ms = mgr.next_action_ms();
        }
        assert_eq!(discovers, DHCPV4_CLIENT_MAX_DISCOVER_ATTEMPTS);

        // Final discover timeout transitions to LinkLocalProbing and emits ARP Probe #1.
        let probe_len = mgr.poll_tx(now_ms, tx_buf).unwrap();
        assert_eq!(probe_len, ETHERNET_HEADER_LEN + ARP_PACKET_LEN);
        assert_eq!(mgr.mode(), AutoIpMode::LinkLocalProbing);
        assert_eq!(mgr.active_ip(), None);
        assert_eq!(mgr.responder().ipv4, Ipv4Addr::UNSPECIFIED);
        now_ms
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
        assert_eq!(u16::from_be_bytes([pkt[6], pkt[7]]), 4); // PTR + SRV + TXT + A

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

    fn drive_link_local_to_active(
        mgr: &mut AutoIpManager<'_>,
        tx_buf: &mut [u8],
    ) -> (Ipv4Addr, u64) {
        let mut now_ms = mgr.next_action_ms();
        for _ in 0..16 {
            let _ = mgr.poll_tx(now_ms, tx_buf);
            if mgr.link_local().is_active() {
                break;
            }
            now_ms = mgr.next_action_ms();
        }
        assert!(mgr.link_local().is_active());
        let ip = mgr.active_ip().unwrap();
        assert!(is_ipv4_link_local(ip));
        assert_eq!(mgr.mode(), AutoIpMode::LinkLocalActive(ip));
        (ip, now_ms)
    }

    #[test]
    fn const_construction_link_down_silence_and_idempotence() {
        let default_retry = AUTO_IP_DHCP_RETRY_INTERVAL_MS;
        let min_retry = AUTO_IP_MIN_DHCP_RETRY_INTERVAL_MS;
        assert_eq!(default_retry, 60_000);
        assert_eq!(min_retry, 1_000);

        const MDNS_CFG: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-334455", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED);
        const BASE: AutoIpManager<'static> = AutoIpManager::new(DEV_MAC);
        const FULL: AutoIpManager<'static> = AutoIpManager::new(DEV_MAC)
            .with_mdns(MDNS_CFG)
            .with_sntp(2, *b"GPS\0")
            .with_dhcp_retry_interval_ms(250);
        const CUSTOM_RETRY: AutoIpManager<'static> =
            AutoIpManager::new(DEV_MAC).with_dhcp_retry_interval_ms(15_000);
        const DOWN_SNAP: NetLinkSnapshot =
            BASE.to_net_link_snapshot("eth0", LinkTransport::EthernetRmii, 0, false);

        let base = BASE;
        assert_eq!(base.mac(), DEV_MAC);
        assert!(!base.is_link_up());
        assert_eq!(base.mode(), AutoIpMode::LinkDown);
        assert_eq!(base.active_ip(), None);
        assert_eq!(base.active_config(), Ipv4Config::Dhcp);
        assert_eq!(base.next_action_ms(), u64::MAX);
        assert_eq!(base.responder().ipv4, Ipv4Addr::UNSPECIFIED);
        assert_eq!(base.dhcp_client().state(), Dhcpv4ClientState::Init);
        assert_eq!(
            base.link_local().state(),
            LinkLocalState::Probing { probes_sent: 0 }
        );

        let snap = DOWN_SNAP;
        assert_eq!(snap.id, "eth0");
        assert_eq!(snap.transport, LinkTransport::EthernetRmii);
        assert_eq!(snap.state, LinkState::Down);
        assert_eq!(snap.mac, Some(DEV_MAC.octets()));
        assert_eq!(snap.ipv4, None);
        assert_eq!(snap.prefix_len, 0);
        assert_eq!(snap.gateway, None);
        assert_eq!(snap.config, Ipv4Config::Dhcp);
        assert_eq!(snap.speed_mbps, 0);
        assert!(!snap.full_duplex);

        let mut mgr = FULL;
        let custom_retry = CUSTOM_RETRY;
        assert_eq!(
            mgr.dhcp_retry_interval_ms,
            AUTO_IP_MIN_DHCP_RETRY_INTERVAL_MS
        );
        assert_eq!(custom_retry.dhcp_retry_interval_ms, 15_000);
        assert_eq!(mgr.responder().sntp_stratum, Some(2));
        assert_eq!(mgr.responder().sntp_ref_id, *b"GPS\0");
        assert_eq!(mgr.responder().mdns, Some(MDNS_CFG));

        // Silence while LinkDown.
        let mut tx_buf = [0u8; 512];
        assert_eq!(mgr.poll_tx(0, &mut tx_buf), None);
        assert_eq!(mgr.poll_tx(100_000, &mut tx_buf), None);

        let mut arp_in = [0u8; 64];
        let arp_len = build_arp_request_frame(
            PEER_MAC,
            Ipv4Addr::new(10, 0, 0, 2),
            OFFERED_IP,
            &mut arp_in,
        );
        assert_eq!(
            mgr.handle_ethernet_frame(&arp_in[..arp_len], 0, 500, &mut tx_buf),
            ResponderAction::Ignored
        );

        // Down -> Up transitions cleanly to DhcpDiscovering.
        mgr.set_link_up(true, 1_000);
        assert!(mgr.is_link_up());
        assert_eq!(mgr.mode(), AutoIpMode::DhcpDiscovering);
        assert_eq!(mgr.active_ip(), None);
        assert_eq!(mgr.active_config(), Ipv4Config::Dhcp);
        assert_eq!(mgr.next_action_ms(), 1_000);
        assert_eq!(mgr.responder().ipv4, Ipv4Addr::UNSPECIFIED);
        assert_eq!(mgr.responder().mdns.unwrap().ipv4, Ipv4Addr::UNSPECIFIED);

        // Up -> Up is an idempotent no-op.
        let snapshot_before = mgr;
        mgr.set_link_up(true, 9_999);
        assert_eq!(mgr, snapshot_before);

        // Up -> Down resets to LinkDown and clears IPv4.
        mgr.responder_mut().ipv4 = OFFERED_IP;
        mgr.set_link_up(false, 10_000);
        assert!(!mgr.is_link_up());
        assert_eq!(mgr.mode(), AutoIpMode::LinkDown);
        assert_eq!(mgr.next_action_ms(), u64::MAX);
        assert_eq!(mgr.responder().ipv4, Ipv4Addr::UNSPECIFIED);
        assert_eq!(mgr.responder().mdns.unwrap().ipv4, Ipv4Addr::UNSPECIFIED);
    }

    #[test]
    fn dhcp_happy_path_responder_and_snapshot() {
        let mdns_cfg =
            MdnsServiceConfig::new("node-334455", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
                .with_txt(&["path=/"]);
        let mut mgr = AutoIpManager::new(DEV_MAC)
            .with_mdns(mdns_cfg)
            .with_sntp(2, *b"LOCL");
        let server_cfg = server_offer_cfg(300);

        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        mgr.set_link_up(true, 1_000);
        let disc_len = mgr.poll_tx(1_000, &mut tx_buf).unwrap();
        assert_eq!(disc_len, ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN);
        assert_eq!(mgr.mode(), AutoIpMode::DhcpDiscovering);

        // Still discovering: ARP/ICMP must be ignored.
        let mut arp_in = [0u8; 64];
        let arp_in_len = build_arp_request_frame(
            PEER_MAC,
            Ipv4Addr::new(192, 168, 50, 99),
            OFFERED_IP,
            &mut arp_in,
        );
        assert_eq!(
            mgr.handle_ethernet_frame(&arp_in[..arp_in_len], 0, 1_010, &mut rx_buf),
            ResponderAction::Ignored
        );

        // DHCPOFFER -> immediate DHCPREQUEST reply.
        let offer_len = build_dhcp_server_frame(&server_cfg, &tx_buf[..disc_len], &mut rx_buf);
        let mut req_buf = [0u8; 512];
        let offer_action = mgr.handle_ethernet_frame(&rx_buf[..offer_len], 0, 1_020, &mut req_buf);
        assert_eq!(
            offer_action,
            ResponderAction::Reply(ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN)
        );
        assert_eq!(mgr.mode(), AutoIpMode::DhcpDiscovering);

        // DHCPACK -> DhcpBound + synced responder and mDNS.
        let ack_len = build_dhcp_server_frame(
            &server_cfg,
            &req_buf[..ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN],
            &mut rx_buf,
        );
        let ack_action = mgr.handle_ethernet_frame(&rx_buf[..ack_len], 0, 1_050, &mut tx_buf);
        assert_eq!(ack_action, ResponderAction::Ignored);

        let AutoIpMode::DhcpBound(lease) = mgr.mode() else {
            panic!("expected DhcpBound, got {:?}", mgr.mode());
        };
        assert_eq!(lease.assigned_ip, OFFERED_IP);
        assert_eq!(lease.server_ip, SERVER_IP);
        assert_eq!(lease.prefix_len(), 24);
        assert_eq!(lease.router, Some(SERVER_IP));
        assert_eq!(lease.dns, Some(DNS_IP));
        assert_eq!(mgr.active_ip(), Some(OFFERED_IP));
        assert_eq!(mgr.active_config(), lease.ipv4_config());
        assert_eq!(mgr.next_action_ms(), 1_050);
        assert_eq!(mgr.dhcp_client().next_action_ms(), lease.t1_renew_ms);
        assert_eq!(mgr.responder().ipv4, OFFERED_IP);
        assert_eq!(mgr.responder().mdns.unwrap().ipv4, OFFERED_IP);

        // ARP works on the bound DHCP IP.
        let peer_ip = Ipv4Addr::new(192, 168, 50, 99);
        let arp_action = mgr.handle_ethernet_frame(&arp_in[..arp_in_len], 0, 1_100, &mut tx_buf);
        assert_eq!(arp_action, ResponderAction::Reply(42));
        let (_eth, arp_body) = EthernetHeader::parse(&tx_buf[..42]).unwrap();
        assert_eq!(
            ArpPacket::parse(arp_body).unwrap(),
            ArpPacket::reply(DEV_MAC, OFFERED_IP, PEER_MAC, peer_ip)
        );

        // ICMPv4 Echo works on the bound DHCP IP.
        let mut icmp_in = [0u8; 128];
        let icmp_in_len = build_icmp_echo_frame(
            PEER_MAC,
            DEV_MAC,
            peer_ip,
            OFFERED_IP,
            b"ping!",
            &mut icmp_in,
        );
        let ResponderAction::Reply(icmp_reply_len) =
            mgr.handle_ethernet_frame(&icmp_in[..icmp_in_len], 0, 1_110, &mut tx_buf)
        else {
            panic!("expected ICMP Echo Reply");
        };
        let (_eth, ip_bytes) = EthernetHeader::parse(&tx_buf[..icmp_reply_len]).unwrap();
        let (ipv4, icmp_body) = Ipv4Header::parse(ip_bytes).unwrap();
        assert_eq!(ipv4.src_ip, OFFERED_IP);
        assert_eq!(ipv4.dst_ip, peer_ip);
        assert_eq!(icmp_body[0], ICMPV4_TYPE_ECHO_REPLY);
        assert!(verify_internet_checksum(icmp_body));
        assert_eq!(&icmp_body[ICMPV4_HEADER_LEN..], b"ping!");

        // mDNS A query answers with the bound DHCP IP.
        let mut mdns_in = [0u8; 128];
        let mdns_in_len = build_mdns_a_query_frame(PEER_MAC, peer_ip, b"node-334455", &mut mdns_in);
        let ResponderAction::Reply(mdns_reply_len) =
            mgr.handle_ethernet_frame(&mdns_in[..mdns_in_len], 0, 1_120, &mut tx_buf)
        else {
            panic!("expected mDNS reply");
        };
        let parsed_mdns = parse_eth_ipv4_udp(&tx_buf[..mdns_reply_len]).unwrap();
        assert_eq!(parsed_mdns.ipv4.src_ip, OFFERED_IP);
        assert!(parsed_mdns.payload.ends_with(&OFFERED_IP.octets()));

        // Application UDP datagrams are forwarded to the caller.
        let mut app_in = [0u8; 128];
        let app_params = UdpFrameParams::new(PEER_MAC, DEV_MAC, peer_ip, OFFERED_IP, 45000, 5800);
        let app_in_len = build_eth_ipv4_udp(&app_params, b"hello", &mut app_in).unwrap();
        assert_eq!(
            mgr.handle_ethernet_frame(&app_in[..app_in_len], 0, 1_130, &mut tx_buf),
            ResponderAction::ForwardUdp {
                src_mac: PEER_MAC,
                src_ip: peer_ip,
                src_port: 45000,
                dst_port: 5800,
                payload_range: ETH_IPV4_UDP_HEADER_LEN..ETH_IPV4_UDP_HEADER_LEN + 5,
            }
        );

        // Snapshot reflects bound DHCP state accurately.
        let snap = mgr.to_net_link_snapshot("eth0", LinkTransport::EthernetRmii, 100, true);
        assert_eq!(snap.id, "eth0");
        assert_eq!(snap.transport, LinkTransport::EthernetRmii);
        assert_eq!(snap.state, LinkState::Up);
        assert_eq!(snap.mac, Some(DEV_MAC.octets()));
        assert_eq!(snap.ipv4, Some(OFFERED_IP));
        assert_eq!(snap.prefix_len, 24);
        assert_eq!(snap.gateway, Some(SERVER_IP));
        assert_eq!(snap.config, lease.ipv4_config());
        assert_eq!(snap.speed_mbps, 100);
        assert!(snap.full_duplex);
    }

    #[test]
    fn dhcp_timeout_falls_back_to_link_local_and_serves_protocols() {
        let mdns_cfg =
            MdnsServiceConfig::new("node-334455", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED);
        let mut mgr = AutoIpManager::new(DEV_MAC).with_mdns(mdns_cfg);
        let mut tx_buf = [0u8; 512];

        mgr.set_link_up(true, 0);
        let ll_start_ms = exhaust_dhcp_to_link_local_probing(&mut mgr, &mut tx_buf);
        assert!(mgr.next_action_ms() > ll_start_ms);

        // Verify Probe #1 payload targets the deterministic link-local candidate.
        let cand_ip = mgr.link_local().candidate_ip();
        assert!(is_ipv4_link_local(cand_ip));
        let (_eth, arp_body) = EthernetHeader::parse(&tx_buf[..42]).unwrap();
        assert_eq!(
            ArpPacket::parse(arp_body).unwrap(),
            ArpPacket::probe(DEV_MAC, cand_ip)
        );

        // Probes #2 and #3 remain in LinkLocalProbing with responder IP still 0.0.0.0.
        for _ in 0..2 {
            let probe_ms = mgr.next_action_ms();
            let n = mgr.poll_tx(probe_ms, &mut tx_buf).unwrap();
            assert_eq!(n, 42);
            assert_eq!(mgr.mode(), AutoIpMode::LinkLocalProbing);
            assert_eq!(mgr.active_ip(), None);
            assert_eq!(mgr.responder().ipv4, Ipv4Addr::UNSPECIFIED);
            assert_eq!(mgr.responder().mdns.unwrap().ipv4, Ipv4Addr::UNSPECIFIED);
        }

        // First ARP announcement activates LinkLocalActive(cand_ip) and syncs responder + mDNS.
        let ann1_ms = mgr.next_action_ms();
        let ann1_len = mgr.poll_tx(ann1_ms, &mut tx_buf).unwrap();
        assert_eq!(ann1_len, 42);
        let (_eth, ann_body) = EthernetHeader::parse(&tx_buf[..42]).unwrap();
        assert_eq!(
            ArpPacket::parse(ann_body).unwrap(),
            ArpPacket::announce(DEV_MAC, cand_ip)
        );
        assert_eq!(mgr.mode(), AutoIpMode::LinkLocalActive(cand_ip));
        assert_eq!(mgr.active_ip(), Some(cand_ip));
        assert_eq!(
            mgr.active_config(),
            Ipv4Config::Static {
                addr: cand_ip,
                prefix_len: LINK_LOCAL_PREFIX_LEN,
                gateway: None,
                dns: None,
            }
        );
        assert_eq!(mgr.responder().ipv4, cand_ip);
        assert_eq!(mgr.responder().mdns.unwrap().ipv4, cand_ip);

        // Finish Announce #2 -> LinkLocalState::Active.
        let (ll_ip, active_ms) = drive_link_local_to_active(&mut mgr, &mut tx_buf);
        assert_eq!(ll_ip, cand_ip);

        // ARP, ICMP, and mDNS all work on 169.254.x.y.
        let peer_ll = if ll_ip == Ipv4Addr::new(169, 254, 1, 2) {
            Ipv4Addr::new(169, 254, 1, 3)
        } else {
            Ipv4Addr::new(169, 254, 1, 2)
        };

        let mut arp_in = [0u8; 64];
        let arp_in_len = build_arp_request_frame(PEER_MAC, peer_ll, ll_ip, &mut arp_in);
        assert_eq!(
            mgr.handle_ethernet_frame(&arp_in[..arp_in_len], 0, active_ms + 10, &mut tx_buf),
            ResponderAction::Reply(42)
        );
        let (_eth, arp_reply_body) = EthernetHeader::parse(&tx_buf[..42]).unwrap();
        assert_eq!(
            ArpPacket::parse(arp_reply_body).unwrap(),
            ArpPacket::reply(DEV_MAC, ll_ip, PEER_MAC, peer_ll)
        );

        let mut icmp_in = [0u8; 128];
        let icmp_in_len =
            build_icmp_echo_frame(PEER_MAC, DEV_MAC, peer_ll, ll_ip, b"ll-ok", &mut icmp_in);
        let ResponderAction::Reply(icmp_len) =
            mgr.handle_ethernet_frame(&icmp_in[..icmp_in_len], 0, active_ms + 20, &mut tx_buf)
        else {
            panic!("expected ICMP Echo Reply on link-local");
        };
        let (_eth, ip_bytes) = EthernetHeader::parse(&tx_buf[..icmp_len]).unwrap();
        let (ipv4, icmp_body) = Ipv4Header::parse(ip_bytes).unwrap();
        assert_eq!(ipv4.src_ip, ll_ip);
        assert_eq!(icmp_body[0], ICMPV4_TYPE_ECHO_REPLY);
        assert!(verify_internet_checksum(icmp_body));

        let mut mdns_in = [0u8; 128];
        let mdns_in_len = build_mdns_a_query_frame(PEER_MAC, peer_ll, b"node-334455", &mut mdns_in);
        let ResponderAction::Reply(mdns_len) =
            mgr.handle_ethernet_frame(&mdns_in[..mdns_in_len], 0, active_ms + 30, &mut tx_buf)
        else {
            panic!("expected mDNS reply on link-local");
        };
        let parsed_mdns = parse_eth_ipv4_udp(&tx_buf[..mdns_len]).unwrap();
        assert_eq!(parsed_mdns.ipv4.src_ip, ll_ip);
        assert!(parsed_mdns.payload.ends_with(&ll_ip.octets()));

        let snap = mgr.to_net_link_snapshot("eth0", LinkTransport::EthernetRmii, 100, true);
        assert_eq!(snap.state, LinkState::Up);
        assert_eq!(snap.ipv4, Some(ll_ip));
        assert_eq!(snap.prefix_len, 16);
        assert_eq!(snap.gateway, None);
    }

    #[test]
    fn link_local_arp_conflicts_during_probing_and_active() {
        let mdns_cfg =
            MdnsServiceConfig::new("node-334455", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED);
        let mut mgr = AutoIpManager::new(DEV_MAC).with_mdns(mdns_cfg);
        let mut tx_buf = [0u8; 512];

        mgr.set_link_up(true, 0);
        let now_ms = exhaust_dhcp_to_link_local_probing(&mut mgr, &mut tx_buf);
        let ip1 = mgr.link_local().candidate_ip();

        // Conflict during LinkLocalProbing via simultaneous peer ARP probe.
        let mut conflict_in = [0u8; 64];
        let probe_conflict = ArpPacket::probe(PEER_MAC, ip1);
        let c_len = build_eth_arp_frame(
            PEER_MAC,
            MacAddr::BROADCAST,
            &probe_conflict,
            &mut conflict_in,
        )
        .unwrap();
        assert_eq!(
            mgr.handle_ethernet_frame(&conflict_in[..c_len], 0, now_ms + 50, &mut tx_buf),
            ResponderAction::Conflict { peer_mac: PEER_MAC }
        );
        let ip2 = mgr.link_local().candidate_ip();
        assert!(is_ipv4_link_local(ip2));
        assert_ne!(ip2, ip1);
        assert_eq!(mgr.mode(), AutoIpMode::LinkLocalProbing);
        assert_eq!(mgr.active_ip(), None);
        assert_eq!(mgr.responder().ipv4, Ipv4Addr::UNSPECIFIED);
        assert_eq!(mgr.responder().mdns.unwrap().ipv4, Ipv4Addr::UNSPECIFIED);

        // Complete probing + announcing for ip2 -> LinkLocalActive(ip2).
        let (active_ip2, active_ms) = drive_link_local_to_active(&mut mgr, &mut tx_buf);
        assert_eq!(active_ip2, ip2);
        assert_eq!(mgr.responder().ipv4, ip2);
        assert_eq!(mgr.responder().mdns.unwrap().ipv4, ip2);

        // Conflict while LinkLocalActive via peer ARP announcement for ip2.
        let ann_conflict = ArpPacket::announce(PEER_MAC, ip2);
        let c2_len = build_eth_arp_frame(
            PEER_MAC,
            MacAddr::BROADCAST,
            &ann_conflict,
            &mut conflict_in,
        )
        .unwrap();
        assert_eq!(
            mgr.handle_ethernet_frame(&conflict_in[..c2_len], 0, active_ms + 100, &mut tx_buf),
            ResponderAction::Conflict { peer_mac: PEER_MAC }
        );
        let ip3 = mgr.link_local().candidate_ip();
        assert!(is_ipv4_link_local(ip3));
        assert_ne!(ip3, ip2);
        assert_eq!(mgr.mode(), AutoIpMode::LinkLocalProbing);
        assert_eq!(mgr.active_ip(), None);
        assert_eq!(mgr.responder().ipv4, Ipv4Addr::UNSPECIFIED);
        assert_eq!(mgr.responder().mdns.unwrap().ipv4, Ipv4Addr::UNSPECIFIED);

        // While re-probing, normal ARP requests for ip2 or ip3 are ignored.
        let mut arp_req_in = [0u8; 64];
        let req_len = build_arp_request_frame(
            PEER_MAC,
            Ipv4Addr::new(169, 254, 1, 9),
            ip3,
            &mut arp_req_in,
        );
        assert_eq!(
            mgr.handle_ethernet_frame(&arp_req_in[..req_len], 0, active_ms + 150, &mut tx_buf),
            ResponderAction::Ignored
        );

        // Re-claim ip3 -> LinkLocalActive(ip3) and verify ARP replies on ip3.
        let (active_ip3, claimed_ms) = drive_link_local_to_active(&mut mgr, &mut tx_buf);
        assert_eq!(active_ip3, ip3);
        assert_eq!(mgr.responder().ipv4, ip3);
        assert_eq!(mgr.responder().mdns.unwrap().ipv4, ip3);
        assert_eq!(
            mgr.handle_ethernet_frame(&arp_req_in[..req_len], 0, claimed_ms + 10, &mut tx_buf),
            ResponderAction::Reply(42)
        );
    }

    #[test]
    fn background_dhcp_retry_upgrades_from_link_local_to_dhcp_bound() {
        let mdns_cfg =
            MdnsServiceConfig::new("node-334455", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED);
        let mut mgr = AutoIpManager::new(DEV_MAC)
            .with_mdns(mdns_cfg)
            .with_dhcp_retry_interval_ms(15_000);
        let server_cfg = server_offer_cfg(120);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        mgr.set_link_up(true, 1_000);
        let _ = exhaust_dhcp_to_link_local_probing(&mut mgr, &mut tx_buf);
        let (ll_ip, _) = drive_link_local_to_active(&mut mgr, &mut tx_buf);

        // Drain the final mDNS startup burst packet so scheduler enters SteadyRefresh.
        let burst4_t = mgr.next_action_ms();
        let burst4_len = mgr.poll_tx(burst4_t, &mut tx_buf).unwrap();
        assert_mdns_frame_rr_ttl(&tx_buf[..burst4_len], ll_ip, MDNS_DEFAULT_TTL_SECS);
        assert_eq!(
            mgr.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::SteadyRefresh
        );

        // First background retry cycle with no server still keeps LinkLocalActive uninterrupted.
        let mut bg_t = mgr.next_action_ms();
        assert_ne!(bg_t, u64::MAX);
        for _ in 0..DHCPV4_CLIENT_MAX_DISCOVER_ATTEMPTS {
            let n = mgr.poll_tx(bg_t, &mut tx_buf).unwrap();
            assert_eq!(n, ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN);
            assert_eq!(mgr.mode(), AutoIpMode::LinkLocalActive(ll_ip));
            assert_eq!(mgr.responder().ipv4, ll_ip);
            bg_t = mgr.next_action_ms();
        }
        // Exhausting background cycle returns None and reschedules +15_000 ms.
        assert_eq!(mgr.poll_tx(bg_t, &mut tx_buf), None);
        assert_eq!(mgr.mode(), AutoIpMode::LinkLocalActive(ll_ip));
        assert_eq!(mgr.next_action_ms(), bg_t + 15_000);

        // Router is plugged in before the next background retry deadline.
        let retry_t = mgr.next_action_ms();
        let disc_len = mgr.poll_tx(retry_t, &mut tx_buf).unwrap();
        assert_eq!(disc_len, ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN);
        assert_eq!(mgr.mode(), AutoIpMode::LinkLocalActive(ll_ip));

        // Feed DHCPOFFER -> immediate DHCPREQUEST while still serving LinkLocalActive.
        let offer_len = build_dhcp_server_frame(&server_cfg, &tx_buf[..disc_len], &mut rx_buf);
        let mut req_buf = [0u8; 512];
        assert_eq!(
            mgr.handle_ethernet_frame(&rx_buf[..offer_len], 0, retry_t + 20, &mut req_buf),
            ResponderAction::Reply(ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN)
        );
        assert_eq!(mgr.mode(), AutoIpMode::LinkLocalActive(ll_ip));

        // Feed DHCPACK -> seamless atomic upgrade to DhcpBound without reboot or link bounce!
        let ack_len = build_dhcp_server_frame(
            &server_cfg,
            &req_buf[..ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN],
            &mut rx_buf,
        );
        assert_eq!(
            mgr.handle_ethernet_frame(&rx_buf[..ack_len], 0, retry_t + 40, &mut tx_buf),
            ResponderAction::Ignored
        );

        let AutoIpMode::DhcpBound(lease) = mgr.mode() else {
            panic!("expected atomic upgrade to DhcpBound, got {:?}", mgr.mode());
        };
        assert_eq!(lease.assigned_ip, OFFERED_IP);
        assert_eq!(mgr.active_ip(), Some(OFFERED_IP));
        assert_eq!(mgr.responder().ipv4, OFFERED_IP);
        assert_eq!(mgr.responder().mdns.unwrap().ipv4, OFFERED_IP);

        // Old link-local IP is no longer answered; new DHCP IP answers ARP & mDNS immediately.
        let mut arp_old = [0u8; 64];
        let old_len =
            build_arp_request_frame(PEER_MAC, Ipv4Addr::new(169, 254, 1, 2), ll_ip, &mut arp_old);
        assert_eq!(
            mgr.handle_ethernet_frame(&arp_old[..old_len], 0, retry_t + 60, &mut tx_buf),
            ResponderAction::Ignored
        );

        let mut arp_new = [0u8; 64];
        let new_len = build_arp_request_frame(
            PEER_MAC,
            Ipv4Addr::new(192, 168, 50, 88),
            OFFERED_IP,
            &mut arp_new,
        );
        assert_eq!(
            mgr.handle_ethernet_frame(&arp_new[..new_len], 0, retry_t + 70, &mut tx_buf),
            ResponderAction::Reply(42)
        );
    }

    #[test]
    fn dhcp_lease_expiry_fallback_and_nak_rediscovery() {
        let mdns_cfg =
            MdnsServiceConfig::new("node-334455", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED);
        let mut mgr = AutoIpManager::new(DEV_MAC)
            .with_mdns(mdns_cfg)
            .with_dhcp_retry_interval_ms(15_000);
        let server_cfg = server_offer_cfg(60);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];
        let mut req_buf = [0u8; 512];

        // Acquire initial DHCP lease.
        mgr.set_link_up(true, 1_000);
        let disc_len = mgr.poll_tx(1_000, &mut tx_buf).unwrap();
        let offer_len = build_dhcp_server_frame(&server_cfg, &tx_buf[..disc_len], &mut rx_buf);
        let ResponderAction::Reply(req_len) =
            mgr.handle_ethernet_frame(&rx_buf[..offer_len], 0, 1_010, &mut req_buf)
        else {
            panic!("expected DHCPREQUEST reply");
        };
        let ack_len = build_dhcp_server_frame(&server_cfg, &req_buf[..req_len], &mut rx_buf);
        assert_eq!(
            mgr.handle_ethernet_frame(&rx_buf[..ack_len], 0, 1_020, &mut tx_buf),
            ResponderAction::Ignored
        );
        let AutoIpMode::DhcpBound(lease1) = mgr.mode() else {
            panic!("expected DhcpBound");
        };

        // At T1 renewal, server sends DHCPNAK -> drops lease, clears responder IP, re-discovers.
        let renew_len = mgr.poll_tx(lease1.t1_renew_ms, &mut tx_buf).unwrap();
        assert_eq!(renew_len, ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN);
        assert_eq!(mgr.mode(), AutoIpMode::DhcpBound(lease1));

        let nak_len =
            build_dhcp_nak_frame(mgr.dhcp_client().xid(), DEV_MAC, SERVER_IP, &mut rx_buf);
        assert_eq!(
            mgr.handle_ethernet_frame(&rx_buf[..nak_len], 0, lease1.t1_renew_ms + 50, &mut tx_buf),
            ResponderAction::Ignored
        );
        assert_eq!(mgr.mode(), AutoIpMode::DhcpDiscovering);
        assert_eq!(mgr.active_ip(), None);
        assert_eq!(mgr.responder().ipv4, Ipv4Addr::UNSPECIFIED);
        assert_eq!(mgr.responder().mdns.unwrap().ipv4, Ipv4Addr::UNSPECIFIED);

        // Immediately re-discovers and obtains a second lease.
        let t2 = lease1.t1_renew_ms + 50;
        let disc2_len = mgr.poll_tx(t2, &mut tx_buf).unwrap();
        let offer2_len = build_dhcp_server_frame(&server_cfg, &tx_buf[..disc2_len], &mut rx_buf);
        let ResponderAction::Reply(req2_len) =
            mgr.handle_ethernet_frame(&rx_buf[..offer2_len], 0, t2 + 10, &mut req_buf)
        else {
            panic!("expected second DHCPREQUEST");
        };
        let ack2_len = build_dhcp_server_frame(&server_cfg, &req_buf[..req2_len], &mut rx_buf);
        assert_eq!(
            mgr.handle_ethernet_frame(&rx_buf[..ack2_len], 0, t2 + 20, &mut tx_buf),
            ResponderAction::Ignored
        );
        let AutoIpMode::DhcpBound(lease2) = mgr.mode() else {
            panic!("expected second DhcpBound");
        };

        // Drive past T1, T2, and lease expiry with no server -> clean fallback to LinkLocalProbing.
        assert!(mgr.poll_tx(lease2.t1_renew_ms, &mut tx_buf).is_some());
        assert_eq!(mgr.mode(), AutoIpMode::DhcpBound(lease2));
        assert!(mgr.poll_tx(lease2.t2_rebind_ms, &mut tx_buf).is_some());
        assert_eq!(mgr.mode(), AutoIpMode::DhcpBound(lease2));

        let probe_len = mgr.poll_tx(lease2.expires_ms, &mut tx_buf).unwrap();
        assert_eq!(probe_len, ETHERNET_HEADER_LEN + ARP_PACKET_LEN);
        assert_eq!(mgr.mode(), AutoIpMode::LinkLocalProbing);
        assert_eq!(mgr.active_ip(), None);
        assert_eq!(mgr.responder().ipv4, Ipv4Addr::UNSPECIFIED);
        assert_eq!(mgr.responder().mdns.unwrap().ipv4, Ipv4Addr::UNSPECIFIED);

        // Link-local claims cleanly after lease expiry.
        let (ll_ip, _) = drive_link_local_to_active(&mut mgr, &mut tx_buf);
        assert_eq!(mgr.mode(), AutoIpMode::LinkLocalActive(ll_ip));

        // Drain the final mDNS startup burst packet before the background DHCP retry window.
        let burst4_t = mgr.next_action_ms();
        let burst4_len = mgr.poll_tx(burst4_t, &mut tx_buf).unwrap();
        assert_mdns_frame_rr_ttl(&tx_buf[..burst4_len], ll_ip, MDNS_DEFAULT_TTL_SECS);
        assert_eq!(
            mgr.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::SteadyRefresh
        );

        // A DHCPNAK during background DHCP retry keeps LinkLocalActive untouched.
        let bg_t = mgr.next_action_ms();
        let bg_disc_len = mgr.poll_tx(bg_t, &mut tx_buf).unwrap();
        let bg_offer_len =
            build_dhcp_server_frame(&server_cfg, &tx_buf[..bg_disc_len], &mut rx_buf);
        assert_eq!(
            mgr.handle_ethernet_frame(&rx_buf[..bg_offer_len], 0, bg_t + 10, &mut req_buf),
            ResponderAction::Reply(ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN)
        );
        let bg_nak_len =
            build_dhcp_nak_frame(mgr.dhcp_client().xid(), DEV_MAC, SERVER_IP, &mut rx_buf);
        assert_eq!(
            mgr.handle_ethernet_frame(&rx_buf[..bg_nak_len], 0, bg_t + 20, &mut tx_buf),
            ResponderAction::Ignored
        );
        assert_eq!(mgr.mode(), AutoIpMode::LinkLocalActive(ll_ip));
        assert_eq!(mgr.responder().ipv4, ll_ip);
        assert_eq!(mgr.responder().mdns.unwrap().ipv4, ll_ip);
    }

    #[test]
    fn mdns_scheduler_burst_dhcp_upgrade_conflict_shutdown_and_flap_stats() {
        const MDNS_CFG: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-334455", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
                .with_txt(&["path=/", "api=v1"]);
        const INIT_MGR: AutoIpManager<'static> = AutoIpManager::new(DEV_MAC)
            .with_mdns(MDNS_CFG)
            .with_mdns_refresh_interval_ms(20_000)
            .with_dhcp_retry_interval_ms(15_000);
        const DHCP_SERVER_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 1);
        const DHCP_LEASE_IP: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 10);

        let mut mgr = INIT_MGR;
        assert_eq!(
            mgr.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::Idle
        );
        assert_eq!(mgr.flap_stats().flap_count(), 0);
        assert_eq!(mgr.flap_stats().total_uptime_ms(1_000), 0);

        let dhcp_cfg = Dhcpv4OfferConfig::new(
            DHCP_SERVER_IP,
            DHCP_LEASE_IP,
            SUBNET_MASK,
            Some(DHCP_SERVER_IP),
            120,
        );
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];
        let mut req_buf = [0u8; 512];

        // Link up at t = 1_000 -> exhaust DHCP -> enter LinkLocalProbing (4 discovers + Probe #1).
        mgr.set_link_up(true, 1_000);
        assert_eq!(mgr.flap_stats().up_transitions, 1);
        assert_eq!(mgr.flap_stats().down_transitions, 0);
        assert!(mgr.flap_stats().link_up);
        let _ll_start_ms = exhaust_dhcp_to_link_local_probing(&mut mgr, &mut tx_buf);
        let mut expected_tx_frames = 5u32;
        let mut expected_tx_bytes = (4 * (ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN)
            + (ETHERNET_HEADER_LEN + ARP_PACKET_LEN)) as u64;

        // Send Probes #2 and #3.
        for _ in 0..2 {
            let probe_ms = mgr.next_action_ms();
            let n = mgr.poll_tx(probe_ms, &mut tx_buf).unwrap();
            assert_eq!(n, ETHERNET_HEADER_LEN + ARP_PACKET_LEN);
            expected_tx_frames += 1;
            expected_tx_bytes += n as u64;
        }

        // ARP Announce #1 activates LinkLocalActive(ll_ip) and arms mDNS startup burst at ann1_ms.
        let ann1_ms = mgr.next_action_ms();
        let ann1_len = mgr.poll_tx(ann1_ms, &mut tx_buf).unwrap();
        assert_eq!(ann1_len, ETHERNET_HEADER_LEN + ARP_PACKET_LEN);
        expected_tx_frames += 1;
        expected_tx_bytes += ann1_len as u64;

        let ll_ip = mgr.active_ip().unwrap();
        assert!(is_ipv4_link_local(ll_ip));
        assert_eq!(
            mgr.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::StartupBurst { sent: 0 }
        );
        assert_eq!(mgr.next_action_ms(), ann1_ms);

        // Verify exact 0 / +1s / +2s / +4s mDNS startup burst interleaved with ARP Announce #2.
        let b1_len = mgr.poll_tx(ann1_ms, &mut tx_buf).unwrap();
        assert_mdns_frame_rr_ttl(&tx_buf[..b1_len], ll_ip, MDNS_DEFAULT_TTL_SECS);
        expected_tx_frames += 1;
        expected_tx_bytes += b1_len as u64;
        assert_eq!(
            mgr.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::StartupBurst { sent: 1 }
        );

        let b2_t = ann1_ms + MDNS_ANNOUNCE_BURST_INTERVALS_MS[0];
        assert_eq!(mgr.next_action_ms(), b2_t);
        let b2_len = mgr.poll_tx(b2_t, &mut tx_buf).unwrap();
        assert_mdns_frame_rr_ttl(&tx_buf[..b2_len], ll_ip, MDNS_DEFAULT_TTL_SECS);
        expected_tx_frames += 1;
        expected_tx_bytes += b2_len as u64;
        assert_eq!(
            mgr.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::StartupBurst { sent: 2 }
        );

        // ARP Announce #2 at ann1_ms + 2_000.
        let ann2_t = ann1_ms + 2_000;
        assert_eq!(mgr.next_action_ms(), ann2_t);
        let ann2_len = mgr.poll_tx(ann2_t, &mut tx_buf).unwrap();
        assert_eq!(ann2_len, ETHERNET_HEADER_LEN + ARP_PACKET_LEN);
        expected_tx_frames += 1;
        expected_tx_bytes += ann2_len as u64;

        // mDNS Burst #3 at +2s after Burst #2 (ann1_ms + 3_000).
        let b3_t = b2_t + MDNS_ANNOUNCE_BURST_INTERVALS_MS[1];
        assert_eq!(mgr.next_action_ms(), b3_t);
        let b3_len = mgr.poll_tx(b3_t, &mut tx_buf).unwrap();
        assert_mdns_frame_rr_ttl(&tx_buf[..b3_len], ll_ip, MDNS_DEFAULT_TTL_SECS);
        expected_tx_frames += 1;
        expected_tx_bytes += b3_len as u64;
        assert_eq!(
            mgr.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::StartupBurst { sent: 3 }
        );

        // Link-local transitions to Active at ann1_ms + 4_000.
        assert_eq!(mgr.next_action_ms(), ann1_ms + 4_000);
        assert_eq!(mgr.poll_tx(ann1_ms + 4_000, &mut tx_buf), None);
        assert!(mgr.link_local().is_active());

        // mDNS Burst #4 at +4s after Burst #3 (ann1_ms + 7_000) -> SteadyRefresh.
        let b4_t = b3_t + MDNS_ANNOUNCE_BURST_INTERVALS_MS[2];
        assert_eq!(mgr.next_action_ms(), b4_t);
        let b4_len = mgr.poll_tx(b4_t, &mut tx_buf).unwrap();
        assert_mdns_frame_rr_ttl(&tx_buf[..b4_len], ll_ip, MDNS_DEFAULT_TTL_SECS);
        expected_tx_frames += 1;
        expected_tx_bytes += b4_len as u64;
        assert_eq!(
            mgr.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::SteadyRefresh
        );
        assert_eq!(mgr.mdns_scheduler().unwrap().announced_ip(), Some(ll_ip));

        // Background DHCP upgrade to 10.42.7.10 queues TTL=0 goodbye for ll_ip followed by burst.
        let bg_t = mgr.next_action_ms();
        let disc_len = mgr.poll_tx(bg_t, &mut tx_buf).unwrap();
        assert_eq!(disc_len, ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN);
        expected_tx_frames += 1;
        expected_tx_bytes += disc_len as u64;

        let offer_len = build_dhcp_server_frame(&dhcp_cfg, &tx_buf[..disc_len], &mut rx_buf);
        let ResponderAction::Reply(req_len) =
            mgr.handle_ethernet_frame(&rx_buf[..offer_len], 0, bg_t + 20, &mut req_buf)
        else {
            panic!("expected immediate DHCPREQUEST");
        };
        expected_tx_frames += 1;
        expected_tx_bytes += req_len as u64;

        let ack_len = build_dhcp_server_frame(&dhcp_cfg, &req_buf[..req_len], &mut rx_buf);
        let ack_ms = bg_t + 40;
        assert_eq!(
            mgr.handle_ethernet_frame(&rx_buf[..ack_len], 0, ack_ms, &mut tx_buf),
            ResponderAction::Ignored
        );
        let expected_rx_frames = 2u32;
        let expected_rx_bytes = (offer_len + ack_len) as u64;

        assert_eq!(mgr.active_ip(), Some(DHCP_LEASE_IP));
        assert_eq!(
            mgr.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::GoodbyePending
        );
        assert_eq!(mgr.next_action_ms(), ack_ms);

        // Priority 1 emits TTL=0 goodbye for the old 169.254.x.y address.
        let upgrade_gb_len = mgr.poll_tx(ack_ms, &mut tx_buf).unwrap();
        assert_mdns_frame_rr_ttl(&tx_buf[..upgrade_gb_len], ll_ip, 0);
        expected_tx_frames += 1;
        expected_tx_bytes += upgrade_gb_len as u64;
        assert_eq!(
            mgr.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::StartupBurst { sent: 0 }
        );

        // Followed immediately by the 0 / +1s / +2s / +4s startup burst for 10.42.7.10.
        let mut burst_t = ack_ms;
        for delta in [
            0,
            MDNS_ANNOUNCE_BURST_INTERVALS_MS[0],
            MDNS_ANNOUNCE_BURST_INTERVALS_MS[1],
            MDNS_ANNOUNCE_BURST_INTERVALS_MS[2],
        ] {
            burst_t += delta;
            assert_eq!(mgr.next_action_ms(), burst_t);
            let len = mgr.poll_tx(burst_t, &mut tx_buf).unwrap();
            assert_mdns_frame_rr_ttl(&tx_buf[..len], DHCP_LEASE_IP, MDNS_DEFAULT_TTL_SECS);
            expected_tx_frames += 1;
            expected_tx_bytes += len as u64;
        }
        assert_eq!(
            mgr.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::SteadyRefresh
        );
        assert_eq!(
            mgr.mdns_scheduler().unwrap().announced_ip(),
            Some(DHCP_LEASE_IP)
        );

        // Graceful shutdown(now_ms) emits TTL=0 goodbye while keeping link_up intact.
        let shut_ms = burst_t + 500;
        mgr.shutdown(shut_ms);
        assert!(mgr.is_link_up());
        assert_eq!(
            mgr.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::GoodbyePending
        );
        assert_eq!(mgr.next_action_ms(), shut_ms);

        let shut_gb_len = mgr.poll_tx(shut_ms, &mut tx_buf).unwrap();
        assert_mdns_frame_rr_ttl(&tx_buf[..shut_gb_len], DHCP_LEASE_IP, 0);
        expected_tx_frames += 1;
        expected_tx_bytes += shut_gb_len as u64;
        assert_eq!(
            mgr.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::Idle
        );
        assert_eq!(mgr.poll_tx(shut_ms + 10, &mut tx_buf), None);

        // Snapshot and flap_stats reflect exact RX/TX counters and uptime.
        let snap = mgr.to_net_link_snapshot("eth0", LinkTransport::EthernetRmii, 100, true);
        assert_eq!(snap.counters, mgr.flap_stats().counters);
        assert_eq!(snap.counters.rx_frames, expected_rx_frames);
        assert_eq!(snap.counters.rx_bytes, expected_rx_bytes);
        assert_eq!(snap.counters.tx_frames, expected_tx_frames);
        assert_eq!(snap.counters.tx_bytes, expected_tx_bytes);
        assert_eq!(
            mgr.flap_stats().current_uptime_ms(shut_ms + 1_000),
            shut_ms + 1_000 - 1_000
        );

        // Link down after shutdown does not emit a duplicate goodbye.
        let down1_ms = shut_ms + 1_000;
        mgr.set_link_up(false, down1_ms);
        assert_eq!(mgr.flap_stats().up_transitions, 1);
        assert_eq!(mgr.flap_stats().down_transitions, 1);
        assert_eq!(mgr.flap_stats().flap_count(), 2);
        assert_eq!(mgr.flap_stats().current_uptime_ms(down1_ms + 500), 0);
        assert_eq!(mgr.flap_stats().total_uptime_ms(down1_ms + 500), shut_ms);
        assert_eq!(mgr.next_action_ms(), u64::MAX);
        assert_eq!(mgr.poll_tx(down1_ms, &mut tx_buf), None);

        // Reconnect, claim link-local, and verify ARP conflict TTL=0 goodbye.
        let up2_ms = down1_ms + 1_000;
        mgr.set_link_up(true, up2_ms);
        let _ = exhaust_dhcp_to_link_local_probing(&mut mgr, &mut tx_buf);
        let (ll_ip1, ll_active_ms) = drive_link_local_to_active(&mut mgr, &mut tx_buf);
        assert_eq!(mgr.mdns_scheduler().unwrap().announced_ip(), Some(ll_ip1));

        let mut conflict_in = [0u8; 64];
        let ann_conflict = ArpPacket::announce(PEER_MAC, ll_ip1);
        let c_len = build_eth_arp_frame(
            PEER_MAC,
            MacAddr::BROADCAST,
            &ann_conflict,
            &mut conflict_in,
        )
        .unwrap();
        let conflict_ms = ll_active_ms + 100;
        assert_eq!(
            mgr.handle_ethernet_frame(&conflict_in[..c_len], 0, conflict_ms, &mut tx_buf),
            ResponderAction::Conflict { peer_mac: PEER_MAC }
        );
        assert_eq!(
            mgr.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::GoodbyePending
        );
        assert_eq!(mgr.next_action_ms(), conflict_ms);
        let conflict_gb_len = mgr.poll_tx(conflict_ms, &mut tx_buf).unwrap();
        assert_mdns_frame_rr_ttl(&tx_buf[..conflict_gb_len], ll_ip1, 0);
        assert_eq!(
            mgr.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::Idle
        );

        // Re-claim next candidate and verify link-down drains TTL=0 goodbye even when !link_up.
        let (ll_ip2, ll2_active_ms) = drive_link_local_to_active(&mut mgr, &mut tx_buf);
        assert_ne!(ll_ip2, ll_ip1);
        let down2_ms = ll2_active_ms + 250;
        mgr.set_link_up(false, down2_ms);
        assert!(!mgr.is_link_up());
        assert_eq!(
            mgr.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::GoodbyePending
        );
        assert_eq!(mgr.next_action_ms(), down2_ms);

        let down_gb_len = mgr.poll_tx(down2_ms, &mut tx_buf).unwrap();
        assert_mdns_frame_rr_ttl(&tx_buf[..down_gb_len], ll_ip2, 0);
        assert_eq!(
            mgr.mdns_scheduler().unwrap().phase(),
            MdnsAnnouncePhase::Idle
        );
        assert_eq!(mgr.next_action_ms(), u64::MAX);
        assert_eq!(mgr.poll_tx(down2_ms + 100, &mut tx_buf), None);

        assert_eq!(mgr.flap_stats().up_transitions, 2);
        assert_eq!(mgr.flap_stats().down_transitions, 2);
        assert_eq!(mgr.flap_stats().flap_count(), 4);
        assert_eq!(
            mgr.flap_stats().total_uptime_ms(down2_ms + 1_000),
            shut_ms + (down2_ms - up2_ms)
        );
    }
}
