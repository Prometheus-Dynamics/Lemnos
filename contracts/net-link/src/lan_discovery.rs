//! Zero-allocation `#![no_std]` unified LAN mDNS/DNS-SD discovery service.
//!
//! [`LanDiscoveryService`] combines unsolicited RFC 6762 §8.3 announcements and §10.1 `TTL = 0`
//! goodbyes ([`MdnsAnnounceScheduler`]), active §5.2 `PTR` browse queries with §7.1 known-answer
//! suppression ([`MdnsQueryScheduler`]), incoming query answering ([`handle_mdns_query`]), and
//! fixed-capacity peer tracking ([`MdnsPeerCache`]) behind a single Ethernet II frame interface
//! with zero heap allocation, zero floating-point math, zero 64-bit division, and zero `unsafe`
//! code.

use crate::frame::{
    ETH_IPV4_UDP_HEADER_LEN, UdpFrameParams, encode_eth_ipv4_udp_in_place, multicast_mac_for_ipv4,
    parse_eth_ipv4_udp,
};
use crate::mdns::{
    MDNS_HEADER_LEN, MDNS_MULTICAST_IPV4, MDNS_PORT, MdnsAnnouncePhase, MdnsAnnounceScheduler,
    MdnsServiceConfig, MdnsTxKind, handle_mdns_query,
};
use crate::mdns_peers::{MdnsPeerCache, PeerCacheEvent};
use crate::mdns_query::MdnsQueryScheduler;
use crate::{Ipv4Addr, MacAddr};

/// IPv4 Time-To-Live required for RFC 6762 §11 mDNS frames (`255`).
const MDNS_IPV4_TTL: u8 = 255;

/// RFC 1112 Ethernet multicast MAC address for `224.0.0.251` (`01:00:5e:00:00:fb`).
const MDNS_MULTICAST_MAC: MacAddr = match multicast_mac_for_ipv4(MDNS_MULTICAST_IPV4) {
    Some(mac) => mac,
    None => MacAddr::ZERO,
};

const fn min_u64(a: u64, b: u64) -> u64 {
    if a < b { a } else { b }
}

/// Kind of multicast mDNS Ethernet frame emitted by [`LanDiscoveryService::poll_tx`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiscoveryTxKind {
    /// Unsolicited authoritative mDNS announcement (`PTR` + `SRV` + `TXT` + `A`).
    Announcement,
    /// RFC 6762 §10.1 graceful goodbye frame (`TTL = 0` on every resource record).
    Goodbye,
    /// Active RFC 6762 §5.2 mDNS `PTR` browse query with §7.1 known-answer suppression.
    BrowseQuery,
}

/// Outcome of processing an incoming Ethernet II frame in
/// [`LanDiscoveryService::handle_ethernet_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiscoveryRxEvent {
    /// Frame was ignored (malformed, own-MAC echo, non-mDNS, unmatched query, or irrelevant
    /// response).
    Ignored,
    /// Complete L2 Ethernet II mDNS response frame written into `reply_buf[..len]` answering an
    /// incoming query for this node's service.
    QueryReply(usize),
    /// Incoming mDNS announcement, response, or `TTL = 0` goodbye updated the peer cache.
    Peer(PeerCacheEvent),
}

/// Zero-allocation `#![no_std]` LAN mDNS/DNS-SD discovery service uniting announcement scheduling,
/// active browse querying, incoming query answering, and fixed-capacity peer caching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LanDiscoveryService<'a, const MAX_PEERS: usize> {
    mac: MacAddr,
    local_ip: Option<Ipv4Addr>,
    announcer: MdnsAnnounceScheduler<'a>,
    querier: MdnsQueryScheduler<'a>,
    peers: MdnsPeerCache<'a, MAX_PEERS>,
    next_ip_id: u16,
}

