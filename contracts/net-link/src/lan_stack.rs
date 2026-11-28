//! Zero-allocation `#![no_std]` unified LAN service stack for MCU Ethernet or USB-NCM nodes.
//!
//! [`LanServiceStack`] combines [`AutoIpManager`], [`LanDiscoveryService`], and
//! [`ArpNeighborCache`] behind a single Ethernet II frame interface. It synchronizes IPv4
//! address changes automatically, learns ARP neighbors passively, avoids duplicate mDNS traffic,
//! and exports [`NetStackDiagnostics`] snapshots without heap allocation, floating-point math,
//! 64-bit division, or `unsafe` code.

use crate::arp_cache::{ArpNeighborCache, ArpNeighborEntry, DEFAULT_ARP_CACHE_MAX_ENTRIES};
use crate::auto_ip::{AutoIpManager, AutoIpMode};
use crate::diagnostics::NetStackDiagnostics;
use crate::frame::EthernetHeader;
use crate::lan_discovery::{DiscoveryRxEvent, LanDiscoveryService};
use crate::link_local::{ArpPacket, ETHERTYPE_ARP};
use crate::mdns::{MDNS_PORT, MdnsAnnouncePhase, MdnsServiceConfig};
use crate::mdns_peers::MdnsPeer;
use crate::responder::ResponderAction;
use crate::{Ipv4Addr, LinkTransport, MacAddr, NetLinkSnapshot};
use lemnos_contract_mcu_registry::McuDeviceRegistry;
use lemnos_core::{Result, Status};

/// Default maximum number of mDNS peers tracked inline by [`LanServiceStack`].
pub const DEFAULT_LAN_STACK_MAX_PEERS: usize = 8;

const fn earliest_ms(a: u64, b: u64) -> u64 {
    if a < b { a } else { b }
}

/// Outcome of processing an incoming Ethernet II frame in
/// [`LanServiceStack::handle_ethernet_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LanStackAction {
    /// Frame required no immediate reply and was not forwarded to an application UDP handler.
    None,
    /// Complete L2 Ethernet II reply frame written into `out[..len]`.
    SendFrame(usize),
    /// Application UDP datagram addressed to this node, carrying validated payload bounds inside
    /// the incoming frame slice.
    ForwardUdp {
        /// Source IPv4 address.
        src_ip: Ipv4Addr,
        /// Source UDP port.
        src_port: u16,
        /// Destination UDP port.
        dst_port: u16,
        /// Byte offset of the UDP payload within the incoming Ethernet frame.
        payload_offset: usize,
        /// Length in bytes of the UDP payload.
        payload_len: usize,
    },
}

/// Zero-allocation `#![no_std]` LAN service stack uniting automatic IPv4 configuration, mDNS
/// service discovery, and ARP neighbor caching.
///
/// [`AutoIpManager`] handles DHCPv4, RFC 3927 link-local fallback, ARP replies, ICMPv4 Echo,
/// optional SNTPv4, and application UDP forwarding. [`LanDiscoveryService`] is the sole owner of
/// mDNS announcements, goodbyes, browse queries, query replies, and peer caching so no duplicate
/// mDNS packets are emitted. [`ArpNeighborCache`] passively learns peer IPv4-to-MAC mappings from
/// incoming ARP traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LanServiceStack<
    'a,
    const MAX_PEERS: usize = DEFAULT_LAN_STACK_MAX_PEERS,
    const MAX_ARP: usize = DEFAULT_ARP_CACHE_MAX_ENTRIES,
> {
    auto_ip: AutoIpManager<'a>,
    discovery: LanDiscoveryService<'a, MAX_PEERS>,
    arp_cache: ArpNeighborCache<MAX_ARP>,
}

impl<'a, const MAX_PEERS: usize, const MAX_ARP: usize> LanServiceStack<'a, MAX_PEERS, MAX_ARP> {
    /// Creates a link-down LAN service stack for `mac` and `service`.
    ///
    /// Call [`Self::on_link_change`] or [`Self::set_link_up`] when carrier comes up.
    pub const fn new(mac: MacAddr, service: MdnsServiceConfig<'a>) -> Self {
        Self {
            auto_ip: AutoIpManager::new(mac),
            discovery: LanDiscoveryService::new(mac, service),
            arp_cache: ArpNeighborCache::new(),
        }
    }

    /// Overrides the advertised mDNS single-label hostname before bringing the link up.
    pub const fn with_hostname(mut self, hostname: &'a str) -> Self {
        let mut cfg = *self.discovery.announcer().config();
        cfg.hostname = hostname;
        self.discovery = LanDiscoveryService::new(self.auto_ip.mac(), cfg);
        self
    }

    /// Configures the default ARP neighbor entry TTL in milliseconds (`0` is clamped to `1` ms).
    pub const fn with_arp_ttl_ms(mut self, ttl_ms: u32) -> Self {
        self.arp_cache = ArpNeighborCache::with_ttl_ms(ttl_ms);
        self
    }

    /// Enables the SNTPv4 server on the embedded responder with `stratum` and `ref_id`.
    pub const fn with_sntp(mut self, stratum: u8, ref_id: [u8; 4]) -> Self {
        self.auto_ip = self.auto_ip.with_sntp(stratum, ref_id);
        self
    }

    /// Configures the background DHCPv4 retry interval in milliseconds while using link-local
    /// fallback.
    pub const fn with_dhcp_retry_interval_ms(mut self, interval_ms: u64) -> Self {
        self.auto_ip = self.auto_ip.with_dhcp_retry_interval_ms(interval_ms);
        self
    }

