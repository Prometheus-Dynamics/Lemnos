//! Zero-allocation `#![no_std]` unified LAN service stack for MCU Ethernet or USB-NCM nodes.
//!
//! [`LanServiceStack`] combines [`AutoIpManager`], [`LanDiscoveryService`],
//! [`ArpNeighborCache`], an optional fail-closed [`NetAclFilter`], an optional RFC 2236
//! [`IgmpV2Client`], optional [`UdpBroadcastBeacon`] / [`UdpBroadcastBeaconRx`] endpoints, an
//! optional [`LanHealthPeerTable`], an optional IEEE 802.1AB [`LldpAdvertiser`], an optional
//! [`LldpNeighborTable`], an optional [`WolDetector`], an optional RFC 5227 [`AcdMonitor`], and
//! an optional IEEE 1588v2 [`PtpV2Client`] behind a single Ethernet II frame interface. It
//! synchronizes IPv4 address changes automatically, learns ARP neighbors passively, avoids
//! duplicate mDNS traffic, and exports [`NetStackDiagnostics`] snapshots without heap allocation,
//! floating-point math, 64-bit division, or `unsafe` code.

use crate::acd::{AcdMonitor, AcdRxEvent, AcdState, AcdStats};
use crate::acl::{AclStats, NetAclFilter};
use crate::arp_cache::{ArpNeighborCache, ArpNeighborEntry, DEFAULT_ARP_CACHE_MAX_ENTRIES};
use crate::auto_ip::{AutoIpManager, AutoIpMode};
use crate::diagnostics::NetStackDiagnostics;
use crate::frame::{ETHERNET_HEADER_LEN, EthernetHeader};
use crate::health::{
    LAN_HEALTH_BEACON_LEN, LAN_HEALTH_BEACON_MAGIC, LAN_SUBSYSTEM_ACD, LAN_SUBSYSTEM_ACL,
    LAN_SUBSYSTEM_ARP, LAN_SUBSYSTEM_AUTO_IP, LAN_SUBSYSTEM_BEACON_RX, LAN_SUBSYSTEM_BEACON_TX,
    LAN_SUBSYSTEM_HEALTH_PEERS, LAN_SUBSYSTEM_ICMP, LAN_SUBSYSTEM_IGMP, LAN_SUBSYSTEM_LLDP_RX,
    LAN_SUBSYSTEM_LLDP_TX, LAN_SUBSYSTEM_MDNS, LAN_SUBSYSTEM_PTP, LAN_SUBSYSTEM_SNTP,
    LAN_SUBSYSTEM_UDP_DIAG, LAN_SUBSYSTEM_WOL, LanHealthSnapshot, LanHealthVerdict,
    encode_lan_health_beacon,
};
use crate::health_peers::{
    LanHealthFleetSummary, LanHealthPeerTable, LanHealthPeerTableStats, write_lan_health_peers_json,
};
use crate::igmp::{IgmpRxEvent, IgmpStats, IgmpV2Client};
use crate::lan_discovery::{DiscoveryRxEvent, LanDiscoveryService};
use crate::link_local::{ArpPacket, ETHERTYPE_ARP};
use crate::lldp::{
    ETHERTYPE_LLDP, LldpAdvertiser, LldpNeighbor, LldpNeighborStats, LldpNeighborTable, LldpStats,
};
use crate::mdns::{MDNS_PORT, MdnsAnnouncePhase, MdnsServiceConfig};
use crate::mdns_peers::MdnsPeer;
use crate::ptp::{PtpClockSample, PtpRxEvent, PtpStats, PtpV2Client, is_ptp_candidate_frame};
use crate::responder::ResponderAction;
use crate::sntp_client::SntpClockSample;
use crate::udp_beacon::{BeaconRxStats, BeaconTxStats, UdpBroadcastBeacon, UdpBroadcastBeaconRx};
use crate::udp_diag::{
    LAN_FULL_HEALTH_ARP, LAN_FULL_HEALTH_BEACON, LAN_FULL_HEALTH_DHCP, LAN_FULL_HEALTH_IGMP,
    LAN_FULL_HEALTH_LINK, LAN_FULL_HEALTH_LLDP, LAN_FULL_HEALTH_MDNS, LAN_FULL_HEALTH_PEERS,
    LAN_FULL_HEALTH_SECURITY, LAN_FULL_HEALTH_TIME, LAN_FULL_HEALTH_UDP_DIAG,
    LanArpSummarySnapshot, LanBeaconSummarySnapshot, LanDhcpSummarySnapshot,
    LanFullSummarySnapshot, LanIgmpSummarySnapshot, LanIpModeCode, LanLldpSummarySnapshot,
    LanMdnsSummarySnapshot, LanSecuSummarySnapshot, LanStackCountersSnapshot,
    LanTimeSyncSummarySnapshot, UdpDiagContext, UdpDiagResponder, UdpDiagRxEvent, UdpDiagStats,
    ms_to_secs_u32,
};
use crate::wol::{ETHERTYPE_WOL, WolDetector, WolStats, WolTransport};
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
    /// Validated UDP beacon accepted by [`UdpBroadcastBeaconRx`], carrying validated payload
    /// bounds inside the incoming frame slice.
    ReceivedBeacon {
        /// Source IPv4 address.
        src_ip: Ipv4Addr,
        /// Source UDP port.
        src_port: u16,
        /// Destination UDP port.
        dst_port: u16,
        /// Byte offset of the UDP beacon payload within the incoming Ethernet frame.
        payload_offset: usize,
        /// Length in bytes of the UDP beacon payload.
        payload_len: usize,
    },
    /// Incoming Wake-on-LAN magic packet matched the installed [`WolDetector`].
    WakeOnLan {
        /// Source Ethernet MAC address of the wake sender.
        src_mac: MacAddr,
        /// Source IPv4 address when carried over UDP, or `None` for Layer 2 EtherType `0x0842`.
        src_ip: Option<Ipv4Addr>,
        /// Transport (`EtherType 0x0842` or `UDP`).
        transport: WolTransport,
    },
    /// RFC 5227 address conflict detected requiring retreat from `conflict_ip`.
    AddressConflict {
        /// Local IPv4 address claimed by another host on the link.
        conflict_ip: Ipv4Addr,
        /// Ethernet MAC address of the conflicting peer.
        peer_mac: MacAddr,
    },
    /// IEEE 1588v2 PTPv2 clock offset or path delay estimate updated by [`PtpV2Client`].
    PtpUpdated(PtpClockSample),
}

/// Zero-allocation `#![no_std]` LAN service stack uniting automatic IPv4 configuration, mDNS
/// service discovery, ARP neighbor caching, optional fail-closed ACL filtering, optional RFC 2236
/// IGMPv2 group management, optional UDP broadcast/multicast beacon TX/RX, optional peer health
/// beacon tracking, optional IEEE 802.1AB LLDP advertising and neighbor tracking, optional
/// Wake-on-LAN RX detection, optional RFC 5227 IPv4 Address Conflict Detection, and optional
/// IEEE 1588v2 PTPv2 clock synchronization.
///
/// [`AutoIpManager`] handles DHCPv4, RFC 3927 link-local fallback, ARP replies, ICMPv4 Echo,
/// optional SNTPv4, and application UDP forwarding. [`LanDiscoveryService`] is the sole owner of
/// mDNS announcements, goodbyes, browse queries, query replies, and peer caching so no duplicate
/// mDNS packets are emitted. [`ArpNeighborCache`] passively learns peer IPv4-to-MAC mappings from
/// incoming ARP traffic. When installed, [`NetAclFilter`] inspects every incoming Ethernet II
/// frame fail-closed before LLDP RX, IGMPv2, Wake-on-LAN RX, ACD, PTPv2, beacon RX, ARP caching,
/// discovery, or protocol dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LanServiceStack<
    'a,
    const MAX_PEERS: usize = DEFAULT_LAN_STACK_MAX_PEERS,
    const MAX_ARP: usize = DEFAULT_ARP_CACHE_MAX_ENTRIES,