impl<'a, const MAX_PEERS: usize> LanDiscoveryService<'a, MAX_PEERS> {
    /// Creates an idle discovery service for `mac` and `service`.
    ///
    /// Call [`Self::on_ipv4_ready`] once the link holds a valid IPv4 address to start startup
    /// announcements, active browse queries, and incoming query answering.
    pub const fn new(mac: MacAddr, service: MdnsServiceConfig<'a>) -> Self {
        Self {
            mac,
            local_ip: None,
            announcer: MdnsAnnounceScheduler::new(mac, service),
            querier: MdnsQueryScheduler::new(mac, Ipv4Addr::UNSPECIFIED, service.service_type),
            peers: MdnsPeerCache::new(service.service_type),
            next_ip_id: 1,
        }
    }

    /// Configures the steady-state mDNS announcement refresh interval in milliseconds.
    pub const fn with_refresh_interval_ms(mut self, interval_ms: u64) -> Self {
        self.announcer = self.announcer.with_refresh_interval_ms(interval_ms);
        self
    }

    /// Configures exponential backoff bounds in milliseconds for active `PTR` browse queries.
    pub const fn with_query_backoff_bounds(mut self, base_ms: u64, max_ms: u64) -> Self {
        self.querier = self.querier.with_backoff_bounds(base_ms, max_ms);
        self
    }

    /// Configures whether active `PTR` browse queries request unicast responses (`QU` bit).
    pub const fn with_unicast_queries(mut self, qu: bool) -> Self {
        self.querier = self.querier.with_unicast_response(qu);
        self
    }

    /// Notifies the service that local IPv4 address `ipv4` is active at monotonic timestamp
    /// `now_ms`.
    ///
    /// Passing [`Ipv4Addr::UNSPECIFIED`] delegates to [`Self::on_link_down`]. Passing a new valid
    /// address queues a `TTL = 0` goodbye for any previously announced address, starts a fresh
    /// announcement burst, and triggers an immediate browse query on `ipv4`.
    pub fn on_ipv4_ready(&mut self, ipv4: Ipv4Addr, now_ms: u64) {
        if ipv4.is_unspecified() {
            self.on_link_down(now_ms);
            return;
        }
        self.local_ip = Some(ipv4);
        self.announcer.on_ipv4_ready(ipv4, now_ms);
        self.querier.set_local_ip(ipv4, now_ms);
    }

    /// Notifies the service that the network link went down at monotonic timestamp `now_ms`.
    ///
    /// Clears the local IPv4 address and peer cache, stops active browse queries, and queues a
    /// `TTL = 0` goodbye frame if an address was previously announced.
    pub fn on_link_down(&mut self, now_ms: u64) {
        self.local_ip = None;
        self.announcer.on_link_down(now_ms);
        self.querier.set_local_ip(Ipv4Addr::UNSPECIFIED, now_ms);
        self.peers.clear();
    }

    /// Initiates graceful service shutdown at monotonic timestamp `now_ms`.
    ///
    /// Stops answering queries and issuing browse queries while queueing a `TTL = 0` goodbye
    /// frame for any previously announced address so the caller can drain it with
    /// [`Self::poll_tx`].
    pub fn shutdown(&mut self, now_ms: u64) {
        self.local_ip = None;
        self.announcer.on_shutdown(now_ms);
        self.querier.set_local_ip(Ipv4Addr::UNSPECIFIED, now_ms);
    }

    /// Resets browse query backoff so a `PTR` query fires on the next [`Self::poll_tx`] call when
    /// a valid local IPv4 address is active.
    pub fn trigger_browse_refresh(&mut self, now_ms: u64) {
        self.querier.trigger_refresh(now_ms);
    }

    /// Returns the earliest monotonic timestamp in milliseconds when [`Self::poll_tx`] next
    /// expects to emit a frame (`u64::MAX` when idle).
    pub const fn next_action_ms(&self) -> u64 {
        min_u64(
            self.announcer.next_action_ms(),
            self.querier.next_action_ms(),
        )
    }