    /// Configures the steady-state mDNS announcement refresh interval in milliseconds.
    pub const fn with_mdns_refresh_interval_ms(mut self, interval_ms: u64) -> Self {
        self.discovery = self.discovery.with_refresh_interval_ms(interval_ms);
        self
    }

    /// Configures exponential backoff bounds in milliseconds for active mDNS `PTR` browse
    /// queries.
    pub const fn with_query_backoff_bounds(mut self, base_ms: u64, max_ms: u64) -> Self {
        self.discovery = self.discovery.with_query_backoff_bounds(base_ms, max_ms);
        self
    }

    /// Configures whether active mDNS `PTR` browse queries request unicast responses (`QU` bit).
    pub const fn with_unicast_queries(mut self, qu: bool) -> Self {
        self.discovery = self.discovery.with_unicast_queries(qu);
        self
    }

    /// Replaces the advertised and browsed DNS-SD service type (for example `"_http._tcp"`).
    ///
    /// Clears cached peers from the previous service type and re-arms announcements and browse
    /// queries immediately when an active IPv4 address is already held.
    pub fn set_browse_service(&mut self, service_type: &'a str, now_ms: u64) {
        let mut cfg = *self.discovery.announcer().config();
        cfg.service_type = service_type;
        let mut next = LanDiscoveryService::new(self.auto_ip.mac(), cfg);
        if let Some(ip) = self.auto_ip.active_ip() {
            next.on_ipv4_ready(ip, now_ms);
        }
        self.discovery = next;
    }

    /// Updates link carrier state at monotonic timestamp `now_ms` without emitting a frame.
    ///
    /// - `link_up == false`: transitions down, clears [`ArpNeighborCache`], clears discovery
    ///   peers, and queues an RFC 6762 §10.1 `TTL = 0` mDNS goodbye when an address was
    ///   previously announced.
    /// - `false -> true`: starts DHCPv4 discovery at `now_ms`.
    /// - `true -> true`: idempotent no-op.
    pub fn set_link_up(&mut self, link_up: bool, now_ms: u64) {
        if !link_up {
            self.auto_ip.set_link_up(false, now_ms);
            self.arp_cache.clear();
            self.discovery.on_link_down(now_ms);
            return;
        }
        if self.auto_ip.is_link_up() {
            return;
        }
        self.auto_ip.set_link_up(true, now_ms);
        self.sync_discovery_ip(now_ms);
    }

    /// Updates link carrier state at monotonic timestamp `now_ms` and writes any immediate
    /// transition frame into `out`.
    ///
    /// - On link-down, clears [`ArpNeighborCache`] and discovery peers, then emits a queued
    ///   RFC 6762 §10.1 `TTL = 0` mDNS goodbye frame into `out` when one is pending.
    /// - On down-to-up, starts DHCPv4 discovery and emits the initial `DHCPDISCOVER` frame into
    ///   `out`.
    /// - Returns `Ok(0)` when no immediate frame is due (for example on an idempotent call or a
    ///   link-down before any mDNS announcement was sent).
    /// - Returns `Err(Status::BUFFER_TOO_SMALL)` without losing the pending frame when `out` is
    ///   too small; a subsequent [`Self::poll_tx`] with a larger buffer will emit it.
    pub fn on_link_change(&mut self, link_up: bool, now_ms: u64, out: &mut [u8]) -> Result<usize> {
        if !link_up {
            self.set_link_up(false, now_ms);
            if self.discovery.announcer().phase() == MdnsAnnouncePhase::GoodbyePending {
                return match self.discovery.poll_tx(now_ms, out) {
                    Some((_, len)) => Ok(len),
                    None => Err(Status::BUFFER_TOO_SMALL),
                };
            }
            return Ok(0);
        }

        let was_up = self.auto_ip.is_link_up();
        self.set_link_up(true, now_ms);
        if was_up {
            return Ok(0);
        }
        match self.auto_ip.poll_tx(now_ms, out) {
            Some(len) => {
                self.sync_discovery_ip(now_ms);
                Ok(len)
            }
            None => Err(Status::BUFFER_TOO_SMALL),
        }
    }

    /// Initiates graceful mDNS shutdown at monotonic timestamp `now_ms`.
    ///
    /// Stops answering mDNS queries and issuing browse queries while queueing a `TTL = 0` goodbye
    /// frame for [`Self::poll_tx`] to drain.
    pub fn shutdown(&mut self, now_ms: u64) {
        self.discovery.shutdown(now_ms);
    }

    /// Resets mDNS browse query backoff so a `PTR` query fires on the next [`Self::poll_tx`] call
    /// when a valid IPv4 address is active.
    pub fn trigger_browse_refresh(&mut self, now_ms: u64) {
        self.discovery.trigger_browse_refresh(now_ms);
    }