> {
    auto_ip: AutoIpManager<'a>,
    discovery: LanDiscoveryService<'a, MAX_PEERS>,
    arp_cache: ArpNeighborCache<MAX_ARP>,
    acl: Option<NetAclFilter>,
    igmp: Option<IgmpV2Client>,
    beacon_tx: Option<UdpBroadcastBeacon>,
    beacon_rx: Option<UdpBroadcastBeaconRx>,
    health_peers: Option<LanHealthPeerTable>,
    lldp: Option<LldpAdvertiser>,
    lldp_neighbors: Option<LldpNeighborTable>,
    wol: Option<WolDetector>,
    acd: Option<AcdMonitor>,
    ptp: Option<PtpV2Client>,
    sntp_last_sync: Option<(SntpClockSample, u32)>,
    udp_diag: Option<UdpDiagResponder>,
    shutting_down: bool,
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
            acl: None,
            igmp: None,
            beacon_tx: None,
            beacon_rx: None,
            health_peers: None,
            lldp: None,
            lldp_neighbors: None,
            wol: None,
            acd: None,
            ptp: None,
            sntp_last_sync: None,
            udp_diag: None,
            shutting_down: false,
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

    /// Installs a fail-closed [`NetAclFilter`] evaluated on incoming Ethernet II frames before
    /// beacon RX, ARP caching, discovery, or protocol dispatch.
    pub const fn with_acl(mut self, acl: NetAclFilter) -> Self {
        self.acl = Some(acl);
        self
    }

    /// Replaces or clears the active [`NetAclFilter`].
    pub fn set_acl(&mut self, acl: Option<NetAclFilter>) {
        self.acl = acl;
    }

    /// Removes any active [`NetAclFilter`], restoring unfiltered frame pass-through.
    pub fn clear_acl(&mut self) {
        self.acl = None;
    }

    /// Installs an RFC 2236 [`IgmpV2Client`] evaluated on incoming Ethernet II frames after any
    /// active [`NetAclFilter`] and polled during [`Self::poll_tx`] before multicast beacons.
    pub const fn with_igmp(mut self, igmp: IgmpV2Client) -> Self {
        self.igmp = Some(igmp);
        self
    }

    /// Replaces or clears the active [`IgmpV2Client`].
    pub fn set_igmp(&mut self, igmp: Option<IgmpV2Client>) {
        self.igmp = igmp;
    }

    /// Removes any active [`IgmpV2Client`].
    pub fn clear_igmp(&mut self) {
        self.igmp = None;
    }

    /// Joins `group_ip` in the active [`IgmpV2Client`] at monotonic timestamp `now_ms`.
    ///
    /// Returns `Err(Status::NOT_SUPPORTED)` when no [`IgmpV2Client`] is installed,
    /// `Err(Status::INVALID_ARGUMENT)` when `group_ip` is not a joinable multicast group, or
    /// `Err(Status::NO_MEMORY)` when the group table is full.
    pub fn join_multicast_group(&mut self, group_ip: Ipv4Addr, now_ms: u64) -> Result<bool> {
        let Some(igmp) = self.igmp.as_mut() else {
            return Err(Status::NOT_SUPPORTED);
        };
        igmp.join_group(group_ip, now_ms as u32)
    }

    /// Leaves `group_ip` in the active [`IgmpV2Client`], queueing an IGMPv2 Leave Group message.
    ///
    /// Returns `false` when no [`IgmpV2Client`] is installed or `group_ip` was not joined.
    pub fn leave_multicast_group(&mut self, group_ip: Ipv4Addr) -> bool {
        match self.igmp.as_mut() {
            Some(igmp) => igmp.leave_group(group_ip),
            None => false,
        }
    }

    /// Installs a periodic [`UdpBroadcastBeacon`] emitter polled during [`Self::poll_tx`] once
    /// the link is up and an IPv4 address is active.
    pub const fn with_beacon_tx(mut self, beacon: UdpBroadcastBeacon) -> Self {
        self.beacon_tx = Some(beacon);
        self
    }

    /// Replaces or clears the periodic [`UdpBroadcastBeacon`] emitter.
    ///
    /// Synchronizes the active IPv4 address into `beacon` immediately when one is already held.
    pub fn set_beacon_tx(&mut self, mut beacon: Option<UdpBroadcastBeacon>) {
        if let (Some(tx), Some(ip)) = (beacon.as_mut(), self.auto_ip.active_ip()) {
            tx.set_source_ip(ip);
        }
        self.beacon_tx = beacon;
    }

    /// Removes any active [`UdpBroadcastBeacon`] emitter.
    pub fn clear_beacon_tx(&mut self) {
        self.beacon_tx = None;
    }

    /// Installs a [`UdpBroadcastBeaconRx`] receiver evaluated on incoming Ethernet II frames
    /// after any active [`NetAclFilter`].
    pub const fn with_beacon_rx(mut self, rx: UdpBroadcastBeaconRx) -> Self {
        self.beacon_rx = Some(rx);
        self
    }

    /// Replaces or clears the active [`UdpBroadcastBeaconRx`] receiver.
    pub fn set_beacon_rx(&mut self, rx: Option<UdpBroadcastBeaconRx>) {
        self.beacon_rx = rx;
    }

    /// Removes any active [`UdpBroadcastBeaconRx`] receiver.
    pub fn clear_beacon_rx(&mut self) {
        self.beacon_rx = None;
    }

    /// Installs a [`LanHealthPeerTable`] populated from incoming `"NLH1"` beacons accepted by
    /// [`UdpBroadcastBeaconRx`].
    pub const fn with_health_peers(mut self, table: LanHealthPeerTable) -> Self {
        self.health_peers = Some(table);
        self
    }

    /// Replaces or clears the active [`LanHealthPeerTable`].
    pub fn set_health_peers(&mut self, table: Option<LanHealthPeerTable>) {
        self.health_peers = table;
    }

    /// Removes any active [`LanHealthPeerTable`].
    pub fn clear_health_peers(&mut self) {
        self.health_peers = None;
    }

    /// Installs an IEEE 802.1AB [`LldpAdvertiser`] polled during [`Self::poll_tx`] whenever the
    /// link is up (both before and after IPv4 acquisition).
    pub const fn with_lldp(mut self, lldp: LldpAdvertiser) -> Self {
        self.lldp = Some(lldp);
        self
    }

    /// Replaces or clears the active [`LldpAdvertiser`].
    ///
    /// Synchronizes the active IPv4 address into `lldp` immediately when one is already held.
    pub fn set_lldp(&mut self, mut lldp: Option<LldpAdvertiser>) {
        if let (Some(adv), Some(ip)) = (lldp.as_mut(), self.auto_ip.active_ip()) {
            *adv = adv.with_mgmt_ipv4(Some(ip));
        }
        self.lldp = lldp;
    }

    /// Removes any active [`LldpAdvertiser`].
    pub fn clear_lldp(&mut self) {
        self.lldp = None;
    }

    /// Schedules an immediate LLDP advertisement at `now_ms` when an [`LldpAdvertiser`] is
    /// installed and enabled.
    pub fn trigger_lldp_refresh(&mut self, now_ms: u64) {
        if let Some(lldp) = self.lldp.as_mut() {
            lldp.trigger_refresh(now_ms as u32);
        }
    }

    /// Installs an IEEE 802.1AB [`LldpNeighborTable`] updated from incoming LLDP frames after
    /// any active [`NetAclFilter`].
    pub const fn with_lldp_neighbors(mut self, table: LldpNeighborTable) -> Self {
        self.lldp_neighbors = Some(table);
        self
    }

    /// Replaces or clears the active [`LldpNeighborTable`].
    pub fn set_lldp_neighbors(&mut self, table: Option<LldpNeighborTable>) {
        self.lldp_neighbors = table;
    }

    /// Removes any active [`LldpNeighborTable`].
    pub fn clear_lldp_neighbors(&mut self) {
        self.lldp_neighbors = None;
    }

    /// Installs a [`WolDetector`] evaluated on incoming Ethernet II frames after any active
    /// [`NetAclFilter`].
    pub const fn with_wol(mut self, wol: WolDetector) -> Self {
        self.wol = Some(wol);
        self
    }

    /// Replaces or clears the active [`WolDetector`].
    pub fn set_wol(&mut self, wol: Option<WolDetector>) {
        self.wol = wol;
    }

    /// Removes any active [`WolDetector`].
    pub fn clear_wol(&mut self) {
        self.wol = None;
    }

    /// Installs an RFC 5227 [`AcdMonitor`] evaluated on incoming ARP frames before ARP neighbor
    /// caching and polled during [`Self::poll_tx`] for probes and announcements.
    pub const fn with_acd(mut self, acd: AcdMonitor) -> Self {
        self.acd = Some(acd);
        self
    }

    /// Replaces or clears the active [`AcdMonitor`].
    ///
    /// Arms active conflict monitoring for the current IPv4 address immediately when one is
    /// already held and the monitor is not already tracking that address.
    pub fn set_acd(&mut self, mut acd: Option<AcdMonitor>) {
        if let (Some(monitor), Some(ip)) = (acd.as_mut(), self.auto_ip.active_ip())
            && monitor.candidate_ip() != Some(ip)
        {
            let _ = monitor.start_active(ip, 0);
        }
        self.acd = acd;
    }

    /// Removes any active [`AcdMonitor`].
    pub fn clear_acd(&mut self) {
        self.acd = None;
    }

    /// Installs an IEEE 1588v2 [`PtpV2Client`] evaluated on incoming Layer 2 (`0x88F7`) and IPv4
    /// UDP (`319`/`320`) frames after any active [`NetAclFilter`] and polled for `Delay_Req`
    /// transmissions during [`Self::poll_tx`] and [`Self::poll_ptp_tx`].
    pub const fn with_ptp(mut self, ptp: PtpV2Client) -> Self {
        self.ptp = Some(ptp);
        self
    }

    /// Replaces or clears the active [`PtpV2Client`].
    ///
    /// Synchronizes the current active IPv4 address into `ptp` immediately when installed.
    pub fn set_ptp(&mut self, mut ptp: Option<PtpV2Client>) {
        if let Some(client) = ptp.as_mut() {
            client.set_local_ip(self.auto_ip.active_ip());
        }
        self.ptp = ptp;
    }

    /// Removes any active [`PtpV2Client`].
    pub fn clear_ptp(&mut self) {
        self.ptp = None;
    }

    /// Records the latest validated SNTPv4 client sync sample and monotonic timestamp.
    pub fn record_sntp_sync(&mut self, sample: SntpClockSample, now_ms: u64) {
        self.sntp_last_sync = Some((sample, now_ms as u32));
    }

    /// Clears the recorded SNTPv4 client sync sample.
    pub fn clear_sntp_sync(&mut self) {
        self.sntp_last_sync = None;
    }

    /// Returns the most recent recorded SNTPv4 client sync sample and its monotonic timestamp.
    pub const fn last_sntp_sync(&self) -> Option<(SntpClockSample, u32)> {
        self.sntp_last_sync
    }

    /// Installs a [`UdpDiagResponder`] evaluated on incoming Ethernet II frames after any active
    /// [`NetAclFilter`] and beacon receiver when an active IPv4 address is held.
    pub const fn with_udp_diag(mut self, diag: UdpDiagResponder) -> Self {
        self.udp_diag = Some(diag);
        self
    }

    /// Replaces or clears the active [`UdpDiagResponder`].
    pub fn set_udp_diag(&mut self, diag: Option<UdpDiagResponder>) {
        self.udp_diag = diag;
    }

    /// Removes any active [`UdpDiagResponder`].
    pub fn clear_udp_diag(&mut self) {
        self.udp_diag = None;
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
    ///   peers, clears the beacon TX source IPv4 address, clears [`LanHealthPeerTable`], clears
    ///   LLDP management IPv4 state and neighbors, and queues an RFC 6762 §10.1 `TTL = 0` mDNS
    ///   goodbye when an address was previously announced.
    /// - `false -> true`: starts DHCPv4 discovery and schedules an immediate LLDP advertisement at
    ///   `now_ms`.
    /// - `true -> true`: idempotent no-op.
    pub fn set_link_up(&mut self, link_up: bool, now_ms: u64) {
        if !link_up {
            self.auto_ip.set_link_up(false, now_ms);
            self.arp_cache.clear();
            self.discovery.on_link_down(now_ms);
            if let Some(beacon) = self.beacon_tx.as_mut() {
                beacon.set_source_ip(Ipv4Addr::UNSPECIFIED);
            }
            if let Some(table) = self.health_peers.as_mut() {
                table.clear();
            }
            if let Some(lldp) = self.lldp.as_mut() {
                lldp.on_link_down();
            }
            if let Some(table) = self.lldp_neighbors.as_mut() {
                table.clear();
            }
            if let Some(acd) = self.acd.as_mut() {
                acd.reset();
            }
            if let Some(ptp) = self.ptp.as_mut() {
                ptp.reset();
                ptp.set_local_ip(None);
            }
            self.sntp_last_sync = None;
            self.shutting_down = false;
            return;
        }
        if self.auto_ip.is_link_up() {
            return;
        }
        self.shutting_down = false;
        self.auto_ip.set_link_up(true, now_ms);
        if let Some(lldp) = self.lldp.as_mut() {
            lldp.on_link_up(now_ms as u32);
        }
        self.sync_active_ip(now_ms);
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
                self.sync_active_ip(now_ms);
                Ok(len)
            }
            None => Err(Status::BUFFER_TOO_SMALL),
        }
    }

    /// Initiates graceful mDNS and LLDP shutdown at monotonic timestamp `now_ms`.
    ///
    /// Stops answering mDNS queries and issuing browse queries while queueing a `TTL = 0` mDNS
    /// goodbye frame and (when an enabled [`LldpAdvertiser`] is installed) a `TTL = 0` LLDP
    /// shutdown frame for [`Self::poll_tx`] to drain.
    pub fn shutdown(&mut self, now_ms: u64) {
        self.shutting_down = true;
        self.discovery.shutdown(now_ms);
        if let Some(lldp) = self.lldp.as_mut()
            && lldp.is_enabled()
        {
            lldp.schedule_shutdown();
        }
    }

    /// Resets mDNS browse query backoff so a `PTR` query fires on the next [`Self::poll_tx`] call
    /// when a valid IPv4 address is active.
    pub fn trigger_browse_refresh(&mut self, now_ms: u64) {
        self.discovery.trigger_browse_refresh(now_ms);
    }

    /// Processes an untrusted incoming Ethernet II frame and writes any immediate L2 reply into
    /// `out`.
    ///
    /// Returns [`LanStackAction::None`] silently while the link is down. When an optional
    /// [`NetAclFilter`] is installed, inspects the raw Ethernet II frame fail-closed before
    /// beacon RX, ARP neighbor learning, discovery, or protocol parsing; denied frames return
    /// [`LanStackAction::None`] without touching caches or protocol state. When an optional
    /// [`UdpBroadcastBeaconRx`] is installed and accepts the frame, ingests remote `"NLH1"` health
    /// beacons into any installed [`LanHealthPeerTable`] (ignoring self-originated frames) and
    /// returns [`LanStackAction::ReceivedBeacon`]. Otherwise passively learns peer IPv4-to-MAC
    /// mappings from incoming ARP frames, dispatches DHCPv4, ARP, ICMPv4 Echo, optional SNTPv4,
    /// and application UDP traffic through [`AutoIpManager`], synchronizes any IPv4 address change
    /// to [`LanDiscoveryService`] and [`UdpBroadcastBeacon`], and routes mDNS queries and
    /// responses to [`LanDiscoveryService`] without forwarding port 5353 traffic to the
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

        if let Some(acl) = self.acl.as_mut()
            && !acl.is_allowed(frame)
        {
            return LanStackAction::None;
        }

        if let Some(table) = self.lldp_neighbors.as_mut()
            && frame.len() >= ETHERNET_HEADER_LEN
            && u16::from_be_bytes([frame[12], frame[13]]) == ETHERTYPE_LLDP
        {
            let _ = table.handle_ethernet_frame(frame, Some(self.auto_ip.mac()), now_ms as u32);
            return LanStackAction::None;
        }

        if let Some(igmp) = self.igmp.as_mut() {
            let active_ip = self.auto_ip.active_ip();
            if !matches!(
                igmp.handle_ethernet_frame(frame, active_ip, now_ms as u32),
                IgmpRxEvent::Ignored
            ) {
                return LanStackAction::None;
            }
        }

        if let Some(wol) = self.wol.as_mut() {
            let prev_stats = wol.stats();
            if let Some(pkt) = wol.handle_ethernet_frame(frame) {
                return LanStackAction::WakeOnLan {
                    src_mac: pkt.src_mac,
                    src_ip: pkt.src_ip,
                    transport: pkt.transport,
                };
            }
            if frame.len() >= ETHERNET_HEADER_LEN
                && u16::from_be_bytes([frame[12], frame[13]]) == ETHERTYPE_WOL
            {
                return LanStackAction::None;
            }
            let after_stats = wol.stats();
            if after_stats.rejected_target_mismatch != prev_stats.rejected_target_mismatch
                || after_stats.rejected_bad_password != prev_stats.rejected_bad_password
                || after_stats.rejected_malformed != prev_stats.rejected_malformed
            {
                return LanStackAction::None;
            }
        }

        if let Some(acd) = self.acd.as_mut() {
            match acd.handle_ethernet_frame(frame, now_ms as u32, out) {
                Ok(AcdRxEvent::Defend(len)) => return LanStackAction::SendFrame(len),
                Ok(AcdRxEvent::Retreat {
                    conflict_ip,
                    peer_mac,
                }) => {
                    return LanStackAction::AddressConflict {
                        conflict_ip,
                        peer_mac,
                    };
                }
                Ok(AcdRxEvent::DefenseSuppressed) => return LanStackAction::None,
                Ok(AcdRxEvent::Ignored) | Err(_) => {}
            }
        }

        if let Some(ptp) = self.ptp.as_mut()
            && is_ptp_candidate_frame(frame)
        {
            return match ptp.handle_ethernet_frame(
                frame,
                now_ms as u32,
                now_unix_us.saturating_mul(1_000),
            ) {
                Ok(PtpRxEvent::ClockUpdated(sample)) => LanStackAction::PtpUpdated(sample),
                Ok(PtpRxEvent::Ignored) | Err(_) => LanStackAction::None,
            };
        }

        if let Some(rx) = self.beacon_rx.as_mut() {
            let prev_rejected_magic = rx.stats().rejected_magic;
            if let Some(beacon) = rx.ingest_ethernet_frame(frame, now_ms as u32) {
                if let Some(table) = self.health_peers.as_mut()
                    && beacon.src_mac != self.auto_ip.mac()
                    && beacon.payload.len() >= LAN_HEALTH_BEACON_MAGIC.len()
                    && beacon.payload[..LAN_HEALTH_BEACON_MAGIC.len()] == LAN_HEALTH_BEACON_MAGIC
                {
                    let _ = table.ingest_received_beacon(&beacon, now_ms as u32);
                }
                return LanStackAction::ReceivedBeacon {
                    src_ip: beacon.src_ip,
                    src_port: beacon.src_port,
                    dst_port: beacon.dst_port,
                    payload_offset: beacon.payload_offset,
                    payload_len: beacon.payload.len(),
                };
            }
            // A frame matching the beacon port and L2/L3 destination filter that failed the
            // 4-byte magic prefix is a rejected beacon and must not leak to ForwardUdp.
            if rx.stats().rejected_magic != prev_rejected_magic {
                return LanStackAction::None;
            }
        }

        if let Some(local_ip) = self.auto_ip.active_ip()
            && self
                .udp_diag
                .as_ref()
                .is_some_and(|diag| diag.is_candidate_frame(frame))
        {
            let health = self.health_snapshot(now_ms);
            let fleet = self
                .health_peers
                .as_ref()
                .map(|table| table.fleet_summary(now_ms as u32));
            let counters = self.stack_counters_snapshot(now_ms);
            let lldp_sum = self.lldp_summary_snapshot(now_ms);
            let time_sync = self.time_sync_summary_snapshot(now_ms);
            let mdns_sum = self.mdns_summary_snapshot(now_ms);
            let arp_sum = self.arp_summary_snapshot(now_ms);
            let igmp_sum = self.igmp_summary_snapshot(now_ms);
            let secu_sum = self.secu_summary_snapshot(now_ms);
            let beac_sum = self.beacon_summary_snapshot(now_ms);
            let dhcp_sum = self.dhcp_summary_snapshot(now_ms);
            let full_sum = self.full_summary_snapshot(now_ms);
            let local_mac = self.auto_ip.mac();
            let mut ctx = UdpDiagContext::new(&health)
                .with_counters(&counters)
                .with_lldp(&lldp_sum)
                .with_time_sync(&time_sync)
                .with_mdns(&mdns_sum)
                .with_arp(&arp_sum)
                .with_igmp(&igmp_sum)
                .with_secu(&secu_sum)
                .with_beacon(&beac_sum)
                .with_dhcp(&dhcp_sum)
                .with_full_summary(&full_sum);
            if let Some(f) = fleet.as_ref() {
                ctx = ctx.with_fleet(f);
            }
            if let Some(diag) = self.udp_diag.as_mut() {
                match diag.handle_ethernet_frame_with_diag_context(
                    frame,
                    local_mac,
                    local_ip,
                    now_ms as u32,
                    &ctx,
                    out,
                ) {
                    Ok(
                        UdpDiagRxEvent::PingReply(len)
                        | UdpDiagRxEvent::HealthReply(len)
                        | UdpDiagRxEvent::PeerReply(len)
                        | UdpDiagRxEvent::StatReply(len)
                        | UdpDiagRxEvent::LldpReply(len)
                        | UdpDiagRxEvent::TimeReply(len)
                        | UdpDiagRxEvent::MdnsReply(len)
                        | UdpDiagRxEvent::ArpsReply(len)
                        | UdpDiagRxEvent::IgmpReply(len)
                        | UdpDiagRxEvent::SecuReply(len)
                        | UdpDiagRxEvent::BeacReply(len)
                        | UdpDiagRxEvent::DhcpReply(len)
                        | UdpDiagRxEvent::SummReply(len),
                    ) => {
                        return LanStackAction::SendFrame(len);
                    }
                    Ok(UdpDiagRxEvent::UnknownCommand | UdpDiagRxEvent::Malformed) | Err(_) => {
                        return LanStackAction::None;
                    }
                    Ok(UdpDiagRxEvent::Ignored) => {}
                }
            }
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
        self.sync_active_ip(now_ms);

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

    /// Prunes expired ARP neighbors, discovery peers, and health peers, advances protocol timers,
    /// and encodes the next due L2 Ethernet II frame into `out`.
    ///
    /// Transmission priority:
    /// 1. Pending RFC 6762 §10.1 `TTL = 0` mDNS goodbye frame (drained even when link is down) and
    ///    pending IEEE 802.1AB `TTL = 0` LLDP shutdown frame (when link is up).
    /// 2. [`AutoIpManager`] DHCPv4 and RFC 3927 link-local ARP frames, followed by optional
    ///    RFC 5227 [`AcdMonitor`] ARP probes and announcements (when link is up).
    /// 3. [`LanDiscoveryService`] mDNS startup announcements, steady refreshes, and `PTR` browse
    ///    queries (when link is up and an active IPv4 address is held).
    /// 4. Optional [`IgmpV2Client`] Leave Group and Membership Report frames (when link is up and
    ///    an active IPv4 address is held), emitted before multicast beacons.
    /// 5. Optional [`PtpV2Client`] `Delay_Req` frames (Layer 2 or UDPv4 once an IPv4 address is
    ///    active).
    /// 6. Optional [`UdpBroadcastBeacon`] periodic beacon frames (when link is up and an active
    ///    IPv4 address is held).
    /// 7. Optional [`LldpAdvertiser`] periodic and IP-refresh Layer 2 advertisements (when link is
    ///    up, both before and after IPv4 acquisition).
    ///
    /// Returns `Ok(Some(len))` when a frame was written into `out`, `Ok(None)` when idle, or
    /// `Err(Status::BUFFER_TOO_SMALL)` when a due frame does not fit in `out`.
    pub fn poll_tx(&mut self, now_ms: u64, out: &mut [u8]) -> Result<Option<usize>> {
        self.arp_cache.prune_expired(now_ms as u32);
        self.discovery.peers_mut().prune_expired(now_ms);
        if let Some(table) = self.health_peers.as_mut() {
            table.prune(now_ms as u32);
        }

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

        // Priority 1b: Drain queued IEEE 802.1AB TTL=0 LLDP shutdown frame immediately while link
        // is up.
        if let Some(lldp) = self.lldp.as_mut()
            && lldp.is_shutdown_pending()
            && let Some(len) = lldp.poll_tx(now_ms as u32, out)?
        {
            return Ok(Some(len));
        }

        // Priority 2: DHCPv4 and RFC 3927 link-local ARP protocol frames.
        let auto_tx = self.auto_ip.poll_tx(now_ms, out);
        self.sync_active_ip(now_ms);
        if let Some(len) = auto_tx {
            return Ok(Some(len));
        }
        if now_ms < u64::MAX && self.auto_ip.next_action_ms() <= now_ms {
            return Err(Status::BUFFER_TOO_SMALL);
        }

        // Priority 2b: Optional RFC 5227 ACD probes and announcements.
        if let Some(acd) = self.acd.as_mut()
            && let Some(len) = acd.poll_tx(now_ms as u32, out)?
        {
            return Ok(Some(len));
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

        // Priority 4: Optional IGMPv2 Leave Group and Membership Report frames before multicast
        // UDP beacons so switches learn group memberships first.
        if let Some(ip) = self.auto_ip.active_ip()
            && let Some(igmp) = self.igmp.as_mut()
            && let Some(len) = igmp.poll_tx(self.auto_ip.mac(), ip, now_ms as u32, out)?
        {
            return Ok(Some(len));
        }

        // Priority 5: Optional IEEE 1588v2 PTPv2 Delay_Req frames (Layer 2 or UDPv4 once IPv4 is
        // active).
        if let Some(ptp) = self.ptp.as_mut()
            && let Some(len) = ptp.poll_tx(now_ms as u32, now_ms.saturating_mul(1_000_000), out)?
        {
            return Ok(Some(len));
        }

        // Priority 6: Optional periodic UDP broadcast/multicast beacon once an IPv4 address is
        // active.
        if self.auto_ip.active_ip().is_some()
            && let Some(beacon) = self.beacon_tx.as_mut()
            && let Some(len) = beacon.poll_tx(now_ms as u32, out)?
        {
            return Ok(Some(len));
        }

        // Priority 7: Optional Layer 2 LLDP advertisements (active both before and after IPv4
        // acquisition).
        if let Some(lldp) = self.lldp.as_mut()
            && let Some(len) = lldp.poll_tx(now_ms as u32, out)?
        {
            return Ok(Some(len));
        }

        Ok(None)
    }

    /// Polls only the installed [`PtpV2Client`] for a due `Delay_Req` frame using a
    /// caller-supplied nanosecond transmit timestamp `tx_ts_ns`.
    ///
    /// Returns `Ok(None)` when the link is down, no [`PtpV2Client`] is installed, or no
    /// `Delay_Req` is due.
    pub fn poll_ptp_tx(
        &mut self,
        now_ms: u64,
        tx_ts_ns: u64,
        out: &mut [u8],
    ) -> Result<Option<usize>> {
        if !self.auto_ip.is_link_up() {
            return Ok(None);
        }
        let Some(ptp) = self.ptp.as_mut() else {
            return Ok(None);
        };
        ptp.poll_tx(now_ms as u32, tx_ts_ns, out)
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
        let igmp_next = match (self.auto_ip.active_ip(), self.igmp.as_ref()) {
            (Some(_), Some(igmp)) => match igmp.next_action_ms() {
                Some(due) => due as u64,
                None => u64::MAX,
            },
            _ => u64::MAX,
        };
        let beacon_next = match (self.auto_ip.active_ip(), self.beacon_tx.as_ref()) {
            (Some(_), Some(beacon)) if beacon.is_enabled() && beacon.has_payload() => {
                match beacon.next_due_ms() {
                    Some(due) => due as u64,
                    None => 0,
                }
            }
            _ => u64::MAX,
        };
        let lldp_next = match self.lldp.as_ref() {
            Some(lldp) => match lldp.next_action_ms() {
                Some(due) => due as u64,
                None => u64::MAX,
            },
            None => u64::MAX,
        };
        let acd_next = match self.acd.as_ref() {
            Some(acd) => match acd.next_action_ms() {
                Some(due) => due as u64,
                None => u64::MAX,
            },
            None => u64::MAX,
        };
        let ptp_next = match self.ptp.as_ref() {
            Some(ptp) => match ptp.next_action_ms() {
                Some(due) => due as u64,
                None => u64::MAX,
            },
            None => u64::MAX,
        };
        earliest_ms(
            earliest_ms(
                earliest_ms(self.auto_ip.next_action_ms(), acd_next),
                self.discovery.next_action_ms(),
            ),
            earliest_ms(
                earliest_ms(igmp_next, ptp_next),
                earliest_ms(beacon_next, lldp_next),
            ),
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

    /// Aggregates live state, counters, neighbor/peer gauges, and PTP lock telemetry from all
    /// active L2/L3/L4 subsystems into a deterministic [`LanHealthSnapshot`] at `now_ms` without
    /// mutating stack state or allocating on the heap.
    pub fn health_snapshot(&self, now_ms: u64) -> LanHealthSnapshot {
        let now_ms_u32 = now_ms as u32;

        let mut active_subsystems =
            LAN_SUBSYSTEM_AUTO_IP | LAN_SUBSYSTEM_ARP | LAN_SUBSYSTEM_ICMP | LAN_SUBSYSTEM_MDNS;
        if self.auto_ip.is_sntp_enabled() {
            active_subsystems |= LAN_SUBSYSTEM_SNTP;
        }
        if self.ptp.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_PTP;
        }
        if self.igmp.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_IGMP;
        }
        if self.lldp.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_LLDP_TX;
        }
        if self.lldp_neighbors.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_LLDP_RX;
        }
        if self.acd.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_ACD;
        }
        if self.acl.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_ACL;
        }
        if self.beacon_tx.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_BEACON_TX;
        }
        if self.beacon_rx.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_BEACON_RX;
        }
        if self.wol.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_WOL;
        }
        if self.health_peers.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_HEALTH_PEERS;
        }
        if self.udp_diag.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_UDP_DIAG;
        }

        let arp_neighbors =
            u16::try_from(self.arp_cache.active_len(now_ms_u32)).unwrap_or(u16::MAX);
        let mdns_peers = u16::try_from(self.discovery.peers().len(now_ms)).unwrap_or(u16::MAX);
        let lldp_neighbors = self.lldp_neighbors.as_ref().map_or(0, |table| {
            u16::try_from(table.len(now_ms_u32)).unwrap_or(u16::MAX)
        });
        let igmp_groups = self.igmp.as_ref().map_or(0, |igmp| {
            u16::try_from(igmp.group_count()).unwrap_or(u16::MAX)
        });

        let acd_state = self.acd.as_ref().map(AcdMonitor::state);
        let acd_stats = self.acd_stats();
        let acl_stats = self.acl_stats();
        let ptp_stats = self.ptp_stats();
        let igmp_stats = self.igmp_stats();
        let lldp_rx_stats = self.lldp_neighbor_stats();
        let beacon_tx_stats = self.beacon_tx_stats();
        let beacon_rx_stats = self.beacon_rx_stats();
        let health_peer_stats = self.health_peer_stats();
        let wol_stats = self.wol_stats();
        let udp_diag_stats = self.udp_diag_stats();
        let resp_stats = self.auto_ip.responder_stats();

        let malformed_frames = acl_stats
            .denied_malformed
            .saturating_add(ptp_stats.malformed_frames)
            .saturating_add(igmp_stats.rejected_malformed)
            .saturating_add(lldp_rx_stats.frames_rejected)
            .saturating_add(beacon_rx_stats.rejected_malformed)
            .saturating_add(health_peer_stats.malformed_beacons)
            .saturating_add(wol_stats.rejected_malformed)
            .saturating_add(udp_diag_stats.malformed_requests)
            .saturating_add(resp_stats.malformed_frames);

        let (ptp_locked, ptp_offset_ns, ptp_mean_path_delay_ns, ptp_smoothed_offset_ns) =
            match &self.ptp {
                Some(ptp) => {
                    let locked = ptp.is_locked(now_ms_u32);
                    match ptp.last_sample() {
                        Some(sample) => (
                            locked,
                            Some(sample.offset_ns),
                            Some(sample.mean_path_delay_ns),
                            Some(sample.smoothed_offset_ns),
                        ),
                        None => (locked, None, None, None),
                    }
                }
                None => (false, None, None, None),
            };

        let mut snap = LanHealthSnapshot {
            captured_ms: now_ms,
            verdict: LanHealthVerdict::Faulted,
            active_subsystems,
            link_up: self.auto_ip.is_link_up(),
            shutting_down: self.shutting_down,
            active_ip: self.auto_ip.active_ip(),
            auto_ip_mode: self.auto_ip.mode(),
            arp_neighbors,
            mdns_peers,
            lldp_neighbors,
            igmp_groups,
            acd_state,
            acd_conflicts: acd_stats.conflicts_detected,
            acd_retreats: acd_stats.retreats,
            acl_denied: acl_stats.total_denied(),
            malformed_frames,
            arp_replies_sent: resp_stats.arp_replies_sent,
            icmp_echo_replies_sent: resp_stats.icmp_echo_replies_sent,
            sntp_replies_sent: resp_stats.sntp_replies_sent,
            beacon_tx_frames: beacon_tx_stats.frames_sent,
            beacon_rx_accepted: beacon_rx_stats.frames_accepted,
            wol_wakes_matched: wol_stats.wakes_matched,
            ptp_locked,
            ptp_offset_ns,
            ptp_mean_path_delay_ns,
            ptp_smoothed_offset_ns,
            ptp_clock_updates: ptp_stats.clock_updates,
        };
        snap.verdict = snap.classify_verdict();
        snap
    }

    /// Captures all live protocol counters and active peer gauges across [`LanServiceStack`] into
    /// a deterministic [`LanStackCountersSnapshot`] at `now_ms` without mutating stack state or
    /// allocating on the heap.
    pub fn stack_counters_snapshot(&self, now_ms: u64) -> LanStackCountersSnapshot {
        let now_ms_u32 = now_ms as u32;

        let mut active_subsystems =
            LAN_SUBSYSTEM_AUTO_IP | LAN_SUBSYSTEM_ARP | LAN_SUBSYSTEM_ICMP | LAN_SUBSYSTEM_MDNS;
        if self.auto_ip.is_sntp_enabled() {
            active_subsystems |= LAN_SUBSYSTEM_SNTP;
        }
        if self.ptp.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_PTP;
        }
        if self.igmp.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_IGMP;
        }
        if self.lldp.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_LLDP_TX;
        }
        if self.lldp_neighbors.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_LLDP_RX;
        }
        if self.acd.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_ACD;
        }
        if self.acl.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_ACL;
        }
        if self.beacon_tx.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_BEACON_TX;
        }
        if self.beacon_rx.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_BEACON_RX;
        }
        if self.wol.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_WOL;
        }
        if self.health_peers.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_HEALTH_PEERS;
        }
        if self.udp_diag.is_some() {
            active_subsystems |= LAN_SUBSYSTEM_UDP_DIAG;
        }

        let resp_stats = self.auto_ip.responder_stats();
        let acd_stats = self.acd_stats();
        let acl_stats = self.acl_stats();
        let ptp_stats = self.ptp_stats();
        let igmp_stats = self.igmp_stats();
        let lldp_tx_stats = self.lldp_stats();
        let lldp_rx_stats = self.lldp_neighbor_stats();
        let beacon_tx_stats = self.beacon_tx_stats();
        let beacon_rx_stats = self.beacon_rx_stats();
        let health_peer_stats = self.health_peer_stats();
        let wol_stats = self.wol_stats();
        let udp_diag_stats = self.udp_diag_stats();

        let malformed_frames = acl_stats
            .denied_malformed
            .saturating_add(ptp_stats.malformed_frames)
            .saturating_add(igmp_stats.rejected_malformed)
            .saturating_add(lldp_rx_stats.frames_rejected)
            .saturating_add(beacon_rx_stats.rejected_malformed)
            .saturating_add(health_peer_stats.malformed_beacons)
            .saturating_add(wol_stats.rejected_malformed)
            .saturating_add(udp_diag_stats.malformed_requests)
            .saturating_add(resp_stats.malformed_frames);

        LanStackCountersSnapshot {
            active_subsystems,
            now_ms: now_ms_u32,
            link_flaps: self.auto_ip.flap_stats().flap_count(),
            arp_replies_sent: resp_stats.arp_replies_sent,
            icmp_echo_replies_sent: resp_stats.icmp_echo_replies_sent,
            sntp_replies_sent: resp_stats.sntp_replies_sent,
            mdns_active_peers: u32::try_from(self.discovery.peers().len(now_ms))
                .unwrap_or(u32::MAX),
            arp_active_neighbors: u32::try_from(self.arp_cache.active_len(now_ms_u32))
                .unwrap_or(u32::MAX),
            igmp_frames_sent: igmp_stats
                .reports_sent
                .saturating_add(igmp_stats.leaves_sent),
            lldp_frames_sent: lldp_tx_stats.frames_sent,
            lldp_frames_accepted: lldp_rx_stats.frames_accepted,
            wol_wakes_matched: wol_stats.wakes_matched,
            acd_conflicts_detected: acd_stats.conflicts_detected,
            ptp_clock_updates: ptp_stats.clock_updates,
            beacon_tx_frames: beacon_tx_stats.frames_sent,
            beacon_rx_accepted: beacon_rx_stats.frames_accepted,
            acl_inspected: acl_stats.inspected,
            acl_denied: acl_stats.total_denied(),
            diag_replies_sent: udp_diag_stats.total_replies_sent(),
            malformed_frames,
        }
    }

    /// Captures a deterministic [`LanLldpSummarySnapshot`] from the installed
    /// [`LldpNeighborTable`] at `now_ms`, or returns a zeroed summary with
    /// `table_enabled == false` when no neighbor table is installed.
    pub fn lldp_summary_snapshot(&self, now_ms: u64) -> LanLldpSummarySnapshot {
        let now_ms_u32 = now_ms as u32;
        match &self.lldp_neighbors {
            Some(table) => LanLldpSummarySnapshot::from_table(table, now_ms_u32),
            None => LanLldpSummarySnapshot {
                now_ms: now_ms_u32,
                ..LanLldpSummarySnapshot::zero()
            },
        }
    }

    /// Captures a deterministic [`LanTimeSyncSummarySnapshot`] from the installed
    /// [`PtpV2Client`], SNTPv4 server configuration, and recorded SNTPv4 client sync sample at
    /// `now_ms`.
    pub fn time_sync_summary_snapshot(&self, now_ms: u64) -> LanTimeSyncSummarySnapshot {
        let sntp_sample = self
            .sntp_last_sync
            .as_ref()
            .map(|(sample, sync_ms)| (sample, *sync_ms));
        LanTimeSyncSummarySnapshot::from_sources(
            self.ptp.as_ref(),
            0,
            self.auto_ip.responder().sntp_stratum,
            sntp_sample,
            self.auto_ip.responder_stats().sntp_replies_sent,
            now_ms as u32,
        )
    }

    /// Captures a deterministic [`LanMdnsSummarySnapshot`] from the embedded mDNS peer cache at
    /// `now_ms`.
    pub fn mdns_summary_snapshot(&self, now_ms: u64) -> LanMdnsSummarySnapshot {
        LanMdnsSummarySnapshot::from_cache(self.discovery.peers(), now_ms)
    }

    /// Captures a deterministic [`LanArpSummarySnapshot`] from the embedded ARP neighbor cache at
    /// `now_ms`.
    pub fn arp_summary_snapshot(&self, now_ms: u64) -> LanArpSummarySnapshot {
        LanArpSummarySnapshot::from_cache(&self.arp_cache, now_ms as u32)
    }

    /// Captures a deterministic [`LanIgmpSummarySnapshot`] from the installed [`IgmpV2Client`] at
    /// `now_ms`, or returns a zeroed summary with `client_enabled == false` when no IGMPv2 client
    /// is installed.
    pub fn igmp_summary_snapshot(&self, now_ms: u64) -> LanIgmpSummarySnapshot {
        let now_ms_u32 = now_ms as u32;
        match &self.igmp {
            Some(igmp) => LanIgmpSummarySnapshot::from_client(igmp, now_ms_u32),
            None => LanIgmpSummarySnapshot {
                now_ms: now_ms_u32,
                ..LanIgmpSummarySnapshot::zero()
            },
        }
    }

    /// Captures a deterministic [`LanSecuSummarySnapshot`] from the installed Wake-on-LAN
    /// detector, RFC 5227 ACD monitor, and fail-closed ACL filter at `now_ms`.
    pub fn secu_summary_snapshot(&self, now_ms: u64) -> LanSecuSummarySnapshot {
        LanSecuSummarySnapshot::from_sources(
            self.wol.as_ref(),
            self.acd.as_ref(),
            self.acl.as_ref(),
            now_ms as u32,
        )
    }

    /// Captures a deterministic [`LanBeaconSummarySnapshot`] from the installed
    /// [`UdpBroadcastBeacon`] and [`UdpBroadcastBeaconRx`] endpoints at `now_ms`.
    pub fn beacon_summary_snapshot(&self, now_ms: u64) -> LanBeaconSummarySnapshot {
        LanBeaconSummarySnapshot::from_endpoints(
            self.beacon_tx.as_ref(),
            self.beacon_rx.as_ref(),
            now_ms as u32,
        )
    }

    /// Captures a deterministic [`LanDhcpSummarySnapshot`] from the embedded [`AutoIpManager`]
    /// and DHCPv4 client at `now_ms`.
    pub fn dhcp_summary_snapshot(&self, now_ms: u64) -> LanDhcpSummarySnapshot {
        LanDhcpSummarySnapshot::from_auto_ip(&self.auto_ip, now_ms)
    }

    /// Captures a deterministic [`LanFullSummarySnapshot`] aggregating verdict, IPv4 mode,
    /// per-subsystem health bitmask, uptime, peer/neighbor gauges, and drop/error counters at
    /// `now_ms` without allocating.
    pub fn full_summary_snapshot(&self, now_ms: u64) -> LanFullSummarySnapshot {
        let health = self.health_snapshot(now_ms);
        let flap_stats = self.auto_ip.flap_stats();
        let fleet = self.health_fleet_summary(now_ms);
        let beacon_tx_stats = self.beacon_tx_stats();
        let beacon_rx_stats = self.beacon_rx_stats();
        let wol_stats = self.wol_stats();
        let acd_stats = self.acd_stats();
        let acl_stats = self.acl_stats();
        let udp_diag_stats = self.udp_diag_stats();

        let acd_conflicted = matches!(health.acd_state, Some(AcdState::Conflicted { .. }));
        let active_ip = if health.link_up {
            health.active_ip.filter(|ip| !ip.is_unspecified())
        } else {
            None
        };
        let ip_mode = if health.link_up {
            LanIpModeCode::from_auto_ip_mode(health.auto_ip_mode)
        } else {
            LanIpModeCode::LinkDown
        };

        let mut subsystem_health_mask = 0u32;
        if health.link_up {
            subsystem_health_mask |= LAN_FULL_HEALTH_LINK;
            subsystem_health_mask |= LAN_FULL_HEALTH_ARP;
        }
        if active_ip.is_some() {
            subsystem_health_mask |= LAN_FULL_HEALTH_DHCP;
        }
        if self.health_peers.is_some() && fleet.faulted_peers == 0 {
            subsystem_health_mask |= LAN_FULL_HEALTH_PEERS;
        }
        if health.ptp_locked || self.sntp_last_sync.is_some() || self.auto_ip.is_sntp_enabled() {
            subsystem_health_mask |= LAN_FULL_HEALTH_TIME;
        }
        if health.link_up && !health.shutting_down {
            subsystem_health_mask |= LAN_FULL_HEALTH_MDNS;
        }
        if self.igmp.is_some() {
            subsystem_health_mask |= LAN_FULL_HEALTH_IGMP;
        }
        if (self.wol.is_some() || self.acd.is_some() || self.acl.is_some()) && !acd_conflicted {
            subsystem_health_mask |= LAN_FULL_HEALTH_SECURITY;
        }
        if self.beacon_tx.is_some() || self.beacon_rx.is_some() {
            subsystem_health_mask |= LAN_FULL_HEALTH_BEACON;
        }
        if self.lldp.is_some() || self.lldp_neighbors.is_some() {
            subsystem_health_mask |= LAN_FULL_HEALTH_LLDP;
        }
        if self.udp_diag.is_some() {
            subsystem_health_mask |= LAN_FULL_HEALTH_UDP_DIAG;
        }

        let acl_denied = acl_stats.total_denied();
        let rx_error_or_drop_count = acl_denied
            .saturating_add(health.malformed_frames)
            .saturating_add(beacon_rx_stats.rejected_magic)
            .saturating_add(wol_stats.rejected_bad_password);
        let tx_drop_or_error_count = beacon_tx_stats
            .skipped_not_ready
            .saturating_add(beacon_tx_stats.buffer_too_small)
            .saturating_add(acd_stats.retreats);
        let uptime_secs = ms_to_secs_u32(flap_stats.total_uptime_ms(now_ms));
        let link_flaps = u16::try_from(flap_stats.flap_count()).unwrap_or(u16::MAX);

        LanFullSummarySnapshot {
            verdict: health.verdict,
            ip_mode,
            link_up: health.link_up,
            shutting_down: health.shutting_down,
            ptp_locked: health.ptp_locked,
            acd_conflicted,
            now_ms: now_ms as u32,
            active_ip,
            subsystem_health_mask,
            active_subsystems: u32::from(health.active_subsystems),
            uptime_secs,
            total_diag_replies_sent: udp_diag_stats.total_replies_sent(),
            rx_error_or_drop_count,
            tx_drop_or_error_count,
            arp_neighbors: health.arp_neighbors,
            mdns_peers: health.mdns_peers,
            health_peers_active: fleet.total_peers,
            igmp_groups: health.igmp_groups,
            lldp_neighbors: health.lldp_neighbors,
            link_flaps,
            acl_denied,
            malformed_frames: health.malformed_frames,
        }
    }

    /// Captures [`Self::health_snapshot`] at `now_ms`, encodes the 64-byte `"NLH1"` health beacon
    /// frame on the stack, and installs it into the active [`UdpBroadcastBeacon`] emitter.
    ///
    /// Returns `Err(Status::NOT_FOUND)` when no [`UdpBroadcastBeacon`] emitter is attached, or
    /// `Ok(LAN_HEALTH_BEACON_LEN)` on success.
    pub fn update_health_beacon(&mut self, now_ms: u64) -> Result<usize> {
        if self.beacon_tx.is_none() {
            return Err(Status::NOT_FOUND);
        }
        let snap = self.health_snapshot(now_ms);
        let mut buf = [0u8; LAN_HEALTH_BEACON_LEN];
        let len = encode_lan_health_beacon(&snap, &mut buf)?;
        let beacon = self.beacon_tx.as_mut().ok_or(Status::NOT_FOUND)?;
        beacon.set_payload(&buf[..len])?;
        Ok(len)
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

    /// Returns a shared reference to the active [`NetAclFilter`], if installed.
    pub const fn acl(&self) -> Option<&NetAclFilter> {
        self.acl.as_ref()
    }

    /// Returns a mutable reference to the active [`NetAclFilter`], if installed.
    pub fn acl_mut(&mut self) -> Option<&mut NetAclFilter> {
        self.acl.as_mut()
    }

    /// Returns a snapshot of the active ACL inspection counters, or [`AclStats::zero`] when no
    /// ACL is installed.
    pub const fn acl_stats(&self) -> AclStats {
        match &self.acl {
            Some(acl) => acl.stats(),
            None => AclStats::zero(),
        }
    }

    /// Returns `true` when a [`NetAclFilter`] is currently installed.
    pub const fn has_acl(&self) -> bool {
        self.acl.is_some()
    }

    /// Returns a shared reference to the active [`IgmpV2Client`], if installed.
    pub const fn igmp(&self) -> Option<&IgmpV2Client> {
        self.igmp.as_ref()
    }

    /// Returns a mutable reference to the active [`IgmpV2Client`], if installed.
    pub fn igmp_mut(&mut self) -> Option<&mut IgmpV2Client> {
        self.igmp.as_mut()
    }

    /// Returns a snapshot of the active IGMPv2 statistics, or [`IgmpStats::zero`] when no
    /// [`IgmpV2Client`] is installed.
    pub const fn igmp_stats(&self) -> IgmpStats {
        match &self.igmp {
            Some(igmp) => igmp.stats(),
            None => IgmpStats::zero(),
        }
    }

    /// Returns a shared reference to the active [`UdpBroadcastBeacon`] emitter, if installed.
    pub const fn beacon_tx(&self) -> Option<&UdpBroadcastBeacon> {
        self.beacon_tx.as_ref()
    }

    /// Returns a mutable reference to the active [`UdpBroadcastBeacon`] emitter, if installed.
    pub fn beacon_tx_mut(&mut self) -> Option<&mut UdpBroadcastBeacon> {
        self.beacon_tx.as_mut()
    }

    /// Returns cumulative transmit statistics for the active beacon emitter, or
    /// [`BeaconTxStats::zero`] when none is installed.
    pub const fn beacon_tx_stats(&self) -> BeaconTxStats {
        match &self.beacon_tx {
            Some(beacon) => beacon.stats(),
            None => BeaconTxStats::zero(),
        }
    }

    /// Returns a shared reference to the active [`UdpBroadcastBeaconRx`] receiver, if installed.
    pub const fn beacon_rx(&self) -> Option<&UdpBroadcastBeaconRx> {
        self.beacon_rx.as_ref()
    }

    /// Returns a mutable reference to the active [`UdpBroadcastBeaconRx`] receiver, if installed.
    pub fn beacon_rx_mut(&mut self) -> Option<&mut UdpBroadcastBeaconRx> {
        self.beacon_rx.as_mut()
    }

    /// Returns cumulative receive statistics for the active beacon receiver, or
    /// [`BeaconRxStats::zero`] when none is installed.
    pub const fn beacon_rx_stats(&self) -> BeaconRxStats {
        match &self.beacon_rx {
            Some(rx) => rx.stats(),
            None => BeaconRxStats::zero(),
        }
    }

    /// Returns a shared reference to the active [`LanHealthPeerTable`], if installed.
    pub const fn health_peers(&self) -> Option<&LanHealthPeerTable> {
        self.health_peers.as_ref()
    }

    /// Returns a mutable reference to the active [`LanHealthPeerTable`], if installed.
    pub fn health_peers_mut(&mut self) -> Option<&mut LanHealthPeerTable> {
        self.health_peers.as_mut()
    }

    /// Returns cumulative ingest and lifecycle statistics for the active peer health table, or
    /// [`LanHealthPeerTableStats::zero`] when none is installed.
    pub const fn health_peer_stats(&self) -> LanHealthPeerTableStats {
        match &self.health_peers {
            Some(table) => table.stats(),
            None => LanHealthPeerTableStats::zero(),
        }
    }

    /// Aggregates a [`LanHealthFleetSummary`] over active peers at `now_ms`, or returns
    /// [`LanHealthFleetSummary::zero`] when no [`LanHealthPeerTable`] is installed.
    pub fn health_fleet_summary(&self, now_ms: u64) -> LanHealthFleetSummary {
        match &self.health_peers {
            Some(table) => table.fleet_summary(now_ms as u32),
            None => LanHealthFleetSummary::zero(),
        }
    }

    /// Writes the active peer health table and fleet summary at `now_ms` as compact `/v1/net/peers`
    /// JSON into `out`.
    ///
    /// Returns `Err(Status::NOT_FOUND)` when no [`LanHealthPeerTable`] is installed, or
    /// `Err(Status::BUFFER_TOO_SMALL)` when `out` cannot hold the JSON object.
    pub fn write_health_peers_json(&self, now_ms: u64, out: &mut [u8]) -> Result<usize> {
        let Some(table) = self.health_peers.as_ref() else {
            return Err(Status::NOT_FOUND);
        };
        write_lan_health_peers_json(table, now_ms as u32, out)
    }

    /// Removes expired entries from the active [`LanHealthPeerTable`] at `now_ms`, returning the
    /// number of peers pruned (or `0` when none is installed).
    pub fn prune_health_peers(&mut self, now_ms: u64) -> usize {
        match self.health_peers.as_mut() {
            Some(table) => table.prune(now_ms as u32),
            None => 0,
        }
    }

    /// Returns a shared reference to the active [`LldpAdvertiser`], if installed.
    pub const fn lldp(&self) -> Option<&LldpAdvertiser> {
        self.lldp.as_ref()
    }

    /// Returns a mutable reference to the active [`LldpAdvertiser`], if installed.
    pub fn lldp_mut(&mut self) -> Option<&mut LldpAdvertiser> {
        self.lldp.as_mut()
    }

    /// Returns cumulative transmit statistics for the active LLDP advertiser, or
    /// [`LldpStats::zero`] when none is installed.
    pub const fn lldp_stats(&self) -> LldpStats {
        match &self.lldp {
            Some(lldp) => lldp.stats(),
            None => LldpStats::zero(),
        }
    }

    /// Returns a shared reference to the active [`LldpNeighborTable`], if installed.
    pub const fn lldp_neighbors(&self) -> Option<&LldpNeighborTable> {
        self.lldp_neighbors.as_ref()
    }

    /// Returns a mutable reference to the active [`LldpNeighborTable`], if installed.
    pub fn lldp_neighbors_mut(&mut self) -> Option<&mut LldpNeighborTable> {
        self.lldp_neighbors.as_mut()
    }

    /// Returns cumulative receive statistics for the active LLDP neighbor table, or
    /// [`LldpNeighborStats::zero`] when none is installed.
    pub const fn lldp_neighbor_stats(&self) -> LldpNeighborStats {
        match &self.lldp_neighbors {
            Some(table) => table.stats(),
            None => LldpNeighborStats::zero(),
        }
    }

    /// Copies up to `out.len()` active LLDP neighbors at `now_ms` into `out`, returning the
    /// number of entries written (or `0` when no [`LldpNeighborTable`] is installed).
    pub fn snapshot_lldp_neighbors(&self, now_ms: u64, out: &mut [LldpNeighbor]) -> usize {
        match &self.lldp_neighbors {
            Some(table) => table.snapshot(now_ms as u32, out),
            None => 0,
        }
    }

    /// Removes expired entries from the active [`LldpNeighborTable`] at `now_ms`, returning the
    /// number of entries pruned (or `0` when none is installed).
    pub fn prune_lldp_neighbors(&mut self, now_ms: u64) -> usize {
        match self.lldp_neighbors.as_mut() {
            Some(table) => table.prune_expired(now_ms as u32),
            None => 0,
        }
    }

    /// Returns a shared reference to the active [`WolDetector`], if installed.
    pub const fn wol(&self) -> Option<&WolDetector> {
        self.wol.as_ref()
    }

    /// Returns a mutable reference to the active [`WolDetector`], if installed.
    pub fn wol_mut(&mut self) -> Option<&mut WolDetector> {
        self.wol.as_mut()
    }

    /// Returns cumulative Wake-on-LAN statistics for the active detector, or [`WolStats::zero`]
    /// when none is installed.
    pub const fn wol_stats(&self) -> WolStats {
        match &self.wol {
            Some(wol) => wol.stats(),
            None => WolStats::zero(),
        }
    }

    /// Returns a shared reference to the active RFC 5227 [`AcdMonitor`], if installed.
    pub const fn acd(&self) -> Option<&AcdMonitor> {
        self.acd.as_ref()
    }

    /// Returns a mutable reference to the active RFC 5227 [`AcdMonitor`], if installed.
    pub fn acd_mut(&mut self) -> Option<&mut AcdMonitor> {
        self.acd.as_mut()
    }

    /// Returns cumulative RFC 5227 Address Conflict Detection statistics, or [`AcdStats::zero`]
    /// when no [`AcdMonitor`] is installed.
    pub const fn acd_stats(&self) -> AcdStats {
        match &self.acd {
            Some(acd) => acd.stats(),
            None => AcdStats::zero(),
        }
    }

    /// Returns a shared reference to the active IEEE 1588v2 [`PtpV2Client`], if installed.
    pub const fn ptp(&self) -> Option<&PtpV2Client> {
        self.ptp.as_ref()
    }

    /// Returns a mutable reference to the active IEEE 1588v2 [`PtpV2Client`], if installed.
    pub fn ptp_mut(&mut self) -> Option<&mut PtpV2Client> {
        self.ptp.as_mut()
    }

    /// Returns cumulative IEEE 1588v2 PTPv2 statistics, or [`PtpStats::zero`] when no
    /// [`PtpV2Client`] is installed.
    pub const fn ptp_stats(&self) -> PtpStats {
        match &self.ptp {
            Some(ptp) => ptp.stats(),
            None => PtpStats::zero(),
        }
    }

    /// Returns the most recent [`PtpClockSample`] from the active [`PtpV2Client`], if available.
    pub const fn ptp_sample(&self) -> Option<PtpClockSample> {
        match &self.ptp {
            Some(ptp) => ptp.last_sample(),
            None => None,
        }
    }

    /// Returns a shared reference to the active [`UdpDiagResponder`], if installed.
    pub const fn udp_diag(&self) -> Option<&UdpDiagResponder> {
        self.udp_diag.as_ref()
    }

    /// Returns a mutable reference to the active [`UdpDiagResponder`], if installed.
    pub fn udp_diag_mut(&mut self) -> Option<&mut UdpDiagResponder> {
        self.udp_diag.as_mut()
    }

    /// Returns cumulative diagnostic responder statistics, or [`UdpDiagStats::zero`] when no
    /// [`UdpDiagResponder`] is installed.
    pub const fn udp_diag_stats(&self) -> UdpDiagStats {
        match &self.udp_diag {
            Some(diag) => diag.stats(),
            None => UdpDiagStats::zero(),
        }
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

    fn sync_active_ip(&mut self, now_ms: u64) {
        if self.shutting_down {
            return;
        }
        let active = self.auto_ip.active_ip();
        if let Some(beacon) = self.beacon_tx.as_mut() {
            beacon.set_source_ip(active.unwrap_or(Ipv4Addr::UNSPECIFIED));
        }
        if let Some(lldp) = self.lldp.as_mut() {
            lldp.set_mgmt_ipv4(active, now_ms as u32);
        }
        if let Some(ptp) = self.ptp.as_mut() {
            ptp.set_local_ip(active);
        }
        if self.discovery.local_ip() == active {
            return;
        }
        match active {
            Some(ip) => {
                self.discovery.on_ipv4_ready(ip, now_ms);
                if let Some(igmp) = self.igmp.as_mut() {
                    igmp.schedule_rejoin_all(now_ms as u32);
                }
                if let Some(acd) = self.acd.as_mut()
                    && acd.candidate_ip() != Some(ip)
                {
                    let _ = acd.start_active(ip, now_ms as u32);
                }
            }
            None => {
                self.discovery.on_link_down(now_ms);
                if let Some(acd) = self.acd.as_mut() {
                    acd.reset();
                }
            }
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
        ETH_IPV4_UDP_HEADER_LEN, IPV4_DEFAULT_TTL, IPV4_MIN_HEADER_LEN, Ipv4Header, UdpFrameParams,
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

    #[test]
    fn acl_denies_untrusted_frames_fail_closed_before_state_updates() {
        const SVC: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-acl", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
                .with_ttl(60);
        const ACL_STACK: LanServiceStack<'static> =
            LanServiceStack::new(DEV_MAC, SVC).with_acl(NetAclFilter::lan_only());
        const HAS_ACL: bool = ACL_STACK.has_acl();
        const ACL_PRESENT: bool = ACL_STACK.acl().is_some();
        const INIT_STATS: AclStats = ACL_STACK.acl_stats();

        let has_acl = HAS_ACL;
        let acl_present = ACL_PRESENT;
        let init_stats = INIT_STATS;
        assert!(has_acl);
        assert!(acl_present);
        assert_eq!(init_stats, AclStats::zero());

        let mut bare_stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, SVC);
        assert!(!bare_stack.has_acl());
        assert_eq!(bare_stack.acl(), None);
        assert_eq!(bare_stack.acl_mut(), None);
        assert_eq!(bare_stack.acl_stats(), AclStats::zero());

        let mut stack = ACL_STACK;
        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];
        let mut server_buf = [0u8; 512];

        // While link is down, incoming frames are ignored before ACL inspection.
        assert_eq!(
            stack.handle_ethernet_frame(&[0u8; 8], 500, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.acl_stats(), AclStats::zero());

        // Bring link up -> emits DHCPDISCOVER.
        let discover_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        let offer_len =
            build_dhcp_server_frame(&server_cfg, &tx_buf[..discover_len], &mut server_buf);

        // 1. DHCPOFFER (UDP 68) is blocked by bare lan_only() port allowlist -> DHCP stays
        //    in DhcpDiscovering without advancing state.
        assert_eq!(
            stack.handle_ethernet_frame(&server_buf[..offer_len], 1_010, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.mode(), AutoIpMode::DhcpDiscovering);
        assert_eq!(stack.active_ip(), None);

        // 2-3. Allow UDP 68 via acl_mut() so the LAN DHCP handshake completes.
        stack
            .acl_mut()
            .unwrap()
            .allow_udp_port(DHCPV4_CLIENT_PORT)
            .unwrap();
        let LanStackAction::SendFrame(req_len) =
            stack.handle_ethernet_frame(&server_buf[..offer_len], 1_020, 0, &mut tx_buf)
        else {
            panic!("expected DHCPREQUEST once UDP 68 is allowlisted");
        };
        let ack_len = build_dhcp_server_frame(&server_cfg, &tx_buf[..req_len], &mut server_buf);
        assert_eq!(
            stack.handle_ethernet_frame(&server_buf[..ack_len], 1_030, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.active_ip(), Some(OFFERED_IP));

        // 4. Public-IP ICMPv4 Echo Request is denied (DenyIp), no Echo Reply emitted.
        let pub_ip = Ipv4Addr::new(198, 51, 100, 9);
        let pub_icmp_len =
            build_icmp_echo_frame(PEER_MAC, DEV_MAC, pub_ip, OFFERED_IP, b"ext", &mut rx_buf);
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..pub_icmp_len], 1_050, 0, &mut tx_buf),
            LanStackAction::None
        );

        // 5. Public-IP UDP to an allowlisted port (68) is still denied by private-LAN gate.
        let pub_udp_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            Ipv4Addr::new(8, 8, 8, 8),
            OFFERED_IP,
            40_000,
            DHCPV4_CLIENT_PORT,
        );
        let pub_udp_len = build_eth_ipv4_udp(&pub_udp_params, b"ext-udp", &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..pub_udp_len], 1_060, 0, &mut tx_buf),
            LanStackAction::None
        );

        // 6. Public-IP mDNS announcement is denied (DenyIp) and never enters discovery cache.
        let ext_peer_cfg = MdnsServiceConfig::new(
            "ext-peer",
            "_http._tcp",
            8080,
            Ipv4Addr::new(203, 0, 113, 77),
        )
        .with_ttl(60);
        let ext_mdns_len = build_peer_mdns_announcement_frame(PEER_MAC, &ext_peer_cfg, &mut rx_buf);
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ext_mdns_len], 1_070, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert!(stack.lookup_peer("ext-peer", 1_070).is_none());

        // 7. LAN mDNS announcement is denied (DenyPort, UDP 5353 not allowlisted) and never
        //    pollutes LanDiscoveryService peer cache.
        let lan_peer_cfg =
            MdnsServiceConfig::new("node-b", "_http._tcp", 8080, PEER_IP).with_ttl(60);
        let lan_mdns_len = build_peer_mdns_announcement_frame(PEER_MAC, &lan_peer_cfg, &mut rx_buf);
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..lan_mdns_len], 1_080, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert!(stack.lookup_peer("node-b", 1_080).is_none());
        assert_eq!(stack.discovery().peers().len(1_080), 0);

        // 8. LAN application UDP to blocked port 9999 is denied (DenyPort), never forwarded.
        let blocked_udp_params =
            UdpFrameParams::new(PEER_MAC, DEV_MAC, PEER_IP, OFFERED_IP, 41_000, 9_999);
        let blocked_udp_len =
            build_eth_ipv4_udp(&blocked_udp_params, b"blocked", &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..blocked_udp_len], 1_090, 0, &mut tx_buf),
            LanStackAction::None
        );

        // 9. Truncated Ethernet frame is denied (DenyMalformed).
        assert_eq!(
            stack.handle_ethernet_frame(&[0u8; 8], 1_100, 0, &mut tx_buf),
            LanStackAction::None
        );

        // 10. Fragmented IPv4 frame with valid header checksum is denied (DenyMalformed).
        let frag_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            41_001,
            DHCPV4_CLIENT_PORT,
        );
        let frag_len = build_eth_ipv4_udp(&frag_params, b"frag", &mut rx_buf).unwrap();
        rx_buf[ETHERNET_HEADER_LEN + 6..ETHERNET_HEADER_LEN + 8]
            .copy_from_slice(&0x2000u16.to_be_bytes());
        rx_buf[ETHERNET_HEADER_LEN + 10] = 0;
        rx_buf[ETHERNET_HEADER_LEN + 11] = 0;
        let frag_csum = internet_checksum(
            &rx_buf[ETHERNET_HEADER_LEN..ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN],
        )
        .to_be_bytes();
        rx_buf[ETHERNET_HEADER_LEN + 10] = frag_csum[0];
        rx_buf[ETHERNET_HEADER_LEN + 11] = frag_csum[1];
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..frag_len], 1_110, 0, &mut tx_buf),
            LanStackAction::None
        );

        assert_eq!(stack.arp_cache().len(), 0);
        assert_eq!(stack.discovery().peers().len(1_110), 0);
        assert_eq!(
            stack.acl_stats(),
            AclStats {
                inspected: 10,
                allowed: 2,
                denied_ip: 3,
                denied_port: 3,
                denied_malformed: 2,
            }
        );

        // When ARP is disabled in ACL, ARP frames are rejected BEFORE passive ArpNeighborCache
        // learning and before ARP reply generation.
        stack.set_acl(Some(NetAclFilter::lan_only().with_allow_arp(false)));
        let arp_len = build_arp_request_frame(PEER_MAC, PEER_IP, OFFERED_IP, &mut rx_buf);
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..arp_len], 1_120, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.arp_cache().len(), 0);
        assert_eq!(stack.lookup_arp(PEER_IP, 1_120), None);
        assert_eq!(
            stack.acl_stats(),
            AclStats {
                inspected: 1,
                allowed: 0,
                denied_ip: 1,
                denied_port: 0,
                denied_malformed: 0,
            }
        );
    }

    #[test]
    fn acl_allows_permitted_lan_traffic_and_clear_restores_passthrough() {
        let svc = MdnsServiceConfig::new("node-a", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_txt(&["role=sensor"])
            .with_ttl(60);
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DHCPV4_CLIENT_PORT).unwrap();
        acl.allow_udp_port(MDNS_PORT).unwrap();
        acl.allow_udp_port(5_800).unwrap();

        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, svc).with_acl(acl);
        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        // 1-2. DHCP handshake (UDP 68 allowed).
        let discover_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..discover_len]);
        assert_eq!(stack.active_ip(), Some(OFFERED_IP));

        // 3. LAN ARP request allowed -> reply + passive ARP cache entry.
        let arp_len = build_arp_request_frame(PEER_MAC, PEER_IP, OFFERED_IP, &mut rx_buf);
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..arp_len], 1_100, 0, &mut tx_buf),
            LanStackAction::SendFrame(ETHERNET_HEADER_LEN + ARP_PACKET_LEN)
        );
        assert_eq!(stack.lookup_arp(PEER_IP, 1_100), Some(PEER_MAC));

        // 4. LAN ICMPv4 Echo Request allowed -> Echo Reply.
        let icmp_len =
            build_icmp_echo_frame(PEER_MAC, DEV_MAC, PEER_IP, OFFERED_IP, b"ping", &mut rx_buf);
        let LanStackAction::SendFrame(icmp_reply_len) =
            stack.handle_ethernet_frame(&rx_buf[..icmp_len], 1_110, 0, &mut tx_buf)
        else {
            panic!("expected ICMP Echo Reply under LAN ACL");
        };
        let (_eth, ip_bytes) = EthernetHeader::parse(&tx_buf[..icmp_reply_len]).unwrap();
        let (_ip, icmp_body) = Ipv4Header::parse(ip_bytes).unwrap();
        assert_eq!(icmp_body[0], ICMPV4_TYPE_ECHO_REPLY);
        assert!(verify_internet_checksum(icmp_body));

        // 5. LAN mDNS peer announcement (UDP 5353 allowed) -> learned in peer cache.
        let peer_cfg = MdnsServiceConfig::new("node-b", "_http._tcp", 8080, PEER_IP).with_ttl(60);
        let peer_ann_len = build_peer_mdns_announcement_frame(PEER_MAC, &peer_cfg, &mut rx_buf);
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..peer_ann_len], 1_120, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.lookup_peer("node-b", 1_120).unwrap().ipv4, PEER_IP);

        // 6. LAN mDNS A query (UDP 5353 allowed) -> mDNS query reply emitted.
        let mdns_q_len = build_mdns_a_query_frame(PEER_MAC, PEER_IP, b"node-a", &mut rx_buf);
        let LanStackAction::SendFrame(mdns_reply_len) =
            stack.handle_ethernet_frame(&rx_buf[..mdns_q_len], 1_130, 0, &mut tx_buf)
        else {
            panic!("expected mDNS query reply under LAN ACL");
        };
        assert!(mdns_reply_len > ETH_IPV4_UDP_HEADER_LEN);

        // 7. LAN app UDP frame to allowlisted port 5800 -> forwarded to application.
        let allow_udp_params =
            UdpFrameParams::new(PEER_MAC, DEV_MAC, PEER_IP, OFFERED_IP, 41_000, 5_800);
        let allow_udp_len = build_eth_ipv4_udp(&allow_udp_params, b"app-msg", &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..allow_udp_len], 1_140, 0, &mut tx_buf),
            LanStackAction::ForwardUdp {
                src_ip: PEER_IP,
                src_port: 41_000,
                dst_port: 5_800,
                payload_offset: ETH_IPV4_UDP_HEADER_LEN,
                payload_len: 7,
            }
        );

        // 8. LAN app UDP frame to non-allowlisted port 9999 -> denied (DenyPort).
        let mut blocked_port_buf = [0u8; 128];
        let blocked_port_params =
            UdpFrameParams::new(PEER_MAC, DEV_MAC, PEER_IP, OFFERED_IP, 41_001, 9_999);
        let blocked_port_len =
            build_eth_ipv4_udp(&blocked_port_params, b"nope", &mut blocked_port_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(
                &blocked_port_buf[..blocked_port_len],
                1_150,
                0,
                &mut tx_buf
            ),
            LanStackAction::None
        );

        // 9. Public-IP UDP frame to allowlisted port 5800 -> denied (DenyIp).
        let pub_ip = Ipv4Addr::new(198, 51, 100, 10);
        let mut pub_udp_buf = [0u8; 128];
        let pub_udp_params =
            UdpFrameParams::new(PEER_MAC, DEV_MAC, pub_ip, OFFERED_IP, 41_002, 5_800);
        let pub_udp_len = build_eth_ipv4_udp(&pub_udp_params, b"pub!", &mut pub_udp_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&pub_udp_buf[..pub_udp_len], 1_160, 0, &mut tx_buf),
            LanStackAction::None
        );

        assert_eq!(
            stack.acl_stats(),
            AclStats {
                inspected: 9,
                allowed: 7,
                denied_ip: 1,
                denied_port: 1,
                denied_malformed: 0,
            }
        );

        // clear_acl() removes the filter and restores unfiltered pass-through.
        stack.clear_acl();
        assert!(!stack.has_acl());
        assert_eq!(stack.acl(), None);
        assert_eq!(stack.acl_mut(), None);
        assert_eq!(stack.acl_stats(), AclStats::zero());

        assert_eq!(
            stack.handle_ethernet_frame(
                &blocked_port_buf[..blocked_port_len],
                1_170,
                0,
                &mut tx_buf
            ),
            LanStackAction::ForwardUdp {
                src_ip: PEER_IP,
                src_port: 41_001,
                dst_port: 9_999,
                payload_offset: ETH_IPV4_UDP_HEADER_LEN,
                payload_len: 4,
            }
        );
        assert_eq!(
            stack.handle_ethernet_frame(&pub_udp_buf[..pub_udp_len], 1_180, 0, &mut tx_buf),
            LanStackAction::ForwardUdp {
                src_ip: pub_ip,
                src_port: 41_002,
                dst_port: 5_800,
                payload_offset: ETH_IPV4_UDP_HEADER_LEN,
                payload_len: 4,
            }
        );

        // set_acl(Some(...)) re-enables filtering; set_acl(None) restores pass-through again.
        stack.set_acl(Some(acl));
        assert!(stack.has_acl());
        assert_eq!(
            stack.handle_ethernet_frame(
                &blocked_port_buf[..blocked_port_len],
                1_190,
                0,
                &mut tx_buf
            ),
            LanStackAction::None
        );
        assert_eq!(stack.acl_stats().denied_port, 1);

        stack.set_acl(None);
        assert!(!stack.has_acl());
        assert_eq!(stack.acl_stats(), AclStats::zero());
        assert_eq!(
            stack.handle_ethernet_frame(
                &blocked_port_buf[..blocked_port_len],
                1_200,
                0,
                &mut tx_buf
            ),
            LanStackAction::ForwardUdp {
                src_ip: PEER_IP,
                src_port: 41_001,
                dst_port: 9_999,
                payload_offset: ETH_IPV4_UDP_HEADER_LEN,
                payload_len: 4,
            }
        );
    }

    #[test]
    fn beacon_tx_rx_loopback_ip_sync_magic_and_acl_ordering() {
        use crate::udp_beacon::{BeaconTarget, build_udp_beacon_frame};

        const MAGIC: [u8; 4] = *b"DHB1";
        const BEACON_PORT: u16 = 5_850;
        const SVC: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-bcn", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
                .with_ttl(60);
        const CONST_STACK: LanServiceStack<'static> = LanServiceStack::new(DEV_MAC, SVC)
            .with_beacon_tx(UdpBroadcastBeacon::broadcast(
                DEV_MAC,
                Ipv4Addr::UNSPECIFIED,
                BEACON_PORT,
                500,
            ))
            .with_beacon_rx(UdpBroadcastBeaconRx::new(BEACON_PORT).with_magic_prefix(MAGIC));
        const HAS_TX: bool = CONST_STACK.beacon_tx().is_some();
        const HAS_RX: bool = CONST_STACK.beacon_rx().is_some();
        const INIT_TX_STATS: BeaconTxStats = CONST_STACK.beacon_tx_stats();
        const INIT_RX_STATS: BeaconRxStats = CONST_STACK.beacon_rx_stats();

        let has_tx = HAS_TX;
        let has_rx = HAS_RX;
        let init_tx_stats = INIT_TX_STATS;
        let init_rx_stats = INIT_RX_STATS;
        assert!(has_tx);
        assert!(has_rx);
        assert_eq!(init_tx_stats, BeaconTxStats::zero());
        assert_eq!(init_rx_stats, BeaconRxStats::zero());

        // Stack without beacons reports None and zeroed stats.
        let mut bare: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, SVC);
        assert_eq!(bare.beacon_tx(), None);
        assert_eq!(bare.beacon_tx_mut(), None);
        assert_eq!(bare.beacon_tx_stats(), BeaconTxStats::zero());
        assert_eq!(bare.beacon_rx(), None);
        assert_eq!(bare.beacon_rx_mut(), None);
        assert_eq!(bare.beacon_rx_stats(), BeaconRxStats::zero());

        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DHCPV4_CLIENT_PORT).unwrap();
        acl.allow_udp_port(BEACON_PORT).unwrap();

        let mut stack = CONST_STACK.with_acl(acl);
        stack
            .beacon_tx_mut()
            .unwrap()
            .set_payload(b"DHB1-hb-001")
            .unwrap();

        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        // While link is down, beacon TX stays silent and does not record skipped_not_ready.
        assert_eq!(stack.poll_tx(500, &mut tx_buf), Ok(None));
        assert_eq!(stack.next_action_ms(), u64::MAX);
        assert_eq!(stack.beacon_tx_stats(), BeaconTxStats::zero());

        // Bring link up -> DHCPDISCOVER fires; beacon stays silent before IP is bound.
        let discover_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        assert_eq!(stack.poll_tx(1_010, &mut tx_buf), Ok(None));
        assert_eq!(stack.beacon_tx_stats().frames_sent, 0);
        assert_eq!(stack.beacon_tx_stats().skipped_not_ready, 0);

        // Complete DHCP -> active_ip syncs automatically into beacon_tx.
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..discover_len]);
        assert_eq!(stack.active_ip(), Some(OFFERED_IP));
        assert_eq!(stack.beacon_tx().unwrap().src_ip(), OFFERED_IP);

        // Drain Priority 3 mDNS startup announcement and PTR browse query first.
        let ann_len = stack.poll_tx(1_050, &mut tx_buf).unwrap().unwrap();
        assert_eq!(
            parse_eth_ipv4_udp(&tx_buf[..ann_len]).unwrap().udp.dst_port,
            MDNS_PORT
        );
        let q_len = stack.poll_tx(1_050, &mut tx_buf).unwrap().unwrap();
        assert_eq!(
            parse_eth_ipv4_udp(&tx_buf[..q_len]).unwrap().udp.dst_port,
            MDNS_PORT
        );

        // Priority 4: next_action_ms is due immediately (0), poll_tx emits the UDP beacon.
        assert_eq!(stack.next_action_ms(), 0);
        let mut beacon_frame = [0u8; 256];
        let beacon_len = stack.poll_tx(1_050, &mut beacon_frame).unwrap().unwrap();
        assert_eq!(beacon_len, ETH_IPV4_UDP_HEADER_LEN + 11);
        assert_eq!(stack.poll_tx(1_050, &mut tx_buf), Ok(None));
        assert_eq!(stack.beacon_tx_stats().frames_sent, 1);
        assert_eq!(stack.beacon_tx_stats().last_sent_ms, 1_050);
        assert_eq!(stack.beacon_tx_stats().last_payload_len, 11);
        assert_eq!(stack.next_action_ms(), 1_550);

        // Loop back the emitted beacon into handle_ethernet_frame -> ReceivedBeacon!
        let action =
            stack.handle_ethernet_frame(&beacon_frame[..beacon_len], 1_060, 0, &mut tx_buf);
        assert_eq!(
            action,
            LanStackAction::ReceivedBeacon {
                src_ip: OFFERED_IP,
                src_port: BEACON_PORT,
                dst_port: BEACON_PORT,
                payload_offset: ETH_IPV4_UDP_HEADER_LEN,
                payload_len: 11,
            }
        );
        if let LanStackAction::ReceivedBeacon {
            payload_offset,
            payload_len,
            ..
        } = action
        {
            assert_eq!(
                &beacon_frame[payload_offset..payload_offset + payload_len],
                b"DHB1-hb-001"
            );
        }
        assert_eq!(stack.beacon_rx_stats().frames_accepted, 1);
        assert_eq!(stack.beacon_rx_stats().bytes_received, 11);
        assert_eq!(stack.beacon_rx_stats().last_rx_ms, 1_060);
        assert_eq!(stack.beacon_rx_stats().last_payload_len, 11);
        assert_eq!(stack.beacon_rx_stats().last_src_ip, OFFERED_IP);

        // Public-IP beacon is blocked by ACL BEFORE beacon_rx sees it (zero rx stats change).
        let rx_stats_before_acl_deny = stack.beacon_rx_stats();
        let pub_bcn_len = build_udp_beacon_frame(
            PEER_MAC,
            Ipv4Addr::new(198, 51, 100, 7),
            BEACON_PORT,
            BEACON_PORT,
            BeaconTarget::LimitedBroadcast,
            1,
            9,
            b"DHB1-ext",
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..pub_bcn_len], 1_070, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.beacon_rx_stats(), rx_stats_before_acl_deny);
        assert_eq!(stack.acl_stats().denied_ip, 1);

        // LAN beacon with wrong 4-byte magic prefix fails beacon_rx with rejected_magic == 1.
        let bad_magic_len = build_udp_beacon_frame(
            PEER_MAC,
            PEER_IP,
            BEACON_PORT,
            BEACON_PORT,
            BeaconTarget::LimitedBroadcast,
            1,
            10,
            b"XXXX-bad",
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..bad_magic_len], 1_080, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.beacon_rx_stats().rejected_magic, 1);

        // Unicast application UDP to BEACON_PORT is not hijacked by default broadcast/multicast
        // beacon_rx and reaches LanStackAction::ForwardUdp.
        let unicast_params =
            UdpFrameParams::new(PEER_MAC, DEV_MAC, PEER_IP, OFFERED_IP, 43_000, BEACON_PORT);
        let unicast_len = build_eth_ipv4_udp(&unicast_params, b"app-unicast", &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..unicast_len], 1_090, 0, &mut tx_buf),
            LanStackAction::ForwardUdp {
                src_ip: PEER_IP,
                src_port: 43_000,
                dst_port: BEACON_PORT,
                payload_offset: ETH_IPV4_UDP_HEADER_LEN,
                payload_len: 11,
            }
        );

        // Runtime set_beacon_tx syncs active IP immediately; clear_beacon_tx/rx remove endpoints.
        let mut new_tx =
            UdpBroadcastBeacon::broadcast(DEV_MAC, Ipv4Addr::UNSPECIFIED, BEACON_PORT, 500);
        new_tx.set_payload(b"DHB1-v2").unwrap();
        stack.set_beacon_tx(Some(new_tx));
        assert_eq!(stack.beacon_tx().unwrap().src_ip(), OFFERED_IP);
        stack.set_beacon_rx(Some(UdpBroadcastBeaconRx::new(BEACON_PORT)));
        assert_eq!(stack.beacon_rx().unwrap().magic_prefix(), None);
        assert!(stack.beacon_rx_mut().is_some());

        // Link down clears beacon_tx source IP to 0.0.0.0.
        stack.set_link_up(false, 1_200);
        assert_eq!(stack.beacon_tx().unwrap().src_ip(), Ipv4Addr::UNSPECIFIED);

        stack.clear_beacon_tx();
        stack.clear_beacon_rx();
        assert_eq!(stack.beacon_tx(), None);
        assert_eq!(stack.beacon_rx(), None);
        assert_eq!(stack.beacon_tx_stats(), BeaconTxStats::zero());
        assert_eq!(stack.beacon_rx_stats(), BeaconRxStats::zero());
    }

    #[test]
    fn igmpv2_dhcp_rejoin_priority_before_multicast_beacon_query_and_leave() {
        use crate::igmp::{
            IGMP_ALL_ROUTERS_GROUP, IGMP_FRAME_LEN, IGMP_MSG_LEAVE, IGMP_MSG_V2_REPORT,
            build_igmpv2_query_frame, parse_igmpv2_frame,
        };

        const MCAST_GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 42, 99);
        const BEACON_PORT: u16 = 5_851;
        const SVC: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-igmp", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
                .with_ttl(60);
        const CONST_STACK: LanServiceStack<'static> = LanServiceStack::new(DEV_MAC, SVC)
            .with_igmp(IgmpV2Client::new().with_unsolicited_delay_ms(500))
            .with_beacon_tx(UdpBroadcastBeacon::multicast(
                DEV_MAC,
                Ipv4Addr::UNSPECIFIED,
                MCAST_GROUP,
                BEACON_PORT,
                1_000,
            ));
        const HAS_IGMP: bool = CONST_STACK.igmp().is_some();
        const INIT_IGMP_STATS: IgmpStats = CONST_STACK.igmp_stats();

        let has_igmp = HAS_IGMP;
        let init_igmp_stats = INIT_IGMP_STATS;
        assert!(has_igmp);
        assert_eq!(init_igmp_stats, IgmpStats::zero());

        // Bare stack without IGMP fails closed on join and returns false on leave.
        let mut bare: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, SVC);
        assert_eq!(bare.igmp(), None);
        assert_eq!(bare.igmp_mut(), None);
        assert_eq!(bare.igmp_stats(), IgmpStats::zero());
        assert_eq!(
            bare.join_multicast_group(MCAST_GROUP, 1_000),
            Err(Status::NOT_SUPPORTED)
        );
        assert!(!bare.leave_multicast_group(MCAST_GROUP));

        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DHCPV4_CLIENT_PORT).unwrap();
        let mut stack = CONST_STACK.with_acl(acl);
        stack
            .beacon_tx_mut()
            .unwrap()
            .set_payload(b"BCN1-mcast")
            .unwrap();

        // Join the multicast group before link-up; DHCP acquisition will schedule rejoin_all.
        assert_eq!(stack.join_multicast_group(MCAST_GROUP, 100), Ok(true));
        assert_eq!(stack.igmp_stats().active_groups, 1);

        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 128];

        // Link up and complete DHCP handshake at t=1_020.
        let discover_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        assert_eq!(stack.poll_tx(1_010, &mut tx_buf), Ok(None));
        assert_eq!(stack.igmp_stats().reports_sent, 0);

        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..discover_len]);
        assert_eq!(stack.active_ip(), Some(OFFERED_IP));

        // Drain Priority 3 mDNS startup announcement and PTR browse query.
        let ann_len = stack.poll_tx(1_050, &mut tx_buf).unwrap().unwrap();
        assert_eq!(
            parse_eth_ipv4_udp(&tx_buf[..ann_len]).unwrap().udp.dst_port,
            MDNS_PORT
        );
        let ptr_len = stack.poll_tx(1_050, &mut tx_buf).unwrap().unwrap();
        assert_eq!(
            parse_eth_ipv4_udp(&tx_buf[..ptr_len]).unwrap().udp.dst_port,
            MDNS_PORT
        );

        // Priority 4: IGMPv2 Membership Report emits BEFORE Priority 5 multicast UDP beacon!
        let rpt1_len = stack.poll_tx(1_050, &mut tx_buf).unwrap().unwrap();
        assert_eq!(rpt1_len, IGMP_FRAME_LEN);
        let rpt1 = parse_igmpv2_frame(&tx_buf[..rpt1_len]).unwrap();
        assert_eq!(rpt1.msg_type, IGMP_MSG_V2_REPORT);
        assert_eq!(rpt1.src_ip, OFFERED_IP);
        assert_eq!(rpt1.dst_ip, MCAST_GROUP);
        assert_eq!(rpt1.group_ip, MCAST_GROUP);
        assert_eq!(stack.igmp_stats().reports_sent, 1);
        assert_eq!(stack.beacon_tx_stats().frames_sent, 0);

        // Priority 5: Next poll emits the multicast UDP beacon.
        let bcn_len = stack.poll_tx(1_050, &mut tx_buf).unwrap().unwrap();
        let parsed_bcn = parse_eth_ipv4_udp(&tx_buf[..bcn_len]).unwrap();
        assert_eq!(parsed_bcn.ipv4.dst_ip, MCAST_GROUP);
        assert_eq!(parsed_bcn.udp.dst_port, BEACON_PORT);
        assert_eq!(parsed_bcn.payload, b"BCN1-mcast");
        assert_eq!(stack.beacon_tx_stats().frames_sent, 1);

        // Second unsolicited IGMPv2 report fires at 1_050 + 500 = 1_550.
        assert_eq!(stack.next_action_ms(), 1_550);
        let rpt2_len = stack.poll_tx(1_550, &mut tx_buf).unwrap().unwrap();
        let rpt2 = parse_igmpv2_frame(&tx_buf[..rpt2_len]).unwrap();
        assert_eq!(rpt2.msg_type, IGMP_MSG_V2_REPORT);
        assert_eq!(rpt2.group_ip, MCAST_GROUP);
        assert_eq!(stack.igmp_stats().reports_sent, 2);

        // Switch General Query from LAN router is consumed by IGMP and schedules a report reply.
        let gq_len = build_igmpv2_query_frame(
            SERVER_MAC,
            SERVER_IP,
            Ipv4Addr::UNSPECIFIED,
            4,
            0x30,
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..gq_len], 1_600, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.igmp_stats().queries_received, 1);

        // Public-IP IGMP query is blocked by ACL before reaching IGMP.
        let pub_gq_len = build_igmpv2_query_frame(
            PEER_MAC,
            Ipv4Addr::new(198, 51, 100, 5),
            Ipv4Addr::UNSPECIFIED,
            4,
            0x31,
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..pub_gq_len], 1_610, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.igmp_stats().queries_received, 1);
        assert_eq!(stack.acl_stats().denied_ip, 1);

        // Advance past Max Response Time (1_600 + 400 = 2_000, before next mDNS/beacon at 2_050):
        // IGMP emits report response cleanly.
        let q_rpt_len = stack.poll_tx(1_850, &mut tx_buf).unwrap().unwrap();
        let q_rpt = parse_igmpv2_frame(&tx_buf[..q_rpt_len]).unwrap();
        assert_eq!(q_rpt.msg_type, IGMP_MSG_V2_REPORT);
        assert_eq!(q_rpt.group_ip, MCAST_GROUP);
        assert_eq!(stack.igmp_stats().reports_sent, 3);

        // leave_multicast_group queues Leave Group (next_action_ms == 0) emitted to 224.0.0.2.
        assert!(stack.leave_multicast_group(MCAST_GROUP));
        assert_eq!(stack.igmp_stats().active_groups, 0);
        assert_eq!(stack.next_action_ms(), 0);
        let leave_len = stack.poll_tx(1_860, &mut tx_buf).unwrap().unwrap();
        let leave_msg = parse_igmpv2_frame(&tx_buf[..leave_len]).unwrap();
        assert_eq!(leave_msg.msg_type, IGMP_MSG_LEAVE);
        assert_eq!(leave_msg.src_ip, OFFERED_IP);
        assert_eq!(leave_msg.dst_ip, IGMP_ALL_ROUTERS_GROUP);
        assert_eq!(leave_msg.group_ip, MCAST_GROUP);
        assert_eq!(stack.igmp_stats().leaves_sent, 1);

        // set_igmp / clear_igmp runtime management.
        stack.set_igmp(Some(IgmpV2Client::new()));
        assert!(stack.igmp().is_some());
        assert!(stack.igmp_mut().is_some());
        stack.clear_igmp();
        assert_eq!(stack.igmp(), None);
        assert_eq!(stack.igmp_stats(), IgmpStats::zero());
    }

    #[test]
    fn lldp_link_up_pre_dhcp_ip_refresh_periodic_and_shutdown() {
        use crate::lldp::{
            DEFAULT_LLDP_TTL_SECS, LLDP_NEAREST_BRIDGE_MAC, LldpAdvertiser, LldpStats,
            parse_lldp_frame,
        };

        const SVC: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-lldp", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
                .with_ttl(60);
        const CONST_STACK: LanServiceStack<'static> = LanServiceStack::new(DEV_MAC, SVC).with_lldp(
            LldpAdvertiser::new(DEV_MAC)
                .with_port_name("eth0")
                .with_system_name("node-lldp")
                .with_system_desc("lemnos-mcu")
                .with_tx_interval_ms(5_000)
                .with_ttl_secs(DEFAULT_LLDP_TTL_SECS),
        );
        const HAS_LLDP: bool = CONST_STACK.lldp().is_some();
        const INIT_LLDP_STATS: LldpStats = CONST_STACK.lldp_stats();

        let has_lldp = HAS_LLDP;
        let init_lldp_stats = INIT_LLDP_STATS;
        assert!(has_lldp);
        assert_eq!(init_lldp_stats, LldpStats::zero());

        // Bare stack without LLDP stays idle and reports zero stats.
        let mut bare: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, SVC);
        assert_eq!(bare.lldp(), None);
        assert_eq!(bare.lldp_mut(), None);
        assert_eq!(bare.lldp_stats(), LldpStats::zero());
        bare.trigger_lldp_refresh(500);

        let mut stack = CONST_STACK;
        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];

        // While link is down, LLDP stays silent.
        assert_eq!(stack.poll_tx(500, &mut tx_buf), Ok(None));
        assert_eq!(stack.next_action_ms(), u64::MAX);
        assert_eq!(stack.lldp_stats(), LldpStats::zero());

        // Link up emits DHCPDISCOVER first; next poll emits pre-DHCP LLDP without IPv4.
        let discover_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        let mut discover_copy = [0u8; 512];
        discover_copy[..discover_len].copy_from_slice(&tx_buf[..discover_len]);

        assert_eq!(stack.next_action_ms(), 1_000);
        let pre_ip_len = stack.poll_tx(1_000, &mut tx_buf).unwrap().unwrap();
        let pre_ip = parse_lldp_frame(&tx_buf[..pre_ip_len]).unwrap();
        assert_eq!(pre_ip.src_mac, DEV_MAC);
        assert_eq!(pre_ip.dst_mac, LLDP_NEAREST_BRIDGE_MAC);
        assert_eq!(pre_ip.chassis_mac(), Some(DEV_MAC));
        assert_eq!(pre_ip.port_id_str(), Some("eth0"));
        assert_eq!(pre_ip.system_name_str(), Some("node-lldp"));
        assert_eq!(pre_ip.system_desc_str(), Some("lemnos-mcu"));
        assert_eq!(pre_ip.ttl_secs, DEFAULT_LLDP_TTL_SECS);
        assert_eq!(pre_ip.mgmt_ipv4, None);
        assert_eq!(stack.lldp_stats().frames_sent, 1);

        // Complete DHCP handshake at t = 1_020 -> sync_active_ip arms immediate LLDP refresh.
        complete_dhcp_handshake(
            &mut stack,
            &server_cfg,
            1_020,
            &discover_copy[..discover_len],
        );
        assert_eq!(stack.active_ip(), Some(OFFERED_IP));
        assert_eq!(stack.lldp().unwrap().mgmt_ipv4(), Some(OFFERED_IP));

        // Drain mDNS startup announcement and PTR browse query first.
        let ann_len = stack.poll_tx(1_050, &mut tx_buf).unwrap().unwrap();
        assert_eq!(
            parse_eth_ipv4_udp(&tx_buf[..ann_len]).unwrap().udp.dst_port,
            MDNS_PORT
        );
        let ptr_len = stack.poll_tx(1_050, &mut tx_buf).unwrap().unwrap();
        assert_eq!(
            parse_eth_ipv4_udp(&tx_buf[..ptr_len]).unwrap().udp.dst_port,
            MDNS_PORT
        );

        // Priority 6: Updated LLDP frame emits with Management IPv4 TLV!
        let post_ip_len = stack.poll_tx(1_050, &mut tx_buf).unwrap().unwrap();
        let post_ip = parse_lldp_frame(&tx_buf[..post_ip_len]).unwrap();
        assert_eq!(post_ip.mgmt_ipv4, Some(OFFERED_IP));
        assert_eq!(post_ip.mgmt_if_index, Some(1));
        assert_eq!(post_ip.ttl_secs, DEFAULT_LLDP_TTL_SECS);
        assert_eq!(stack.lldp_stats().frames_sent, 2);
        assert_eq!(stack.poll_tx(1_050, &mut tx_buf), Ok(None));

        // Periodic LLDP cadence fires at 1_030 + 5_000 = 6_030 (DHCPACK landed at 1_020 + 10).
        assert_eq!(stack.lldp().unwrap().next_action_ms(), Some(6_030));
        let mut saw_periodic = false;
        for _ in 0..8 {
            let Some(len) = stack.poll_tx(6_030, &mut tx_buf).unwrap() else {
                break;
            };
            if let Ok(lldp) = parse_lldp_frame(&tx_buf[..len]) {
                assert_eq!(lldp.mgmt_ipv4, Some(OFFERED_IP));
                assert_eq!(lldp.ttl_secs, DEFAULT_LLDP_TTL_SECS);
                saw_periodic = true;
                break;
            }
        }
        assert!(saw_periodic);
        assert_eq!(stack.lldp_stats().frames_sent, 3);

        // Manual refresh emits immediately at t = 7_000.
        stack.trigger_lldp_refresh(7_000);
        let ref_len = stack.poll_tx(7_000, &mut tx_buf).unwrap().unwrap();
        assert_eq!(
            parse_lldp_frame(&tx_buf[..ref_len]).unwrap().mgmt_ipv4,
            Some(OFFERED_IP)
        );
        assert_eq!(stack.lldp_stats().frames_sent, 4);

        // Graceful shutdown emits mDNS TTL=0 goodbye followed immediately by LLDP TTL=0 shutdown.
        stack.shutdown(8_000);
        let goodbye_len = stack.poll_tx(8_000, &mut tx_buf).unwrap().unwrap();
        assert_eq!(
            parse_eth_ipv4_udp(&tx_buf[..goodbye_len])
                .unwrap()
                .udp
                .dst_port,
            MDNS_PORT
        );
        assert_eq!(stack.next_action_ms(), 0);
        let sd_len = stack.poll_tx(8_000, &mut tx_buf).unwrap().unwrap();
        let sd = parse_lldp_frame(&tx_buf[..sd_len]).unwrap();
        assert!(sd.is_shutdown());
        assert_eq!(sd.ttl_secs, 0);
        assert_eq!(sd.mgmt_ipv4, Some(OFFERED_IP));
        assert_eq!(stack.lldp_stats().frames_sent, 5);
        assert_eq!(stack.lldp_stats().shutdown_frames_sent, 1);

        // No further LLDP frames emit after shutdown.
        assert_eq!(stack.poll_tx(20_000, &mut tx_buf), Ok(None));
        assert_eq!(stack.lldp_stats().frames_sent, 5);

        // Runtime set_lldp syncs active IPv4 immediately; link-down clears mgmt_ipv4.
        stack.set_lldp(Some(LldpAdvertiser::new(DEV_MAC)));
        assert_eq!(stack.lldp().unwrap().mgmt_ipv4(), Some(OFFERED_IP));
        assert!(stack.lldp_mut().is_some());
        let _ = stack.on_link_change(false, 21_000, &mut tx_buf).unwrap();
        assert_eq!(stack.lldp().unwrap().mgmt_ipv4(), None);

        stack.clear_lldp();
        assert_eq!(stack.lldp(), None);
        assert_eq!(stack.lldp_stats(), LldpStats::zero());
    }

    #[test]
    fn lldp_rx_neighbor_table_acl_shutdown_and_link_down_clear() {
        use crate::lldp::{LLDP_MIN_FRAME_LEN, build_lldp_frame};

        const SW_MAC: MacAddr = MacAddr::new([0x02, 0xCC, 0xDD, 0xEE, 0x00, 0x01]);
        const SW_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 254);
        const SVC: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-lldp-rx", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
                .with_ttl(60);
        const CONST_STACK: LanServiceStack<'static> = LanServiceStack::new(DEV_MAC, SVC)
            .with_acl(NetAclFilter::lan_only())
            .with_lldp_neighbors(LldpNeighborTable::new());
        const HAS_TBL: bool = CONST_STACK.lldp_neighbors().is_some();
        const INIT_STATS: LldpNeighborStats = CONST_STACK.lldp_neighbor_stats();

        let has_tbl = HAS_TBL;
        let init_stats = INIT_STATS;
        assert!(has_tbl);
        assert_eq!(init_stats, LldpNeighborStats::zero());

        // Bare stack without LLDP neighbor table returns zero stats and 0 snapshot/prune counts.
        let mut bare: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, SVC);
        let mut snap = [LldpNeighbor::EMPTY; 4];
        assert_eq!(bare.lldp_neighbors(), None);
        assert_eq!(bare.lldp_neighbors_mut(), None);
        assert_eq!(bare.lldp_neighbor_stats(), LldpNeighborStats::zero());
        assert_eq!(bare.snapshot_lldp_neighbors(1_000, &mut snap), 0);
        assert_eq!(bare.prune_lldp_neighbors(1_000), 0);

        let mut stack = CONST_STACK;
        let mut rx_buf = [0u8; 256];
        let mut tx_buf = [0u8; 512];
        stack.set_link_up(true, 1_000);

        // 1. Valid PoE switch LLDP frame traverses NetAclFilter::lan_only() into LldpNeighborTable.
        let sw_len = build_lldp_frame(
            SW_MAC,
            Some("Gi0/1"),
            120,
            Some("sw-poe-01"),
            Some("managed-poe-switch"),
            Some(SW_IP),
            5,
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..sw_len], 1_100, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.acl_stats().allowed, 1);
        assert_eq!(stack.lldp_neighbor_stats().frames_accepted, 1);
        assert_eq!(stack.lldp_neighbor_stats().neighbors_added, 1);
        assert_eq!(stack.lldp_neighbor_stats().active_neighbors, 1);

        assert_eq!(stack.snapshot_lldp_neighbors(1_100, &mut snap), 1);
        assert_eq!(snap[0].chassis_mac(), Some(SW_MAC));
        assert_eq!(snap[0].port_id_str(), Some("Gi0/1"));
        assert_eq!(snap[0].system_name(), Some("sw-poe-01"));
        assert_eq!(snap[0].mgmt_ipv4(), Some(SW_IP));
        assert_eq!(snap[0].mgmt_if_index(), Some(5));
        assert_eq!(snap[0].ttl_secs(), 120);

        // 2. Own-MAC LLDP echo is ignored without modifying neighbor table stats.
        let echo_len = build_lldp_frame(
            DEV_MAC,
            Some("eth0"),
            120,
            Some("node-lldp-rx"),
            None,
            None,
            1,
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..echo_len], 1_200, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.lldp_neighbor_stats().frames_accepted, 1);
        assert_eq!(stack.lldp_neighbor_stats().active_neighbors, 1);

        // 3. Truncated LLDP frame (< LLDP_MIN_FRAME_LEN) is denied by ACL (denied_malformed).
        let mut trunc_lldp = [0u8; LLDP_MIN_FRAME_LEN - 1];
        trunc_lldp[12..14].copy_from_slice(&ETHERTYPE_LLDP.to_be_bytes());
        assert_eq!(
            stack.handle_ethernet_frame(&trunc_lldp, 1_300, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.acl_stats().denied_malformed, 1);
        assert_eq!(stack.lldp_neighbor_stats().frames_rejected, 0);

        // 4. With ACL disabled, malformed LLDP frame (>= 14 bytes) increments frames_rejected.
        stack.clear_acl();
        let mut bad_lldp = [0u8; 32];
        bad_lldp[12..14].copy_from_slice(&ETHERTYPE_LLDP.to_be_bytes());
        assert_eq!(
            stack.handle_ethernet_frame(&bad_lldp, 1_350, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.lldp_neighbor_stats().frames_rejected, 1);

        // 5. Switch TTL = 0 shutdown frame immediately evicts the neighbor.
        stack.set_acl(Some(NetAclFilter::lan_only()));
        let sd_len =
            build_lldp_frame(SW_MAC, Some("Gi0/1"), 0, None, None, None, 1, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..sd_len], 1_400, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.lldp_neighbor_stats().neighbors_evicted_shutdown, 1);
        assert_eq!(stack.lldp_neighbor_stats().active_neighbors, 0);
        assert_eq!(stack.snapshot_lldp_neighbors(1_400, &mut snap), 0);

        // 6. Re-add neighbor, then verify link-down clears the table.
        let sw_len2 = build_lldp_frame(
            SW_MAC,
            Some("Gi0/1"),
            60,
            Some("sw-poe-01"),
            None,
            Some(SW_IP),
            5,
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..sw_len2], 2_000, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.lldp_neighbor_stats().active_neighbors, 1);
        stack.set_link_up(false, 2_500);
        assert_eq!(stack.lldp_neighbor_stats().active_neighbors, 0);
        assert_eq!(stack.snapshot_lldp_neighbors(2_500, &mut snap), 0);

        // 7. with_allow_lldp(false) blocks LLDP at ACL before touching LldpNeighborTable.
        stack.set_acl(Some(NetAclFilter::lan_only().with_allow_lldp(false)));
        stack.set_link_up(true, 3_000);
        let prev_accepted = stack.lldp_neighbor_stats().frames_accepted;
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..sw_len2], 3_100, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.acl_stats().denied_ip, 1);
        assert_eq!(stack.lldp_neighbor_stats().frames_accepted, prev_accepted);
        assert_eq!(stack.lldp_neighbor_stats().active_neighbors, 0);

        // Runtime set_lldp_neighbors / lldp_neighbors_mut / prune_lldp_neighbors / clear_lldp_neighbors.
        stack.set_acl(Some(NetAclFilter::lan_only()));
        stack.set_lldp_neighbors(Some(LldpNeighborTable::new()));
        assert!(stack.lldp_neighbors_mut().is_some());
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..sw_len2], 4_000, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.prune_lldp_neighbors(64_000), 1);
        assert_eq!(stack.lldp_neighbor_stats().neighbors_expired, 1);
        stack.clear_lldp_neighbors();
        assert_eq!(stack.lldp_neighbors(), None);
        assert_eq!(stack.lldp_neighbor_stats(), LldpNeighborStats::zero());
    }

    #[test]
    fn wol_l2_and_udp_magic_packet_secureon_acl_and_mismatch_handling() {
        use crate::wol::{
            WOL_L2_FRAME_LEN, WOL_L2_MAX_FRAME_LEN, WOL_UDP_MAX_FRAME_LEN, WOL_UDP_PORT,
            WolPassword, build_wol_l2_frame, build_wol_udp_frame,
        };

        const SECRET: WolPassword = WolPassword::Len6([0x10, 0x20, 0x30, 0x40, 0x50, 0x60]);
        const WRONG_SECRET: WolPassword = WolPassword::Len6([0x10, 0x20, 0x30, 0x40, 0x50, 0x61]);
        const OTHER_TARGET: MacAddr = MacAddr::new([0x02, 0x99, 0x88, 0x77, 0x66, 0x55]);
        const SVC: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-wol", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
                .with_ttl(60);
        const CONST_STACK: LanServiceStack<'static> = LanServiceStack::new(DEV_MAC, SVC)
            .with_wol(WolDetector::new(DEV_MAC).with_password(SECRET));
        const HAS_WOL: bool = CONST_STACK.wol().is_some();
        const INIT_WOL_STATS: WolStats = CONST_STACK.wol_stats();

        let has_wol = HAS_WOL;
        let init_wol_stats = INIT_WOL_STATS;
        assert!(has_wol);
        assert_eq!(init_wol_stats, WolStats::zero());

        // Bare stack without WoL reports None and zero stats.
        let mut bare: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, SVC);
        assert_eq!(bare.wol(), None);
        assert_eq!(bare.wol_mut(), None);
        assert_eq!(bare.wol_stats(), WolStats::zero());

        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DHCPV4_CLIENT_PORT).unwrap();
        acl.allow_udp_port(WOL_UDP_PORT).unwrap();
        acl.allow_udp_port(5_800).unwrap();

        let mut stack = CONST_STACK.with_acl(acl);
        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut l2_buf = [0u8; WOL_L2_MAX_FRAME_LEN];
        let mut udp_buf = [0u8; WOL_UDP_MAX_FRAME_LEN];
        let mut rx_buf = [0u8; 256];

        // While link is down, incoming WoL frames are ignored before ACL or detector.
        let l2_ok_len = build_wol_l2_frame(PEER_MAC, DEV_MAC, SECRET, &mut l2_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&l2_buf[..l2_ok_len], 500, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.wol_stats(), WolStats::zero());
        assert_eq!(stack.acl_stats(), AclStats::zero());

        // Bring link up and acquire IPv4 address via DHCP.
        let discover_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..discover_len]);
        assert_eq!(stack.active_ip(), Some(OFFERED_IP));

        // 1. Valid Layer 2 (0x0842) magic packet with SecureOn wakes node through lan_only() ACL.
        assert_eq!(
            stack.handle_ethernet_frame(&l2_buf[..l2_ok_len], 1_100, 0, &mut tx_buf),
            LanStackAction::WakeOnLan {
                src_mac: PEER_MAC,
                src_ip: None,
                transport: WolTransport::EtherType,
            }
        );

        // 2. Valid UDP port 9 magic packet with SecureOn wakes node and carries src_ip.
        let udp_ok_len = build_wol_udp_frame(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            WOL_UDP_PORT,
            DEV_MAC,
            SECRET,
            &mut udp_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&udp_buf[..udp_ok_len], 1_110, 0, &mut tx_buf),
            LanStackAction::WakeOnLan {
                src_mac: PEER_MAC,
                src_ip: Some(PEER_IP),
                transport: WolTransport::Udp {
                    dst_port: WOL_UDP_PORT,
                },
            }
        );

        // 3. Wrong SecureOn password over UDP port 9 is consumed (does NOT leak to ForwardUdp).
        let bad_pw_len = build_wol_udp_frame(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            WOL_UDP_PORT,
            DEV_MAC,
            WRONG_SECRET,
            &mut udp_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&udp_buf[..bad_pw_len], 1_120, 0, &mut tx_buf),
            LanStackAction::None
        );

        // 4. Target MAC mismatch over UDP port 9 is consumed (does NOT leak to ForwardUdp).
        let wrong_mac_len = build_wol_udp_frame(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            WOL_UDP_PORT,
            OTHER_TARGET,
            SECRET,
            &mut udp_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&udp_buf[..wrong_mac_len], 1_130, 0, &mut tx_buf),
            LanStackAction::None
        );

        // 5. Malformed payload on UDP port 9 is consumed (does NOT leak to ForwardUdp).
        let bad_udp_params =
            UdpFrameParams::new(PEER_MAC, DEV_MAC, PEER_IP, OFFERED_IP, 41_000, WOL_UDP_PORT);
        let bad_udp_len = build_eth_ipv4_udp(&bad_udp_params, b"not-magic", &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..bad_udp_len], 1_140, 0, &mut tx_buf),
            LanStackAction::None
        );

        // 6. Unrelated application UDP on port 5800 reaches ForwardUdp without altering WoL stats.
        let app_params = UdpFrameParams::new(PEER_MAC, DEV_MAC, PEER_IP, OFFERED_IP, 41_001, 5_800);
        let app_len = build_eth_ipv4_udp(&app_params, b"app-ok", &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..app_len], 1_150, 0, &mut tx_buf),
            LanStackAction::ForwardUdp {
                src_ip: PEER_IP,
                src_port: 41_001,
                dst_port: 5_800,
                payload_offset: ETH_IPV4_UDP_HEADER_LEN,
                payload_len: 6,
            }
        );

        assert_eq!(
            stack.wol_stats(),
            WolStats {
                wakes_matched: 2,
                l2_wakes_matched: 1,
                udp_wakes_matched: 1,
                rejected_target_mismatch: 1,
                rejected_bad_password: 1,
                rejected_malformed: 1,
            }
        );

        // 7. ACL blocks public-IP UDP WoL and truncated L2 WoL before WolDetector sees them.
        let stats_before_acl = stack.wol_stats();
        let pub_udp_len = build_wol_udp_frame(
            PEER_MAC,
            DEV_MAC,
            Ipv4Addr::new(198, 51, 100, 9),
            OFFERED_IP,
            WOL_UDP_PORT,
            DEV_MAC,
            SECRET,
            &mut udp_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&udp_buf[..pub_udp_len], 1_160, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(
            stack.handle_ethernet_frame(&l2_buf[..WOL_L2_FRAME_LEN - 1], 1_170, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.wol_stats(), stats_before_acl);
        assert_eq!(stack.acl_stats().denied_ip, 1);
        assert_eq!(stack.acl_stats().denied_malformed, 1);

        // 8. Disabling L2 WoL in ACL blocks 0x0842 before WolDetector sees it.
        stack.set_acl(Some(NetAclFilter::lan_only().with_allow_wol(false)));
        assert_eq!(
            stack.handle_ethernet_frame(&l2_buf[..l2_ok_len], 1_180, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.acl_stats().denied_ip, 1);
        assert_eq!(stack.wol_stats(), stats_before_acl);

        // 9. Runtime set_wol, wol_mut, and clear_wol management.
        stack.clear_acl();
        stack.set_wol(Some(WolDetector::new(DEV_MAC)));
        assert!(stack.wol_mut().is_some());
        assert_eq!(
            stack.handle_ethernet_frame(&l2_buf[..l2_ok_len], 1_190, 0, &mut tx_buf),
            LanStackAction::WakeOnLan {
                src_mac: PEER_MAC,
                src_ip: None,
                transport: WolTransport::EtherType,
            }
        );
        assert_eq!(stack.wol_stats().wakes_matched, 1);

        stack.clear_wol();
        assert_eq!(stack.wol(), None);
        assert_eq!(stack.wol_stats(), WolStats::zero());
    }

    #[test]
    fn acd_dhcp_conflict_defense_retreat_and_standalone_probing() {
        use crate::acd::{
            ACD_DEFEND_INTERVAL_MS, ACD_FRAME_LEN, AcdMonitor, AcdState, AcdStats,
            build_acd_announcement_frame,
        };

        const CANDIDATE_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 99);
        const SVC: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-acd", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
                .with_ttl(60);
        const CONST_STACK: LanServiceStack<'static> =
            LanServiceStack::new(DEV_MAC, SVC).with_acd(AcdMonitor::new(DEV_MAC));
        const HAS_ACD: bool = CONST_STACK.acd().is_some();
        const INIT_ACD_STATS: AcdStats = CONST_STACK.acd_stats();

        let has_acd = HAS_ACD;
        let init_acd_stats = INIT_ACD_STATS;
        assert!(has_acd);
        assert_eq!(init_acd_stats, AcdStats::zero());

        // Bare stack without ACD reports None and zero stats.
        let mut bare: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, SVC);
        assert_eq!(bare.acd(), None);
        assert_eq!(bare.acd_mut(), None);
        assert_eq!(bare.acd_stats(), AcdStats::zero());

        let mut stack = CONST_STACK;
        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 128];
        let mut conflict_buf = [0u8; ACD_FRAME_LEN];
        let conflict_len =
            build_acd_announcement_frame(PEER_MAC, OFFERED_IP, &mut conflict_buf).unwrap();

        // While link is down, conflicting ARP frames are ignored.
        assert_eq!(
            stack.handle_ethernet_frame(&conflict_buf[..conflict_len], 500, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.acd_stats(), AcdStats::zero());

        // Link up + DHCP handshake automatically arms AcdMonitor in Active for OFFERED_IP.
        let discover_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..discover_len]);
        assert_eq!(stack.active_ip(), Some(OFFERED_IP));
        assert_eq!(stack.acd().unwrap().state(), AcdState::Active);
        assert_eq!(stack.acd().unwrap().candidate_ip(), Some(OFFERED_IP));

        // Drain initial mDNS announcement + PTR browse query at t = 1_050 so next_action_ms = 2_050.
        let _ = stack.poll_tx(1_050, &mut tx_buf).unwrap().unwrap();
        let _ = stack.poll_tx(1_050, &mut tx_buf).unwrap().unwrap();
        assert_eq!(stack.next_action_ms(), 2_050);

        // Normal ARP request from PEER_IP targeting OFFERED_IP is answered normally (not a conflict).
        let normal_arp_len = build_arp_request_frame(PEER_MAC, PEER_IP, OFFERED_IP, &mut rx_buf);
        let LanStackAction::SendFrame(reply_len) =
            stack.handle_ethernet_frame(&rx_buf[..normal_arp_len], 1_080, 0, &mut tx_buf)
        else {
            panic!("expected normal ARP reply");
        };
        assert_eq!(reply_len, ACD_FRAME_LEN);
        let (_, reply_payload) = EthernetHeader::parse(&tx_buf[..reply_len]).unwrap();
        assert_eq!(
            ArpPacket::parse(reply_payload).unwrap().opcode,
            ArpOpcode::Reply
        );
        assert_eq!(stack.lookup_arp(PEER_IP, 1_080), Some(PEER_MAC));
        assert_eq!(stack.acd_stats().conflicts_detected, 0);

        // 1. Conflicting peer ARP claiming OFFERED_IP triggers immediate ARP defense announcement.
        let LanStackAction::SendFrame(def1_len) =
            stack.handle_ethernet_frame(&conflict_buf[..conflict_len], 2_000, 0, &mut tx_buf)
        else {
            panic!("expected RFC 5227 ARP defense announcement");
        };
        assert_eq!(def1_len, ACD_FRAME_LEN);
        let (def1_eth, def1_payload) = EthernetHeader::parse(&tx_buf[..def1_len]).unwrap();
        assert_eq!(def1_eth.dst_mac, MacAddr::BROADCAST);
        assert_eq!(def1_eth.src_mac, DEV_MAC);
        let def1_arp = ArpPacket::parse(def1_payload).unwrap();
        assert!(def1_arp.is_announcement());
        assert_eq!(def1_arp.sender_mac, DEV_MAC);
        assert_eq!(def1_arp.sender_ip, OFFERED_IP);
        assert!(stack.acd().unwrap().is_active());
        assert_eq!(stack.lookup_arp(OFFERED_IP, 2_000), None);

        // 2. Conflict AFTER DEFEND_INTERVAL (> 10 s) defends again instead of retreating.
        let after_defend_ms = 2_000 + u64::from(ACD_DEFEND_INTERVAL_MS) + 1;
        let LanStackAction::SendFrame(def2_len) = stack.handle_ethernet_frame(
            &conflict_buf[..conflict_len],
            after_defend_ms,
            0,
            &mut tx_buf,
        ) else {
            panic!("expected second RFC 5227 ARP defense after DEFEND_INTERVAL");
        };
        assert_eq!(def2_len, ACD_FRAME_LEN);
        assert!(stack.acd().unwrap().is_active());

        // 3. Second conflict WITHIN DEFEND_INTERVAL triggers LanStackAction::AddressConflict retreat.
        let within_defend_ms = after_defend_ms + 5_000;
        assert_eq!(
            stack.handle_ethernet_frame(
                &conflict_buf[..conflict_len],
                within_defend_ms,
                0,
                &mut tx_buf
            ),
            LanStackAction::AddressConflict {
                conflict_ip: OFFERED_IP,
                peer_mac: PEER_MAC,
            }
        );
        assert_eq!(
            stack.acd().unwrap().state(),
            AcdState::Conflicted { peer_mac: PEER_MAC }
        );
        assert_eq!(
            stack.acd_stats(),
            AcdStats {
                probes_sent: 0,
                announcements_sent: 2,
                conflicts_detected: 3,
                defenses_sent: 2,
                retreats: 1,
            }
        );

        // 4. Runtime set_acd syncs active IP immediately; standalone start_probing drives
        //    3 probes + 2 announcements via poll_tx -> Active.
        let mut stack2: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, SVC);
        let d2 = stack2.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack2, &server_cfg, 1_020, &tx_buf[..d2]);
        let _ = stack2.poll_tx(1_050, &mut tx_buf).unwrap().unwrap();
        let _ = stack2.poll_tx(1_050, &mut tx_buf).unwrap().unwrap();
        assert_eq!(stack2.next_action_ms(), 2_050);

        stack2.set_acd(Some(
            AcdMonitor::new(DEV_MAC)
                .with_probe_interval_ms(100)
                .with_announce_wait_ms(200)
                .with_announce_interval_ms(100),
        ));
        assert_eq!(stack2.acd().unwrap().state(), AcdState::Active);
        assert_eq!(stack2.acd().unwrap().candidate_ip(), Some(OFFERED_IP));

        stack2
            .acd_mut()
            .unwrap()
            .start_probing(CANDIDATE_IP, 1_100)
            .unwrap();
        for (ts, expect_probe) in [
            (1_100u64, true),
            (1_200, true),
            (1_300, true),
            (1_500, false),
            (1_600, false),
        ] {
            assert_eq!(stack2.next_action_ms(), ts);
            let len = stack2.poll_tx(ts, &mut tx_buf).unwrap().unwrap();
            assert_eq!(len, ACD_FRAME_LEN);
            let (_, payload) = EthernetHeader::parse(&tx_buf[..len]).unwrap();
            let arp = ArpPacket::parse(payload).unwrap();
            if expect_probe {
                assert!(arp.is_probe());
                assert_eq!(arp.target_ip, CANDIDATE_IP);
            } else {
                assert!(arp.is_announcement());
                assert_eq!(arp.sender_ip, CANDIDATE_IP);
            }
        }
        assert_eq!(stack2.acd().unwrap().state(), AcdState::Active);
        assert_eq!(stack2.acd().unwrap().next_action_ms(), None);
        assert_eq!(stack2.next_action_ms(), 2_050);
        assert_eq!(stack2.acd_stats().probes_sent, 3);
        assert_eq!(stack2.acd_stats().announcements_sent, 2);

        // Link-down resets ACD to Idle while preserving stats; clear_acd removes the monitor.
        stack2.set_link_up(false, 1_700);
        assert_eq!(stack2.acd().unwrap().state(), AcdState::Idle);
        assert_eq!(stack2.acd().unwrap().candidate_ip(), None);
        assert_eq!(stack2.acd_stats().probes_sent, 3);

        stack2.clear_acd();
        assert_eq!(stack2.acd(), None);
        assert_eq!(stack2.acd_stats(), AcdStats::zero());
    }

    #[test]
    fn ptp_l2_and_udp_two_step_sync_through_lan_stack_and_acl() {
        use crate::ptp::{
            PTP_FLAG_TWO_STEP, PTP_IPV4_MULTICAST_IP, PTP_IPV4_MULTICAST_MAC,
            PTP_L2_EVENT_FRAME_LEN, PTP_L2_MULTICAST_MAC, PTP_UDP_EVENT_FRAME_LEN,
            PTP_UDP_EVENT_PORT, PTP_UDP_GENERAL_PORT, PtpHeader, PtpMessage, PtpMessageType,
            PtpPortIdentity, PtpStats, PtpTimestamp, PtpTransport, PtpV2Client, build_ptp_l2_frame,
            build_ptp_udp_frame, parse_ptp_ethernet_frame,
        };

        const SVC: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-ptp", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
                .with_ttl(60);
        const CONST_STACK: LanServiceStack<'static> = LanServiceStack::new(DEV_MAC, SVC)
            .with_ptp(PtpV2Client::new(DEV_MAC).with_filter_shift(0));
        const HAS_PTP: bool = CONST_STACK.ptp().is_some();
        const INIT_PTP_STATS: PtpStats = CONST_STACK.ptp_stats();

        let has_ptp = HAS_PTP;
        let init_ptp_stats = INIT_PTP_STATS;
        assert!(has_ptp);
        assert_eq!(init_ptp_stats, PtpStats::zero());
        assert_eq!(CONST_STACK.ptp_sample(), None);

        let master_port = PtpPortIdentity::from_mac(SERVER_MAC, 1);
        let slave_port = PtpPortIdentity::from_mac(DEV_MAC, 1);
        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut ptp_buf = [0u8; 128];

        // 1. Layer 2 two-step PTPv2 through NetAclFilter::lan_only() (L2 PTP allowed by default).
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DHCPV4_CLIENT_PORT).unwrap();
        let mut stack = CONST_STACK.with_acl(acl);
        let discover_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..discover_len]);
        assert_eq!(stack.active_ip(), Some(OFFERED_IP));
        assert_eq!(stack.ptp().unwrap().local_ip(), Some(OFFERED_IP));

        // Drain initial mDNS announcement + PTR browse query at t = 1_050.
        let _ = stack.poll_tx(1_050, &mut tx_buf).unwrap().unwrap();
        let _ = stack.poll_tx(1_050, &mut tx_buf).unwrap().unwrap();

        // Master sends L2 2-step Sync (t1 = 2.000_000 s, true offset = +40_000 ns, delay = 10_000 ns).
        // Slave receives at t2 = 2.000_050 s = 2_000_050 us.
        let mut sync_hdr = PtpHeader::new(PtpMessageType::Sync, 0, master_port, 1);
        sync_hdr.flags = PTP_FLAG_TWO_STEP;
        let sync_msg = PtpMessage::Sync {
            header: sync_hdr,
            origin_timestamp: PtpTimestamp::ZERO,
        };
        let sync_len =
            build_ptp_l2_frame(SERVER_MAC, PTP_L2_MULTICAST_MAC, &sync_msg, &mut ptp_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&ptp_buf[..sync_len], 1_100, 2_000_050, &mut tx_buf),
            LanStackAction::None
        );

        let fup_msg = PtpMessage::FollowUp {
            header: PtpHeader::new(PtpMessageType::FollowUp, 0, master_port, 1),
            precise_origin_timestamp: PtpTimestamp::from_total_ns(2_000_000_000),
        };
        let fup_len =
            build_ptp_l2_frame(SERVER_MAC, PTP_L2_MULTICAST_MAC, &fup_msg, &mut ptp_buf).unwrap();
        let LanStackAction::PtpUpdated(s1) =
            stack.handle_ethernet_frame(&ptp_buf[..fup_len], 1_100, 2_000_055, &mut tx_buf)
        else {
            panic!("expected PtpUpdated after L2 Follow_Up");
        };
        assert_eq!(s1.offset_ns, 50_000);
        assert_eq!(s1.mean_path_delay_ns, 0);
        assert_eq!(stack.next_action_ms(), 1_100);

        // Emit Delay_Req via poll_ptp_tx with precise nanosecond timestamp t3 = 2_001_000_000.
        let req_len = stack
            .poll_ptp_tx(1_100, 2_001_000_000, &mut tx_buf)
            .unwrap()
            .unwrap();
        assert_eq!(req_len, PTP_L2_EVENT_FRAME_LEN);
        let parsed_req = parse_ptp_ethernet_frame(&tx_buf[..req_len]).unwrap();
        assert_eq!(parsed_req.transport, PtpTransport::Layer2);
        assert_eq!(parsed_req.message.header().sequence_id, 0);

        // Master receives Delay_Req at t4 = 2_001_000_000 - 40_000 + 10_000 = 2_000_970_000.
        let resp_msg = PtpMessage::DelayResp {
            header: PtpHeader::new(PtpMessageType::DelayResp, 0, master_port, 0),
            receive_timestamp: PtpTimestamp::from_total_ns(2_000_970_000),
            requesting_port_identity: slave_port,
        };
        let resp_len =
            build_ptp_l2_frame(SERVER_MAC, PTP_L2_MULTICAST_MAC, &resp_msg, &mut ptp_buf).unwrap();
        let LanStackAction::PtpUpdated(s2) =
            stack.handle_ethernet_frame(&ptp_buf[..resp_len], 1_105, 2_001_050, &mut tx_buf)
        else {
            panic!("expected PtpUpdated after L2 Delay_Resp");
        };
        assert_eq!(s2.mean_path_delay_ns, 10_000);
        assert_eq!(s2.offset_ns, 40_000);
        assert_eq!(stack.ptp_sample(), Some(s2));

        // Disabling L2 PTP in ACL blocks 0x88F7 before PtpV2Client sees it.
        let stats_before_deny = stack.ptp_stats();
        stack.set_acl(Some(NetAclFilter::lan_only().with_allow_ptp(false)));
        assert_eq!(
            stack.handle_ethernet_frame(&ptp_buf[..resp_len], 1_200, 3_000_000, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.ptp_stats(), stats_before_deny);
        assert_eq!(stack.acl_stats().denied_ip, 1);
        assert!(stack.ptp_mut().is_some());

        // 2. UDPv4 two-step PTPv2 through NetAclFilter::lan_only() + ports 319/320.
        let mut udp_acl = NetAclFilter::lan_only();
        udp_acl.allow_udp_port(PTP_UDP_EVENT_PORT).unwrap();
        udp_acl.allow_udp_port(PTP_UDP_GENERAL_PORT).unwrap();
        stack.set_acl(Some(udp_acl));
        stack.set_ptp(Some(
            PtpV2Client::new(DEV_MAC)
                .with_transport(PtpTransport::UdpIpv4)
                .with_filter_shift(0),
        ));
        assert_eq!(stack.ptp().unwrap().local_ip(), Some(OFFERED_IP));

        let udp_sync_len = build_ptp_udp_frame(
            SERVER_MAC,
            SERVER_IP,
            PTP_IPV4_MULTICAST_MAC,
            PTP_IPV4_MULTICAST_IP,
            &sync_msg,
            &mut ptp_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&ptp_buf[..udp_sync_len], 1_300, 2_000_050, &mut tx_buf),
            LanStackAction::None
        );
        let udp_fup_len = build_ptp_udp_frame(
            SERVER_MAC,
            SERVER_IP,
            PTP_IPV4_MULTICAST_MAC,
            PTP_IPV4_MULTICAST_IP,
            &fup_msg,
            &mut ptp_buf,
        )
        .unwrap();
        let LanStackAction::PtpUpdated(u1) =
            stack.handle_ethernet_frame(&ptp_buf[..udp_fup_len], 1_300, 2_000_055, &mut tx_buf)
        else {
            panic!("expected PtpUpdated after UDP Follow_Up");
        };
        assert_eq!(u1.offset_ns, 50_000);

        // poll_tx emits UDPv4 Delay_Req with tx_ts_ns = 1_300 * 1_000_000 = 1_300_000_000.
        let udp_req_len = stack.poll_tx(1_300, &mut tx_buf).unwrap().unwrap();
        assert_eq!(udp_req_len, PTP_UDP_EVENT_FRAME_LEN);
        let parsed_udp_req = parse_ptp_ethernet_frame(&tx_buf[..udp_req_len]).unwrap();
        assert_eq!(parsed_udp_req.transport, PtpTransport::UdpIpv4);
        assert_eq!(parsed_udp_req.src_ip, Some(OFFERED_IP));

        // Master receives Delay_Req at t4 = 1_300_000_000 - 40_000 + 10_000 = 1_299_970_000.
        let udp_resp_msg = PtpMessage::DelayResp {
            header: PtpHeader::new(PtpMessageType::DelayResp, 0, master_port, 0),
            receive_timestamp: PtpTimestamp::from_total_ns(1_299_970_000),
            requesting_port_identity: slave_port,
        };
        let udp_resp_len = build_ptp_udp_frame(
            SERVER_MAC,
            SERVER_IP,
            PTP_IPV4_MULTICAST_MAC,
            PTP_IPV4_MULTICAST_IP,
            &udp_resp_msg,
            &mut ptp_buf,
        )
        .unwrap();
        let LanStackAction::PtpUpdated(u2) =
            stack.handle_ethernet_frame(&ptp_buf[..udp_resp_len], 1_305, 1_305_000, &mut tx_buf)
        else {
            panic!("expected PtpUpdated after UDP Delay_Resp");
        };
        assert_eq!(u2.mean_path_delay_ns, 10_000);
        assert_eq!(u2.offset_ns, 40_000);

        // Link-down resets PTP sample and local IP while preserving stats; clear_ptp removes it.
        stack.set_link_up(false, 1_400);
        assert_eq!(stack.ptp_sample(), None);
        assert_eq!(stack.ptp().unwrap().local_ip(), None);
        assert_eq!(stack.ptp_stats().delay_resp_received, 1);

        stack.clear_ptp();
        assert_eq!(stack.ptp(), None);
        assert_eq!(stack.ptp_stats(), PtpStats::zero());
    }

    #[test]
    fn health_snapshot_subsystem_bitmask_toggles() {
        use crate::udp_beacon::BeaconTarget;

        const SVC: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-health", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
                .with_ttl(60);

        let mut stack: LanServiceStack<'static, 4, 8> = LanServiceStack::new(DEV_MAC, SVC);
        let base_mask =
            LAN_SUBSYSTEM_AUTO_IP | LAN_SUBSYSTEM_ARP | LAN_SUBSYSTEM_ICMP | LAN_SUBSYSTEM_MDNS;

        let s0 = stack.health_snapshot(100);
        assert_eq!(s0.captured_ms, 100);
        assert_eq!(s0.active_subsystems, base_mask);
        assert_eq!(s0.active_subsystem_count(), 4);
        assert!(s0.has_subsystem(base_mask));
        assert!(!s0.has_subsystem(LAN_SUBSYSTEM_SNTP));
        assert!(!s0.has_subsystem(LAN_SUBSYSTEM_PTP));
        assert!(!s0.has_subsystem(LAN_SUBSYSTEM_IGMP));
        assert!(!s0.has_subsystem(LAN_SUBSYSTEM_LLDP_TX));
        assert!(!s0.has_subsystem(LAN_SUBSYSTEM_LLDP_RX));
        assert!(!s0.has_subsystem(LAN_SUBSYSTEM_ACD));
        assert!(!s0.has_subsystem(LAN_SUBSYSTEM_ACL));
        assert!(!s0.has_subsystem(LAN_SUBSYSTEM_BEACON_TX));
        assert!(!s0.has_subsystem(LAN_SUBSYSTEM_BEACON_RX));
        assert!(!s0.has_subsystem(LAN_SUBSYSTEM_WOL));
        assert!(!s0.has_subsystem(LAN_SUBSYSTEM_HEALTH_PEERS));
        assert!(!s0.has_subsystem(LAN_SUBSYSTEM_UDP_DIAG));

        // Enable SNTP via builder.
        stack = stack.with_sntp(2, *b"LOCL");
        let s1 = stack.health_snapshot(200);
        assert!(s1.has_subsystem(LAN_SUBSYSTEM_SNTP));
        assert_eq!(s1.active_subsystem_count(), 5);

        // Attach every optional subsystem one by one and check bitmask & count.
        stack.set_ptp(Some(PtpV2Client::new(DEV_MAC)));
        assert!(stack.health_snapshot(201).has_subsystem(LAN_SUBSYSTEM_PTP));
        assert_eq!(stack.health_snapshot(201).active_subsystem_count(), 6);

        stack.set_igmp(Some(IgmpV2Client::new()));
        assert!(stack.health_snapshot(202).has_subsystem(LAN_SUBSYSTEM_IGMP));
        assert_eq!(stack.health_snapshot(202).active_subsystem_count(), 7);

        stack.set_lldp(Some(LldpAdvertiser::new(DEV_MAC)));
        assert!(
            stack
                .health_snapshot(203)
                .has_subsystem(LAN_SUBSYSTEM_LLDP_TX)
        );
        assert_eq!(stack.health_snapshot(203).active_subsystem_count(), 8);

        stack.set_lldp_neighbors(Some(LldpNeighborTable::new()));
        assert!(
            stack
                .health_snapshot(204)
                .has_subsystem(LAN_SUBSYSTEM_LLDP_RX)
        );
        assert_eq!(stack.health_snapshot(204).active_subsystem_count(), 9);

        stack.set_acd(Some(AcdMonitor::new(DEV_MAC)));
        assert!(stack.health_snapshot(205).has_subsystem(LAN_SUBSYSTEM_ACD));
        assert_eq!(stack.health_snapshot(205).active_subsystem_count(), 10);

        stack.set_acl(Some(NetAclFilter::lan_only()));
        assert!(stack.health_snapshot(206).has_subsystem(LAN_SUBSYSTEM_ACL));
        assert_eq!(stack.health_snapshot(206).active_subsystem_count(), 11);

        stack.set_beacon_tx(Some(UdpBroadcastBeacon::new(
            DEV_MAC,
            Ipv4Addr::UNSPECIFIED,
            5_900,
            5_900,
            BeaconTarget::LimitedBroadcast,
            1_000,
        )));
        assert!(
            stack
                .health_snapshot(207)
                .has_subsystem(LAN_SUBSYSTEM_BEACON_TX)
        );
        assert_eq!(stack.health_snapshot(207).active_subsystem_count(), 12);

        stack.set_beacon_rx(Some(UdpBroadcastBeaconRx::new(5_901)));
        assert!(
            stack
                .health_snapshot(208)
                .has_subsystem(LAN_SUBSYSTEM_BEACON_RX)
        );
        assert_eq!(stack.health_snapshot(208).active_subsystem_count(), 13);

        stack.set_wol(Some(WolDetector::new(DEV_MAC)));
        assert!(stack.health_snapshot(209).has_subsystem(LAN_SUBSYSTEM_WOL));
        assert_eq!(stack.health_snapshot(209).active_subsystem_count(), 14);

        stack.set_health_peers(Some(LanHealthPeerTable::new()));
        assert!(
            stack
                .health_snapshot(210)
                .has_subsystem(LAN_SUBSYSTEM_HEALTH_PEERS)
        );
        assert_eq!(stack.health_snapshot(210).active_subsystem_count(), 15);

        stack.set_udp_diag(Some(UdpDiagResponder::with_default_port()));
        let full = stack.health_snapshot(211);
        assert!(full.has_subsystem(LAN_SUBSYSTEM_UDP_DIAG));
        assert_eq!(full.active_subsystem_count(), 16);
        assert_eq!(full.active_subsystems, u16::MAX);

        // Clear all optional runtime subsystems and confirm only base + SNTP remain.
        stack.clear_ptp();
        stack.clear_igmp();
        stack.clear_lldp();
        stack.clear_lldp_neighbors();
        stack.clear_acd();
        stack.clear_acl();
        stack.clear_beacon_tx();
        stack.clear_beacon_rx();
        stack.clear_wol();
        stack.clear_health_peers();
        stack.clear_udp_diag();
        let cleared = stack.health_snapshot(212);
        assert_eq!(cleared.active_subsystems, base_mask | LAN_SUBSYSTEM_SNTP);
        assert_eq!(cleared.active_subsystem_count(), 5);
    }

    #[test]
    fn health_snapshot_verdict_transitions() {
        use crate::acd::{ACD_DEFEND_INTERVAL_MS, AcdState, build_acd_announcement_frame};
        use crate::ptp::{
            PTP_DEFAULT_SYNC_TIMEOUT_MS, PTP_FLAG_TWO_STEP, PTP_L2_MULTICAST_MAC, PtpHeader,
            PtpMessage, PtpMessageType, PtpPortIdentity, PtpTimestamp, build_ptp_l2_frame,
        };

        let svc = MdnsServiceConfig::new("node-verdict", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        // 1. Link-down -> Faulted; DHCP discovering (no IP) -> Faulted; DHCP bound -> Ready.
        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, svc);
        let s_down = stack.health_snapshot(500);
        assert_eq!(s_down.verdict, LanHealthVerdict::Faulted);
        assert_eq!(s_down.verdict.to_device_health(), DeviceHealth::Faulted);
        assert!(!s_down.link_up);
        assert_eq!(s_down.active_ip, None);

        let discover_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        let s_disc = stack.health_snapshot(1_000);
        assert_eq!(s_disc.verdict, LanHealthVerdict::Faulted);
        assert!(s_disc.link_up);
        assert_eq!(s_disc.active_ip, None);
        assert_eq!(s_disc.auto_ip_mode, AutoIpMode::DhcpDiscovering);

        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..discover_len]);
        let s_ready = stack.health_snapshot(1_050);
        assert_eq!(s_ready.verdict, LanHealthVerdict::Ready);
        assert!(s_ready.is_ready());
        assert_eq!(s_ready.verdict.to_device_health(), DeviceHealth::Healthy);
        assert_eq!(s_ready.active_ip, Some(OFFERED_IP));

        // 2. Link-local fallback -> Degraded.
        let mut ll_stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, svc);
        let _ = ll_stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        let mut now_ms = ll_stack.next_action_ms();
        for _ in 0..48 {
            let _ = ll_stack.poll_tx(now_ms, &mut tx_buf).unwrap();
            if ll_stack.auto_ip().link_local().is_active() {
                break;
            }
            now_ms = ll_stack.next_action_ms();
        }
        assert!(ll_stack.auto_ip().link_local().is_active());
        let s_ll = ll_stack.health_snapshot(now_ms);
        assert_eq!(s_ll.verdict, LanHealthVerdict::Degraded);
        assert!(s_ll.is_degraded());
        assert_eq!(s_ll.verdict.to_device_health(), DeviceHealth::Degraded);
        assert!(matches!(s_ll.auto_ip_mode, AutoIpMode::LinkLocalActive(_)));

        // 3. PTP installed unlocked -> Degraded; locked via Sync+Follow_Up -> Ready; timeout -> Degraded.
        stack.set_ptp(Some(PtpV2Client::new(DEV_MAC).with_filter_shift(0)));
        let s_ptp_unlocked = stack.health_snapshot(1_060);
        assert_eq!(s_ptp_unlocked.verdict, LanHealthVerdict::Degraded);
        assert!(!s_ptp_unlocked.ptp_locked);

        let master_port = PtpPortIdentity::from_mac(SERVER_MAC, 1);
        let mut sync_hdr = PtpHeader::new(PtpMessageType::Sync, 0, master_port, 1);
        sync_hdr.flags = PTP_FLAG_TWO_STEP;
        let sync_msg = PtpMessage::Sync {
            header: sync_hdr,
            origin_timestamp: PtpTimestamp::ZERO,
        };
        let fup_msg = PtpMessage::FollowUp {
            header: PtpHeader::new(PtpMessageType::FollowUp, 0, master_port, 1),
            precise_origin_timestamp: PtpTimestamp::from_total_ns(2_000_000_000),
        };
        let sync_len =
            build_ptp_l2_frame(SERVER_MAC, PTP_L2_MULTICAST_MAC, &sync_msg, &mut rx_buf).unwrap();
        let _ = stack.handle_ethernet_frame(&rx_buf[..sync_len], 1_100, 2_000_050, &mut tx_buf);
        let fup_len =
            build_ptp_l2_frame(SERVER_MAC, PTP_L2_MULTICAST_MAC, &fup_msg, &mut rx_buf).unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..fup_len], 1_100, 2_000_055, &mut tx_buf),
            LanStackAction::PtpUpdated(_)
        ));
        let s_ptp_locked = stack.health_snapshot(1_105);
        assert_eq!(s_ptp_locked.verdict, LanHealthVerdict::Ready);
        assert!(s_ptp_locked.ptp_locked);
        assert_eq!(s_ptp_locked.ptp_offset_ns, Some(50_000));

        let timeout_ms = 1_100 + u64::from(PTP_DEFAULT_SYNC_TIMEOUT_MS) + 1;
        let s_ptp_stale = stack.health_snapshot(timeout_ms);
        assert_eq!(s_ptp_stale.verdict, LanHealthVerdict::Degraded);
        assert!(!s_ptp_stale.ptp_locked);

        // Remove PTP to test ACL drop, malformed frame, ACD conflict/retreat, and shutdown cleanly.
        stack.clear_ptp();
        assert_eq!(
            stack.health_snapshot(1_200).verdict,
            LanHealthVerdict::Ready
        );

        // 4. ACL drop -> Degraded.
        let mut acl_stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, svc);
        let d = acl_stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut acl_stack, &server_cfg, 1_020, &tx_buf[..d]);
        acl_stack.set_acl(Some(NetAclFilter::lan_only()));
        assert_eq!(
            acl_stack.health_snapshot(1_050).verdict,
            LanHealthVerdict::Ready
        );
        let ext_icmp_len = build_icmp_echo_frame(
            PEER_MAC,
            DEV_MAC,
            Ipv4Addr::new(198, 51, 100, 9),
            OFFERED_IP,
            b"drop",
            &mut rx_buf,
        );
        assert_eq!(
            acl_stack.handle_ethernet_frame(&rx_buf[..ext_icmp_len], 1_060, 0, &mut tx_buf),
            LanStackAction::None
        );
        let s_acl = acl_stack.health_snapshot(1_060);
        assert_eq!(s_acl.verdict, LanHealthVerdict::Degraded);
        assert_eq!(s_acl.acl_denied, 1);
        assert_eq!(s_acl.malformed_frames, 0);

        // 5. Malformed frame (no ACL) -> Degraded.
        let mut mal_stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, svc);
        let d = mal_stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut mal_stack, &server_cfg, 1_020, &tx_buf[..d]);
        assert_eq!(
            mal_stack.health_snapshot(1_050).verdict,
            LanHealthVerdict::Ready
        );
        assert_eq!(
            mal_stack.handle_ethernet_frame(&[0u8; 6], 1_060, 0, &mut tx_buf),
            LanStackAction::None
        );
        let s_mal = mal_stack.health_snapshot(1_060);
        assert_eq!(s_mal.verdict, LanHealthVerdict::Degraded);
        assert_eq!(s_mal.malformed_frames, 1);

        // 6. ACD active conflict defense -> Degraded; second conflict within DEFEND_INTERVAL -> Faulted.
        let mut acd_stack: LanServiceStack<'_, 4, 8> =
            LanServiceStack::new(DEV_MAC, svc).with_acd(AcdMonitor::new(DEV_MAC));
        let d = acd_stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut acd_stack, &server_cfg, 1_020, &tx_buf[..d]);
        assert_eq!(
            acd_stack.health_snapshot(1_050).verdict,
            LanHealthVerdict::Ready
        );

        let conflict_len = build_acd_announcement_frame(PEER_MAC, OFFERED_IP, &mut rx_buf).unwrap();
        assert!(matches!(
            acd_stack.handle_ethernet_frame(&rx_buf[..conflict_len], 2_000, 0, &mut tx_buf),
            LanStackAction::SendFrame(_)
        ));
        let s_defended = acd_stack.health_snapshot(2_000);
        assert_eq!(s_defended.verdict, LanHealthVerdict::Degraded);
        assert_eq!(s_defended.acd_state, Some(AcdState::Active));
        assert_eq!(s_defended.acd_conflicts, 1);
        assert_eq!(s_defended.acd_retreats, 0);

        let within_defend = 2_000 + u64::from(ACD_DEFEND_INTERVAL_MS) - 1_000;
        assert_eq!(
            acd_stack.handle_ethernet_frame(&rx_buf[..conflict_len], within_defend, 0, &mut tx_buf),
            LanStackAction::AddressConflict {
                conflict_ip: OFFERED_IP,
                peer_mac: PEER_MAC,
            }
        );
        let s_retreated = acd_stack.health_snapshot(within_defend);
        assert_eq!(s_retreated.verdict, LanHealthVerdict::Faulted);
        assert_eq!(
            s_retreated.acd_state,
            Some(AcdState::Conflicted { peer_mac: PEER_MAC })
        );
        assert_eq!(s_retreated.acd_conflicts, 2);
        assert_eq!(s_retreated.acd_retreats, 1);

        // 7. Graceful shutdown on a Ready stack -> Faulted.
        assert_eq!(
            stack.health_snapshot(1_250).verdict,
            LanHealthVerdict::Ready
        );
        stack.shutdown(1_300);
        let s_shutdown = stack.health_snapshot(1_300);
        assert_eq!(s_shutdown.verdict, LanHealthVerdict::Faulted);
        assert!(s_shutdown.shutting_down);
        assert!(s_shutdown.link_up);
    }

    #[test]
    fn health_snapshot_live_traffic_aggregation() {
        use crate::lldp::build_lldp_frame;
        use crate::ptp::{
            PTP_FLAG_TWO_STEP, PTP_L2_EVENT_FRAME_LEN, PTP_L2_MULTICAST_MAC, PtpHeader, PtpMessage,
            PtpMessageType, PtpPortIdentity, PtpTimestamp, build_ptp_l2_frame,
        };
        use crate::sntp::{NtpTimestamp, SNTP_PACKET_LEN, SNTP_PORT, SntpPacket};
        use crate::udp_beacon::{BeaconTarget, build_udp_beacon_frame};
        use crate::wol::{WolPassword, build_wol_l2_frame};

        let svc = MdnsServiceConfig::new("node-agg", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut bcn_tx =
            UdpBroadcastBeacon::broadcast(DEV_MAC, Ipv4Addr::UNSPECIFIED, 5_900, 1_000);
        bcn_tx.set_payload(b"BCN1alive").unwrap();

        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, svc)
            .with_sntp(2, *b"LOCL")
            .with_ptp(PtpV2Client::new(DEV_MAC).with_filter_shift(0))
            .with_igmp(IgmpV2Client::new())
            .with_lldp(LldpAdvertiser::new(DEV_MAC).with_system_name("node-agg"))
            .with_lldp_neighbors(LldpNeighborTable::new())
            .with_acd(AcdMonitor::new(DEV_MAC))
            .with_beacon_tx(bcn_tx)
            .with_beacon_rx(UdpBroadcastBeaconRx::new(5_901).with_magic_prefix(*b"RXOK"))
            .with_wol(WolDetector::new(DEV_MAC));

        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        // Link up + DHCP bind + IGMP group joins + drain scheduled TX (including Beacon TX & LLDP TX).
        let discover_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..discover_len]);
        stack
            .join_multicast_group(Ipv4Addr::new(239, 10, 0, 1), 1_030)
            .unwrap();
        stack
            .join_multicast_group(Ipv4Addr::new(239, 10, 0, 2), 1_030)
            .unwrap();
        for _ in 0..10 {
            if stack.poll_tx(1_050, &mut tx_buf).unwrap().is_none() {
                break;
            }
        }

        // 1. ARP request -> ARP reply + neighbor learned.
        let arp_len = build_arp_request_frame(PEER_MAC, PEER_IP, OFFERED_IP, &mut rx_buf);
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..arp_len], 1_100, 0, &mut tx_buf),
            LanStackAction::SendFrame(_)
        ));

        // 2. ICMPv4 Echo Request -> Echo Reply.
        let icmp_len =
            build_icmp_echo_frame(PEER_MAC, DEV_MAC, PEER_IP, OFFERED_IP, b"hi", &mut rx_buf);
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..icmp_len], 1_110, 0, &mut tx_buf),
            LanStackAction::SendFrame(_)
        ));

        // 3. SNTPv4 client request -> SNTP reply.
        let t1 = NtpTimestamp::from_unix_us(1_764_315_142_000_000).unwrap();
        let mut sntp_req = [0u8; SNTP_PACKET_LEN];
        SntpPacket::client_request(t1).encode(&mut sntp_req);
        let sntp_params =
            UdpFrameParams::new(PEER_MAC, DEV_MAC, PEER_IP, OFFERED_IP, 51_234, SNTP_PORT);
        let sntp_len = build_eth_ipv4_udp(&sntp_params, &sntp_req, &mut rx_buf).unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(
                &rx_buf[..sntp_len],
                1_120,
                1_764_315_142_002_500,
                &mut tx_buf
            ),
            LanStackAction::SendFrame(_)
        ));

        // 4. mDNS peer announcement -> 1 active mDNS peer.
        let peer_cfg =
            MdnsServiceConfig::new("node-peer", "_http._tcp", 8080, PEER_IP).with_ttl(60);
        let mdns_len = build_peer_mdns_announcement_frame(PEER_MAC, &peer_cfg, &mut rx_buf);
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..mdns_len], 1_130, 0, &mut tx_buf),
            LanStackAction::None
        );

        // 5. LLDP neighbor frame -> 1 active LLDP neighbor.
        let lldp_len = build_lldp_frame(
            PEER_MAC,
            Some("eth1"),
            120,
            Some("switch-a"),
            None,
            Some(PEER_IP),
            1,
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..lldp_len], 1_140, 0, &mut tx_buf),
            LanStackAction::None
        );

        // 6. UDP beacon RX -> 1 accepted beacon.
        let bcn_rx_len = build_udp_beacon_frame(
            PEER_MAC,
            PEER_IP,
            5_901,
            5_901,
            BeaconTarget::LimitedBroadcast,
            1,
            0x0010,
            b"RXOKbody",
            &mut rx_buf,
        )
        .unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..bcn_rx_len], 1_150, 0, &mut tx_buf),
            LanStackAction::ReceivedBeacon { .. }
        ));

        // 7. Wake-on-LAN magic packet -> 1 matched wake.
        let wol_len =
            build_wol_l2_frame(PEER_MAC, DEV_MAC, WolPassword::None, &mut rx_buf).unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..wol_len], 1_160, 0, &mut tx_buf),
            LanStackAction::WakeOnLan { .. }
        ));

        // 8. PTPv2 two-step Sync + Follow_Up + Delay_Req + Delay_Resp -> locked with offset 40_000 ns, delay 10_000 ns.
        let master_port = PtpPortIdentity::from_mac(SERVER_MAC, 1);
        let slave_port = PtpPortIdentity::from_mac(DEV_MAC, 1);
        let mut sync_hdr = PtpHeader::new(PtpMessageType::Sync, 0, master_port, 1);
        sync_hdr.flags = PTP_FLAG_TWO_STEP;
        let sync_msg = PtpMessage::Sync {
            header: sync_hdr,
            origin_timestamp: PtpTimestamp::ZERO,
        };
        let fup_msg = PtpMessage::FollowUp {
            header: PtpHeader::new(PtpMessageType::FollowUp, 0, master_port, 1),
            precise_origin_timestamp: PtpTimestamp::from_total_ns(2_000_000_000),
        };
        let resp_msg = PtpMessage::DelayResp {
            header: PtpHeader::new(PtpMessageType::DelayResp, 0, master_port, 0),
            receive_timestamp: PtpTimestamp::from_total_ns(2_000_970_000),
            requesting_port_identity: slave_port,
        };
        let sync_len =
            build_ptp_l2_frame(SERVER_MAC, PTP_L2_MULTICAST_MAC, &sync_msg, &mut rx_buf).unwrap();
        let _ = stack.handle_ethernet_frame(&rx_buf[..sync_len], 1_200, 2_000_050, &mut tx_buf);
        let fup_len =
            build_ptp_l2_frame(SERVER_MAC, PTP_L2_MULTICAST_MAC, &fup_msg, &mut rx_buf).unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..fup_len], 1_200, 2_000_055, &mut tx_buf),
            LanStackAction::PtpUpdated(_)
        ));
        assert_eq!(
            stack.poll_ptp_tx(1_200, 2_001_000_000, &mut tx_buf),
            Ok(Some(PTP_L2_EVENT_FRAME_LEN))
        );
        let resp_len =
            build_ptp_l2_frame(SERVER_MAC, PTP_L2_MULTICAST_MAC, &resp_msg, &mut rx_buf).unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..resp_len], 1_205, 2_001_050, &mut tx_buf),
            LanStackAction::PtpUpdated(_)
        ));

        let snap = stack.health_snapshot(1_210);
        assert_eq!(snap.captured_ms, 1_210);
        assert_eq!(snap.verdict, LanHealthVerdict::Ready);
        assert!(snap.is_ready());
        assert_eq!(snap.active_subsystem_count(), 13); // All except ACL
        assert!(!snap.has_subsystem(LAN_SUBSYSTEM_ACL));
        assert!(snap.link_up);
        assert!(!snap.shutting_down);
        assert_eq!(snap.active_ip, Some(OFFERED_IP));
        assert_eq!(snap.arp_neighbors, 1);
        assert_eq!(snap.mdns_peers, 1);
        assert_eq!(snap.lldp_neighbors, 1);
        assert_eq!(snap.igmp_groups, 2);
        assert_eq!(snap.acd_state, Some(crate::acd::AcdState::Active));
        assert_eq!(snap.acd_conflicts, 0);
        assert_eq!(snap.acd_retreats, 0);
        assert_eq!(snap.acl_denied, 0);
        assert_eq!(snap.malformed_frames, 0);
        assert_eq!(snap.arp_replies_sent, 1);
        assert_eq!(snap.icmp_echo_replies_sent, 1);
        assert_eq!(snap.sntp_replies_sent, 1);
        assert_eq!(snap.beacon_tx_frames, 1);
        assert_eq!(snap.beacon_rx_accepted, 1);
        assert_eq!(snap.wol_wakes_matched, 1);
        assert!(snap.ptp_locked);
        assert_eq!(snap.ptp_offset_ns, Some(40_000));
        assert_eq!(snap.ptp_mean_path_delay_ns, Some(10_000));
        assert_eq!(snap.ptp_smoothed_offset_ns, Some(40_000));
        assert_eq!(snap.ptp_clock_updates, 2);
    }

    #[test]
    fn health_peers_two_node_auto_population_summary_json_and_pruning() {
        use crate::health_peers::{
            LAN_HEALTH_PEER_JSON_ENTRY_MAX_LEN, LAN_HEALTH_PEERS_JSON_HEADER_MAX_LEN,
        };
        use crate::udp_beacon::{BeaconTarget, build_udp_beacon_frame};

        const BEACON_PORT: u16 = 5_950;
        const NODE_A_SVC: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-a", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED).with_ttl(60);
        const NODE_B_SVC: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-b", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED).with_ttl(60);
        const NODE_B_INIT: LanServiceStack<'static, 4, 8> =
            LanServiceStack::new(PEER_MAC, NODE_B_SVC)
                .with_beacon_rx(
                    UdpBroadcastBeaconRx::new(BEACON_PORT)
                        .with_magic_prefix(LAN_HEALTH_BEACON_MAGIC),
                )
                .with_health_peers(
                    LanHealthPeerTable::new()
                        .with_stale_timeout_ms(2_000)
                        .with_expire_timeout_ms(5_000),
                );
        const INIT_STATS: LanHealthPeerTableStats = NODE_B_INIT.health_peer_stats();
        assert_eq!(INIT_STATS, LanHealthPeerTableStats::zero());
        assert!(NODE_B_INIT.health_peers().is_some());

        let mut node_a: LanServiceStack<'static, 4, 8> =
            LanServiceStack::new(DEV_MAC, NODE_A_SVC).with_beacon_tx(
                UdpBroadcastBeacon::broadcast(DEV_MAC, Ipv4Addr::UNSPECIFIED, BEACON_PORT, 1_000),
            );
        let mut node_b = NODE_B_INIT;
        assert_eq!(
            node_b.health_peers_mut().unwrap().expire_timeout_ms(),
            5_000
        );

        let server_cfg_a = server_offer_cfg(3_600);
        let server_cfg_b =
            Dhcpv4OfferConfig::new(SERVER_IP, PEER_IP, SUBNET_MASK, Some(SERVER_IP), 3_600);
        let mut tx_buf = [0u8; 512];
        let mut out_buf = [0u8; 512];

        // Bring both nodes up and complete DHCP handshakes.
        let disc_a = node_a.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut node_a, &server_cfg_a, 1_010, &tx_buf[..disc_a]);
        let disc_b = node_b.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut node_b, &server_cfg_b, 1_010, &tx_buf[..disc_b]);

        // Node A encodes and emits an "NLH1" health beacon via poll_tx.
        assert_eq!(
            node_a.update_health_beacon(1_200),
            Ok(LAN_HEALTH_BEACON_LEN)
        );
        let mut beacon_frame = [0u8; 512];
        let mut beacon_len = None;
        for _ in 0..8 {
            let Some(len) = node_a.poll_tx(1_200, &mut tx_buf).unwrap() else {
                break;
            };
            if let Ok(parsed) = parse_eth_ipv4_udp(&tx_buf[..len])
                && parsed.udp.dst_port == BEACON_PORT
            {
                beacon_frame[..len].copy_from_slice(&tx_buf[..len]);
                beacon_len = Some(len);
                break;
            }
        }
        let beacon_len = beacon_len.expect("node A should emit health beacon");

        // Node B receives Node A's beacon via handle_ethernet_frame.
        let action =
            node_b.handle_ethernet_frame(&beacon_frame[..beacon_len], 1_210, 0, &mut out_buf);
        assert!(matches!(
            action,
            LanStackAction::ReceivedBeacon {
                src_ip,
                dst_port: BEACON_PORT,
                payload_len: LAN_HEALTH_BEACON_LEN,
                ..
            } if src_ip == OFFERED_IP
        ));

        let peer_a = node_b
            .health_peers()
            .unwrap()
            .get_by_mac(DEV_MAC, 1_210)
            .expect("node A should be auto-populated");
        assert_eq!(peer_a.ip, OFFERED_IP);
        assert_eq!(peer_a.verdict, LanHealthVerdict::Ready);
        assert_eq!(peer_a.beacons_received, 1);
        assert_eq!(node_b.health_peer_stats().beacons_ingested, 1);
        assert_eq!(node_b.health_peer_stats().malformed_beacons, 0);

        // Ingest a second degraded peer at t=2_000.
        let peer2_mac = MacAddr::new([0x02, 0xCC, 0xDD, 0xEE, 0x00, 0x09]);
        let peer2_ip = Ipv4Addr::new(192, 168, 50, 99);
        let mut snap2 = LanHealthSnapshot::zero();
        snap2.captured_ms = 2_000;
        snap2.link_up = true;
        snap2.active_ip = Some(peer2_ip);
        snap2.auto_ip_mode = AutoIpMode::LinkLocalActive(peer2_ip);
        snap2.acl_denied = 2;
        snap2.verdict = snap2.classify_verdict();
        let mut payload2 = [0u8; LAN_HEALTH_BEACON_LEN];
        encode_lan_health_beacon(&snap2, &mut payload2).unwrap();
        let frame2_len = build_udp_beacon_frame(
            peer2_mac,
            peer2_ip,
            BEACON_PORT,
            BEACON_PORT,
            BeaconTarget::LimitedBroadcast,
            1,
            0x0022,
            &payload2,
            &mut tx_buf,
        )
        .unwrap();
        assert!(matches!(
            node_b.handle_ethernet_frame(&tx_buf[..frame2_len], 2_000, 0, &mut out_buf),
            LanStackAction::ReceivedBeacon { .. }
        ));

        // Verify fleet summary and JSON rendering at t=2_100.
        let summary = node_b.health_fleet_summary(2_100);
        assert_eq!(summary.total_peers, 2);
        assert_eq!(summary.ready_peers, 1);
        assert_eq!(summary.degraded_peers, 1);
        assert_eq!(summary.faulted_peers, 0);
        assert_eq!(summary.stale_peers, 0);
        assert_eq!(summary.total_acl_denied, 2);

        let mut json_buf =
            [0u8; LAN_HEALTH_PEERS_JSON_HEADER_MAX_LEN + 2 * LAN_HEALTH_PEER_JSON_ENTRY_MAX_LEN];
        let json_len = node_b
            .write_health_peers_json(2_100, &mut json_buf)
            .unwrap();
        let json = core::str::from_utf8(&json_buf[..json_len]).unwrap();
        assert!(json.contains("\"now_ms\":2100"));
        assert!(json.contains("\"total\":2"));
        assert!(json.contains("\"ready\":1"));
        assert!(json.contains("\"degraded\":1"));
        assert!(json.contains("\"mac\":\"02:11:22:33:44:55\""));
        assert!(json.contains("\"mac\":\"02:cc:dd:ee:00:09\""));
        assert_eq!(
            node_b.write_health_peers_json(2_100, &mut json_buf[..json_len - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );

        // At t=6_300, node A (seen at 1_210) is expired (>= 5_000 ms), peer 2 (seen at 2_000) is stale.
        assert_eq!(node_b.prune_health_peers(6_300), 1);
        assert_eq!(node_b.health_peer_stats().peers_expired, 1);
        assert!(
            node_b
                .health_peers()
                .unwrap()
                .get_by_mac(DEV_MAC, 6_300)
                .is_none()
        );
        let after_prune = node_b.health_fleet_summary(6_300);
        assert_eq!(after_prune.total_peers, 1);
        assert_eq!(after_prune.stale_peers, 1);
    }

    #[test]
    fn health_peers_ignores_self_loopback_and_non_health_beacons_and_degrades_on_malformed() {
        use crate::udp_beacon::{BeaconTarget, build_udp_beacon_frame};

        const BEACON_PORT: u16 = 5_951;
        let svc = MdnsServiceConfig::new("node-filter", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let server_cfg = server_offer_cfg(3_600);
        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, svc)
            .with_beacon_rx(UdpBroadcastBeaconRx::new(BEACON_PORT))
            .with_health_peers(LanHealthPeerTable::new());

        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];
        let disc = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_010, &tx_buf[..disc]);
        assert_eq!(
            stack.health_snapshot(1_050).verdict,
            LanHealthVerdict::Ready
        );

        // 1. Self-loopback "NLH1" beacon (src_mac == DEV_MAC) is ignored by health_peers.
        let self_snap = stack.health_snapshot(1_100);
        let mut payload = [0u8; LAN_HEALTH_BEACON_LEN];
        encode_lan_health_beacon(&self_snap, &mut payload).unwrap();
        let self_frame_len = build_udp_beacon_frame(
            DEV_MAC,
            OFFERED_IP,
            BEACON_PORT,
            BEACON_PORT,
            BeaconTarget::LimitedBroadcast,
            1,
            0x0001,
            &payload,
            &mut rx_buf,
        )
        .unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..self_frame_len], 1_100, 0, &mut tx_buf),
            LanStackAction::ReceivedBeacon {
                payload_len: LAN_HEALTH_BEACON_LEN,
                ..
            }
        ));
        assert_eq!(stack.health_peers().unwrap().active_count(1_100), 0);
        assert_eq!(stack.health_peer_stats().beacons_ingested, 0);
        assert_eq!(stack.health_peer_stats().malformed_beacons, 0);

        // 2. Non-"NLH1" UDP beacons (both >=4 bytes and <4 bytes) do not bump malformed_beacons.
        let other_len = build_udp_beacon_frame(
            PEER_MAC,
            PEER_IP,
            BEACON_PORT,
            BEACON_PORT,
            BeaconTarget::LimitedBroadcast,
            1,
            0x0002,
            b"OTHR-beacon-payload",
            &mut rx_buf,
        )
        .unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..other_len], 1_110, 0, &mut tx_buf),
            LanStackAction::ReceivedBeacon { .. }
        ));
        let short_len = build_udp_beacon_frame(
            PEER_MAC,
            PEER_IP,
            BEACON_PORT,
            BEACON_PORT,
            BeaconTarget::LimitedBroadcast,
            1,
            0x0003,
            b"HI",
            &mut rx_buf,
        )
        .unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..short_len], 1_115, 0, &mut tx_buf),
            LanStackAction::ReceivedBeacon { .. }
        ));
        assert_eq!(stack.beacon_rx_stats().frames_accepted, 3);
        assert_eq!(stack.health_peers().unwrap().active_count(1_115), 0);
        assert_eq!(stack.health_peer_stats().beacons_ingested, 0);
        assert_eq!(stack.health_peer_stats().malformed_beacons, 0);
        assert_eq!(
            stack.health_snapshot(1_115).verdict,
            LanHealthVerdict::Ready
        );

        // 3. Malformed "NLH1" beacon (corrupted CRC) increments malformed_beacons and degrades snapshot.
        let mut bad_crc = payload;
        bad_crc[60] ^= 0xFF;
        let bad_crc_len = build_udp_beacon_frame(
            PEER_MAC,
            PEER_IP,
            BEACON_PORT,
            BEACON_PORT,
            BeaconTarget::LimitedBroadcast,
            1,
            0x0004,
            &bad_crc,
            &mut rx_buf,
        )
        .unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..bad_crc_len], 1_120, 0, &mut tx_buf),
            LanStackAction::ReceivedBeacon { .. }
        ));
        assert_eq!(stack.health_peer_stats().malformed_beacons, 1);
        let snap_after_crc = stack.health_snapshot(1_120);
        assert_eq!(snap_after_crc.malformed_frames, 1);
        assert_eq!(snap_after_crc.verdict, LanHealthVerdict::Degraded);

        // 4. Malformed "NLH1" beacon (truncated length) also increments malformed_beacons.
        let bad_len_frame = build_udp_beacon_frame(
            PEER_MAC,
            PEER_IP,
            BEACON_PORT,
            BEACON_PORT,
            BeaconTarget::LimitedBroadcast,
            1,
            0x0005,
            b"NLH1short",
            &mut rx_buf,
        )
        .unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..bad_len_frame], 1_130, 0, &mut tx_buf),
            LanStackAction::ReceivedBeacon { .. }
        ));
        assert_eq!(stack.health_peer_stats().malformed_beacons, 2);
        assert_eq!(stack.health_peer_stats().beacons_ingested, 0);
        assert_eq!(stack.health_snapshot(1_130).malformed_frames, 2);
        assert_eq!(
            stack.health_snapshot(1_130).verdict,
            LanHealthVerdict::Degraded
        );
    }

    #[test]
    fn health_peers_acl_denial_link_down_poll_tx_prune_and_uninstalled_behavior() {
        use crate::udp_beacon::{BeaconTarget, build_udp_beacon_frame};

        const BEACON_PORT: u16 = 5_952;
        let svc = MdnsServiceConfig::new("node-acl-hp", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let server_cfg = server_offer_cfg(3_600);
        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, svc);

        // Uninstalled state checks.
        let mut json_buf = [0u8; 512];
        assert!(stack.health_peers().is_none());
        assert!(stack.health_peers_mut().is_none());
        assert_eq!(stack.health_peer_stats(), LanHealthPeerTableStats::zero());
        assert_eq!(
            stack.health_fleet_summary(1_000),
            LanHealthFleetSummary::zero()
        );
        assert_eq!(stack.prune_health_peers(1_000), 0);
        assert_eq!(
            stack.write_health_peers_json(1_000, &mut json_buf),
            Err(Status::NOT_FOUND)
        );
        assert!(
            !stack
                .health_snapshot(1_000)
                .has_subsystem(LAN_SUBSYSTEM_HEALTH_PEERS)
        );

        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];
        let disc = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_010, &tx_buf[..disc]);

        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(BEACON_PORT).unwrap();
        stack.set_acl(Some(acl));
        stack.set_beacon_rx(Some(
            UdpBroadcastBeaconRx::new(BEACON_PORT).with_magic_prefix(LAN_HEALTH_BEACON_MAGIC),
        ));
        stack.set_health_peers(Some(
            LanHealthPeerTable::new()
                .with_stale_timeout_ms(1_500)
                .with_expire_timeout_ms(3_000),
        ));
        assert!(
            stack
                .health_snapshot(1_050)
                .has_subsystem(LAN_SUBSYSTEM_HEALTH_PEERS)
        );

        let mut peer_snap = LanHealthSnapshot::zero();
        peer_snap.captured_ms = 1_100;
        peer_snap.link_up = true;
        peer_snap.active_ip = Some(PEER_IP);
        peer_snap.verdict = LanHealthVerdict::Ready;
        let mut payload = [0u8; LAN_HEALTH_BEACON_LEN];
        encode_lan_health_beacon(&peer_snap, &mut payload).unwrap();

        // 1. Fail-closed ACL denial prevents external "NLH1" beacon from populating health_peers.
        let ext_frame_len = build_udp_beacon_frame(
            PEER_MAC,
            Ipv4Addr::new(198, 51, 100, 20),
            BEACON_PORT,
            BEACON_PORT,
            BeaconTarget::LimitedBroadcast,
            1,
            0x0010,
            &payload,
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ext_frame_len], 1_100, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.acl_stats().total_denied(), 1);
        assert_eq!(stack.health_peers().unwrap().active_count(1_100), 0);
        assert_eq!(stack.health_peer_stats().beacons_ingested, 0);

        // 2. Allowed LAN beacon populates health_peers; poll_tx prunes it once expired.
        let lan_frame_len = build_udp_beacon_frame(
            PEER_MAC,
            PEER_IP,
            BEACON_PORT,
            BEACON_PORT,
            BeaconTarget::LimitedBroadcast,
            1,
            0x0011,
            &payload,
            &mut rx_buf,
        )
        .unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..lan_frame_len], 1_200, 0, &mut tx_buf),
            LanStackAction::ReceivedBeacon { .. }
        ));
        assert_eq!(stack.health_peers().unwrap().active_count(1_200), 1);
        assert_eq!(stack.health_peer_stats().beacons_ingested, 1);

        let _ = stack.poll_tx(4_200, &mut tx_buf).unwrap();
        assert_eq!(stack.health_peers().unwrap().active_count(4_200), 0);
        assert_eq!(stack.health_peer_stats().peers_expired, 1);

        // 3. Re-ingest, then link-down clears table entries while preserving cumulative stats.
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..lan_frame_len], 4_300, 0, &mut tx_buf),
            LanStackAction::ReceivedBeacon { .. }
        ));
        assert_eq!(stack.health_peers().unwrap().active_count(4_300), 1);
        assert_eq!(stack.health_peer_stats().beacons_ingested, 2);

        stack.set_link_up(false, 4_400);
        assert_eq!(stack.health_peers().unwrap().active_count(4_400), 0);
        assert_eq!(stack.health_fleet_summary(4_400).total_peers, 0);
        assert_eq!(stack.health_peer_stats().beacons_ingested, 2);
        assert_eq!(stack.health_peer_stats().peers_expired, 1);

        // Buffer-too-small check when installed.
        assert_eq!(
            stack.write_health_peers_json(4_400, &mut json_buf[..4]),
            Err(Status::BUFFER_TOO_SMALL)
        );

        // Removing the table restores NOT_FOUND and clears the subsystem bit.
        stack.clear_health_peers();
        assert_eq!(
            stack.write_health_peers_json(4_400, &mut json_buf),
            Err(Status::NOT_FOUND)
        );
        assert!(
            !stack
                .health_snapshot(4_400)
                .has_subsystem(LAN_SUBSYSTEM_HEALTH_PEERS)
        );
    }

    #[test]
    fn udp_diag_ping_and_health_replies_over_lan_stack_without_forwarding() {
        use crate::health::{LanHealthBeacon, decode_lan_health_beacon};
        use crate::udp_diag::{
            DEFAULT_UDP_DIAG_PORT, UDP_DIAG_CMD_HEALTH, UDP_DIAG_CMD_PING,
            UDP_DIAG_HEALTH_REPLY_FRAME_LEN, UDP_DIAG_PING_REPLY_FRAME_LEN, UDP_DIAG_REPLY_PONG,
        };

        const SVC: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-diag", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
                .with_ttl(60);
        const INIT_STACK: LanServiceStack<'static, 4, 8> =
            LanServiceStack::new(DEV_MAC, SVC).with_udp_diag(UdpDiagResponder::with_default_port());
        const INIT_STATS: UdpDiagStats = INIT_STACK.udp_diag_stats();
        assert_eq!(INIT_STATS, UdpDiagStats::zero());
        assert_eq!(INIT_STACK.udp_diag().unwrap().port(), DEFAULT_UDP_DIAG_PORT);

        let mut stack = INIT_STACK;
        assert!(stack.udp_diag_mut().unwrap().allows_broadcast());

        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        let disc = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..disc]);

        // 1. Unicast PING -> SendFrame(46) with PONG payload, never ForwardUdp.
        let ping_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            45_001,
            DEFAULT_UDP_DIAG_PORT,
        );
        let ping_len = build_eth_ipv4_udp(&ping_params, &UDP_DIAG_CMD_PING, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ping_len], 1_100, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_PING_REPLY_FRAME_LEN)
        );
        let parsed_pong = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_PING_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_pong.eth.src_mac, DEV_MAC);
        assert_eq!(parsed_pong.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed_pong.ipv4.src_ip, OFFERED_IP);
        assert_eq!(parsed_pong.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed_pong.udp.src_port, DEFAULT_UDP_DIAG_PORT);
        assert_eq!(parsed_pong.udp.dst_port, 45_001);
        assert_eq!(parsed_pong.payload, &UDP_DIAG_REPLY_PONG);

        // 2. Broadcast HLTH -> SendFrame(106) with decoded NLH1 LanHealthBeacon.
        let hlth_params = UdpFrameParams::new(
            PEER_MAC,
            MacAddr::BROADCAST,
            PEER_IP,
            Ipv4Addr::BROADCAST,
            45_002,
            DEFAULT_UDP_DIAG_PORT,
        );
        let hlth_len = build_eth_ipv4_udp(&hlth_params, &UDP_DIAG_CMD_HEALTH, &mut rx_buf).unwrap();
        let expected_snap = stack.health_snapshot(1_200);
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..hlth_len], 1_200, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_HEALTH_REPLY_FRAME_LEN)
        );
        let parsed_hlth = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_HEALTH_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_hlth.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed_hlth.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed_hlth.udp.dst_port, 45_002);
        let decoded = decode_lan_health_beacon(parsed_hlth.payload).unwrap();
        assert_eq!(decoded, LanHealthBeacon::from_snapshot(&expected_snap));
        assert_eq!(decoded.verdict, LanHealthVerdict::Ready);
        assert_eq!(decoded.captured_ms, 1_200);
        assert_eq!(decoded.active_ip, Some(OFFERED_IP));
        assert_ne!(decoded.active_subsystems & LAN_SUBSYSTEM_UDP_DIAG, 0);

        // 3. Unknown 4-byte command is swallowed (does not leak to ForwardUdp).
        let unk_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            45_003,
            DEFAULT_UDP_DIAG_PORT,
        );
        let unk_len = build_eth_ipv4_udp(&unk_params, b"INFO", &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..unk_len], 1_250, 0, &mut tx_buf),
            LanStackAction::None
        );

        // 4. Other UDP ports still forward normally to the application.
        let app_params = UdpFrameParams::new(PEER_MAC, DEV_MAC, PEER_IP, OFFERED_IP, 45_004, 9_000);
        let app_len = build_eth_ipv4_udp(&app_params, b"app", &mut rx_buf).unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..app_len], 1_260, 0, &mut tx_buf),
            LanStackAction::ForwardUdp {
                dst_port: 9_000,
                payload_len: 3,
                ..
            }
        ));

        let stats = stack.udp_diag_stats();
        assert_eq!(stats.ping_replies_sent, 1);
        assert_eq!(stats.health_replies_sent, 1);
        assert_eq!(stats.total_replies_sent(), 2);
        assert_eq!(stats.unknown_commands, 1);
        assert_eq!(stats.malformed_requests, 0);
    }

    #[test]
    fn udp_diag_acl_denial_link_down_no_ip_and_malformed_degrades_health() {
        use crate::udp_diag::{
            DEFAULT_UDP_DIAG_PORT, UDP_DIAG_CMD_HEALTH, UDP_DIAG_CMD_PING,
            UDP_DIAG_PING_REPLY_FRAME_LEN,
        };

        let svc = MdnsServiceConfig::new("node-diag-acl", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let server_cfg = server_offer_cfg(3_600);
        let mut stack: LanServiceStack<'_, 4, 8> =
            LanServiceStack::new(DEV_MAC, svc).with_udp_diag(UdpDiagResponder::with_default_port());

        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        let ping_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            46_001,
            DEFAULT_UDP_DIAG_PORT,
        );
        let ping_len = build_eth_ipv4_udp(&ping_params, &UDP_DIAG_CMD_PING, &mut rx_buf).unwrap();

        // 1. Link down -> no reply, stats stay zero.
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ping_len], 500, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.udp_diag_stats(), UdpDiagStats::zero());

        // 2. Link up, DHCP discovering (no active IPv4 yet) -> no reply, stats stay zero.
        let disc = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        assert_eq!(stack.active_ip(), None);
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ping_len], 1_005, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.udp_diag_stats(), UdpDiagStats::zero());

        // Complete DHCP so IPv4 is active.
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..disc]);
        assert_eq!(
            stack.health_snapshot(1_050).verdict,
            LanHealthVerdict::Ready
        );

        // 3. Fail-closed ACL blocks PING and HLTH before UdpDiagResponder sees them.
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DEFAULT_UDP_DIAG_PORT).unwrap();
        stack.set_acl(Some(acl));

        let ext_ip = Ipv4Addr::new(198, 51, 100, 55);
        for cmd in [&UDP_DIAG_CMD_PING, &UDP_DIAG_CMD_HEALTH] {
            let ext_params = UdpFrameParams::new(
                PEER_MAC,
                DEV_MAC,
                ext_ip,
                OFFERED_IP,
                46_002,
                DEFAULT_UDP_DIAG_PORT,
            );
            let ext_len = build_eth_ipv4_udp(&ext_params, cmd, &mut rx_buf).unwrap();
            assert_eq!(
                stack.handle_ethernet_frame(&rx_buf[..ext_len], 1_100, 0, &mut tx_buf),
                LanStackAction::None
            );
        }
        assert_eq!(stack.acl_stats().total_denied(), 2);
        assert_eq!(stack.udp_diag_stats(), UdpDiagStats::zero());

        // Allowed LAN PING succeeds when ACL permits LAN + diag port.
        let ping_len = build_eth_ipv4_udp(&ping_params, &UDP_DIAG_CMD_PING, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ping_len], 1_110, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_PING_REPLY_FRAME_LEN)
        );
        assert_eq!(stack.udp_diag_stats().ping_replies_sent, 1);

        // 4. Malformed diag request (no ACL) increments malformed_requests and degrades health.
        let mut mal_stack: LanServiceStack<'_, 4, 8> =
            LanServiceStack::new(DEV_MAC, svc).with_udp_diag(UdpDiagResponder::with_default_port());
        let disc2 = mal_stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut mal_stack, &server_cfg, 1_020, &tx_buf[..disc2]);
        assert_eq!(
            mal_stack.health_snapshot(1_050).verdict,
            LanHealthVerdict::Ready
        );
        assert_eq!(mal_stack.health_snapshot(1_050).malformed_frames, 0);

        let bad_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            46_003,
            DEFAULT_UDP_DIAG_PORT,
        );
        let bad_len = build_eth_ipv4_udp(&bad_params, b"TOO_LONG", &mut rx_buf).unwrap();
        assert_eq!(
            mal_stack.handle_ethernet_frame(&rx_buf[..bad_len], 1_120, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(mal_stack.udp_diag_stats().malformed_requests, 1);
        let snap = mal_stack.health_snapshot(1_120);
        assert_eq!(snap.malformed_frames, 1);
        assert_eq!(snap.verdict, LanHealthVerdict::Degraded);
    }

    #[test]
    fn udp_diag_peer_fleet_summary_over_lan_stack_with_and_without_tracker_and_acl() {
        use crate::udp_beacon::{BeaconTarget, build_udp_beacon_frame};
        use crate::udp_diag::{
            DEFAULT_UDP_DIAG_PORT, LAN_FLEET_PEERS_MAGIC, LAN_FLEET_PEERS_WIRE_LEN,
            LanFleetPeersWire, UDP_DIAG_CMD_PEER, UDP_DIAG_PEER_REPLY_FRAME_LEN,
            decode_lan_fleet_peers,
        };

        const BEACON_PORT: u16 = 5_877;
        let svc = MdnsServiceConfig::new("node-diag-peer", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let server_cfg = server_offer_cfg(3_600);
        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, svc)
            .with_beacon_rx(
                UdpBroadcastBeaconRx::new(BEACON_PORT).with_magic_prefix(LAN_HEALTH_BEACON_MAGIC),
            )
            .with_health_peers(
                LanHealthPeerTable::new()
                    .with_stale_timeout_ms(2_000)
                    .with_expire_timeout_ms(10_000),
            )
            .with_udp_diag(UdpDiagResponder::with_default_port());

        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        let disc = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..disc]);

        let ingest_peer = |stack: &mut LanServiceStack<'_, 4, 8>,
                           mac: MacAddr,
                           ip: Ipv4Addr,
                           snap: &LanHealthSnapshot,
                           ts_ms: u64,
                           ip_id: u16| {
            let mut payload = [0u8; LAN_HEALTH_BEACON_LEN];
            encode_lan_health_beacon(snap, &mut payload).unwrap();
            let mut frame = [0u8; 256];
            let mut scratch = [0u8; 256];
            let len = build_udp_beacon_frame(
                mac,
                ip,
                BEACON_PORT,
                BEACON_PORT,
                BeaconTarget::LimitedBroadcast,
                1,
                ip_id,
                &payload,
                &mut frame,
            )
            .unwrap();
            assert!(matches!(
                stack.handle_ethernet_frame(&frame[..len], ts_ms, 0, &mut scratch),
                LanStackAction::ReceivedBeacon { .. }
            ));
        };

        // Peer 1 (ingested at t=1_100): will be STALE at t=4_000 (age 2_900 >= 2_000, < 10_000).
        let mut snap_stale = LanHealthSnapshot::zero();
        snap_stale.captured_ms = 1_100;
        snap_stale.link_up = true;
        snap_stale.active_ip = Some(Ipv4Addr::new(192, 168, 50, 101));
        snap_stale.verdict = LanHealthVerdict::Ready;
        snap_stale.ptp_locked = true;
        snap_stale.ptp_offset_ns = Some(-2_500_000); // -2_500 us
        snap_stale.acd_conflicts = 1;
        snap_stale.acl_denied = 2;
        snap_stale.malformed_frames = 3;
        ingest_peer(
            &mut stack,
            MacAddr::new([0x02, 0x50, 0x00, 0x00, 0x00, 0x01]),
            Ipv4Addr::new(192, 168, 50, 101),
            &snap_stale,
            1_100,
            0x0101,
        );

        // Peer 2 (ingested at t=3_500): fresh READY with PTP lock and +125 us offset.
        let mut snap_ready = LanHealthSnapshot::zero();
        snap_ready.captured_ms = 3_500;
        snap_ready.link_up = true;
        snap_ready.active_ip = Some(Ipv4Addr::new(192, 168, 50, 102));
        snap_ready.verdict = LanHealthVerdict::Ready;
        snap_ready.ptp_locked = true;
        snap_ready.ptp_offset_ns = Some(125_000); // +125 us
        ingest_peer(
            &mut stack,
            MacAddr::new([0x02, 0x50, 0x00, 0x00, 0x00, 0x02]),
            Ipv4Addr::new(192, 168, 50, 102),
            &snap_ready,
            3_500,
            0x0102,
        );

        // Peer 3 (ingested at t=3_600): fresh DEGRADED with huge negative PTP offset, conflicts, ACL, malformed.
        let mut snap_degraded = LanHealthSnapshot::zero();
        snap_degraded.captured_ms = 3_600;
        snap_degraded.link_up = true;
        snap_degraded.active_ip = Some(Ipv4Addr::new(192, 168, 50, 103));
        snap_degraded.verdict = LanHealthVerdict::Degraded;
        snap_degraded.ptp_locked = false;
        snap_degraded.ptp_offset_ns = Some(-5_000_000_000_000); // -5_000_000_000 us (> u32::MAX)
        snap_degraded.acd_conflicts = 4;
        snap_degraded.acl_denied = 6;
        snap_degraded.malformed_frames = 8;
        ingest_peer(
            &mut stack,
            MacAddr::new([0x02, 0x50, 0x00, 0x00, 0x00, 0x03]),
            Ipv4Addr::new(192, 168, 50, 103),
            &snap_degraded,
            3_600,
            0x0103,
        );

        // Peer 4 (ingested at t=3_700): fresh FAULTED with PTP unlocked and malformed frames.
        let mut snap_faulted = LanHealthSnapshot::zero();
        snap_faulted.captured_ms = 3_700;
        snap_faulted.link_up = false;
        snap_faulted.active_ip = None;
        snap_faulted.verdict = LanHealthVerdict::Faulted;
        snap_faulted.ptp_locked = false;
        snap_faulted.acd_conflicts = 2;
        snap_faulted.acl_denied = 1;
        snap_faulted.malformed_frames = 5;
        ingest_peer(
            &mut stack,
            MacAddr::new([0x02, 0x50, 0x00, 0x00, 0x00, 0x04]),
            Ipv4Addr::new(192, 168, 50, 104),
            &snap_faulted,
            3_700,
            0x0104,
        );

        // 1. Send PEER probe at t=4_000 and verify decoded NLP1 fleet summary.
        let peer_req_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            47_001,
            DEFAULT_UDP_DIAG_PORT,
        );
        let peer_req_len =
            build_eth_ipv4_udp(&peer_req_params, &UDP_DIAG_CMD_PEER, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..peer_req_len], 4_000, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_PEER_REPLY_FRAME_LEN)
        );

        let parsed = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_PEER_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.eth.src_mac, DEV_MAC);
        assert_eq!(parsed.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed.ipv4.src_ip, OFFERED_IP);
        assert_eq!(parsed.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed.udp.src_port, DEFAULT_UDP_DIAG_PORT);
        assert_eq!(parsed.udp.dst_port, 47_001);
        assert_eq!(parsed.payload.len(), LAN_FLEET_PEERS_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_FLEET_PEERS_MAGIC);

        let decoded = decode_lan_fleet_peers(parsed.payload).unwrap();
        let expected_summary = LanHealthFleetSummary {
            total_peers: 4,
            ready_peers: 1,
            degraded_peers: 1,
            faulted_peers: 1,
            stale_peers: 1,
            ptp_locked_peers: 2,
            total_acd_conflicts: 7,
            total_acl_denied: 9,
            total_malformed_frames: 16,
            max_abs_ptp_offset_us: 5_000_000_000,
        };
        assert_eq!(decoded.summary, stack.health_fleet_summary(4_000));
        assert_eq!(
            decoded,
            LanFleetPeersWire {
                tracker_enabled: true,
                now_ms: 4_000,
                summary: expected_summary,
            }
        );
        assert_eq!(stack.udp_diag_stats().peer_replies_sent, 1);
        assert_eq!(stack.udp_diag_stats().total_replies_sent(), 1);

        // 2. Fail-closed ACL denial blocks PEER probes from external IPs.
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DEFAULT_UDP_DIAG_PORT).unwrap();
        stack.set_acl(Some(acl));

        let ext_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            Ipv4Addr::new(198, 51, 100, 77),
            OFFERED_IP,
            47_002,
            DEFAULT_UDP_DIAG_PORT,
        );
        let ext_len = build_eth_ipv4_udp(&ext_params, &UDP_DIAG_CMD_PEER, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ext_len], 4_050, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.acl_stats().total_denied(), 1);
        assert_eq!(stack.udp_diag_stats().peer_replies_sent, 1);

        // 3. When health_peers is NOT installed, PEER returns tracker_enabled == false and zeroed summary.
        stack.clear_acl();
        stack.clear_health_peers();
        let bcast_params = UdpFrameParams::new(
            PEER_MAC,
            MacAddr::BROADCAST,
            PEER_IP,
            Ipv4Addr::BROADCAST,
            47_003,
            DEFAULT_UDP_DIAG_PORT,
        );
        let bcast_len = build_eth_ipv4_udp(&bcast_params, &UDP_DIAG_CMD_PEER, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..bcast_len], 4_100, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_PEER_REPLY_FRAME_LEN)
        );
        let parsed_no_tracker =
            parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_PEER_REPLY_FRAME_LEN]).unwrap();
        let decoded_no_tracker = decode_lan_fleet_peers(parsed_no_tracker.payload).unwrap();
        assert_eq!(
            decoded_no_tracker,
            LanFleetPeersWire {
                tracker_enabled: false,
                now_ms: 4_100,
                summary: LanHealthFleetSummary::zero(),
            }
        );
        assert_eq!(stack.udp_diag_stats().peer_replies_sent, 2);
        assert_eq!(stack.udp_diag_stats().total_replies_sent(), 2);
    }

    #[test]
    fn udp_diag_stat_counters_snapshot_over_lan_stack_and_acl() {
        use crate::acd::build_acd_announcement_frame;
        use crate::lldp::build_lldp_frame;
        use crate::ptp::{
            PTP_FLAG_TWO_STEP, PTP_L2_EVENT_FRAME_LEN, PTP_L2_MULTICAST_MAC, PtpHeader, PtpMessage,
            PtpMessageType, PtpPortIdentity, PtpTimestamp, build_ptp_l2_frame,
        };
        use crate::sntp::{NtpTimestamp, SNTP_PACKET_LEN, SNTP_PORT, SntpPacket};
        use crate::udp_beacon::{BeaconTarget, build_udp_beacon_frame};
        use crate::udp_diag::{
            DEFAULT_UDP_DIAG_PORT, LAN_STACK_COUNTERS_MAGIC, LAN_STACK_COUNTERS_WIRE_LEN,
            UDP_DIAG_CMD_PING, UDP_DIAG_CMD_STAT, UDP_DIAG_PING_REPLY_FRAME_LEN,
            UDP_DIAG_STAT_REPLY_FRAME_LEN, decode_lan_stack_counters,
        };
        use crate::wol::{WolPassword, build_wol_l2_frame};

        let svc = MdnsServiceConfig::new("node-diag-stat", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut bcn_tx =
            UdpBroadcastBeacon::broadcast(DEV_MAC, Ipv4Addr::UNSPECIFIED, 5_910, 1_000);
        bcn_tx.set_payload(b"BCN1stat").unwrap();

        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, svc)
            .with_sntp(2, *b"LOCL")
            .with_ptp(PtpV2Client::new(DEV_MAC).with_filter_shift(0))
            .with_igmp(IgmpV2Client::new())
            .with_lldp(LldpAdvertiser::new(DEV_MAC).with_system_name("node-diag-stat"))
            .with_lldp_neighbors(LldpNeighborTable::new())
            .with_acd(AcdMonitor::new(DEV_MAC))
            .with_beacon_tx(bcn_tx)
            .with_beacon_rx(UdpBroadcastBeaconRx::new(5_911).with_magic_prefix(*b"STOK"))
            .with_wol(WolDetector::new(DEV_MAC))
            .with_udp_diag(UdpDiagResponder::with_default_port());

        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        // Link up -> DHCP bind -> join + leave an IGMP group + drain TX (IGMP reports + leave, Beacon TX, LLDP TX).
        let disc_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..disc_len]);
        let group_a = Ipv4Addr::new(239, 10, 1, 1);
        let group_b = Ipv4Addr::new(239, 10, 1, 2);
        stack.join_multicast_group(group_a, 1_030).unwrap();
        stack.join_multicast_group(group_b, 1_030).unwrap();
        for _ in 0..12 {
            if stack.poll_tx(1_050, &mut tx_buf).unwrap().is_none() {
                break;
            }
        }
        assert!(stack.leave_multicast_group(group_b));
        for _ in 0..6 {
            if stack.poll_tx(1_060, &mut tx_buf).unwrap().is_none() {
                break;
            }
        }

        // Install ACL that allows private LAN traffic + ARP + ICMP + IGMP + LLDP + WoL + PTP + needed UDP ports.
        let mut acl = NetAclFilter::lan_only()
            .with_allow_icmp(true)
            .with_allow_igmp(true)
            .with_allow_lldp(true)
            .with_allow_wol(true)
            .with_allow_ptp(true);
        acl.allow_udp_port(SNTP_PORT).unwrap();
        acl.allow_udp_port(MDNS_PORT).unwrap();
        acl.allow_udp_port(5_911).unwrap();
        acl.allow_udp_port(DEFAULT_UDP_DIAG_PORT).unwrap();
        stack.set_acl(Some(acl));

        // 1. ARP request -> ARP reply + active neighbor.
        let arp_len = build_arp_request_frame(PEER_MAC, PEER_IP, OFFERED_IP, &mut rx_buf);
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..arp_len], 1_100, 0, &mut tx_buf),
            LanStackAction::SendFrame(_)
        ));

        // 2. ICMPv4 Echo Request -> Echo Reply.
        let icmp_len =
            build_icmp_echo_frame(PEER_MAC, DEV_MAC, PEER_IP, OFFERED_IP, b"ok", &mut rx_buf);
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..icmp_len], 1_110, 0, &mut tx_buf),
            LanStackAction::SendFrame(_)
        ));

        // 3. SNTPv4 client request -> SNTP reply.
        let t1 = NtpTimestamp::from_unix_us(1_764_315_142_000_000).unwrap();
        let mut sntp_req = [0u8; SNTP_PACKET_LEN];
        SntpPacket::client_request(t1).encode(&mut sntp_req);
        let sntp_params =
            UdpFrameParams::new(PEER_MAC, DEV_MAC, PEER_IP, OFFERED_IP, 51_300, SNTP_PORT);
        let sntp_len = build_eth_ipv4_udp(&sntp_params, &sntp_req, &mut rx_buf).unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(
                &rx_buf[..sntp_len],
                1_120,
                1_764_315_142_002_500,
                &mut tx_buf
            ),
            LanStackAction::SendFrame(_)
        ));

        // 4. mDNS peer announcement -> 1 active mDNS peer.
        let peer_cfg =
            MdnsServiceConfig::new("node-stat-peer", "_http._tcp", 8080, PEER_IP).with_ttl(60);
        let mdns_len = build_peer_mdns_announcement_frame(PEER_MAC, &peer_cfg, &mut rx_buf);
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..mdns_len], 1_130, 0, &mut tx_buf),
            LanStackAction::None
        );

        // 5. LLDP neighbor frame -> 1 LLDP frame accepted.
        let lldp_len = build_lldp_frame(
            PEER_MAC,
            Some("eth0"),
            120,
            Some("switch-stat"),
            None,
            Some(PEER_IP),
            1,
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..lldp_len], 1_140, 0, &mut tx_buf),
            LanStackAction::None
        );

        // 6. UDP beacon RX -> 1 beacon accepted.
        let bcn_rx_len = build_udp_beacon_frame(
            PEER_MAC,
            PEER_IP,
            5_911,
            5_911,
            BeaconTarget::LimitedBroadcast,
            1,
            0x0022,
            b"STOKbody",
            &mut rx_buf,
        )
        .unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..bcn_rx_len], 1_150, 0, &mut tx_buf),
            LanStackAction::ReceivedBeacon { .. }
        ));

        // 7. Wake-on-LAN magic packet -> 1 matched wake.
        let wol_len =
            build_wol_l2_frame(PEER_MAC, DEV_MAC, WolPassword::None, &mut rx_buf).unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..wol_len], 1_160, 0, &mut tx_buf),
            LanStackAction::WakeOnLan { .. }
        ));

        // 8. ACD conflict announcement -> 1 conflict detected (defended, IP stays active).
        let conflict_mac = MacAddr::new([0x02, 0xCA, 0xFE, 0xBA, 0xBE, 0x01]);
        let acd_len = build_acd_announcement_frame(conflict_mac, OFFERED_IP, &mut rx_buf).unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..acd_len], 1_170, 0, &mut tx_buf),
            LanStackAction::SendFrame(_)
        ));

        // 9. PTPv2 two-step Sync + Follow_Up + Delay_Req + Delay_Resp -> 2 clock updates.
        let master_port = PtpPortIdentity::from_mac(SERVER_MAC, 1);
        let slave_port = PtpPortIdentity::from_mac(DEV_MAC, 1);
        let mut sync_hdr = PtpHeader::new(PtpMessageType::Sync, 0, master_port, 1);
        sync_hdr.flags = PTP_FLAG_TWO_STEP;
        let sync_msg = PtpMessage::Sync {
            header: sync_hdr,
            origin_timestamp: PtpTimestamp::ZERO,
        };
        let fup_msg = PtpMessage::FollowUp {
            header: PtpHeader::new(PtpMessageType::FollowUp, 0, master_port, 1),
            precise_origin_timestamp: PtpTimestamp::from_total_ns(2_000_000_000),
        };
        let resp_msg = PtpMessage::DelayResp {
            header: PtpHeader::new(PtpMessageType::DelayResp, 0, master_port, 0),
            receive_timestamp: PtpTimestamp::from_total_ns(2_000_970_000),
            requesting_port_identity: slave_port,
        };
        let sync_len =
            build_ptp_l2_frame(SERVER_MAC, PTP_L2_MULTICAST_MAC, &sync_msg, &mut rx_buf).unwrap();
        let _ = stack.handle_ethernet_frame(&rx_buf[..sync_len], 1_200, 2_000_050, &mut tx_buf);
        let fup_len =
            build_ptp_l2_frame(SERVER_MAC, PTP_L2_MULTICAST_MAC, &fup_msg, &mut rx_buf).unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..fup_len], 1_200, 2_000_055, &mut tx_buf),
            LanStackAction::PtpUpdated(_)
        ));
        assert_eq!(
            stack.poll_ptp_tx(1_200, 2_001_000_000, &mut tx_buf),
            Ok(Some(PTP_L2_EVENT_FRAME_LEN))
        );
        let resp_len =
            build_ptp_l2_frame(SERVER_MAC, PTP_L2_MULTICAST_MAC, &resp_msg, &mut rx_buf).unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..resp_len], 1_205, 2_001_050, &mut tx_buf),
            LanStackAction::PtpUpdated(_)
        ));

        // 10. One PING diag probe (diag_replies_sent = 1) + one malformed diag probe (malformed_frames = 1).
        let ping_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            48_100,
            DEFAULT_UDP_DIAG_PORT,
        );
        let ping_len = build_eth_ipv4_udp(&ping_params, &UDP_DIAG_CMD_PING, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ping_len], 1_210, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_PING_REPLY_FRAME_LEN)
        );
        let bad_diag_len = build_eth_ipv4_udp(&ping_params, b"BADLEN!", &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..bad_diag_len], 1_215, 0, &mut tx_buf),
            LanStackAction::None
        );

        // 11. External STAT probe is blocked fail-closed by ACL (increments acl_inspected & acl_denied, not stat_replies_sent).
        let ext_stat_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            Ipv4Addr::new(198, 51, 100, 88),
            OFFERED_IP,
            48_101,
            DEFAULT_UDP_DIAG_PORT,
        );
        let ext_stat_len =
            build_eth_ipv4_udp(&ext_stat_params, &UDP_DIAG_CMD_STAT, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ext_stat_len], 1_220, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.acl_stats().total_denied(), 1);
        assert_eq!(stack.udp_diag_stats().stat_replies_sent, 0);

        // 12. Allowed LAN STAT probe -> SendFrame(130) carrying exact NLS1 counters.
        let stat_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            48_102,
            DEFAULT_UDP_DIAG_PORT,
        );
        let stat_len = build_eth_ipv4_udp(&stat_params, &UDP_DIAG_CMD_STAT, &mut rx_buf).unwrap();
        let pre_acl_inspected = stack.acl_stats().inspected;
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..stat_len], 1_230, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_STAT_REPLY_FRAME_LEN)
        );

        let parsed = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_STAT_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.eth.src_mac, DEV_MAC);
        assert_eq!(parsed.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed.ipv4.src_ip, OFFERED_IP);
        assert_eq!(parsed.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed.udp.src_port, DEFAULT_UDP_DIAG_PORT);
        assert_eq!(parsed.udp.dst_port, 48_102);
        assert_eq!(parsed.payload.len(), LAN_STACK_COUNTERS_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_STACK_COUNTERS_MAGIC);

        let decoded = decode_lan_stack_counters(parsed.payload).unwrap();
        let expected_subsystems = LAN_SUBSYSTEM_AUTO_IP
            | LAN_SUBSYSTEM_ARP
            | LAN_SUBSYSTEM_ICMP
            | LAN_SUBSYSTEM_MDNS
            | LAN_SUBSYSTEM_SNTP
            | LAN_SUBSYSTEM_PTP
            | LAN_SUBSYSTEM_IGMP
            | LAN_SUBSYSTEM_LLDP_TX
            | LAN_SUBSYSTEM_LLDP_RX
            | LAN_SUBSYSTEM_ACD
            | LAN_SUBSYSTEM_ACL
            | LAN_SUBSYSTEM_BEACON_TX
            | LAN_SUBSYSTEM_BEACON_RX
            | LAN_SUBSYSTEM_WOL
            | LAN_SUBSYSTEM_UDP_DIAG;
        assert_eq!(
            decoded,
            LanStackCountersSnapshot {
                active_subsystems: expected_subsystems,
                now_ms: 1_230,
                link_flaps: 1,
                arp_replies_sent: 1,
                icmp_echo_replies_sent: 1,
                sntp_replies_sent: 1,
                mdns_active_peers: 1,
                arp_active_neighbors: 1,
                igmp_frames_sent: 3, // 2 reports (group_a + group_b) + 1 leave (group_b)
                lldp_frames_sent: stack.lldp_stats().frames_sent,
                lldp_frames_accepted: 1,
                wol_wakes_matched: 1,
                acd_conflicts_detected: 1,
                ptp_clock_updates: 2,
                beacon_tx_frames: 1,
                beacon_rx_accepted: 1,
                acl_inspected: pre_acl_inspected + 1,
                acl_denied: 1,
                diag_replies_sent: 1, // PING reply before this STAT reply
                malformed_frames: 1,  // bad_diag_len
            }
        );
        assert!(decoded.lldp_frames_sent >= 1);

        // Verify post-STAT direct snapshot reflects diag_replies_sent == 2.
        let post_snap = stack.stack_counters_snapshot(1_240);
        assert_eq!(post_snap.now_ms, 1_240);
        assert_eq!(post_snap.diag_replies_sent, 2);
        assert_eq!(stack.udp_diag_stats().ping_replies_sent, 1);
        assert_eq!(stack.udp_diag_stats().stat_replies_sent, 1);
        assert_eq!(stack.udp_diag_stats().total_replies_sent(), 2);
    }

    #[test]
    fn udp_diag_lldp_summary_over_lan_stack_and_acl() {
        use crate::lldp::{
            DEFAULT_LLDP_MAX_NEIGHBORS, LLDP_CHASSIS_SUBTYPE_MAC, LLDP_NEAREST_BRIDGE_MAC,
            LLDP_PORT_SUBTYPE_IF_NAME, build_lldp_frame,
        };
        use crate::udp_diag::{
            DEFAULT_UDP_DIAG_PORT, LAN_LLDP_SUMMARY_MAGIC, LAN_LLDP_SUMMARY_WIRE_LEN,
            UDP_DIAG_CMD_LLDP, UDP_DIAG_LLDP_REPLY_FRAME_LEN, decode_lan_lldp_summary,
        };

        let svc = MdnsServiceConfig::new("node-diag-lldp", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, svc)
            .with_lldp_neighbors(LldpNeighborTable::new())
            .with_udp_diag(UdpDiagResponder::with_default_port());

        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        let disc_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..disc_len]);

        // Neighbor 1: short 1s TTL at t=1_100 -> expires by t=2_500.
        let n1_mac = MacAddr::new([0x02, 0x60, 0x00, 0x00, 0x00, 0x01]);
        let f1 = build_lldp_frame(
            n1_mac,
            Some("ge-0/0/1"),
            1,
            Some("sw-expiring"),
            None,
            Some(Ipv4Addr::new(192, 168, 50, 201)),
            1,
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..f1], 1_100, 0, &mut tx_buf),
            LanStackAction::None
        );

        // Neighbor 2: inserted at t=1_200 then evicted via TTL=0 shutdown at t=1_300.
        let n2_mac = MacAddr::new([0x02, 0x60, 0x00, 0x00, 0x00, 0x02]);
        let f2 = build_lldp_frame(
            n2_mac,
            Some("ge-0/0/2"),
            120,
            Some("sw-shutdown"),
            None,
            None,
            2,
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..f2], 1_200, 0, &mut tx_buf),
            LanStackAction::None
        );
        let f2_shut = build_lldp_frame(
            n2_mac,
            Some("ge-0/0/2"),
            0,
            None,
            None,
            None,
            2,
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..f2_shut], 1_300, 0, &mut tx_buf),
            LanStackAction::None
        );

        // Neighbor 3: older active neighbor at t=2_500 (also prunes expired Neighbor 1).
        let n3_mac = MacAddr::new([0x02, 0x60, 0x00, 0x00, 0x00, 0x03]);
        let f3 = build_lldp_frame(
            n3_mac,
            Some("ge-0/0/3"),
            120,
            Some("sw-older"),
            None,
            Some(Ipv4Addr::new(192, 168, 50, 203)),
            3,
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..f3], 2_500, 0, &mut tx_buf),
            LanStackAction::None
        );

        // Neighbor 4: most recently seen active neighbor at t=3_200 with mgmt IPv4.
        let n4_mac = MacAddr::new([0x02, 0x60, 0x00, 0x00, 0x00, 0x04]);
        let n4_ip = Ipv4Addr::new(192, 168, 50, 204);
        let f4 = build_lldp_frame(
            n4_mac,
            Some("sfp-1/1/4"),
            90,
            Some("sw-latest"),
            None,
            Some(n4_ip),
            4,
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..f4], 3_200, 0, &mut tx_buf),
            LanStackAction::None
        );

        // Feed one malformed LLDP frame (too short after EtherType 0x88CC) -> frames_rejected == 1.
        let mut bad_lldp = [0u8; 20];
        let bad_eth = EthernetHeader {
            dst_mac: LLDP_NEAREST_BRIDGE_MAC,
            src_mac: n4_mac,
            ethertype: ETHERTYPE_LLDP,
        };
        bad_eth.encode(&mut bad_lldp).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&bad_lldp, 3_300, 0, &mut tx_buf),
            LanStackAction::None
        );

        // 1. Send unicast LLDP probe at t=4_000 and verify decoded NLL1 summary.
        let lldp_req_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            49_001,
            DEFAULT_UDP_DIAG_PORT,
        );
        let lldp_req_len =
            build_eth_ipv4_udp(&lldp_req_params, &UDP_DIAG_CMD_LLDP, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..lldp_req_len], 4_000, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_LLDP_REPLY_FRAME_LEN)
        );

        let parsed = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_LLDP_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.eth.src_mac, DEV_MAC);
        assert_eq!(parsed.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed.ipv4.src_ip, OFFERED_IP);
        assert_eq!(parsed.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed.udp.src_port, DEFAULT_UDP_DIAG_PORT);
        assert_eq!(parsed.udp.dst_port, 49_001);
        assert_eq!(parsed.payload.len(), LAN_LLDP_SUMMARY_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_LLDP_SUMMARY_MAGIC);

        let decoded = decode_lan_lldp_summary(parsed.payload).unwrap();
        assert_eq!(decoded, stack.lldp_summary_snapshot(4_000));
        assert!(decoded.table_enabled);
        assert!(decoded.has_latest);
        assert_eq!(decoded.active_neighbors, 2);
        assert_eq!(decoded.table_capacity, DEFAULT_LLDP_MAX_NEIGHBORS as u16);
        assert_eq!(decoded.now_ms, 4_000);
        assert_eq!(decoded.frames_accepted, 5);
        assert_eq!(decoded.frames_rejected, 1);
        assert_eq!(decoded.neighbors_added, 4);
        assert_eq!(decoded.neighbors_expired, 1);
        assert_eq!(decoded.neighbors_evicted, 1);
        assert_eq!(decoded.latest_src_mac, n4_mac);
        assert_eq!(decoded.latest_chassis_subtype, LLDP_CHASSIS_SUBTYPE_MAC);
        assert_eq!(decoded.latest_chassis_id_bytes(), &n4_mac.octets());
        assert_eq!(decoded.latest_port_subtype, LLDP_PORT_SUBTYPE_IF_NAME);
        assert_eq!(decoded.latest_port_id_bytes(), b"sfp-1/1/4");
        assert_eq!(decoded.latest_ttl_secs, 90);
        assert_eq!(decoded.latest_remaining_ttl_ms, 89_200);
        assert_eq!(decoded.latest_last_seen_ms, 3_200);
        assert_eq!(decoded.latest_mgmt_ipv4, Some(n4_ip));
        assert_eq!(stack.udp_diag_stats().lldp_replies_sent, 1);
        assert_eq!(stack.udp_diag_stats().total_replies_sent(), 1);

        // 2. Fail-closed ACL denial blocks LLDP probes from external IPs.
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DEFAULT_UDP_DIAG_PORT).unwrap();
        stack.set_acl(Some(acl));

        let ext_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            Ipv4Addr::new(198, 51, 100, 99),
            OFFERED_IP,
            49_002,
            DEFAULT_UDP_DIAG_PORT,
        );
        let ext_len = build_eth_ipv4_udp(&ext_params, &UDP_DIAG_CMD_LLDP, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ext_len], 4_050, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.acl_stats().total_denied(), 1);
        assert_eq!(stack.udp_diag_stats().lldp_replies_sent, 1);

        // 3. When lldp_neighbors is NOT installed, LLDP returns table_enabled == false and zeroed summary.
        stack.clear_acl();
        stack.clear_lldp_neighbors();
        let bcast_params = UdpFrameParams::new(
            PEER_MAC,
            MacAddr::BROADCAST,
            PEER_IP,
            Ipv4Addr::BROADCAST,
            49_003,
            DEFAULT_UDP_DIAG_PORT,
        );
        let bcast_len = build_eth_ipv4_udp(&bcast_params, &UDP_DIAG_CMD_LLDP, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..bcast_len], 4_100, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_LLDP_REPLY_FRAME_LEN)
        );
        let parsed_uninstalled =
            parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_LLDP_REPLY_FRAME_LEN]).unwrap();
        let decoded_uninstalled = decode_lan_lldp_summary(parsed_uninstalled.payload).unwrap();
        assert_eq!(
            decoded_uninstalled,
            LanLldpSummarySnapshot {
                now_ms: 4_100,
                ..LanLldpSummarySnapshot::zero()
            }
        );
        assert_eq!(decoded_uninstalled, stack.lldp_summary_snapshot(4_100));
        assert!(!decoded_uninstalled.table_enabled);
        assert!(!decoded_uninstalled.has_latest);
        assert_eq!(stack.udp_diag_stats().lldp_replies_sent, 2);
        assert_eq!(stack.udp_diag_stats().total_replies_sent(), 2);
    }

    #[test]
    fn udp_diag_time_sync_summary_over_lan_stack_acl_and_link_down() {
        use crate::ptp::{
            PTP_FLAG_TWO_STEP, PTP_L2_MULTICAST_MAC, PTP_UDP_EVENT_FRAME_LEN, PtpHeader,
            PtpMessage, PtpMessageType, PtpPortIdentity, PtpTimestamp, PtpTransport,
            build_ptp_l2_frame,
        };
        use crate::sntp::{NtpTimestamp, SNTP_PACKET_LEN, SNTP_PORT, SntpPacket};
        use crate::udp_diag::{
            DEFAULT_UDP_DIAG_PORT, LAN_TIME_SYNC_SUMMARY_MAGIC, LAN_TIME_SYNC_SUMMARY_WIRE_LEN,
            PtpSyncState, UDP_DIAG_CMD_TIME, UDP_DIAG_TIME_REPLY_FRAME_LEN,
            decode_lan_time_sync_summary,
        };

        let svc = MdnsServiceConfig::new("node-diag-time", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, svc)
            .with_sntp(2, *b"LOCL")
            .with_ptp(
                PtpV2Client::new(DEV_MAC)
                    .with_domain(7)
                    .with_transport(PtpTransport::UdpIpv4)
                    .with_sync_timeout_ms(5_000),
            )
            .with_udp_diag(UdpDiagResponder::with_default_port());

        assert_eq!(stack.last_sntp_sync(), None);

        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        let disc_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..disc_len]);

        // 1. Before PTP sync and SNTP client sync -> Listening + SNTP server stratum 2.
        let time_req_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            49_501,
            DEFAULT_UDP_DIAG_PORT,
        );
        let time_req_len =
            build_eth_ipv4_udp(&time_req_params, &UDP_DIAG_CMD_TIME, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..time_req_len], 1_100, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_TIME_REPLY_FRAME_LEN)
        );
        let parsed = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_TIME_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.payload.len(), LAN_TIME_SYNC_SUMMARY_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_TIME_SYNC_SUMMARY_MAGIC);
        let decoded = decode_lan_time_sync_summary(parsed.payload).unwrap();
        assert_eq!(decoded, stack.time_sync_summary_snapshot(1_100));
        assert!(decoded.ptp_enabled);
        assert!(!decoded.ptp_locked);
        assert!(!decoded.ptp_has_sample);
        assert_eq!(decoded.ptp_transport, PtpTransport::UdpIpv4);
        assert_eq!(decoded.ptp_state, PtpSyncState::Listening);
        assert_eq!(decoded.ptp_domain, 7);
        assert!(decoded.sntp_server_enabled);
        assert!(!decoded.sntp_synced);
        assert_eq!(decoded.sntp_stratum, 2);
        assert_eq!(decoded.sntp_replies_sent, 0);

        // 2. Serve one SNTPv4 client request -> sntp_replies_sent == 1.
        let t1 = NtpTimestamp::from_unix_us(1_764_315_142_000_000).unwrap();
        let mut sntp_req = [0u8; SNTP_PACKET_LEN];
        SntpPacket::client_request(t1).encode(&mut sntp_req);
        let sntp_params =
            UdpFrameParams::new(PEER_MAC, DEV_MAC, PEER_IP, OFFERED_IP, 51_234, SNTP_PORT);
        let sntp_len = build_eth_ipv4_udp(&sntp_params, &sntp_req, &mut rx_buf).unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(
                &rx_buf[..sntp_len],
                1_150,
                1_764_315_142_002_000,
                &mut tx_buf
            ),
            LanStackAction::SendFrame(_)
        ));

        // 3. Complete PTPv2 Sync + Follow_Up + Delay_Req + Delay_Resp -> Locked.
        let master_port = PtpPortIdentity::from_mac(SERVER_MAC, 3);
        let slave_port = PtpPortIdentity::from_mac(DEV_MAC, 1);
        let mut sync_hdr = PtpHeader::new(PtpMessageType::Sync, 7, master_port, 1);
        sync_hdr.flags = PTP_FLAG_TWO_STEP;
        let sync_msg = PtpMessage::Sync {
            header: sync_hdr,
            origin_timestamp: PtpTimestamp::ZERO,
        };
        let fup_msg = PtpMessage::FollowUp {
            header: PtpHeader::new(PtpMessageType::FollowUp, 7, master_port, 1),
            precise_origin_timestamp: PtpTimestamp::from_total_ns(2_000_000_000),
        };
        let dresp_msg = PtpMessage::DelayResp {
            header: PtpHeader::new(PtpMessageType::DelayResp, 7, master_port, 0),
            receive_timestamp: PtpTimestamp::from_total_ns(2_000_970_000),
            requesting_port_identity: slave_port,
        };
        let sync_len =
            build_ptp_l2_frame(SERVER_MAC, PTP_L2_MULTICAST_MAC, &sync_msg, &mut rx_buf).unwrap();
        let _ = stack.handle_ethernet_frame(&rx_buf[..sync_len], 1_200, 2_000_050, &mut tx_buf);
        let fup_len =
            build_ptp_l2_frame(SERVER_MAC, PTP_L2_MULTICAST_MAC, &fup_msg, &mut rx_buf).unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..fup_len], 1_200, 2_000_055, &mut tx_buf),
            LanStackAction::PtpUpdated(_)
        ));
        assert_eq!(
            stack.poll_ptp_tx(1_200, 2_001_000_000, &mut tx_buf),
            Ok(Some(PTP_UDP_EVENT_FRAME_LEN))
        );
        let dresp_len =
            build_ptp_l2_frame(SERVER_MAC, PTP_L2_MULTICAST_MAC, &dresp_msg, &mut rx_buf).unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..dresp_len], 1_205, 2_001_050, &mut tx_buf),
            LanStackAction::PtpUpdated(_)
        ));

        // 4. Record an SNTP client sync sample.
        let sntp_sample = SntpClockSample {
            server_ip: SERVER_IP,
            stratum: 1,
            reference_id: *b"GPS\0",
            offset_us: -1_750,
            rtt_us: 480,
            server_tx_ts: t1,
        };
        stack.record_sntp_sync(sntp_sample, 1_300);
        assert_eq!(stack.last_sntp_sync(), Some((sntp_sample, 1_300)));

        // 5. Query TIME at t=1_350 -> Locked + SNTP synced.
        let time_req_len =
            build_eth_ipv4_udp(&time_req_params, &UDP_DIAG_CMD_TIME, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..time_req_len], 1_350, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_TIME_REPLY_FRAME_LEN)
        );
        let parsed_locked = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_TIME_REPLY_FRAME_LEN]).unwrap();
        let decoded_locked = decode_lan_time_sync_summary(parsed_locked.payload).unwrap();
        assert_eq!(decoded_locked, stack.time_sync_summary_snapshot(1_350));
        assert!(decoded_locked.ptp_enabled);
        assert!(decoded_locked.ptp_locked);
        assert!(decoded_locked.ptp_has_sample);
        assert_eq!(decoded_locked.ptp_state, PtpSyncState::Locked);
        assert_eq!(decoded_locked.ptp_gm_clock_id, master_port.clock_id);
        assert_eq!(decoded_locked.ptp_gm_port_number, 3);
        assert_eq!(decoded_locked.ptp_clock_updates, 2);
        assert_eq!(decoded_locked.ptp_last_update_ms, 1_205);
        assert!(decoded_locked.sntp_server_enabled);
        assert!(decoded_locked.sntp_synced);
        assert_eq!(decoded_locked.sntp_stratum, 1);
        assert_eq!(decoded_locked.sntp_last_sync_ms, 1_300);
        assert_eq!(decoded_locked.sntp_offset_us, -1_750);
        assert_eq!(decoded_locked.sntp_rtt_us, 480);
        assert_eq!(decoded_locked.sntp_replies_sent, 1);
        assert_eq!(decoded_locked.sntp_server_ip, SERVER_IP);

        // 6. Query TIME after sync timeout -> Holdover.
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..time_req_len], 10_000, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_TIME_REPLY_FRAME_LEN)
        );
        let parsed_ho = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_TIME_REPLY_FRAME_LEN]).unwrap();
        let decoded_ho = decode_lan_time_sync_summary(parsed_ho.payload).unwrap();
        assert_eq!(decoded_ho.ptp_state, PtpSyncState::Holdover);
        assert!(!decoded_ho.ptp_locked);
        assert!(decoded_ho.ptp_has_sample);

        // 7. Fail-closed ACL blocks external TIME probes.
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DEFAULT_UDP_DIAG_PORT).unwrap();
        stack.set_acl(Some(acl));
        let ext_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            Ipv4Addr::new(198, 51, 100, 42),
            OFFERED_IP,
            49_502,
            DEFAULT_UDP_DIAG_PORT,
        );
        let ext_len = build_eth_ipv4_udp(&ext_params, &UDP_DIAG_CMD_TIME, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ext_len], 10_100, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.acl_stats().total_denied(), 1);
        assert_eq!(stack.udp_diag_stats().time_replies_sent, 3);
        assert_eq!(stack.udp_diag_stats().total_replies_sent(), 3);

        // 8. clear_sntp_sync clears recorded SNTP sample; link down clears both SNTP and PTP state.
        stack.clear_sntp_sync();
        assert_eq!(stack.last_sntp_sync(), None);
        let after_clear = stack.time_sync_summary_snapshot(10_200);
        assert!(!after_clear.sntp_synced);
        assert_eq!(after_clear.sntp_stratum, 2);

        stack.record_sntp_sync(sntp_sample, 10_300);
        assert!(stack.last_sntp_sync().is_some());
        stack.set_link_up(false, 11_000);
        assert_eq!(stack.last_sntp_sync(), None);
        let after_down = stack.time_sync_summary_snapshot(11_000);
        assert!(!after_down.sntp_synced);
        assert_eq!(after_down.ptp_state, PtpSyncState::Listening);
        assert!(!after_down.ptp_has_sample);

        // 9. Clearing PTP transitions snapshot to Disabled.
        stack.clear_ptp();
        let disabled = stack.time_sync_summary_snapshot(11_100);
        assert!(!disabled.ptp_enabled);
        assert_eq!(disabled.ptp_state, PtpSyncState::Disabled);
    }

    #[test]
    fn lan_service_stack_udp_diag_mdns_and_acl_gate() {
        use crate::frame::{UdpFrameParams, build_eth_ipv4_udp, multicast_mac_for_ipv4};
        use crate::mdns::{MDNS_MULTICAST_IPV4, MDNS_PORT, build_mdns_announcement};
        use crate::udp_diag::{
            DEFAULT_UDP_DIAG_PORT, LAN_MDNS_SUMMARY_MAGIC, LAN_MDNS_SUMMARY_WIRE_LEN,
            UDP_DIAG_CMD_MDNS, UDP_DIAG_MDNS_REPLY_FRAME_LEN, decode_lan_mdns_summary,
        };

        let svc = MdnsServiceConfig::new("node-diag-mdns", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut stack: LanServiceStack<'_, 4, 8> =
            LanServiceStack::new(DEV_MAC, svc).with_udp_diag(UdpDiagResponder::with_default_port());

        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];
        let mut mdns_pkt = [0u8; 512];

        let disc_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..disc_len]);

        // 1. Query MDNS before any peers are learned -> empty discovery summary.
        let mdns_req_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            49_601,
            DEFAULT_UDP_DIAG_PORT,
        );
        let req_len =
            build_eth_ipv4_udp(&mdns_req_params, &UDP_DIAG_CMD_MDNS, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..req_len], 1_100, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_MDNS_REPLY_FRAME_LEN)
        );
        let parsed = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_MDNS_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.payload.len(), LAN_MDNS_SUMMARY_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_MDNS_SUMMARY_MAGIC);
        let decoded = decode_lan_mdns_summary(parsed.payload).unwrap();
        assert_eq!(decoded, stack.mdns_summary_snapshot(1_100));
        assert!(decoded.discovery_enabled);
        assert!(!decoded.has_latest);
        assert_eq!(decoded.active_peers, 0);
        assert_eq!(decoded.stale_peers, 0);
        assert_eq!(decoded.expired_peers, 0);
        assert_eq!(decoded.capacity, 4);
        assert_eq!(decoded.service_type_str(), "_http._tcp");

        // 2. Ingest three mDNS peer announcements over Ethernet II frames.
        let mdns_mcast_mac = multicast_mac_for_ipv4(MDNS_MULTICAST_IPV4).unwrap();
        let peer_a_ip = Ipv4Addr::new(192, 168, 50, 101);
        let peer_b_ip = Ipv4Addr::new(192, 168, 50, 102);
        let peer_c_ip = Ipv4Addr::new(192, 168, 50, 103);

        // Peer A: ttl=120s at t=2_000 -> stale at t=96_000 (26s left <= 30s).
        let cfg_a =
            MdnsServiceConfig::new("peer-stale", "_http._tcp", 8080, peer_a_ip).with_ttl(120);
        let pkt_a_len = build_mdns_announcement(&cfg_a, &mut mdns_pkt).unwrap();
        let frame_a_len = build_eth_ipv4_udp(
            &UdpFrameParams::new(
                PEER_MAC,
                mdns_mcast_mac,
                peer_a_ip,
                MDNS_MULTICAST_IPV4,
                MDNS_PORT,
                MDNS_PORT,
            ),
            &mdns_pkt[..pkt_a_len],
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..frame_a_len], 2_000, 0, &mut tx_buf),
            LanStackAction::None
        );

        // Peer B: ttl=20s at t=3_000 -> expired at t=96_000.
        let cfg_b =
            MdnsServiceConfig::new("peer-expired", "_http._tcp", 8081, peer_b_ip).with_ttl(20);
        let pkt_b_len = build_mdns_announcement(&cfg_b, &mut mdns_pkt).unwrap();
        let frame_b_len = build_eth_ipv4_udp(
            &UdpFrameParams::new(
                PEER_MAC,
                mdns_mcast_mac,
                peer_b_ip,
                MDNS_MULTICAST_IPV4,
                MDNS_PORT,
                MDNS_PORT,
            ),
            &mdns_pkt[..pkt_b_len],
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..frame_b_len], 3_000, 0, &mut tx_buf),
            LanStackAction::None
        );

        // Peer C: ttl=200s at t=6_000 -> latest active & fresh at t=96_000 (110s left).
        let cfg_c =
            MdnsServiceConfig::new("peer-fresh", "_http._tcp", 8443, peer_c_ip).with_ttl(200);
        let pkt_c_len = build_mdns_announcement(&cfg_c, &mut mdns_pkt).unwrap();
        let frame_c_len = build_eth_ipv4_udp(
            &UdpFrameParams::new(
                PEER_MAC,
                mdns_mcast_mac,
                peer_c_ip,
                MDNS_MULTICAST_IPV4,
                MDNS_PORT,
                MDNS_PORT,
            ),
            &mdns_pkt[..pkt_c_len],
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..frame_c_len], 6_000, 0, &mut tx_buf),
            LanStackAction::None
        );

        // 3. Query MDNS at t=96_000 -> 2 active, 1 stale, 1 expired, latest = peer-fresh.
        let req_len =
            build_eth_ipv4_udp(&mdns_req_params, &UDP_DIAG_CMD_MDNS, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..req_len], 96_000, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_MDNS_REPLY_FRAME_LEN)
        );
        let parsed_live = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_MDNS_REPLY_FRAME_LEN]).unwrap();
        let decoded_live = decode_lan_mdns_summary(parsed_live.payload).unwrap();
        assert_eq!(decoded_live, stack.mdns_summary_snapshot(96_000));
        assert!(decoded_live.discovery_enabled);
        assert!(decoded_live.has_latest);
        assert_eq!(decoded_live.now_ms, 96_000);
        assert_eq!(decoded_live.active_peers, 2);
        assert_eq!(decoded_live.stale_peers, 1);
        assert_eq!(decoded_live.expired_peers, 1);
        assert_eq!(decoded_live.capacity, 4);
        assert_eq!(decoded_live.latest_hostname_str(), "peer-fresh");
        assert_eq!(decoded_live.latest_ipv4, peer_c_ip);
        assert_eq!(decoded_live.latest_port, 8443);
        assert_eq!(decoded_live.latest_ttl_secs, 200);
        assert_eq!(decoded_live.latest_remaining_ttl_secs, 110);
        assert_eq!(decoded_live.latest_last_seen_ms, 6_000);

        // 4. Fail-closed ACL blocks external MDNS probes while allowing LAN MDNS probes.
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DEFAULT_UDP_DIAG_PORT).unwrap();
        stack.set_acl(Some(acl));

        let ext_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            Ipv4Addr::new(198, 51, 100, 42),
            OFFERED_IP,
            49_602,
            DEFAULT_UDP_DIAG_PORT,
        );
        let ext_len = build_eth_ipv4_udp(&ext_params, &UDP_DIAG_CMD_MDNS, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ext_len], 96_100, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.acl_stats().total_denied(), 1);
        assert_eq!(stack.udp_diag_stats().mdns_replies_sent, 2);

        let lan_len =
            build_eth_ipv4_udp(&mdns_req_params, &UDP_DIAG_CMD_MDNS, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..lan_len], 96_200, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_MDNS_REPLY_FRAME_LEN)
        );
        assert_eq!(stack.udp_diag_stats().mdns_replies_sent, 3);
        assert_eq!(stack.udp_diag_stats().total_replies_sent(), 3);

        // 5. Link down clears discovery peers in mdns_summary_snapshot.
        stack.set_link_up(false, 97_000);
        let down_snap = stack.mdns_summary_snapshot(97_000);
        assert!(down_snap.discovery_enabled);
        assert!(!down_snap.has_latest);
        assert_eq!(down_snap.active_peers, 0);
        assert_eq!(down_snap.stale_peers, 0);
        assert_eq!(down_snap.expired_peers, 0);
    }

    #[test]
    fn lan_service_stack_udp_diag_arps_and_acl_gate() {
        use crate::frame::{UdpFrameParams, build_eth_arp_frame, build_eth_ipv4_udp};
        use crate::link_local::{ArpOpcode, ArpPacket};
        use crate::udp_diag::{
            DEFAULT_UDP_DIAG_PORT, LAN_ARP_SUMMARY_MAGIC, LAN_ARP_SUMMARY_WIRE_LEN,
            UDP_DIAG_ARPS_REPLY_FRAME_LEN, UDP_DIAG_CMD_ARPS, decode_lan_arp_summary,
        };

        let svc = MdnsServiceConfig::new("node-diag-arps", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, svc)
            .with_arp_ttl_ms(10_000)
            .with_udp_diag(UdpDiagResponder::with_default_port());

        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        let disc_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..disc_len]);

        // 1. Query ARPS before any ARP frames are learned -> empty ARP summary.
        let arps_req_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            49_701,
            DEFAULT_UDP_DIAG_PORT,
        );
        let req_len =
            build_eth_ipv4_udp(&arps_req_params, &UDP_DIAG_CMD_ARPS, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..req_len], 1_100, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_ARPS_REPLY_FRAME_LEN)
        );
        let parsed = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_ARPS_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.payload.len(), LAN_ARP_SUMMARY_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_ARP_SUMMARY_MAGIC);
        let decoded = decode_lan_arp_summary(parsed.payload).unwrap();
        assert_eq!(decoded, stack.arp_summary_snapshot(1_100));
        assert!(decoded.cache_enabled);
        assert!(!decoded.has_latest);
        assert!(!decoded.latest_is_gratuitous);
        assert_eq!(decoded.active_neighbors, 0);
        assert_eq!(decoded.stale_neighbors, 0);
        assert_eq!(decoded.expired_neighbors, 0);
        assert_eq!(decoded.capacity, 8);
        assert_eq!(decoded.default_ttl_ms, 10_000);

        // 2. Learn three neighbors (one expired, one stale, one fresh gratuitous) at t=12_500.
        let mac_a = MacAddr::new([0x02, 0x10, 0x20, 0x30, 0x40, 0x01]);
        let ip_a = Ipv4Addr::new(192, 168, 50, 111);
        let mac_b = MacAddr::new([0x02, 0x10, 0x20, 0x30, 0x40, 0x02]);
        let ip_b = Ipv4Addr::new(192, 168, 50, 112);
        let mac_c = MacAddr::new([0x02, 0x10, 0x20, 0x30, 0x40, 0x03]);
        let ip_c = Ipv4Addr::new(192, 168, 50, 113);

        // Neighbor A at t=2_000 (ttl=10_000) -> expired at t=12_500.
        let arp_a = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: mac_a,
            sender_ip: ip_a,
            target_mac: MacAddr::ZERO,
            target_ip: Ipv4Addr::new(192, 168, 50, 250),
        };
        let len_a = build_eth_arp_frame(mac_a, MacAddr::BROADCAST, &arp_a, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..len_a], 2_000, 0, &mut tx_buf),
            LanStackAction::None
        );

        // Neighbor B at t=4_500 (ttl=10_000) -> stale at t=12_500 (rem=2_000 <= 2_500).
        let arp_b = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: mac_b,
            sender_ip: ip_b,
            target_mac: MacAddr::ZERO,
            target_ip: Ipv4Addr::new(192, 168, 50, 250),
        };
        let len_b = build_eth_arp_frame(mac_b, MacAddr::BROADCAST, &arp_b, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..len_b], 4_500, 0, &mut tx_buf),
            LanStackAction::None
        );

        // Neighbor C at t=11_500 (gratuitous ARP, ttl=10_000) -> latest active & fresh at t=12_500.
        let arp_c = ArpPacket::announce(mac_c, ip_c);
        let len_c = build_eth_arp_frame(mac_c, MacAddr::BROADCAST, &arp_c, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..len_c], 11_500, 0, &mut tx_buf),
            LanStackAction::None
        );

        // 3. Query ARPS at t=12_500 -> 2 active, 1 stale, 1 expired, latest = neighbor C (garp).
        let req_len =
            build_eth_ipv4_udp(&arps_req_params, &UDP_DIAG_CMD_ARPS, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..req_len], 12_500, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_ARPS_REPLY_FRAME_LEN)
        );
        let parsed_live = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_ARPS_REPLY_FRAME_LEN]).unwrap();
        let decoded_live = decode_lan_arp_summary(parsed_live.payload).unwrap();
        assert_eq!(decoded_live, stack.arp_summary_snapshot(12_500));
        assert!(decoded_live.cache_enabled);
        assert!(decoded_live.has_latest);
        assert!(decoded_live.latest_is_gratuitous);
        assert_eq!(decoded_live.now_ms, 12_500);
        assert_eq!(decoded_live.active_neighbors, 2);
        assert_eq!(decoded_live.stale_neighbors, 1);
        assert_eq!(decoded_live.expired_neighbors, 1);
        assert_eq!(decoded_live.capacity, 8);
        assert_eq!(decoded_live.latest_ipv4, ip_c);
        assert_eq!(decoded_live.latest_mac, mac_c);
        assert_eq!(decoded_live.latest_age_ms, 1_000);
        assert_eq!(decoded_live.latest_remaining_ttl_ms, 9_000);
        assert_eq!(decoded_live.default_ttl_ms, 10_000);

        // 4. Fail-closed ACL blocks external ARPS probes while allowing LAN ARPS probes.
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DEFAULT_UDP_DIAG_PORT).unwrap();
        stack.set_acl(Some(acl));

        let ext_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            Ipv4Addr::new(198, 51, 100, 42),
            OFFERED_IP,
            49_702,
            DEFAULT_UDP_DIAG_PORT,
        );
        let ext_len = build_eth_ipv4_udp(&ext_params, &UDP_DIAG_CMD_ARPS, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ext_len], 12_600, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.acl_stats().total_denied(), 1);
        assert_eq!(stack.udp_diag_stats().arps_replies_sent, 2);

        let lan_len =
            build_eth_ipv4_udp(&arps_req_params, &UDP_DIAG_CMD_ARPS, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..lan_len], 12_700, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_ARPS_REPLY_FRAME_LEN)
        );
        assert_eq!(stack.udp_diag_stats().arps_replies_sent, 3);
        assert_eq!(stack.udp_diag_stats().total_replies_sent(), 3);

        // 5. Link down clears ARP neighbors in arp_summary_snapshot.
        stack.set_link_up(false, 13_000);
        let down_snap = stack.arp_summary_snapshot(13_000);
        assert!(down_snap.cache_enabled);
        assert!(!down_snap.has_latest);
        assert!(!down_snap.latest_is_gratuitous);
        assert_eq!(down_snap.active_neighbors, 0);
        assert_eq!(down_snap.stale_neighbors, 0);
        assert_eq!(down_snap.expired_neighbors, 0);
    }

    #[test]
    fn lan_service_stack_udp_diag_igmp_and_acl_gate() {
        use crate::frame::{UdpFrameParams, build_eth_ipv4_udp};
        use crate::igmp::{
            DEFAULT_IGMP_MAX_GROUPS, build_igmpv2_query_frame, build_igmpv2_report_frame,
        };
        use crate::udp_diag::{
            DEFAULT_UDP_DIAG_PORT, LAN_IGMP_SUMMARY_MAGIC, LAN_IGMP_SUMMARY_WIRE_LEN,
            UDP_DIAG_CMD_IGMP, UDP_DIAG_IGMP_REPLY_FRAME_LEN, decode_lan_igmp_summary,
        };

        let svc = MdnsServiceConfig::new("node-diag-igmp", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut stack: LanServiceStack<'_, 4, 8> =
            LanServiceStack::new(DEV_MAC, svc).with_udp_diag(UdpDiagResponder::with_default_port());

        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        let disc_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..disc_len]);

        // 1. Query IGMP when no IgmpV2Client is installed -> disabled summary.
        let igmp_req_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            49_801,
            DEFAULT_UDP_DIAG_PORT,
        );
        let req_len =
            build_eth_ipv4_udp(&igmp_req_params, &UDP_DIAG_CMD_IGMP, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..req_len], 1_100, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_IGMP_REPLY_FRAME_LEN)
        );
        let parsed = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_IGMP_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.payload.len(), LAN_IGMP_SUMMARY_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_IGMP_SUMMARY_MAGIC);
        let decoded_off = decode_lan_igmp_summary(parsed.payload).unwrap();
        assert_eq!(decoded_off, stack.igmp_summary_snapshot(1_100));
        assert!(!decoded_off.client_enabled);
        assert!(!decoded_off.truncated);
        assert_eq!(decoded_off.now_ms, 1_100);
        assert_eq!(decoded_off.active_groups, 0);
        assert_eq!(decoded_off.capacity, 0);
        assert_eq!(decoded_off.listed_groups, 0);

        // 2. Install IgmpV2Client, join groups, trigger query/suppression/leave.
        stack.set_igmp(Some(IgmpV2Client::new()));
        let g1 = Ipv4Addr::new(239, 255, 50, 1);
        let g2 = Ipv4Addr::new(239, 255, 50, 2);
        let g3 = Ipv4Addr::new(239, 255, 50, 3);
        assert_eq!(stack.join_multicast_group(g1, 1_200), Ok(true));
        assert_eq!(stack.join_multicast_group(g2, 1_200), Ok(true));
        assert_eq!(stack.join_multicast_group(g3, 1_200), Ok(true));

        // Emit one report directly through poll_tx (drain until at least one IGMP report is sent).
        let _ = stack
            .igmp_mut()
            .unwrap()
            .poll_tx(DEV_MAC, OFFERED_IP, 1_200, &mut tx_buf)
            .unwrap();

        // Feed a General Query and a peer report suppression for g2.
        let q_len = build_igmpv2_query_frame(
            SERVER_MAC,
            SERVER_IP,
            Ipv4Addr::UNSPECIFIED,
            20,
            1,
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..q_len], 1_250, 0, &mut tx_buf),
            LanStackAction::None
        );
        let r_len = build_igmpv2_report_frame(PEER_MAC, PEER_IP, g2, 2, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..r_len], 1_260, 0, &mut tx_buf),
            LanStackAction::None
        );

        // Leave g2 so pending_leaves == 1 and active groups are [g1, g3].
        assert!(stack.leave_multicast_group(g2));

        // 3. Query IGMP at t=1_300 -> enabled summary with [g1, g3], pending_leaves = 1.
        let req_len =
            build_eth_ipv4_udp(&igmp_req_params, &UDP_DIAG_CMD_IGMP, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..req_len], 1_300, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_IGMP_REPLY_FRAME_LEN)
        );
        let parsed_live = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_IGMP_REPLY_FRAME_LEN]).unwrap();
        let decoded_live = decode_lan_igmp_summary(parsed_live.payload).unwrap();
        assert_eq!(decoded_live, stack.igmp_summary_snapshot(1_300));
        assert!(decoded_live.client_enabled);
        assert!(!decoded_live.truncated);
        assert_eq!(decoded_live.now_ms, 1_300);
        assert_eq!(decoded_live.active_groups, 2);
        assert_eq!(decoded_live.capacity, DEFAULT_IGMP_MAX_GROUPS as u16);
        assert_eq!(decoded_live.pending_leaves, 1);
        assert_eq!(decoded_live.reports_sent, 1);
        assert_eq!(decoded_live.leaves_sent, 0);
        assert_eq!(decoded_live.queries_received, 1);
        assert_eq!(decoded_live.reports_suppressed, 1);
        assert_eq!(decoded_live.rejected_malformed, 0);
        assert_eq!(decoded_live.listed_groups, 2);
        assert_eq!(decoded_live.listed_group_slice(), &[g1, g3]);

        // 4. Fail-closed ACL blocks external IGMP probes while allowing LAN IGMP probes.
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DEFAULT_UDP_DIAG_PORT).unwrap();
        stack.set_acl(Some(acl));

        let ext_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            Ipv4Addr::new(198, 51, 100, 42),
            OFFERED_IP,
            49_802,
            DEFAULT_UDP_DIAG_PORT,
        );
        let ext_len = build_eth_ipv4_udp(&ext_params, &UDP_DIAG_CMD_IGMP, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ext_len], 1_400, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.acl_stats().total_denied(), 1);
        assert_eq!(stack.udp_diag_stats().igmp_replies_sent, 2);

        let lan_len =
            build_eth_ipv4_udp(&igmp_req_params, &UDP_DIAG_CMD_IGMP, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..lan_len], 1_500, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_IGMP_REPLY_FRAME_LEN)
        );
        assert_eq!(stack.udp_diag_stats().igmp_replies_sent, 3);
        assert_eq!(stack.udp_diag_stats().total_replies_sent(), 3);

        // 5. Clearing IGMP transitions igmp_summary_snapshot back to disabled.
        stack.clear_igmp();
        let after_clear = stack.igmp_summary_snapshot(1_600);
        assert!(!after_clear.client_enabled);
        assert_eq!(after_clear.active_groups, 0);
        assert_eq!(after_clear.listed_groups, 0);
    }

    #[test]
    fn lan_service_stack_udp_diag_secu_and_acl_gate() {
        use crate::acd::{ACD_FRAME_LEN, AcdDefensePolicy, build_acd_announcement_frame};
        use crate::frame::{UdpFrameParams, build_eth_ipv4_udp};
        use crate::udp_diag::{
            AcdStateCode, DEFAULT_UDP_DIAG_PORT, LAN_SECU_SUMMARY_MAGIC, LAN_SECU_SUMMARY_WIRE_LEN,
            UDP_DIAG_CMD_SECU, UDP_DIAG_SECU_REPLY_FRAME_LEN, decode_lan_secu_summary,
        };
        use crate::wol::{WOL_UDP_PORT, WolPassword, build_wol_l2_frame, build_wol_udp_frame};

        let svc = MdnsServiceConfig::new("node-diag-secu", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut stack: LanServiceStack<'_, 4, 8> =
            LanServiceStack::new(DEV_MAC, svc).with_udp_diag(UdpDiagResponder::with_default_port());

        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        let disc_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..disc_len]);

        // 1. Query SECU before WoL, ACD, or ACL are installed -> all disabled.
        let secu_req_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            49_901,
            DEFAULT_UDP_DIAG_PORT,
        );
        let req_len =
            build_eth_ipv4_udp(&secu_req_params, &UDP_DIAG_CMD_SECU, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..req_len], 1_100, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_SECU_REPLY_FRAME_LEN)
        );
        let parsed = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_SECU_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.payload.len(), LAN_SECU_SUMMARY_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_SECU_SUMMARY_MAGIC);
        let decoded_off = decode_lan_secu_summary(parsed.payload).unwrap();
        assert_eq!(decoded_off, stack.secu_summary_snapshot(1_100));
        assert!(!decoded_off.wol_enabled);
        assert!(!decoded_off.acd_enabled);
        assert!(!decoded_off.acl_enabled);
        assert_eq!(decoded_off.acd_state, AcdStateCode::Disabled);
        assert_eq!(decoded_off.acd_candidate_ip, None);

        // 2. Install WoL (with SecureOn), ACD (DefendOnce), and fail-closed ACL.
        let pw = WolPassword::Len4([0xDE, 0xAD, 0xBE, 0xEF]);
        let bad_pw = WolPassword::Len4([0x00, 0x11, 0x22, 0x33]);
        stack.set_wol(Some(WolDetector::new(DEV_MAC).with_password(pw)));
        stack.set_acd(Some(
            AcdMonitor::new(DEV_MAC).with_policy(AcdDefensePolicy::DefendOnce),
        ));
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DEFAULT_UDP_DIAG_PORT).unwrap();
        acl.allow_udp_port(WOL_UDP_PORT).unwrap();
        stack.set_acl(Some(acl));

        // Trigger live L2 WoL wake, UDP WoL wake, and bad-password rejection.
        let l2_wol_len = build_wol_l2_frame(PEER_MAC, DEV_MAC, pw, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..l2_wol_len], 1_200, 0, &mut tx_buf),
            LanStackAction::WakeOnLan {
                src_mac: PEER_MAC,
                src_ip: None,
                transport: WolTransport::EtherType,
            }
        );
        let udp_wol_len = build_wol_udp_frame(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            WOL_UDP_PORT,
            DEV_MAC,
            pw,
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..udp_wol_len], 1_210, 0, &mut tx_buf),
            LanStackAction::WakeOnLan {
                src_mac: PEER_MAC,
                src_ip: Some(PEER_IP),
                transport: WolTransport::Udp {
                    dst_port: WOL_UDP_PORT,
                },
            }
        );
        let bad_wol_len = build_wol_l2_frame(PEER_MAC, DEV_MAC, bad_pw, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..bad_wol_len], 1_220, 0, &mut tx_buf),
            LanStackAction::None
        );

        // Trigger ACD conflict defense then retreat into Conflicted state.
        let conflict_len = build_acd_announcement_frame(PEER_MAC, OFFERED_IP, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..conflict_len], 1_300, 0, &mut tx_buf),
            LanStackAction::SendFrame(ACD_FRAME_LEN)
        );
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..conflict_len], 1_400, 0, &mut tx_buf),
            LanStackAction::AddressConflict {
                conflict_ip: OFFERED_IP,
                peer_mac: PEER_MAC,
            }
        );

        // Trigger all three ACL denial categories: external SECU probe (IP), blocked port,
        // and truncated frame (malformed).
        let ext_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            Ipv4Addr::new(198, 51, 100, 42),
            OFFERED_IP,
            49_902,
            DEFAULT_UDP_DIAG_PORT,
        );
        let ext_len = build_eth_ipv4_udp(&ext_params, &UDP_DIAG_CMD_SECU, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ext_len], 1_500, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.udp_diag_stats().secu_replies_sent, 1);

        let blocked_port_params =
            UdpFrameParams::new(PEER_MAC, DEV_MAC, PEER_IP, OFFERED_IP, 49_903, 9_999);
        let blocked_len = build_eth_ipv4_udp(&blocked_port_params, b"drop", &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..blocked_len], 1_510, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(
            stack.handle_ethernet_frame(&[0u8; 8], 1_520, 0, &mut tx_buf),
            LanStackAction::None
        );

        // 3. Query SECU from LAN -> ACL allows, reply carries live WoL/ACD/ACL state.
        let req_len =
            build_eth_ipv4_udp(&secu_req_params, &UDP_DIAG_CMD_SECU, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..req_len], 1_600, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_SECU_REPLY_FRAME_LEN)
        );
        let parsed_live = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_SECU_REPLY_FRAME_LEN]).unwrap();
        let decoded_live = decode_lan_secu_summary(parsed_live.payload).unwrap();
        assert_eq!(decoded_live, stack.secu_summary_snapshot(1_600));
        assert!(decoded_live.wol_enabled);
        assert!(decoded_live.acd_enabled);
        assert!(decoded_live.acl_enabled);
        assert_eq!(decoded_live.acd_state, AcdStateCode::Conflicted);
        assert_eq!(decoded_live.now_ms, 1_600);
        assert_eq!(decoded_live.wol_wakes_matched, 2);
        assert_eq!(decoded_live.wol_l2_wakes_matched, 1);
        assert_eq!(decoded_live.wol_udp_wakes_matched, 1);
        assert_eq!(decoded_live.wol_rejected_bad_password, 1);
        assert_eq!(decoded_live.acd_conflicts_detected, 2);
        assert_eq!(decoded_live.acd_defenses_sent, 1);
        assert_eq!(decoded_live.acd_retreats, 1);
        assert_eq!(decoded_live.acl_inspected, 9);
        assert_eq!(decoded_live.acl_denied_ip, 1);
        assert_eq!(decoded_live.acl_denied_port, 1);
        assert_eq!(decoded_live.acl_denied_malformed, 1);
        assert_eq!(decoded_live.acl_total_denied(), 3);
        assert_eq!(decoded_live.acd_candidate_ip, Some(OFFERED_IP));
        assert_eq!(stack.udp_diag_stats().secu_replies_sent, 2);
        assert_eq!(stack.udp_diag_stats().total_replies_sent(), 2);

        // 4. Clearing WoL, ACD, and ACL transitions secu_summary_snapshot back to disabled.
        stack.clear_wol();
        stack.clear_acd();
        stack.clear_acl();
        let after_clear = stack.secu_summary_snapshot(1_700);
        assert!(!after_clear.wol_enabled);
        assert!(!after_clear.acd_enabled);
        assert!(!after_clear.acl_enabled);
        assert_eq!(after_clear.acd_state, AcdStateCode::Disabled);
        assert_eq!(after_clear.acd_candidate_ip, None);
        assert_eq!(after_clear.acl_total_denied(), 0);
    }

    #[test]
    fn lan_service_stack_udp_diag_beac_and_acl_gate() {
        use crate::frame::{UdpFrameParams, build_eth_ipv4_udp};
        use crate::udp_beacon::{BeaconTarget, build_udp_beacon_frame};
        use crate::udp_diag::{
            DEFAULT_UDP_DIAG_PORT, LAN_BEACON_SUMMARY_MAGIC, LAN_BEACON_SUMMARY_WIRE_LEN,
            UDP_DIAG_BEAC_REPLY_FRAME_LEN, UDP_DIAG_CMD_BEAC, decode_lan_beacon_summary,
        };

        let svc = MdnsServiceConfig::new("node-diag-beac", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut stack: LanServiceStack<'_, 4, 8> =
            LanServiceStack::new(DEV_MAC, svc).with_udp_diag(UdpDiagResponder::with_default_port());

        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        let disc_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..disc_len]);

        // 1. Query BEAC before beacon TX or RX are installed -> disabled summary.
        let beac_req_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            49_951,
            DEFAULT_UDP_DIAG_PORT,
        );
        let req_len =
            build_eth_ipv4_udp(&beac_req_params, &UDP_DIAG_CMD_BEAC, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..req_len], 1_100, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_BEAC_REPLY_FRAME_LEN)
        );
        let parsed = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_BEAC_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.payload.len(), LAN_BEACON_SUMMARY_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_BEACON_SUMMARY_MAGIC);
        let decoded_off = decode_lan_beacon_summary(parsed.payload).unwrap();
        assert_eq!(decoded_off, stack.beacon_summary_snapshot(1_100));
        assert!(!decoded_off.tx_enabled);
        assert!(!decoded_off.rx_enabled);
        assert!(!decoded_off.has_last_peer);
        assert_eq!(decoded_off.now_ms, 1_100);
        assert_eq!(decoded_off.rx_last_src_ip, Ipv4Addr::UNSPECIFIED);

        // 2. Install beacon TX and RX endpoints and exercise both paths.
        let tx = UdpBroadcastBeacon::broadcast(DEV_MAC, Ipv4Addr::UNSPECIFIED, 5_820, 1_000);
        let rx = UdpBroadcastBeaconRx::new(5_820).with_magic_prefix(*b"NLH1");
        stack.set_beacon_tx(Some(tx));
        stack.set_beacon_rx(Some(rx));
        assert_eq!(stack.update_health_beacon(1_200), Ok(LAN_HEALTH_BEACON_LEN));

        // Emit one beacon TX frame directly via beacon_tx_mut.
        assert!(
            stack
                .beacon_tx_mut()
                .unwrap()
                .poll_tx(1_200, &mut tx_buf)
                .unwrap()
                .is_some()
        );

        // Feed one bad-magic beacon and one valid peer beacon through handle_ethernet_frame.
        let bad_magic_len = build_udp_beacon_frame(
            PEER_MAC,
            PEER_IP,
            5_820,
            5_820,
            BeaconTarget::LimitedBroadcast,
            1,
            10,
            b"BAD!-frame",
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..bad_magic_len], 1_250, 0, &mut tx_buf),
            LanStackAction::None
        );

        let good_len = build_udp_beacon_frame(
            PEER_MAC,
            PEER_IP,
            5_820,
            5_820,
            BeaconTarget::LimitedBroadcast,
            1,
            11,
            b"NLH1-peer-beacon-payload",
            &mut rx_buf,
        )
        .unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..good_len], 1_300, 0, &mut tx_buf),
            LanStackAction::ReceivedBeacon {
                src_ip: PEER_IP,
                dst_port: 5_820,
                payload_len: 24,
                ..
            }
        ));

        // 3. Install fail-closed ACL: external BEAC probe is denied, LAN BEAC probe succeeds.
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DEFAULT_UDP_DIAG_PORT).unwrap();
        stack.set_acl(Some(acl));

        let ext_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            Ipv4Addr::new(198, 51, 100, 77),
            OFFERED_IP,
            49_952,
            DEFAULT_UDP_DIAG_PORT,
        );
        let ext_len = build_eth_ipv4_udp(&ext_params, &UDP_DIAG_CMD_BEAC, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ext_len], 1_400, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.acl_stats().total_denied(), 1);
        assert_eq!(stack.udp_diag_stats().beac_replies_sent, 1);

        let lan_len =
            build_eth_ipv4_udp(&beac_req_params, &UDP_DIAG_CMD_BEAC, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..lan_len], 1_500, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_BEAC_REPLY_FRAME_LEN)
        );
        let parsed_live = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_BEAC_REPLY_FRAME_LEN]).unwrap();
        let decoded_live = decode_lan_beacon_summary(parsed_live.payload).unwrap();
        assert_eq!(decoded_live, stack.beacon_summary_snapshot(1_500));
        assert!(decoded_live.tx_enabled);
        assert!(decoded_live.rx_enabled);
        assert!(decoded_live.has_last_peer);
        assert_eq!(decoded_live.now_ms, 1_500);
        assert_eq!(decoded_live.tx_dst_port, 5_820);
        assert_eq!(decoded_live.tx_interval_ms, 1_000);
        assert_eq!(decoded_live.tx_frames_sent, 1);
        assert_eq!(decoded_live.tx_last_sent_ms, 1_200);
        assert_eq!(decoded_live.tx_skipped_or_small, 0);
        assert_eq!(
            decoded_live.tx_last_payload_len,
            LAN_HEALTH_BEACON_LEN as u16
        );
        assert_eq!(decoded_live.rx_dst_port, 5_820);
        assert_eq!(decoded_live.rx_frames_accepted, 1);
        assert_eq!(decoded_live.rx_bytes_received, 24);
        assert_eq!(decoded_live.rx_rejected_magic, 1);
        assert_eq!(decoded_live.rx_rejected_malformed, 0);
        assert_eq!(decoded_live.rx_last_rx_ms, 1_300);
        assert_eq!(decoded_live.rx_last_payload_len, 24);
        assert_eq!(decoded_live.rx_last_src_ip, PEER_IP);
        assert_eq!(stack.udp_diag_stats().beac_replies_sent, 2);
        assert_eq!(stack.udp_diag_stats().total_replies_sent(), 2);

        // 4. Clearing beacon TX and RX transitions beacon_summary_snapshot back to disabled.
        stack.clear_beacon_tx();
        stack.clear_beacon_rx();
        let after_clear = stack.beacon_summary_snapshot(1_600);
        assert!(!after_clear.tx_enabled);
        assert!(!after_clear.rx_enabled);
        assert!(!after_clear.has_last_peer);
        assert_eq!(after_clear.tx_frames_sent, 0);
        assert_eq!(after_clear.rx_frames_accepted, 0);
        assert_eq!(after_clear.rx_last_src_ip, Ipv4Addr::UNSPECIFIED);
    }

    #[test]
    fn lan_service_stack_udp_diag_dhcp_and_acl_gate() {
        use crate::dhcpv4_client::DHCPV4_CLIENT_MAX_DISCOVER_ATTEMPTS;
        use crate::frame::{UdpFrameParams, build_eth_ipv4_udp};
        use crate::udp_diag::{
            DEFAULT_UDP_DIAG_PORT, DhcpClientStateCode, LAN_DHCP_SUMMARY_MAGIC,
            LAN_DHCP_SUMMARY_WIRE_LEN, LanIpModeCode, UDP_DIAG_CMD_DHCP,
            UDP_DIAG_DHCP_REPLY_FRAME_LEN, decode_lan_dhcp_summary,
        };

        let svc = MdnsServiceConfig::new("node-diag-dhcp", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut stack: LanServiceStack<'_, 4, 8> =
            LanServiceStack::new(DEV_MAC, svc).with_udp_diag(UdpDiagResponder::with_default_port());

        // 1. LinkDown snapshot before carrier comes up.
        let down_snap = stack.dhcp_summary_snapshot(500);
        assert!(!down_snap.link_up);
        assert_eq!(down_snap.ip_mode, LanIpModeCode::LinkDown);
        assert_eq!(down_snap.dhcp_state, DhcpClientStateCode::Init);
        assert_eq!(down_snap.now_ms, 500);
        assert_eq!(down_snap.active_ip, None);
        assert_eq!(down_snap.lease_secs, 0);

        let dns_ip = Ipv4Addr::new(192, 168, 50, 2);
        let server_cfg = server_offer_cfg(3_600).with_dns(dns_ip);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        // 2. Link up starts DHCP discovery.
        let disc_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        let disc_snap = stack.dhcp_summary_snapshot(1_005);
        assert!(disc_snap.link_up);
        assert_eq!(disc_snap.ip_mode, LanIpModeCode::DhcpDiscovering);
        assert_eq!(disc_snap.dhcp_state, DhcpClientStateCode::Selecting);
        assert_eq!(disc_snap.active_ip, None);

        // 3. Bind DHCP lease and install fail-closed ACL.
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..disc_len]);
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DEFAULT_UDP_DIAG_PORT).unwrap();
        stack.set_acl(Some(acl));

        // External DHCP probe is denied by ACL.
        let ext_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            Ipv4Addr::new(198, 51, 100, 88),
            OFFERED_IP,
            49_960,
            DEFAULT_UDP_DIAG_PORT,
        );
        let ext_len = build_eth_ipv4_udp(&ext_params, &UDP_DIAG_CMD_DHCP, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ext_len], 11_020, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.acl_stats().total_denied(), 1);
        assert_eq!(stack.udp_diag_stats().dhcp_replies_sent, 0);

        // LAN DHCP probe succeeds and returns live lease details + remaining_secs.
        let lan_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            49_961,
            DEFAULT_UDP_DIAG_PORT,
        );
        let lan_len = build_eth_ipv4_udp(&lan_params, &UDP_DIAG_CMD_DHCP, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..lan_len], 11_020, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_DHCP_REPLY_FRAME_LEN)
        );
        let parsed = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_DHCP_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.payload.len(), LAN_DHCP_SUMMARY_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_DHCP_SUMMARY_MAGIC);
        let decoded = decode_lan_dhcp_summary(parsed.payload).unwrap();
        assert_eq!(decoded, stack.dhcp_summary_snapshot(11_020));
        assert!(decoded.link_up);
        assert_eq!(decoded.ip_mode, LanIpModeCode::DhcpBound);
        assert_eq!(decoded.dhcp_state, DhcpClientStateCode::Bound);
        assert_eq!(decoded.now_ms, 11_020);
        assert_eq!(decoded.active_ip, Some(OFFERED_IP));
        assert_eq!(decoded.subnet_mask, SUBNET_MASK);
        assert_eq!(decoded.gateway, Some(SERVER_IP));
        assert_eq!(decoded.dns, Some(dns_ip));
        assert_eq!(decoded.server_ip, SERVER_IP);
        assert_eq!(decoded.lease_secs, 3_600);
        assert_eq!(decoded.lease_remaining_secs, 3_590);
        assert_eq!(decoded.leases_obtained, 1);
        assert_eq!(decoded.renew_attempts, 0);
        assert_eq!(decoded.rebind_attempts, 0);
        assert_eq!(decoded.fallback_count, 0);
        assert_eq!(stack.udp_diag_stats().dhcp_replies_sent, 1);
        assert_eq!(stack.udp_diag_stats().total_replies_sent(), 1);

        // 4. Separate stack falling back to LinkLocalActive reports fallback_count = 1 and /16.
        let mut ll_stack: LanServiceStack<'_, 4, 8> =
            LanServiceStack::new(DEV_MAC, svc).with_udp_diag(UdpDiagResponder::with_default_port());
        let mut now_ms = 2_000u64;
        ll_stack.set_link_up(true, now_ms);
        for _ in 0..DHCPV4_CLIENT_MAX_DISCOVER_ATTEMPTS {
            let _ = ll_stack.poll_tx(now_ms, &mut tx_buf);
            now_ms = ll_stack.next_action_ms();
        }
        // Exhaust DHCP -> LinkLocalProbing -> claim LinkLocalActive.
        while !matches!(ll_stack.mode(), AutoIpMode::LinkLocalActive(_)) {
            let _ = ll_stack.poll_tx(now_ms, &mut tx_buf);
            now_ms = ll_stack.next_action_ms();
        }
        let ll_ip = ll_stack.active_ip().unwrap();
        let ll_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            Ipv4Addr::new(169, 254, 1, 2),
            ll_ip,
            49_962,
            DEFAULT_UDP_DIAG_PORT,
        );
        let ll_req_len = build_eth_ipv4_udp(&ll_params, &UDP_DIAG_CMD_DHCP, &mut rx_buf).unwrap();
        assert_eq!(
            ll_stack.handle_ethernet_frame(&rx_buf[..ll_req_len], now_ms, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_DHCP_REPLY_FRAME_LEN)
        );
        let ll_decoded = decode_lan_dhcp_summary(
            parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_DHCP_REPLY_FRAME_LEN])
                .unwrap()
                .payload,
        )
        .unwrap();
        assert!(ll_decoded.link_up);
        assert_eq!(ll_decoded.ip_mode, LanIpModeCode::LinkLocalActive);
        assert_eq!(ll_decoded.dhcp_state, DhcpClientStateCode::ExpiredFallback);
        assert_eq!(ll_decoded.active_ip, Some(ll_ip));
        assert_eq!(ll_decoded.subnet_mask, Ipv4Addr::new(255, 255, 0, 0));
        assert_eq!(ll_decoded.gateway, None);
        assert_eq!(ll_decoded.dns, None);
        assert_eq!(ll_decoded.server_ip, Ipv4Addr::UNSPECIFIED);
        assert_eq!(ll_decoded.lease_secs, 0);
        assert_eq!(ll_decoded.lease_remaining_secs, 0);
        assert_eq!(ll_decoded.fallback_count, 1);
    }

    #[test]
    fn lan_service_stack_udp_diag_summ_and_acl_gate() {
        use crate::acd::AcdDefensePolicy;
        use crate::frame::{UdpFrameParams, build_eth_arp_frame, build_eth_ipv4_udp};
        use crate::health::{LanHealthBeacon, encode_lan_health_beacon};
        use crate::link_local::{ArpOpcode, ArpPacket};
        use crate::udp_beacon::{BeaconTarget, build_udp_beacon_frame};
        use crate::udp_diag::{
            DEFAULT_UDP_DIAG_PORT, LAN_FULL_HEALTH_ARP, LAN_FULL_HEALTH_BEACON,
            LAN_FULL_HEALTH_DHCP, LAN_FULL_HEALTH_IGMP, LAN_FULL_HEALTH_LINK, LAN_FULL_HEALTH_LLDP,
            LAN_FULL_HEALTH_MDNS, LAN_FULL_HEALTH_PEERS, LAN_FULL_HEALTH_SECURITY,
            LAN_FULL_HEALTH_TIME, LAN_FULL_HEALTH_UDP_DIAG, LAN_FULL_SUMMARY_MAGIC,
            LAN_FULL_SUMMARY_WIRE_LEN, LanIpModeCode, UDP_DIAG_CMD_SUMM,
            UDP_DIAG_SUMM_REPLY_FRAME_LEN, decode_lan_full_summary,
        };

        let svc = MdnsServiceConfig::new("node-diag-summ", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(DEV_MAC, svc)
            .with_sntp(2, *b"LOCL")
            .with_igmp(IgmpV2Client::new())
            .with_lldp(LldpAdvertiser::new(DEV_MAC))
            .with_lldp_neighbors(LldpNeighborTable::new())
            .with_wol(WolDetector::new(DEV_MAC))
            .with_acd(AcdMonitor::new(DEV_MAC).with_policy(AcdDefensePolicy::RetreatImmediately))
            .with_beacon_tx(UdpBroadcastBeacon::broadcast(
                DEV_MAC,
                Ipv4Addr::UNSPECIFIED,
                5_820,
                1_000,
            ))
            .with_beacon_rx(UdpBroadcastBeaconRx::new(5_820).with_magic_prefix(*b"NLH1"))
            .with_health_peers(LanHealthPeerTable::new())
            .with_udp_diag(UdpDiagResponder::with_default_port());

        // 1. LinkDown snapshot before carrier comes up.
        let down_snap = stack.full_summary_snapshot(500);
        assert_eq!(down_snap.verdict, LanHealthVerdict::Faulted);
        assert_eq!(down_snap.ip_mode, LanIpModeCode::LinkDown);
        assert!(!down_snap.link_up);
        assert_eq!(down_snap.active_ip, None);
        assert_eq!(down_snap.uptime_secs, 0);
        assert_eq!(down_snap.link_flaps, 0);
        assert_eq!(down_snap.subsystem_health_mask & LAN_FULL_HEALTH_LINK, 0);
        assert_eq!(down_snap.subsystem_health_mask & LAN_FULL_HEALTH_DHCP, 0);
        assert_eq!(down_snap.subsystem_health_mask & LAN_FULL_HEALTH_ARP, 0);
        assert_eq!(down_snap.subsystem_health_mask & LAN_FULL_HEALTH_MDNS, 0);
        assert_ne!(
            down_snap.subsystem_health_mask & LAN_FULL_HEALTH_UDP_DIAG,
            0
        );

        let server_cfg = server_offer_cfg(3_600);
        let mut tx_buf = [0u8; 512];
        let mut rx_buf = [0u8; 512];

        // 2. Link up + DHCP bind + join multicast group + install ACL.
        let disc_len = stack.on_link_change(true, 1_000, &mut tx_buf).unwrap();
        complete_dhcp_handshake(&mut stack, &server_cfg, 1_020, &tx_buf[..disc_len]);
        assert_eq!(
            stack.join_multicast_group(Ipv4Addr::new(239, 10, 10, 1), 1_030),
            Ok(true)
        );

        // Ingest one healthy remote peer beacon.
        let mut peer_health = LanHealthSnapshot::zero();
        peer_health.captured_ms = 60_000;
        peer_health.verdict = LanHealthVerdict::Ready;
        peer_health.link_up = true;
        peer_health.active_ip = Some(PEER_IP);
        peer_health.auto_ip_mode = AutoIpMode::LinkLocalActive(PEER_IP);
        let mut nlh1 = [0u8; LAN_HEALTH_BEACON_LEN];
        encode_lan_health_beacon(&peer_health, &mut nlh1).unwrap();
        let peer_beacon_len = build_udp_beacon_frame(
            PEER_MAC,
            PEER_IP,
            5_820,
            5_820,
            BeaconTarget::LimitedBroadcast,
            1,
            1,
            &nlh1,
            &mut rx_buf,
        )
        .unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..peer_beacon_len], 60_000, 0, &mut tx_buf),
            LanStackAction::ReceivedBeacon { .. }
        ));
        let _ = LanHealthBeacon::from_snapshot(&peer_health);

        // Install fail-closed ACL allowing LAN + UDP diag port.
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DEFAULT_UDP_DIAG_PORT).unwrap();
        acl.allow_udp_port(5_820).unwrap();
        stack.set_acl(Some(acl));

        // 3. External SUMM probe is denied by ACL.
        let ext_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            Ipv4Addr::new(198, 51, 100, 99),
            OFFERED_IP,
            49_970,
            DEFAULT_UDP_DIAG_PORT,
        );
        let ext_len = build_eth_ipv4_udp(&ext_params, &UDP_DIAG_CMD_SUMM, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..ext_len], 61_000, 0, &mut tx_buf),
            LanStackAction::None
        );
        assert_eq!(stack.acl_stats().total_denied(), 1);
        assert_eq!(stack.udp_diag_stats().summ_replies_sent, 0);

        // 4. LAN SUMM probe succeeds and returns live full summary with all 11 health bits.
        let expected_before = stack.full_summary_snapshot(61_000);
        let lan_params = UdpFrameParams::new(
            PEER_MAC,
            DEV_MAC,
            PEER_IP,
            OFFERED_IP,
            49_971,
            DEFAULT_UDP_DIAG_PORT,
        );
        let lan_len = build_eth_ipv4_udp(&lan_params, &UDP_DIAG_CMD_SUMM, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..lan_len], 61_000, 0, &mut tx_buf),
            LanStackAction::SendFrame(UDP_DIAG_SUMM_REPLY_FRAME_LEN)
        );
        let parsed = parse_eth_ipv4_udp(&tx_buf[..UDP_DIAG_SUMM_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.payload.len(), LAN_FULL_SUMMARY_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_FULL_SUMMARY_MAGIC);
        let decoded = decode_lan_full_summary(parsed.payload).unwrap();
        assert_eq!(decoded, expected_before);
        assert_eq!(decoded.verdict, LanHealthVerdict::Degraded); // ACL denied 1 frame
        assert_eq!(decoded.ip_mode, LanIpModeCode::DhcpBound);
        assert!(decoded.link_up);
        assert!(!decoded.shutting_down);
        assert!(!decoded.acd_conflicted);
        assert_eq!(decoded.active_ip, Some(OFFERED_IP));
        assert_eq!(decoded.uptime_secs, 60); // 61_000 - 1_000 ms
        assert_eq!(decoded.link_flaps, 1);
        assert_eq!(decoded.igmp_groups, 1);
        assert_eq!(decoded.health_peers_active, 1);
        assert_eq!(decoded.acl_denied, 1);
        assert_eq!(decoded.rx_error_or_drop_count, 1);
        assert_eq!(decoded.tx_drop_or_error_count, 0);
        assert_eq!(decoded.total_diag_replies_sent, 0);
        let expected_all_bits = LAN_FULL_HEALTH_LINK
            | LAN_FULL_HEALTH_DHCP
            | LAN_FULL_HEALTH_ARP
            | LAN_FULL_HEALTH_PEERS
            | LAN_FULL_HEALTH_TIME
            | LAN_FULL_HEALTH_MDNS
            | LAN_FULL_HEALTH_IGMP
            | LAN_FULL_HEALTH_SECURITY
            | LAN_FULL_HEALTH_BEACON
            | LAN_FULL_HEALTH_LLDP
            | LAN_FULL_HEALTH_UDP_DIAG;
        assert_eq!(decoded.subsystem_health_mask, expected_all_bits);
        assert_eq!(stack.udp_diag_stats().summ_replies_sent, 1);
        assert_eq!(stack.udp_diag_stats().total_replies_sent(), 1);

        // 5. Large 64-bit timestamp (> 2^32 ms) computes uptime_secs cleanly without __udivdi3.
        let large_now_ms = 5_000_001_000u64;
        let large_snap = stack.full_summary_snapshot(large_now_ms);
        assert_eq!(large_snap.uptime_secs, 5_000_000);
        assert_eq!(large_snap.total_diag_replies_sent, 1);

        // 6. Faulted remote peer clears LAN_FULL_HEALTH_PEERS; ACD retreat clears
        // LAN_FULL_HEALTH_SECURITY and increments tx_drop_or_error_count; shutdown clears
        // LAN_FULL_HEALTH_MDNS.
        let mut faulted_peer = LanHealthSnapshot::zero();
        faulted_peer.captured_ms = 62_000;
        faulted_peer.verdict = LanHealthVerdict::Faulted;
        encode_lan_health_beacon(&faulted_peer, &mut nlh1).unwrap();
        let faulted_beacon_len = build_udp_beacon_frame(
            MacAddr::new([0x02, 0xCC, 0xDD, 0xEE, 0xFF, 0x09]),
            Ipv4Addr::new(192, 168, 50, 99),
            5_820,
            5_820,
            BeaconTarget::LimitedBroadcast,
            1,
            2,
            &nlh1,
            &mut rx_buf,
        )
        .unwrap();
        assert!(matches!(
            stack.handle_ethernet_frame(&rx_buf[..faulted_beacon_len], 62_000, 0, &mut tx_buf),
            LanStackAction::ReceivedBeacon { .. }
        ));
        let snap_faulted_peer = stack.full_summary_snapshot(62_000);
        assert_eq!(
            snap_faulted_peer.subsystem_health_mask & LAN_FULL_HEALTH_PEERS,
            0
        );

        let conflict_arp = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: PEER_MAC,
            sender_ip: OFFERED_IP,
            target_mac: MacAddr::ZERO,
            target_ip: OFFERED_IP,
        };
        let conflict_len =
            build_eth_arp_frame(PEER_MAC, MacAddr::BROADCAST, &conflict_arp, &mut rx_buf).unwrap();
        assert_eq!(
            stack.handle_ethernet_frame(&rx_buf[..conflict_len], 62_100, 0, &mut tx_buf),
            LanStackAction::AddressConflict {
                conflict_ip: OFFERED_IP,
                peer_mac: PEER_MAC,
            }
        );
        let snap_conflict = stack.full_summary_snapshot(62_100);
        assert!(snap_conflict.acd_conflicted);
        assert_eq!(
            snap_conflict.subsystem_health_mask & LAN_FULL_HEALTH_SECURITY,
            0
        );
        assert_eq!(snap_conflict.tx_drop_or_error_count, 1);

        stack.shutdown(62_200);
        let snap_shutdown = stack.full_summary_snapshot(62_200);
        assert!(snap_shutdown.shutting_down);
        assert_eq!(
            snap_shutdown.subsystem_health_mask & LAN_FULL_HEALTH_MDNS,
            0
        );
    }
}