    /// Emits the highest-priority due multicast mDNS Ethernet II frame into `eth_reply_buf`.
    ///
    /// Transmission priority:
    /// 1. Pending RFC 6762 §10.1 `TTL = 0` goodbye frame.
    /// 2. Startup burst or steady refresh announcement frame.
    /// 3. Active `PTR` browse query with RFC 6762 §7.1 known-answer suppression from the peer
    ///    cache.
    pub fn poll_tx(
        &mut self,
        now_ms: u64,
        eth_reply_buf: &mut [u8],
    ) -> Option<(DiscoveryTxKind, usize)> {
        if self.announcer.phase() == MdnsAnnouncePhase::GoodbyePending {
            return self
                .announcer
                .poll_tx(now_ms, eth_reply_buf)
                .map(|(kind, len)| (map_announce_tx_kind(kind), len));
        }
        if let Some((kind, len)) = self.announcer.poll_tx(now_ms, eth_reply_buf) {
            return Some((map_announce_tx_kind(kind), len));
        }
        if let Some(len) = self
            .querier
            .poll_tx_for_cache(now_ms, &self.peers, eth_reply_buf)
        {
            return Some((DiscoveryTxKind::BrowseQuery, len));
        }
        None
    }

    /// Processes an incoming Ethernet II frame at monotonic timestamp `now_ms`.
    ///
    /// - Own-MAC frames, non-mDNS packets, and truncated payloads return
    ///   [`DiscoveryRxEvent::Ignored`].
    /// - Incoming mDNS queries (`QR == 0`) matching our service when a local IPv4 address is
    ///   active write a multicast L2 mDNS response into `reply_buf` and return
    ///   [`DiscoveryRxEvent::QueryReply`].
    /// - Incoming multicast or local-unicast mDNS responses (`QR != 0`) are ingested into the
    ///   peer cache and return [`DiscoveryRxEvent::Peer`] when the cache changes.
    pub fn handle_ethernet_frame(
        &mut self,
        incoming: &[u8],
        now_ms: u64,
        reply_buf: &mut [u8],
    ) -> DiscoveryRxEvent {
        let Ok(parsed) = parse_eth_ipv4_udp(incoming) else {
            return DiscoveryRxEvent::Ignored;
        };
        if parsed.eth.src_mac == self.mac
            || parsed.udp.dst_port != MDNS_PORT
            || parsed.payload.len() < MDNS_HEADER_LEN
        {
            return DiscoveryRxEvent::Ignored;
        }

        if (parsed.payload[2] & 0x80) == 0 {
            let Some(local_ip) = self.local_ip else {
                return DiscoveryRxEvent::Ignored;
            };
            if parsed.ipv4.dst_ip != MDNS_MULTICAST_IPV4 && parsed.ipv4.dst_ip != local_ip {
                return DiscoveryRxEvent::Ignored;
            }
            if reply_buf.len() <= ETH_IPV4_UDP_HEADER_LEN {
                return DiscoveryRxEvent::Ignored;
            }
            let mut cfg = *self.announcer.config();
            cfg.ipv4 = local_ip;
            let Ok(Some(dns_len)) = handle_mdns_query(
                &cfg,
                parsed.payload,
                &mut reply_buf[ETH_IPV4_UDP_HEADER_LEN..],
            ) else {
                return DiscoveryRxEvent::Ignored;
            };
            let mut params = UdpFrameParams::new(
                self.mac,
                MDNS_MULTICAST_MAC,
                local_ip,
                MDNS_MULTICAST_IPV4,
                MDNS_PORT,
                MDNS_PORT,
            );
            params.ttl = MDNS_IPV4_TTL;
            params.identification = self.next_ip_id;
            match encode_eth_ipv4_udp_in_place(&params, dns_len, reply_buf) {
                Ok(frame_len) => {
                    self.advance_ip_id();
                    DiscoveryRxEvent::QueryReply(frame_len)
                }
                Err(_) => DiscoveryRxEvent::Ignored,
            }
        } else {
            if parsed.ipv4.dst_ip != MDNS_MULTICAST_IPV4
                && Some(parsed.ipv4.dst_ip) != self.local_ip
            {
                return DiscoveryRxEvent::Ignored;
            }
            match self.peers.ingest_mdns_payload(parsed.payload, now_ms) {
                PeerCacheEvent::Ignored => DiscoveryRxEvent::Ignored,
                ev => DiscoveryRxEvent::Peer(ev),
            }
        }
    }