    /// Processes an untrusted incoming Ethernet II frame and writes any immediate L2 reply into
    /// `out`.
    ///
    /// Passively learns peer IPv4-to-MAC mappings from incoming ARP frames, dispatches DHCPv4,
    /// ARP, ICMPv4 Echo, optional SNTPv4, and application UDP traffic through [`AutoIpManager`],
    /// synchronizes any IPv4 address change to [`LanDiscoveryService`], and routes mDNS queries
    /// and responses to [`LanDiscoveryService`] without forwarding port 5353 traffic to the
    /// application.
    pub fn handle_ethernet_frame(
        &mut self,
        frame: &[u8],
        now_ms: u64,
        now_unix_us: u64,
        out: &mut [u8],
    ) -> LanStackAction {
        if !self.auto_ip.is_link_up() {
            return LanStackAction::None;
        }

        let local_mac = self.auto_ip.mac();
        if let Ok((eth, payload)) = EthernetHeader::parse(frame)
            && eth.src_mac != local_mac
            && eth.ethertype == ETHERTYPE_ARP
            && let Ok(arp) = ArpPacket::parse(payload)
            && arp.sender_mac != local_mac
        {
            let _ = self.arp_cache.ingest_arp_packet(&arp, now_ms as u32);
        }

        let action = self
            .auto_ip
            .handle_ethernet_frame(frame, now_unix_us, now_ms, out);
        self.sync_discovery_ip(now_ms);

        match action {
            ResponderAction::Reply(len) => LanStackAction::SendFrame(len),
            ResponderAction::Conflict { .. } => LanStackAction::None,
            ResponderAction::ForwardUdp {
                src_ip,
                src_port,
                dst_port,
                payload_range,
                ..
            } => {
                if dst_port == MDNS_PORT {
                    match self.discovery.handle_ethernet_frame(frame, now_ms, out) {
                        DiscoveryRxEvent::QueryReply(len) => LanStackAction::SendFrame(len),
                        DiscoveryRxEvent::Peer(_) | DiscoveryRxEvent::Ignored => {
                            LanStackAction::None
                        }
                    }
                } else {
                    LanStackAction::ForwardUdp {
                        src_ip,
                        src_port,
                        dst_port,
                        payload_offset: payload_range.start,
                        payload_len: payload_range.end.saturating_sub(payload_range.start),
                    }
                }
            }
            ResponderAction::Ignored => {
                match self.discovery.handle_ethernet_frame(frame, now_ms, out) {
                    DiscoveryRxEvent::QueryReply(len) => LanStackAction::SendFrame(len),
                    DiscoveryRxEvent::Peer(_) | DiscoveryRxEvent::Ignored => LanStackAction::None,
                }
            }
        }
    }

    /// Prunes expired ARP neighbors and discovery peers, advances protocol timers, and encodes
    /// the next due L2 Ethernet II frame into `out`.
    ///
    /// Transmission priority:
    /// 1. Pending RFC 6762 §10.1 `TTL = 0` mDNS goodbye frame (drained even when link is down).
    /// 2. [`AutoIpManager`] DHCPv4 and RFC 3927 link-local ARP frames (when link is up).
    /// 3. [`LanDiscoveryService`] mDNS startup announcements, steady refreshes, and `PTR` browse
    ///    queries (when link is up and an active IPv4 address is held).
    ///
    /// Returns `Ok(Some(len))` when a frame was written into `out`, `Ok(None)` when idle, or
    /// `Err(Status::BUFFER_TOO_SMALL)` when a due frame does not fit in `out`.
    pub fn poll_tx(&mut self, now_ms: u64, out: &mut [u8]) -> Result<Option<usize>> {
        self.arp_cache.prune_expired(now_ms as u32);
        self.discovery.peers_mut().prune_expired(now_ms);

        // Priority 1: Drain queued RFC 6762 TTL=0 goodbye frames even while link is down.
        if self.discovery.announcer().phase() == MdnsAnnouncePhase::GoodbyePending
            && now_ms >= self.discovery.announcer().next_action_ms()
        {
            return match self.discovery.poll_tx(now_ms, out) {
                Some((_, len)) => Ok(Some(len)),
                None => Err(Status::BUFFER_TOO_SMALL),
            };
        }

        if !self.auto_ip.is_link_up() {
            return Ok(None);
        }

        // Priority 2: DHCPv4 and RFC 3927 link-local ARP protocol frames.
        let auto_tx = self.auto_ip.poll_tx(now_ms, out);
        self.sync_discovery_ip(now_ms);
        if let Some(len) = auto_tx {
            return Ok(Some(len));
        }
        if now_ms < u64::MAX && self.auto_ip.next_action_ms() <= now_ms {
            return Err(Status::BUFFER_TOO_SMALL);
        }

        // Priority 3: mDNS announcements, goodbyes queued by a transition above, and browse
        // queries once an active IPv4 address is held.
        let goodbye_due = self.discovery.announcer().phase() == MdnsAnnouncePhase::GoodbyePending;
        if self.auto_ip.active_ip().is_some() || goodbye_due {
            if let Some((_, len)) = self.discovery.poll_tx(now_ms, out) {
                return Ok(Some(len));
            }
            if now_ms < u64::MAX && self.discovery.next_action_ms() <= now_ms {
                return Err(Status::BUFFER_TOO_SMALL);
            }
        }

        Ok(None)
    }

    /// Returns the earliest monotonic timestamp in milliseconds at which [`Self::poll_tx`] next
    /// expects to emit a frame, or `u64::MAX` when idle.
    pub const fn next_action_ms(&self) -> u64 {
        let goodbye_pending = matches!(
            self.discovery.announcer().phase(),
            MdnsAnnouncePhase::GoodbyePending
        );
        if !self.auto_ip.is_link_up() {
            return if goodbye_pending {
                self.discovery.announcer().next_action_ms()
            } else {
                u64::MAX
            };
        }
        earliest_ms(
            self.auto_ip.next_action_ms(),
            self.discovery.next_action_ms(),
        )
    }

    /// Builds a point-in-time [`NetStackDiagnostics`] snapshot from link flap telemetry, active
    /// ARP neighbors, and active discovery peers at `now_ms`.
    pub fn diagnostics(&self, now_ms: u64) -> NetStackDiagnostics {
        let mut diag = NetStackDiagnostics::zero().with_link(*self.auto_ip.flap_stats());
        diag.capture_arp(&self.arp_cache, now_ms as u32);
        diag.capture_discovery(&self.discovery, now_ms);
        diag
    }

    /// Captures [`Self::diagnostics`] at `now_ms` and writes health and stack metrics into the
    /// `device_name` entry in `registry`.
    ///
    /// Returns `true` on success, or `false` when `device_name` is missing or its metric table is
    /// full.
    pub fn sync_to_registry<const N: usize>(
        &self,
        device_name: &str,
        now_ms: u64,
        registry: &mut McuDeviceRegistry<N>,
    ) -> bool {
        self.diagnostics(now_ms)
            .sync_to_registry(device_name, registry)
            .is_ok()
    }

    /// Builds a [`NetLinkSnapshot`] reflecting the current link state, active IPv4 address,
    /// subnet prefix length, gateway, provisioning configuration, and counters.
    pub const fn to_net_link_snapshot(
        &self,
        name: &'static str,
        transport: LinkTransport,
        speed_mbps: u16,
        full_duplex: bool,
    ) -> NetLinkSnapshot {
        self.auto_ip
            .to_net_link_snapshot(name, transport, speed_mbps, full_duplex)
    }

    /// Returns the local hardware Ethernet MAC address.
    pub const fn mac(&self) -> MacAddr {
        self.auto_ip.mac()
    }

    /// Returns the active IPv4 address, or `None` when down, discovering, or probing.
    pub const fn active_ip(&self) -> Option<Ipv4Addr> {
        self.auto_ip.active_ip()
    }

    /// Returns `true` when the link carrier is up.
    pub const fn is_link_up(&self) -> bool {
        self.auto_ip.is_link_up()
    }

    /// Returns the current [`AutoIpMode`].
    pub const fn mode(&self) -> AutoIpMode {
        self.auto_ip.mode()
    }