    /// Returns the local Ethernet MAC address.
    pub const fn mac(&self) -> MacAddr {
        self.mac
    }

    /// Returns the active local IPv4 address, if any.
    pub const fn local_ip(&self) -> Option<Ipv4Addr> {
        self.local_ip
    }

    /// Returns a shared reference to the embedded [`MdnsAnnounceScheduler`].
    pub const fn announcer(&self) -> &MdnsAnnounceScheduler<'a> {
        &self.announcer
    }

    /// Returns a shared reference to the embedded [`MdnsQueryScheduler`].
    pub const fn querier(&self) -> &MdnsQueryScheduler<'a> {
        &self.querier
    }

    /// Returns a shared reference to the embedded [`MdnsPeerCache`].
    pub const fn peers(&self) -> &MdnsPeerCache<'a, MAX_PEERS> {
        &self.peers
    }

    /// Returns a mutable reference to the embedded [`MdnsPeerCache`].
    pub fn peers_mut(&mut self) -> &mut MdnsPeerCache<'a, MAX_PEERS> {
        &mut self.peers
    }

    fn advance_ip_id(&mut self) {
        self.next_ip_id = self.next_ip_id.wrapping_add(1);
        if self.next_ip_id == 0 {
            self.next_ip_id = 1;
        }
    }
}