    /// Returns a shared reference to the embedded [`AutoIpManager`].
    pub const fn auto_ip(&self) -> &AutoIpManager<'a> {
        &self.auto_ip
    }

    /// Returns a mutable reference to the embedded [`AutoIpManager`].
    pub fn auto_ip_mut(&mut self) -> &mut AutoIpManager<'a> {
        &mut self.auto_ip
    }

    /// Returns a shared reference to the embedded [`LanDiscoveryService`].
    pub const fn discovery(&self) -> &LanDiscoveryService<'a, MAX_PEERS> {
        &self.discovery
    }

    /// Returns a mutable reference to the embedded [`LanDiscoveryService`].
    pub fn discovery_mut(&mut self) -> &mut LanDiscoveryService<'a, MAX_PEERS> {
        &mut self.discovery
    }

    /// Returns a shared reference to the embedded [`ArpNeighborCache`].
    pub const fn arp_cache(&self) -> &ArpNeighborCache<MAX_ARP> {
        &self.arp_cache
    }

    /// Returns a mutable reference to the embedded [`ArpNeighborCache`].
    pub fn arp_cache_mut(&mut self) -> &mut ArpNeighborCache<MAX_ARP> {
        &mut self.arp_cache
    }

    /// Resolves `ip` to its cached Ethernet MAC address at `now_ms`, refreshing LRU recency.
    pub fn lookup_arp(&mut self, ip: Ipv4Addr, now_ms: u64) -> Option<MacAddr> {
        self.arp_cache.lookup(ip, now_ms as u32)
    }

    /// Read-only lookup returning a copy of the active ARP neighbor entry for `ip` at `now_ms`.
    pub fn peek_arp(&self, ip: Ipv4Addr, now_ms: u64) -> Option<ArpNeighborEntry> {
        self.arp_cache.peek(ip, now_ms as u32)
    }

    /// Looks up an active discovered mDNS peer by single-label hostname (case-insensitive ASCII).
    pub fn lookup_peer(&self, hostname: &str, now_ms: u64) -> Option<&MdnsPeer> {
        self.discovery.peers().find_by_hostname(hostname, now_ms)
    }

    /// Looks up an active discovered mDNS peer by IPv4 address.
    pub fn lookup_peer_by_ip(&self, ipv4: Ipv4Addr, now_ms: u64) -> Option<&MdnsPeer> {
        self.discovery.peers().find_by_ipv4(ipv4, now_ms)
    }

    fn sync_discovery_ip(&mut self, now_ms: u64) {
        let active = self.auto_ip.active_ip();
        if self.discovery.local_ip() == active {
            return;
        }
        match active {
            Some(ip) => self.discovery.on_ipv4_ready(ip, now_ms),
            None => self.discovery.on_link_down(now_ms),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dhcpv4_client::DHCPV4_CLIENT_MAX_DISCOVER_ATTEMPTS;
    use crate::diagnostics::{
        METRIC_ARP_NEIGHBORS, METRIC_DISCOVERY_PEERS, METRIC_LINK_FLAPS,
        METRIC_LINK_HEALTH_PERMILLE, NET_HEALTH_MAX_PERMILLE,
    };
    use crate::frame::{
        ETH_IPV4_UDP_HEADER_LEN, ETHERNET_HEADER_LEN, IPV4_DEFAULT_TTL, Ipv4Header, UdpFrameParams,
        build_eth_arp_frame, build_eth_ipv4_packet, build_eth_ipv4_udp, multicast_mac_for_ipv4,
        parse_eth_ipv4_udp,
    };
    use crate::icmp::{
        ICMPV4_HEADER_LEN, ICMPV4_TYPE_ECHO_REPLY, ICMPV4_TYPE_ECHO_REQUEST, IP_PROTO_ICMPV4,
        internet_checksum, verify_internet_checksum,
    };
    use crate::link_local::{ARP_PACKET_LEN, ArpOpcode, is_ipv4_link_local};
    use crate::mdns::{
        DNS_CLASS_IN, DNS_TYPE_A, MDNS_HEADER_LEN, MDNS_MULTICAST_IPV4, build_mdns_announcement,
    };
    use crate::{
        DHCPV4_CLIENT_PORT, DHCPV4_MIN_REPLY_LEN, DHCPV4_SERVER_PORT, Dhcpv4OfferConfig, LinkState,
        handle_dhcpv4_request,
    };
    use lemnos_contract_mcu_registry::{DeviceClass, DeviceDescriptor, DeviceHealth, MetricKey};

    const DEV_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    const SERVER_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    const PEER_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02]);
    const SERVER_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 1);
    const OFFERED_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 42);
    const PEER_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 77);
    const SUBNET_MASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);

    fn server_offer_cfg(lease_secs: u32) -> Dhcpv4OfferConfig {
        Dhcpv4OfferConfig::new(
            SERVER_IP,
            OFFERED_IP,
            SUBNET_MASK,
            Some(SERVER_IP),
            lease_secs,
        )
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

    fn build_peer_mdns_announcement_frame(
        peer_mac: MacAddr,
        cfg: &MdnsServiceConfig<'_>,
        out: &mut [u8],
    ) -> usize {
        let mut dns = [0u8; 256];
        let dns_len = build_mdns_announcement(cfg, &mut dns).unwrap();
        let mcast_mac = multicast_mac_for_ipv4(MDNS_MULTICAST_IPV4).unwrap();
        let params = UdpFrameParams::new(
            peer_mac,
            mcast_mac,
            cfg.ipv4,
            MDNS_MULTICAST_IPV4,
            MDNS_PORT,
            MDNS_PORT,
        );
        build_eth_ipv4_udp(&params, &dns[..dns_len], out).unwrap()
    }

    fn build_mdns_a_query_frame(
        src_mac: MacAddr,
        src_ip: Ipv4Addr,
        host_label: &[u8],
        out: &mut [u8],
    ) -> usize {
        let mut q = [0u8; 96];
        q[5] = 1; // QDCOUNT = 1
        let mut pos = MDNS_HEADER_LEN;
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

    fn complete_dhcp_handshake<const P: usize, const A: usize>(
        stack: &mut LanServiceStack<'_, P, A>,
        server_cfg: &Dhcpv4OfferConfig,
        now_ms: u64,
        discover_frame: &[u8],
    ) {
        let mut server_buf = [0u8; 512];
        let mut reply_buf = [0u8; 512];

        let offer_len = build_dhcp_server_frame(server_cfg, discover_frame, &mut server_buf);
        let LanStackAction::SendFrame(req_len) =
            stack.handle_ethernet_frame(&server_buf[..offer_len], now_ms, 0, &mut reply_buf)
        else {
            panic!("expected DHCPREQUEST frame after DHCPOFFER");
        };
        assert_eq!(req_len, ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN);

        let ack_len = build_dhcp_server_frame(server_cfg, &reply_buf[..req_len], &mut server_buf);
        assert_eq!(
            stack.handle_ethernet_frame(&server_buf[..ack_len], now_ms + 10, 0, &mut reply_buf),
            LanStackAction::None
        );
    }

    #[test]
    fn const_construction_and_link_down_silence() {
        let default_peers = DEFAULT_LAN_STACK_MAX_PEERS;
        assert_eq!(default_peers, 8);

        const SVC: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-a", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
                .with_txt(&["role=sensor"])
                .with_ttl(60);
        const STACK: LanServiceStack<'static> = LanServiceStack::new(DEV_MAC, SVC)
            .with_hostname("node-alpha")
            .with_arp_ttl_ms(12_000)
            .with_sntp(2, *b"LOCL")
            .with_dhcp_retry_interval_ms(15_000)
            .with_mdns_refresh_interval_ms(20_000)
            .with_query_backoff_bounds(1_000, 16_000)
            .with_unicast_queries(true);
        const DOWN_SNAP: NetLinkSnapshot =
            STACK.to_net_link_snapshot("eth0", LinkTransport::EthernetRmii, 0, false);

        let mut stack = STACK;
        assert_eq!(stack.mac(), DEV_MAC);
        assert!(!stack.is_link_up());
        assert_eq!(stack.active_ip(), None);
        assert_eq!(stack.mode(), AutoIpMode::LinkDown);
        assert_eq!(stack.next_action_ms(), u64::MAX);
        assert_eq!(stack.arp_cache().capacity(), DEFAULT_ARP_CACHE_MAX_ENTRIES);
        assert_eq!(stack.arp_cache().default_ttl_ms(), 12_000);
        assert_eq!(stack.arp_cache_mut().len(), 0);
        assert_eq!(stack.discovery().peers().capacity(), 8);
        assert_eq!(stack.discovery_mut().local_ip(), None);
        assert_eq!(
            stack.discovery().announcer().config().hostname,
            "node-alpha"
        );
        assert_eq!(stack.auto_ip().responder().sntp_stratum, Some(2));
        assert_eq!(stack.auto_ip_mut().active_ip(), None);
        let down_snap = DOWN_SNAP;
        assert_eq!(down_snap.state, LinkState::Down);

        // Link-down stack stays completely silent on RX and TX.
        let mut rx_buf = [0u8; 128];
        let mut tx_buf = [0u8; 512];
        let arp_len = build_arp_request_frame(PEER_MAC, PEER_IP, OFFERED_IP, &mut rx_buf);
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..arp_len], 500, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.lookup_arp(PEER_IP, 500), None);
        assert_eq!(stack.poll_tx(500, &mut tx_buf), Ok(None));
        assert_eq!(stack.on_link_change(false, 600, &mut tx_buf), Ok(0));

        let diag = stack.diagnostics(600);
        assert_eq!(diag.link_health_permille(), 0);
        assert_eq!(diag.device_health(), DeviceHealth::Offline);
        assert_eq!(diag.arp_neighbors, 0);
        assert_eq!(diag.discovery_peers, 0);
    }

    #[test]
    fn dhcp_sync_arp_learning_mdns_discovery_and_registry_sync() {
        let svc = MdnsServiceConfig::new("node-a", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_txt(&["role=sensor"])
            .with_ttl(60);
        let mut stack: LanServiceStack<'_, 4, 8> =
            LanServiceStack::new(DEV_MAC, svc).with_arp_ttl_ms(10_000);
        let server_cfg = server_offer_cfg(3_600);

        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        // 1. Link up emits initial DHCPDISCOVER immediately.
        let discover_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        assert_eq!(discover_len, ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN);
        assert!(stack.is_link_up());
        assert_eq!(stack.mode(), AutoIpMode::DhcpDiscovering);
        assert_eq!(stack.discovery().local_ip(), None);

        // Idempotent link-up returns 0 without re-emitting.
        assert_eq!(stack.on_link_change(true, 1_005, &mut rx_buf), Ok(0));

        // 2. Complete DHCPv4 handshake -> IP syncs automatically to LanDiscoveryService.
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_050, &tx_buf[..discover_len]);
        assert_eq!(stack.active_ip(), Some(OFFERED_IP));
        assert_eq!(stack.discovery().local_ip(), Some(OFFERED_IP));
        assert_eq!(stack.auto_ip().mdns_scheduler(), None);

        // 3. First poll_tx emits mDNS startup announcement (sole announcer, no duplicate).
        let ann_len = stack.poll_tx(1_060, &mut tx_buf).unwrap().unwrap();
        let parsed_ann = parse_eth_ipv4_udp(&tx_buf[..ann_len]).unwrap();
        assert_eq!(parsed_ann.ipv4.src_ip, OFFERED_IP);
        assert_eq!(parsed_ann.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
        assert_eq!(parsed_ann.udp.dst_port, MDNS_PORT);
        assert_ne!(parsed_ann.payload[2] & 0x80, 0); // QR == 1 (response/announcement)

        // 4. Second poll_tx at same timestamp emits active mDNS PTR browse query.
        let q_len = stack.poll_tx(1_060, &mut tx_buf).unwrap().unwrap();
        let parsed_q = parse_eth_ipv4_udp(&tx_buf[..q_len]).unwrap();
        assert_eq!(parsed_q.ipv4.src_ip, OFFERED_IP);
        assert_eq!(parsed_q.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
        assert_eq!(parsed_q.udp.dst_port, MDNS_PORT);
        assert_eq!(parsed_q.payload[2] & 0x80, 0); // QR == 0 (query)
        assert_eq!(stack.poll_tx(1_060, &mut tx_buf), Ok(None));

        // 5. Incoming ARP request passively learns peer into ArpNeighborCache AND emits reply.
        let arp_in_len = build_arp_request_frame(PEER_MAC, PEER_IP, OFFERED_IP, &mut rx_buf);
        let LanStackAction::SendFrame(arp_reply_len) =
            stack.handle_ethernet_frame(&rx_buf[..arp_in_len], 1_100, 0, &mut tx_buf)
        else {
            panic!("expected ARP reply frame");
        };
        assert_eq!(arp_reply_len, ETHERNET_HEADER_LEN + ARP_PACKET_LEN);
        assert_eq!(stack.lookup_arp(PEER_IP, 1_100), Some(PEER_MAC));
        assert_eq!(stack.peek_arp(PEER_IP, 1_100).unwrap().mac, PEER_MAC);

        // 6. Incoming mDNS peer announcement is learned into LanDiscoveryService without
        //    forwarding port 5353 to application UDP.
        let peer_cfg = MdnsServiceConfig::new("node-b", "_http._tcp", 8080, PEER_IP)
            .with_txt(&["role=hub"])
            .with_ttl(60);
        let peer_ann_len = build_peer_mdns_announcement_frame(PEER_MAC, &peer_cfg, &mut rx_buf);
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..peer_ann_len], 1_150, 0, &mut tx_buf),
            LanStackAction::None
        );
        let peer = stack.lookup_peer("node-b", 1_150).unwrap();
        assert_eq!(peer.ipv4, PEER_IP);
        assert_eq!(peer.port, 8080);
        assert_eq!(
            stack.lookup_peer_by_ip(PEER_IP, 1_150).unwrap().hostname(),
            "node-b"
        );

        // 7. Incoming mDNS A query for our hostname is answered cleanly (single reply).
        let mdns_q_len = build_mdns_a_query_frame(PEER_MAC, PEER_IP, b"node-a", &mut rx_buf);
        let LanStackAction::SendFrame(mdns_reply_len) =
            stack.handle_ethernet_frame(&rx_buf[..mdns_q_len], 1_200, 0, &mut tx_buf)
        else {
            panic!("expected mDNS query reply");
        };
        let parsed_mdns_reply = parse_eth_ipv4_udp(&tx_buf[..mdns_reply_len]).unwrap();
        assert_eq!(parsed_mdns_reply.ipv4.src_ip, OFFERED_IP);
        assert_eq!(parsed_mdns_reply.ipv4.dst_ip, MDNS_MULTICAST_IPV4);

        // 8. Diagnostics and McuDeviceRegistry sync reflect 1 ARP neighbor, 1 peer, 1000 health.
        let diag = stack.diagnostics(1_200);
        assert!(diag.link.link_up);
        assert_eq!(diag.link.up_transitions, 1);
        assert_eq!(diag.link.down_transitions, 0);
        assert_eq!(diag.arp_neighbors, 1);
        assert_eq!(diag.discovery_peers, 1);
        assert_eq!(diag.link_health_permille(), NET_HEALTH_MAX_PERMILLE);
        assert_eq!(diag.device_health(), DeviceHealth::Healthy);

        let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
        assert!(!stack.sync_to_registry("eth0", 1_200, &mut reg));
        reg.register(
            DeviceDescriptor::new("eth0", DeviceClass::NetworkPhy, "rmii-phy")
                .with_bus_label("rmii0"),
        )
        .unwrap();
        assert!(stack.sync_to_registry("eth0", 1_200, &mut reg));
        let entry = reg.get("eth0").unwrap();
        assert_eq!(entry.health(), DeviceHealth::Healthy);
        assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
        assert_eq!(entry.metric(METRIC_LINK_HEALTH_PERMILLE), Some(1_000));
        assert_eq!(entry.metric(METRIC_LINK_FLAPS), Some(1));
        assert_eq!(entry.metric(METRIC_ARP_NEIGHBORS), Some(1));
        assert_eq!(entry.metric(METRIC_DISCOVERY_PEERS), Some(1));

        // 9. Advancing past ARP TTL prunes expired ARP entry during poll_tx.
        assert!(stack.poll_tx(11_150, &mut tx_buf).is_ok());
        assert_eq!(stack.arp_cache().len(), 0);
        assert_eq!(stack.lookup_arp(PEER_IP, 11_150), None);
    }

    #[test]
    fn dhcp_timeout_link_local_fallback_arp_icmp_and_udp_forward() {
        let svc = MdnsServiceConfig::new("node-ll", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED);
        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, svc);

        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        // Link up emits DHCPDISCOVER #1.
        let d1 = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        assert_eq!(d1, ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN);

        // Exhaust remaining DHCPDISCOVER attempts -> enters LinkLocalProbing and emits ARP probe.
        let mut now_ms = stack.next_action_ms();
        for _ in 1..DHCPV4_CLIENT_MAX_DISCOVER_ATTEMPTS {
            let n = stack.poll_tx(now_ms, &mut tx_buf).unwrap().unwrap();
            assert_eq!(n, ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN);
            assert_eq!(stack.mode(), AutoIpMode::DhcpDiscovering);
            now_ms = stack.next_action_ms();
        }
        let probe_len = stack.poll_tx(now_ms, &mut tx_buf).unwrap().unwrap();
        assert_eq!(probe_len, ETHERNET_HEADER_LEN + ARP_PACKET_LEN);
        assert_eq!(stack.mode(), AutoIpMode::LinkLocalProbing);
        assert_eq!(stack.active_ip(), None);

        // Drive RFC 3927 probing + announcing until link-local address is active.
        for _ in 0..32 {
            now_ms = stack.next_action_ms();
            let _ = stack.poll_tx(now_ms, &mut tx_buf).unwrap();
            if stack.auto_ip().link_local().is_active() {
                break;
            }
        }
        assert!(stack.auto_ip().link_local().is_active());
        let ll_ip = stack.active_ip().unwrap();
        assert!(is_ipv4_link_local(ll_ip));
        assert_eq!(stack.mode(), AutoIpMode::LinkLocalActive(ll_ip));
        assert_eq!(stack.discovery().local_ip(), Some(ll_ip));

        // 1. ARP request for our link-local IP -> reply + passive ARP learning.
        let peer_ll = Ipv4Addr::new(169, 254, 10, 20);
        let arp_in_len = build_arp_request_frame(PEER_MAC, peer_ll, ll_ip, &mut rx_buf);
        let LanStackAction::SendFrame(arp_out_len) =
            stack.handle_ethernet_frame(&rx_buf[..arp_in_len], now_ms, 0, &mut tx_buf)
        else {
            panic!("expected ARP reply in link-local mode");
        };
        assert_eq!(arp_out_len, ETHERNET_HEADER_LEN + ARP_PACKET_LEN);
        assert_eq!(stack.lookup_arp(peer_ll, now_ms), Some(PEER_MAC));

        // 2. ICMPv4 Echo Request -> Echo Reply with valid checksum and payload.
        let icmp_in_len =
            build_icmp_echo_frame(PEER_MAC, DEV_MAC, peer_ll, ll_ip, b"hello", &mut rx_buf);
        let LanStackAction::SendFrame(icmp_out_len) =
            stack.handle_ethernet_frame(&rx_buf[..icmp_in_len], now_ms + 1, 0, &mut tx_buf)
        else {
            panic!("expected ICMP Echo Reply");
        };
        let (_eth, ip_bytes) = EthernetHeader::parse(&tx_buf[..icmp_out_len]).unwrap();
        let (_ip, icmp_body) = Ipv4Header::parse(ip_bytes).unwrap();
        assert_eq!(icmp_body[0], ICMPV4_TYPE_ECHO_REPLY);
        assert!(verify_internet_checksum(icmp_body));
        assert_eq!(&icmp_body[ICMPV4_HEADER_LEN..], b"hello");

        // 3. Application UDP datagram -> LanStackAction::ForwardUdp with exact payload slice.
        let app_params = UdpFrameParams::new(PEER_MAC, DEV_MAC, peer_ll, ll_ip, 44_000, 5_800);
        let app_in_len = build_eth_ipv4_udp(&app_params, b"telemetry-42", &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..app_in_len], now_ms + 2, 0, &mut tx_buf),
            LanStackAction::ForwardUdp {
                src_ip: peer_ll,
                src_port: 44_000,
                dst_port: 5_800,
                payload_offset: ETH_IPV4_UDP_HEADER_LEN,
                payload_len: 12,
            }
        );
        assert_eq!(
            &rx_buf[ETH_IPV4_UDP_HEADER_LEN..ETH_IPV4_UDP_HEADER_LEN + 12],
            b"telemetry-42"
        );
    }

    #[test]
    fn link_flap_goodbye_arp_clear_recovery_and_health_score() {
        let svc = MdnsServiceConfig::new("node-flap", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, svc);
        let server_cfg = server_offer_cfg(3_600);

        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        // Bring link up, bind DHCP, emit mDNS announcement, learn an ARP neighbor + mDNS peer.
        let d1 = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..d1]);
        let ann_len = stack.poll_tx(1_030, &mut tx_buf).unwrap().unwrap();
        assert!(ann_len > ETH_IPV4_UDP_HEADER_LEN);

        let arp_len = build_arp_request_frame(PEER_MAC, PEER_IP, OFFERED_IP, &mut rx_buf);
        let _ = stack.handle_ethernet_frame(&rx_buf[..arp_len], 1_040, 0, &mut tx_buf);
        let peer_cfg = MdnsServiceConfig::new("node-peer", "_http._tcp", 8080, PEER_IP);
        let peer_ann = build_peer_mdns_announcement_frame(PEER_MAC, &peer_cfg, &mut rx_buf);
        let _ = stack.handle_ethernet_frame(&rx_buf[..peer_ann], 1_045, 0, &mut tx_buf);
        assert_eq!(stack.arp_cache().len(), 1);
        assert_eq!(stack.discovery().peers().len(1_045), 1);

        // Link down with tiny buffer preserves pending goodbye and returns BUFFER_TOO_SMALL.
        let mut tiny = [0u8; 8];
        assert_eq!(
            stack.on_link_change(false, 2_000, &mut tiny),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert!(!stack.is_link_up());
        assert_eq!(stack.active_ip(), None);
        assert_eq!(stack.arp_cache().len(), 0);
        assert!(stack.discovery().peers().is_empty(2_000));
        assert_eq!(stack.next_action_ms(), 2_000);

        // Drain the pending RFC 6762 TTL=0 goodbye frame via poll_tx while still link-down.
        let gb_len = stack.poll_tx(2_000, &mut tx_buf).unwrap().unwrap();
        let parsed_gb = parse_eth_ipv4_udp(&tx_buf[..gb_len]).unwrap();
        assert_eq!(parsed_gb.ipv4.src_ip, OFFERED_IP);
        assert_eq!(parsed_gb.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
        assert_eq!(parsed_gb.udp.dst_port, MDNS_PORT);
        assert_eq!(stack.poll_tx(2_000, &mut tx_buf), Ok(None));
        assert_eq!(stack.next_action_ms(), u64::MAX);

        // Diagnostics while down report 0 health and Offline.
        let down_diag = stack.diagnostics(2_050);
        assert!(!down_diag.link.link_up);
        assert_eq!(down_diag.link.up_transitions, 1);
        assert_eq!(down_diag.link.down_transitions, 1);
        assert_eq!(down_diag.link.flap_count(), 2);
        assert_eq!(down_diag.link_health_permille(), 0);
        assert_eq!(down_diag.device_health(), DeviceHealth::Offline);

        // Recover link up -> re-acquires DHCP lease, diagnostics show 1 down transition (-50).
        let d2 = stack.on_link_change(true, 3_000, &mut tx_buf).unwrap();
        assert_eq!(d2, ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN);
        complete_dhcp_handshake(&mut stack, &server_cfg, 3_020, &tx_buf[..d2]);
        assert_eq!(stack.active_ip(), Some(OFFERED_IP));
        assert_eq!(stack.discovery().local_ip(), Some(OFFERED_IP));

        // Emit announcement again, then test direct on_link_change(false) goodbye emission.
        let _ = stack.poll_tx(3_030, &mut tx_buf).unwrap().unwrap();

        let up_diag = stack.diagnostics(3_050);
        assert!(up_diag.link.link_up);
        assert_eq!(up_diag.link.up_transitions, 2);
        assert_eq!(up_diag.link.down_transitions, 1);
        assert_eq!(up_diag.link.flap_count(), 3);
        // 1 down_transition * 50 permille penalty = 950.
        assert_eq!(up_diag.link_health_permille(), 950);
        assert_eq!(up_diag.device_health(), DeviceHealth::Healthy);

        let direct_gb = stack.on_link_change(false, 4_000, &mut tx_buf).unwrap();
        assert!(direct_gb > ETH_IPV4_UDP_HEADER_LEN);
        assert_eq!(stack.poll_tx(4_000, &mut tx_buf), Ok(None));

        // Test set_browse_service, trigger_browse_refresh, and shutdown helpers.
        let d3 = stack.on_link_change(true, 5_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 5_020, &tx_buf[..d3]);
        stack.set_browse_service("_svc._tcp", 5_030);
        assert_eq!(stack.discovery().querier().service_type(), "_svc._tcp");
        assert_eq!(stack.discovery().local_ip(), Some(OFFERED_IP));
        let _ = stack.poll_tx(5_030, &mut tx_buf).unwrap().unwrap();
        let _ = stack.poll_tx(5_030, &mut tx_buf).unwrap().unwrap();
        assert_eq!(stack.next_action_ms(), 6_030);
        stack.trigger_browse_refresh(5_035);
        assert_eq!(stack.next_action_ms(), 5_035);
        stack.shutdown(5_040);
        let shutdown_gb = stack.poll_tx(5_040, &mut tx_buf).unwrap().unwrap();
        assert!(shutdown_gb > ETH_IPV4_UDP_HEADER_LEN);
    }
}