const fn map_announce_tx_kind(kind: MdnsTxKind) -> DiscoveryTxKind {
    match kind {
        MdnsTxKind::Announcement => DiscoveryTxKind::Announcement,
        MdnsTxKind::Goodbye => DiscoveryTxKind::Goodbye,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{build_eth_arp_frame, build_eth_ipv4_udp};
    use crate::link_local::ArpPacket;
    use crate::mdns::{DNS_CLASS_IN, build_mdns_announcement};
    use crate::mdns_query::MDNS_CLASS_QU_BIT;

    const MAC_A: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x01]);
    const MAC_B: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x02]);
    const MAC_C: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x03]);
    const IP_A1: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 1);
    const IP_A2: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 11);
    const IP_B: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 2);
    const IP_C: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 3);

    #[test]
    fn const_construction_and_builders() {
        const CFG: MdnsServiceConfig<'static> =
            MdnsServiceConfig::new("node-a", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
                .with_txt(&["role=sensor", "api=v1"])
                .with_ttl(120);
        const SVC: LanDiscoveryService<'static, 4> = LanDiscoveryService::new(MAC_A, CFG)
            .with_refresh_interval_ms(15_000)
            .with_query_backoff_bounds(2_000, 16_000)
            .with_unicast_queries(true);

        let mut svc = SVC;
        assert_eq!(svc.mac(), MAC_A);
        assert_eq!(svc.local_ip(), None);
        assert_eq!(svc.next_action_ms(), u64::MAX);
        assert_eq!(svc.announcer().phase(), MdnsAnnouncePhase::Idle);
        assert!(!svc.querier().is_active());
        assert_eq!(svc.querier().service_type(), "_http._tcp");
        assert_eq!(svc.peers().capacity(), 4);
        assert!(svc.peers().is_empty(0));
        assert!(svc.peers_mut().is_empty(0));

        // Verify builder parameters take effect once online.
        svc.on_ipv4_ready(IP_A1, 1_000);
        let mut buf = [0u8; 512];
        assert!(matches!(
            svc.poll_tx(1_000, &mut buf),
            Some((DiscoveryTxKind::Announcement, _))
        ));
        let (kind, q_len) = svc.poll_tx(1_000, &mut buf).unwrap();
        assert_eq!(kind, DiscoveryTxKind::BrowseQuery);
        assert_eq!(svc.querier().next_action_ms(), 3_000);
        let parsed = parse_eth_ipv4_udp(&buf[..q_len]).unwrap();
        assert_eq!(
            u16::from_be_bytes([
                parsed.payload[parsed.payload.len() - 2],
                parsed.payload[parsed.payload.len() - 1],
            ]),
            DNS_CLASS_IN | MDNS_CLASS_QU_BIT
        );
    }

    #[test]
    fn two_node_fleet_loopback_discovery_ip_switch_shutdown_and_link_down() {
        let cfg_a = MdnsServiceConfig::new("node-a", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_txt(&["role=sensor", "api=v1"])
            .with_ttl(120);
        let cfg_b = MdnsServiceConfig::new("node-b", "_http._tcp", 8080, Ipv4Addr::UNSPECIFIED)
            .with_txt(&["role=hub", "api=v1"])
            .with_ttl(120);

        let mut node_a = LanDiscoveryService::<4>::new(MAC_A, cfg_a);
        let mut node_b = LanDiscoveryService::<4>::new(MAC_B, cfg_b);

        let mut tx_buf = [0u8; 512];
        let mut reply_buf = [0u8; 512];
        let mut scratch_buf = [0u8; 512];

        // 1. node_a comes online at t = 1_000 -> emits startup announcement + active browse query.
        node_a.on_ipv4_ready(IP_A1, 1_000);
        assert_eq!(node_a.local_ip(), Some(IP_A1));
        assert_eq!(node_a.next_action_ms(), 1_000);

        let (kind_a1, len_a1) = node_a.poll_tx(1_000, &mut tx_buf).unwrap();
        assert_eq!(kind_a1, DiscoveryTxKind::Announcement);
        // Own-MAC echo of our own announcement is suppressed.
        assert_eq!(
            node_a.handle_ethernet_frame(&tx_buf[..len_a1], 1_000, &mut scratch_buf),
            DiscoveryRxEvent::Ignored
        );
        // node_b is still offline, so node_a's initial announcement is missed on the wire.

        let (kind_q1, _len_q1) = node_a.poll_tx(1_000, &mut tx_buf).unwrap();
        assert_eq!(kind_q1, DiscoveryTxKind::BrowseQuery);
        assert_eq!(node_a.poll_tx(1_000, &mut tx_buf), None);
        assert_eq!(node_a.next_action_ms(), 2_000);

        // 2. node_b comes online at t = 1_500 -> node_a discovers node_b via unsolicited
        //    announcement, and node_b discovers node_a via BrowseQuery -> QueryReply -> Peer.
        node_b.on_ipv4_ready(IP_B, 1_500);

        let (kind_b1, len_b1) = node_b.poll_tx(1_500, &mut tx_buf).unwrap();
        assert_eq!(kind_b1, DiscoveryTxKind::Announcement);
        assert_eq!(
            node_a.handle_ethernet_frame(&tx_buf[..len_b1], 1_500, &mut scratch_buf),
            DiscoveryRxEvent::Peer(PeerCacheEvent::Added(0))
        );
        let peer_b_on_a = node_a.peers().find_by_hostname("node-b", 1_500).unwrap();
        assert_eq!(peer_b_on_a.ipv4, IP_B);
        assert_eq!(peer_b_on_a.port, 8080);
        assert_eq!(peer_b_on_a.txt_summary(), "role=hub,api=v1");

        let (kind_qb, len_qb) = node_b.poll_tx(1_500, &mut tx_buf).unwrap();
        assert_eq!(kind_qb, DiscoveryTxKind::BrowseQuery);
        let DiscoveryRxEvent::QueryReply(reply_len) =
            node_a.handle_ethernet_frame(&tx_buf[..len_qb], 1_500, &mut reply_buf)
        else {
            panic!("expected QueryReply from node_a");
        };
        let parsed_reply = parse_eth_ipv4_udp(&reply_buf[..reply_len]).unwrap();
        assert_eq!(parsed_reply.eth.src_mac, MAC_A);
        assert_eq!(parsed_reply.eth.dst_mac, MDNS_MULTICAST_MAC);
        assert_eq!(parsed_reply.ipv4.src_ip, IP_A1);
        assert_eq!(parsed_reply.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
        assert_eq!(parsed_reply.ipv4.ttl, 255);
        assert_eq!(parsed_reply.udp.src_port, MDNS_PORT);
        assert_eq!(parsed_reply.udp.dst_port, MDNS_PORT);

        assert_eq!(
            node_b.handle_ethernet_frame(&reply_buf[..reply_len], 1_500, &mut scratch_buf),
            DiscoveryRxEvent::Peer(PeerCacheEvent::Added(0))
        );
        let peer_a_on_b = node_b.peers().find_by_hostname("node-a", 1_500).unwrap();
        assert_eq!(peer_a_on_b.ipv4, IP_A1);
        assert_eq!(peer_a_on_b.port, 80);
        assert_eq!(peer_a_on_b.txt_summary(), "role=sensor,api=v1");

        // 3. node_a switches IPv4 to IP_A2 at t = 2_500 -> emits TTL=0 Goodbye for IP_A1 (evicting
        //    old entry on node_b), immediately followed by Announcement for IP_A2 (re-adding on
        //    node_b) and BrowseQuery with known-answer suppression.
        node_a.on_ipv4_ready(IP_A2, 2_500);
        assert_eq!(node_a.local_ip(), Some(IP_A2));
        assert_eq!(
            node_a.announcer().phase(),
            MdnsAnnouncePhase::GoodbyePending
        );

        let (kind_gb, len_gb) = node_a.poll_tx(2_500, &mut tx_buf).unwrap();
        assert_eq!(kind_gb, DiscoveryTxKind::Goodbye);
        let parsed_gb = parse_eth_ipv4_udp(&tx_buf[..len_gb]).unwrap();
        assert_eq!(parsed_gb.ipv4.src_ip, IP_A1);
        assert_eq!(
            node_b.handle_ethernet_frame(&tx_buf[..len_gb], 2_500, &mut scratch_buf),
            DiscoveryRxEvent::Peer(PeerCacheEvent::Evicted(0))
        );
        assert!(node_b.peers().is_empty(2_500));

        let (kind_new_ann, len_new_ann) = node_a.poll_tx(2_500, &mut tx_buf).unwrap();
        assert_eq!(kind_new_ann, DiscoveryTxKind::Announcement);
        let parsed_new_ann = parse_eth_ipv4_udp(&tx_buf[..len_new_ann]).unwrap();
        assert_eq!(parsed_new_ann.ipv4.src_ip, IP_A2);
        assert_eq!(
            node_b.handle_ethernet_frame(&tx_buf[..len_new_ann], 2_500, &mut scratch_buf),
            DiscoveryRxEvent::Peer(PeerCacheEvent::Added(0))
        );
        let updated_a = node_b.peers().find_by_hostname("node-a", 2_500).unwrap();
        assert_eq!(updated_a.ipv4, IP_A2);

        let (kind_new_q, len_new_q) = node_a.poll_tx(2_500, &mut tx_buf).unwrap();
        assert_eq!(kind_new_q, DiscoveryTxKind::BrowseQuery);
        let parsed_new_q = parse_eth_ipv4_udp(&tx_buf[..len_new_q]).unwrap();
        assert_eq!(parsed_new_q.ipv4.src_ip, IP_A2);
        // node_a already knows node-b with >50% TTL remaining, so ANCOUNT == 1.
        assert_eq!(
            u16::from_be_bytes([parsed_new_q.payload[6], parsed_new_q.payload[7]]),
            1
        );
        assert_eq!(node_a.poll_tx(2_500, &mut tx_buf), None);

        // 4. node_b calls shutdown(3_000) -> stops answering queries, emits TTL=0 Goodbye, and
        //    node_a evicts node_b immediately.
        node_b.shutdown(3_000);
        assert_eq!(node_b.local_ip(), None);
        assert!(!node_b.querier().is_active());
        assert_eq!(
            node_b.announcer().phase(),
            MdnsAnnouncePhase::GoodbyePending
        );
        // Incoming query while shutting down is ignored.
        assert_eq!(
            node_b.handle_ethernet_frame(&tx_buf[..len_new_q], 3_000, &mut reply_buf),
            DiscoveryRxEvent::Ignored
        );

        let (kind_b_gb, len_b_gb) = node_b.poll_tx(3_000, &mut tx_buf).unwrap();
        assert_eq!(kind_b_gb, DiscoveryTxKind::Goodbye);
        assert_eq!(node_b.poll_tx(3_000, &mut tx_buf), None);
        assert_eq!(node_b.announcer().phase(), MdnsAnnouncePhase::Idle);
        assert_eq!(node_b.next_action_ms(), u64::MAX);

        assert_eq!(
            node_a.handle_ethernet_frame(&tx_buf[..len_b_gb], 3_000, &mut scratch_buf),
            DiscoveryRxEvent::Peer(PeerCacheEvent::Evicted(0))
        );
        assert!(node_a.peers().is_empty(3_000));

        // 5. Re-populate node_a's peer cache, then trigger on_link_down(4_000) -> clears peers,
        //    stops querier, clears local_ip, and queues TTL=0 goodbye for IP_A2.
        let cfg_c = MdnsServiceConfig::new("node-c", "_http._tcp", 9000, IP_C).with_ttl(60);
        let mut dns_c = [0u8; 256];
        let dns_c_len = build_mdns_announcement(&cfg_c, &mut dns_c).unwrap();
        let params_c = UdpFrameParams::new(
            MAC_C,
            MDNS_MULTICAST_MAC,
            IP_C,
            MDNS_MULTICAST_IPV4,
            MDNS_PORT,
            MDNS_PORT,
        );
        let frame_c_len = build_eth_ipv4_udp(&params_c, &dns_c[..dns_c_len], &mut tx_buf).unwrap();
        assert_eq!(
            node_a.handle_ethernet_frame(&tx_buf[..frame_c_len], 3_500, &mut scratch_buf),
            DiscoveryRxEvent::Peer(PeerCacheEvent::Added(0))
        );
        assert_eq!(node_a.peers().len(3_500), 1);

        node_a.on_link_down(4_000);
        assert_eq!(node_a.local_ip(), None);
        assert!(node_a.peers().is_empty(4_000));
        assert!(!node_a.querier().is_active());
        assert_eq!(
            node_a.announcer().phase(),
            MdnsAnnouncePhase::GoodbyePending
        );

        let (kind_a_gb, len_a_gb) = node_a.poll_tx(4_000, &mut tx_buf).unwrap();
        assert_eq!(kind_a_gb, DiscoveryTxKind::Goodbye);
        let parsed_a_gb = parse_eth_ipv4_udp(&tx_buf[..len_a_gb]).unwrap();
        assert_eq!(parsed_a_gb.ipv4.src_ip, IP_A2);
        assert_eq!(node_a.poll_tx(4_000, &mut tx_buf), None);
        assert_eq!(node_a.announcer().phase(), MdnsAnnouncePhase::Idle);
        assert_eq!(node_a.next_action_ms(), u64::MAX);
    }

    #[test]
    fn filtering_unicast_qu_refresh_and_unspecified_ip() {
        let cfg_a = MdnsServiceConfig::new("node-a", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED);
        let mut svc = LanDiscoveryService::<4>::new(MAC_A, cfg_a);
        svc.on_ipv4_ready(IP_A1, 1_000);

        let mut frame = [0u8; 512];
        let mut reply = [0u8; 512];

        // Drain initial announcement and query at t = 1_000.
        assert!(matches!(
            svc.poll_tx(1_000, &mut frame),
            Some((DiscoveryTxKind::Announcement, _))
        ));
        assert!(matches!(
            svc.poll_tx(1_000, &mut frame),
            Some((DiscoveryTxKind::BrowseQuery, _))
        ));
        assert_eq!(svc.next_action_ms(), 2_000);

        // trigger_browse_refresh schedules an immediate browse query at t = 1_250.
        svc.trigger_browse_refresh(1_250);
        assert_eq!(svc.next_action_ms(), 1_250);
        let (kind, q_len) = svc.poll_tx(1_250, &mut frame).unwrap();
        assert_eq!(kind, DiscoveryTxKind::BrowseQuery);
        assert!(q_len > ETH_IPV4_UDP_HEADER_LEN);

        // Non-IPv4 (ARP) frame is ignored.
        let arp = ArpPacket::announce(MAC_B, IP_B);
        let arp_len = build_eth_arp_frame(MAC_B, MacAddr::BROADCAST, &arp, &mut frame).unwrap();
        assert_eq!(
            svc.handle_ethernet_frame(&frame[..arp_len], 1_300, &mut reply),
            DiscoveryRxEvent::Ignored
        );

        // Non-mDNS UDP port frame is ignored.
        let non_mdns = UdpFrameParams::new(MAC_B, MAC_A, IP_B, IP_A1, 5353, 8080);
        let non_mdns_len = build_eth_ipv4_udp(&non_mdns, &[0u8; 16], &mut frame).unwrap();
        assert_eq!(
            svc.handle_ethernet_frame(&frame[..non_mdns_len], 1_300, &mut reply),
            DiscoveryRxEvent::Ignored
        );

        // Truncated DNS payload (< 12 bytes) is ignored.
        let trunc = UdpFrameParams::new(
            MAC_B,
            MDNS_MULTICAST_MAC,
            IP_B,
            MDNS_MULTICAST_IPV4,
            MDNS_PORT,
            MDNS_PORT,
        );
        let trunc_len = build_eth_ipv4_udp(&trunc, &[0u8; 11], &mut frame).unwrap();
        assert_eq!(
            svc.handle_ethernet_frame(&frame[..trunc_len], 1_300, &mut reply),
            DiscoveryRxEvent::Ignored
        );

        // Unicast QU response addressed to a DIFFERENT IPv4 is ignored.
        let cfg_b = MdnsServiceConfig::new("node-b", "_http._tcp", 8080, IP_B).with_ttl(60);
        let mut dns_b = [0u8; 256];
        let dns_b_len = build_mdns_announcement(&cfg_b, &mut dns_b).unwrap();
        let wrong_unicast = UdpFrameParams::new(MAC_B, MAC_C, IP_B, IP_C, MDNS_PORT, MDNS_PORT);
        let wrong_len =
            build_eth_ipv4_udp(&wrong_unicast, &dns_b[..dns_b_len], &mut frame).unwrap();
        assert_eq!(
            svc.handle_ethernet_frame(&frame[..wrong_len], 1_300, &mut reply),
            DiscoveryRxEvent::Ignored
        );

        // Unicast QU response addressed to our local_ip is ingested.
        let our_unicast = UdpFrameParams::new(MAC_B, MAC_A, IP_B, IP_A1, MDNS_PORT, MDNS_PORT);
        let our_len = build_eth_ipv4_udp(&our_unicast, &dns_b[..dns_b_len], &mut frame).unwrap();
        assert_eq!(
            svc.handle_ethernet_frame(&frame[..our_len], 1_300, &mut reply),
            DiscoveryRxEvent::Peer(PeerCacheEvent::Added(0))
        );

        // Own-MAC response frame is suppressed even if it carries valid peer data.
        let echo_params = UdpFrameParams::new(
            MAC_A,
            MDNS_MULTICAST_MAC,
            IP_B,
            MDNS_MULTICAST_IPV4,
            MDNS_PORT,
            MDNS_PORT,
        );
        let echo_len = build_eth_ipv4_udp(&echo_params, &dns_b[..dns_b_len], &mut frame).unwrap();
        assert_eq!(
            svc.handle_ethernet_frame(&frame[..echo_len], 1_350, &mut reply),
            DiscoveryRxEvent::Ignored
        );

        // Passing Ipv4Addr::UNSPECIFIED to on_ipv4_ready delegates to on_link_down.
        svc.on_ipv4_ready(Ipv4Addr::UNSPECIFIED, 1_400);
        assert_eq!(svc.local_ip(), None);
        assert!(svc.peers().is_empty(1_400));
        assert!(!svc.querier().is_active());
        assert_eq!(svc.announcer().phase(), MdnsAnnouncePhase::GoodbyePending);
        // trigger_browse_refresh while offline does not reactivate querying.
        svc.trigger_browse_refresh(1_450);
        assert!(!svc.querier().is_active());
    }
}
