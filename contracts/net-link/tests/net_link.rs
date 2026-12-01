use lemnos_contract_mcu_registry::{
    DeviceClass, DeviceDescriptor, DeviceHealth, McuDeviceRegistry, MetricKey,
};
use lemnos_contract_net_link::{
    ACD_ANNOUNCE_INTERVAL_MS, ACD_ANNOUNCE_NUM, ACD_ANNOUNCE_WAIT_MS, ACD_DEFEND_INTERVAL_MS,
    ACD_FRAME_LEN, ACD_PROBE_INTERVAL_MS, ACD_PROBE_NUM, ACD_PROBE_WAIT_MS, ARP_FRAME_LEN,
    ARP_PACKET_LEN, AcdDefensePolicy, AcdMonitor, AcdRxEvent, AcdState, AcdStateCode, AcdStats,
    AclAction, AclDecision, AclProto, AclRule, AclStats, ArpAction, ArpCacheEvent,
    ArpNeighborCache, ArpNeighborEntry, ArpOpcode, ArpPacket, AutoIpManager, AutoIpMode,
    BeaconRxStats, BeaconTarget, BeaconTxStats, DEFAULT_ACL_MAX_ALLOWED_PORTS,
    DEFAULT_ACL_MAX_RULES, DEFAULT_ARP_CACHE_MAX_ENTRIES, DEFAULT_ARP_CACHE_TTL_MS,
    DEFAULT_BEACON_INTERVAL_MS, DEFAULT_BEACON_TTL, DEFAULT_DNS_CACHE_MAX_ENTRIES,
    DEFAULT_DNS_CLIENT_PORT, DEFAULT_DNS_TIMEOUT_MS, DEFAULT_HOSTNAME_PREFIX,
    DEFAULT_IGMP_MAX_GROUPS, DEFAULT_IGMP_UNSOLICITED_DELAY_MS, DEFAULT_LAN_HEALTH_MAX_PEERS,
    DEFAULT_LAN_HEALTH_PEER_EXPIRE_MS, DEFAULT_LAN_HEALTH_PEER_STALE_MS,
    DEFAULT_LAN_STACK_MAX_PEERS, DEFAULT_LLDP_MAX_NEIGHBORS, DEFAULT_LLDP_TTL_SECS,
    DEFAULT_LLDP_TX_INTERVAL_MS, DEFAULT_PING_MAX_INFLIGHT, DEFAULT_PING_PAYLOAD_LEN,
    DEFAULT_PING_TIMEOUT_US, DEFAULT_SNTP_CLIENT_PORT, DEFAULT_SNTP_TIMEOUT_US,
    DEFAULT_SYSLOG_BURST, DEFAULT_SYSLOG_REFILL_INTERVAL_MS, DEFAULT_SYSLOG_SRC_PORT,
    DEFAULT_TELEMETRY_BURST, DEFAULT_TELEMETRY_REFILL_INTERVAL_MS,
    DEFAULT_TELEMETRY_RX_MAX_STREAMS, DEFAULT_UDP_DIAG_PORT, DHCPV4_CLIENT_MAX_DISCOVER_ATTEMPTS,
    DHCPV4_CLIENT_PORT, DHCPV4_HEADER_LEN, DHCPV4_MAGIC_COOKIE, DHCPV4_MIN_REPLY_LEN,
    DHCPV4_SERVER_PORT, DNS_CACHE_MAX_HOST_LEN, DNS_CACHE_MAX_TTL_SECS, DNS_CLASS_IN,
    DNS_HEADER_LEN, DNS_MAX_QUERY_FRAME_LEN, DNS_TYPE_A, DNS_TYPE_PTR, DNS_UDP_PORT,
    DhcpClientStateCode, Dhcpv4ClientState, Dhcpv4ClientStateMachine, Dhcpv4ClientStats,
    Dhcpv4Lease, Dhcpv4MessageType, Dhcpv4OfferConfig, Dhcpv4ReplyInfo, DiscoveryRxEvent,
    DiscoveryTxKind, DnsAQueryClient, DnsARecord, DnsCache, DnsCacheEntry, DnsCacheStats,
    DnsClientStats, ETH_IPV4_UDP_HEADER_LEN, ETHERNET_HEADER_LEN, ETHERTYPE_ARP, ETHERTYPE_IPV4,
    ETHERTYPE_LLDP, ETHERTYPE_PTP, ETHERTYPE_WOL, EthernetHeader, HostLeaseState,
    ICMPV4_HEADER_LEN, ICMPV4_TYPE_ECHO_REPLY, ICMPV4_TYPE_ECHO_REQUEST, IGMP_ALL_ROUTERS_GROUP,
    IGMP_ALL_SYSTEMS_GROUP, IGMP_FRAME_LEN, IGMP_IPV4_HEADER_LEN, IGMP_MSG_LEAVE, IGMP_MSG_QUERY,
    IGMP_MSG_V2_REPORT, IGMP_PACKET_LEN, IP_PROTO_ICMPV4, IP_PROTO_IGMP, IP_PROTO_TCP,
    IP_PROTO_UDP, IPV4_DEFAULT_TTL, IPV4_MIN_HEADER_LEN, IPV4_ROUTER_ALERT_OPTION, IcmpPingClient,
    Icmpv4EchoInfo, IgmpRxEvent, IgmpStats, IgmpV2Client, IgmpV2Message, Ipv4Addr, Ipv4Cidr,
    Ipv4Config, Ipv4Header, LAN_ARP_SUMMARY_FLAG_CACHE_ENABLED, LAN_ARP_SUMMARY_FLAG_HAS_LATEST,
    LAN_ARP_SUMMARY_FLAG_LATEST_GRATUITOUS, LAN_ARP_SUMMARY_MAGIC, LAN_ARP_SUMMARY_VERSION,
    LAN_ARP_SUMMARY_WIRE_LEN, LAN_BEACON_SUMMARY_FLAG_HAS_LAST_PEER,
    LAN_BEACON_SUMMARY_FLAG_RX_ENABLED, LAN_BEACON_SUMMARY_FLAG_TX_ENABLED,
    LAN_BEACON_SUMMARY_MAGIC, LAN_BEACON_SUMMARY_VERSION, LAN_BEACON_SUMMARY_WIRE_LEN,
    LAN_DHCP_SUMMARY_FLAG_HAS_ACTIVE_IP, LAN_DHCP_SUMMARY_FLAG_HAS_DNS,
    LAN_DHCP_SUMMARY_FLAG_HAS_GATEWAY, LAN_DHCP_SUMMARY_FLAG_HAS_LEASE,
    LAN_DHCP_SUMMARY_FLAG_LINK_UP, LAN_DHCP_SUMMARY_MAGIC, LAN_DHCP_SUMMARY_VERSION,
    LAN_DHCP_SUMMARY_WIRE_LEN, LAN_FLEET_PEERS_FLAG_TRACKER_ENABLED, LAN_FLEET_PEERS_MAGIC,
    LAN_FLEET_PEERS_VERSION, LAN_FLEET_PEERS_WIRE_LEN, LAN_FULL_HEALTH_ARP, LAN_FULL_HEALTH_BEACON,
    LAN_FULL_HEALTH_DHCP, LAN_FULL_HEALTH_IGMP, LAN_FULL_HEALTH_LINK, LAN_FULL_HEALTH_LLDP,
    LAN_FULL_HEALTH_MDNS, LAN_FULL_HEALTH_PEERS, LAN_FULL_HEALTH_SECURITY, LAN_FULL_HEALTH_TIME,
    LAN_FULL_HEALTH_UDP_DIAG, LAN_FULL_SUMMARY_FLAG_ACD_CONFLICTED,
    LAN_FULL_SUMMARY_FLAG_HAS_ACTIVE_IP, LAN_FULL_SUMMARY_FLAG_LINK_UP,
    LAN_FULL_SUMMARY_FLAG_PTP_LOCKED, LAN_FULL_SUMMARY_FLAG_SHUTTING_DOWN, LAN_FULL_SUMMARY_MAGIC,
    LAN_FULL_SUMMARY_VERSION, LAN_FULL_SUMMARY_WIRE_LEN, LAN_HEALTH_BEACON_LEN,
    LAN_HEALTH_BEACON_MAGIC, LAN_HEALTH_BEACON_VERSION, LAN_HEALTH_FLAG_ACD_CONFLICTED,
    LAN_HEALTH_FLAG_HAS_ACTIVE_IP, LAN_HEALTH_FLAG_HAS_PTP_DELAY, LAN_HEALTH_FLAG_HAS_PTP_OFFSET,
    LAN_HEALTH_FLAG_LINK_UP, LAN_HEALTH_FLAG_PTP_LOCKED, LAN_HEALTH_FLAG_SHUTTING_DOWN,
    LAN_HEALTH_JSON_MAX_LEN, LAN_HEALTH_PEER_JSON_ENTRY_MAX_LEN,
    LAN_HEALTH_PEERS_JSON_HEADER_MAX_LEN, LAN_IGMP_SUMMARY_FLAG_CLIENT_ENABLED,
    LAN_IGMP_SUMMARY_FLAG_TRUNCATED, LAN_IGMP_SUMMARY_MAGIC, LAN_IGMP_SUMMARY_MAX_GROUPS,
    LAN_IGMP_SUMMARY_VERSION, LAN_IGMP_SUMMARY_WIRE_LEN, LAN_LLDP_SUMMARY_FLAG_HAS_LATEST,
    LAN_LLDP_SUMMARY_FLAG_HAS_MGMT_IPV4, LAN_LLDP_SUMMARY_FLAG_TABLE_ENABLED,
    LAN_LLDP_SUMMARY_ID_MAX_LEN, LAN_LLDP_SUMMARY_MAGIC, LAN_LLDP_SUMMARY_VERSION,
    LAN_LLDP_SUMMARY_WIRE_LEN, LAN_MDNS_SUMMARY_FLAG_DISCOVERY_ENABLED,
    LAN_MDNS_SUMMARY_FLAG_HAS_LATEST, LAN_MDNS_SUMMARY_HOST_MAX_LEN, LAN_MDNS_SUMMARY_MAGIC,
    LAN_MDNS_SUMMARY_SERVICE_MAX_LEN, LAN_MDNS_SUMMARY_VERSION, LAN_MDNS_SUMMARY_WIRE_LEN,
    LAN_SECU_SUMMARY_FLAG_ACD_ENABLED, LAN_SECU_SUMMARY_FLAG_ACD_HAS_CANDIDATE_IP,
    LAN_SECU_SUMMARY_FLAG_ACL_ENABLED, LAN_SECU_SUMMARY_FLAG_WOL_ENABLED, LAN_SECU_SUMMARY_MAGIC,
    LAN_SECU_SUMMARY_VERSION, LAN_SECU_SUMMARY_WIRE_LEN, LAN_STACK_COUNTERS_MAGIC,
    LAN_STACK_COUNTERS_VERSION, LAN_STACK_COUNTERS_WIRE_LEN, LAN_SUBSYSTEM_ACD, LAN_SUBSYSTEM_ACL,
    LAN_SUBSYSTEM_ARP, LAN_SUBSYSTEM_AUTO_IP, LAN_SUBSYSTEM_BEACON_RX, LAN_SUBSYSTEM_BEACON_TX,
    LAN_SUBSYSTEM_HEALTH_PEERS, LAN_SUBSYSTEM_ICMP, LAN_SUBSYSTEM_IGMP, LAN_SUBSYSTEM_LLDP_RX,
    LAN_SUBSYSTEM_LLDP_TX, LAN_SUBSYSTEM_MDNS, LAN_SUBSYSTEM_PTP, LAN_SUBSYSTEM_SNTP,
    LAN_SUBSYSTEM_UDP_DIAG, LAN_SUBSYSTEM_WOL, LAN_TIME_SYNC_FLAG_PTP_ENABLED,
    LAN_TIME_SYNC_FLAG_PTP_HAS_SAMPLE, LAN_TIME_SYNC_FLAG_PTP_LOCKED,
    LAN_TIME_SYNC_FLAG_PTP_TRANSPORT_UDP, LAN_TIME_SYNC_FLAG_SNTP_SERVER_ENABLED,
    LAN_TIME_SYNC_FLAG_SNTP_SYNCED, LAN_TIME_SYNC_SUMMARY_MAGIC, LAN_TIME_SYNC_SUMMARY_VERSION,
    LAN_TIME_SYNC_SUMMARY_WIRE_LEN, LLDP_CHASSIS_SUBTYPE_MAC, LLDP_MAX_STR_LEN, LLDP_MIN_FRAME_LEN,
    LLDP_NEAREST_BRIDGE_MAC, LLDP_PORT_SUBTYPE_IF_NAME, LanArpSummarySnapshot,
    LanBeaconSummarySnapshot, LanDhcpSummarySnapshot, LanDiscoveryService, LanFleetPeersWire,
    LanFullSummarySnapshot, LanHealthBeacon, LanHealthFleetSummary, LanHealthPeerEntry,
    LanHealthPeerTable, LanHealthPeerTableStats, LanHealthPeerUpdate, LanHealthSnapshot,
    LanHealthVerdict, LanIgmpSummarySnapshot, LanIpModeCode, LanLldpSummarySnapshot,
    LanMdnsSummarySnapshot, LanSecuSummarySnapshot, LanServiceStack, LanStackAction,
    LanStackCountersSnapshot, LanTimeSyncSummarySnapshot, LinkFlapStats, LinkLocalFallback,
    LinkLocalState, LinkLocalStateMachine, LinkState, LinkTransport, LldpAdvertiser, LldpNeighbor,
    LldpNeighborEvent, LldpNeighborStats, LldpNeighborTable, LldpStats,
    MDNS_ANNOUNCE_BURST_INTERVALS_MS, MDNS_ANNOUNCE_INITIAL_DELAY_MS, MDNS_CLASS_QU_BIT,
    MDNS_DEFAULT_REFRESH_INTERVAL_MS, MDNS_DEFAULT_TTL_SECS, MDNS_HEADER_LEN,
    MDNS_MAX_KNOWN_ANSWERS, MDNS_MULTICAST_IPV4, MDNS_PEER_MAX_HOST_LEN,
    MDNS_PEER_MAX_TXT_SUMMARY_LEN, MDNS_PORT, MDNS_QUERY_BASE_INTERVAL_MS,
    MDNS_QUERY_MAX_INTERVAL_MS, METRIC_ARP_NEIGHBORS, METRIC_DISCOVERY_PEERS, METRIC_LINK_FLAPS,
    METRIC_LINK_HEALTH_PERMILLE, MIN_LLDP_TX_INTERVAL_MS, MacAddr, MdnsAnnouncePhase,
    MdnsAnnounceScheduler, MdnsPeer, MdnsPeerCache, MdnsQueryScheduler, MdnsServiceConfig,
    MdnsTxKind, NET_HEALTH_DEGRADED_THRESHOLD_PERMILLE, NET_HEALTH_MAX_PERMILLE, NetAclFilter,
    NetLink, NetLinkSnapshot, NetStackDiagnostics, NtpTimestamp, PING_ECHO_FRAME_LEN,
    PTP_FLAG_TWO_STEP, PTP_IPV4_MULTICAST_IP, PTP_IPV4_MULTICAST_MAC, PTP_L2_DELAY_RESP_FRAME_LEN,
    PTP_L2_EVENT_FRAME_LEN, PTP_L2_MULTICAST_MAC, PTP_UDP_DELAY_RESP_FRAME_LEN,
    PTP_UDP_EVENT_FRAME_LEN, PTP_UDP_EVENT_PORT, PTP_UDP_GENERAL_PORT, PeerCacheEvent,
    PingInflightEntry, PingReply, PingStats, PtpClockSample, PtpHeader, PtpMessage, PtpMessageType,
    PtpPortIdentity, PtpRxEvent, PtpStats, PtpSyncState, PtpTimestamp, PtpTransport, PtpV2Client,
    ReceivedBeacon, ResponderAction, ResponderStats, Result, SNTP_FRAME_LEN, SNTP_MAX_STRATUM,
    SNTP_MIN_STRATUM, SNTP_PACKET_LEN, SNTP_PORT, SYSLOG_MAX_FRAME_LEN, SYSLOG_MAX_PAYLOAD_LEN,
    SYSLOG_UDP_PORT, SntpClientStats, SntpClockClient, SntpClockSample, SntpPacket,
    SntpPendingRequest, SntpSample, StaticLinkResponder, Status, SyslogEmitterStats,
    SyslogFacility, SyslogFormat, SyslogRateLimiter, SyslogSeverity, TCP_MIN_HEADER_LEN,
    TELEMETRY_SEQ_HEADER_LEN, TELEMETRY_SEQ_VERSION, TELEMETRY_UDP_MAX_FRAME_LEN,
    TELEMETRY_UDP_MAX_PAYLOAD_LEN, TelemetryRateLimiter, TelemetryRxPacket, TelemetryRxStats,
    TelemetrySeqOrder, TelemetryStreamState, UDP_DIAG_ARPS_REPLY_FRAME_LEN,
    UDP_DIAG_BEAC_REPLY_FRAME_LEN, UDP_DIAG_CMD_ARPS, UDP_DIAG_CMD_BEAC, UDP_DIAG_CMD_DHCP,
    UDP_DIAG_CMD_HEALTH, UDP_DIAG_CMD_IGMP, UDP_DIAG_CMD_LLDP, UDP_DIAG_CMD_MDNS,
    UDP_DIAG_CMD_PEER, UDP_DIAG_CMD_PING, UDP_DIAG_CMD_SECU, UDP_DIAG_CMD_STAT, UDP_DIAG_CMD_SUMM,
    UDP_DIAG_CMD_TIME, UDP_DIAG_DHCP_REPLY_FRAME_LEN, UDP_DIAG_HEALTH_REPLY_FRAME_LEN,
    UDP_DIAG_IGMP_REPLY_FRAME_LEN, UDP_DIAG_LLDP_REPLY_FRAME_LEN, UDP_DIAG_MDNS_REPLY_FRAME_LEN,
    UDP_DIAG_PEER_REPLY_FRAME_LEN, UDP_DIAG_PING_REPLY_FRAME_LEN, UDP_DIAG_REPLY_PONG,
    UDP_DIAG_SECU_REPLY_FRAME_LEN, UDP_DIAG_STAT_REPLY_FRAME_LEN, UDP_DIAG_SUMM_REPLY_FRAME_LEN,
    UDP_DIAG_TIME_REPLY_FRAME_LEN, UdpBroadcastBeacon, UdpBroadcastBeaconRx, UdpDiagContext,
    UdpDiagResponder, UdpDiagRxEvent, UdpDiagStats, UdpFrameParams, UdpSyslogEmitter,
    UdpTelemetryEmitter, UdpTelemetryHeader, UdpTelemetryReceiver, UdpTelemetrySeq,
    UdpTelemetryStats, UsbNcmAutoLink, UsbNcmIdentity, WOL_ALT_UDP_PORT, WOL_L2_FRAME_LEN,
    WOL_L2_MAX_FRAME_LEN, WOL_MAC_REPETITIONS, WOL_MAGIC_LEN, WOL_SECUREON_LEN_4,
    WOL_SECUREON_LEN_6, WOL_SYNC_LEN, WOL_UDP_FRAME_LEN, WOL_UDP_MAX_FRAME_LEN, WOL_UDP_PORT,
    WolDetector, WolMagicPacket, WolPassword, WolStats, WolTransport, build_a_query_frame,
    build_acd_announcement_frame, build_acd_probe_frame, build_arp_request_frame,
    build_eth_arp_frame, build_eth_ipv4_packet, build_eth_ipv4_udp, build_igmpv2_leave_frame,
    build_igmpv2_query_frame, build_igmpv2_report_frame, build_lldp_frame, build_mdns_announcement,
    build_mdns_goodbye, build_mdns_ptr_query, build_ptp_l2_frame, build_ptp_udp_frame,
    build_syslog_frame, build_syslog_frame_with_format, build_udp_beacon_frame,
    build_udp_datagram_frame, build_udp_datagram_frame_with_id, build_wol_l2_frame,
    build_wol_magic_payload, build_wol_udp_frame, crc32c, crc32c_update, decode_lan_arp_summary,
    decode_lan_beacon_summary, decode_lan_dhcp_summary, decode_lan_fleet_peers,
    decode_lan_full_summary, decode_lan_health_beacon, decode_lan_igmp_summary,
    decode_lan_lldp_summary, decode_lan_mdns_summary, decode_lan_secu_summary,
    decode_lan_stack_counters, decode_lan_time_sync_summary, encode_lan_arp_summary,
    encode_lan_beacon_summary, encode_lan_dhcp_summary, encode_lan_fleet_peers,
    encode_lan_full_summary, encode_lan_health_beacon, encode_lan_igmp_summary,
    encode_lan_lldp_summary, encode_lan_mdns_summary, encode_lan_secu_summary,
    encode_lan_stack_counters, encode_lan_time_sync_summary, encode_syslog_payload,
    handle_arp_for_ipv4, handle_dhcpv4_request, handle_icmpv4_echo_request,
    handle_icmpv4_echo_request_in_place, handle_mdns_query, handle_sntp_client_request,
    internet_checksum, ipv4_multicast_mac, is_ipv4_link_local, is_ipv4_multicast,
    is_joinable_multicast_group, is_link_local_ipv4, is_loopback_ipv4, is_private_or_link_local,
    is_rfc1918, multicast_mac_for_ipv4, parse_eth_ipv4_udp, parse_igmpv2_frame, parse_lldp_frame,
    parse_ptp_ethernet_frame, parse_sntp_server_reply, parse_udp_beacon_frame,
    parse_wol_magic_packet, parse_wol_magic_packet_with_port, parse_wol_magic_payload,
    subnet_broadcast_ipv4, verify_internet_checksum, write_lan_health_json,
    write_lan_health_peers_json,
};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

struct MockLink {
    snapshot: NetLinkSnapshot,
}

impl MockLink {
    const fn new(id: &'static str, transport: LinkTransport) -> Self {
        Self {
            snapshot: NetLinkSnapshot::new(id, transport),
        }
    }
}

impl NetLink for MockLink {
    fn link_snapshot(&mut self) -> Result<NetLinkSnapshot> {
        Ok(self.snapshot)
    }

    fn set_ipv4_config(&mut self, config: Ipv4Config) -> Result<()> {
        let valid = config.validate()?;
        self.snapshot.config = valid;
        if let Ipv4Config::Static {
            addr,
            prefix_len,
            gateway,
            ..
        } = valid
        {
            self.snapshot.ipv4 = Some(addr);
            self.snapshot.prefix_len = prefix_len;
            self.snapshot.gateway = gateway;
        }
        Ok(())
    }
}

#[test]
fn steady_state_net_link_operations_allocate_nothing() {
    let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
    let mut link = MockLink::new("eth0", LinkTransport::EthernetRmii);

    let (res, allocs) = allocations(|| -> Result<()> {
        reg.register(
            DeviceDescriptor::new("eth0", DeviceClass::NetworkPhy, "ip101").with_bus_label("rmii0"),
        )?;

        let mask = Ipv4Addr::netmask_from_prefix(24)?;
        if mask != Ipv4Addr::new(255, 255, 255, 0) {
            return Err(Status::INVALID_ARGUMENT);
        }

        link.set_ipv4_config(Ipv4Config::Static {
            addr: Ipv4Addr::new(192, 168, 50, 10),
            prefix_len: 24,
            gateway: Some(Ipv4Addr::new(192, 168, 50, 1)),
            dns: Some(Ipv4Addr::new(192, 168, 50, 1)),
        })?;

        link.snapshot.state = LinkState::Negotiating;
        link.snapshot.sync_to_registry(&mut reg)?;

        link.snapshot.state = LinkState::Up;
        link.snapshot.mac = Some([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        link.snapshot.speed_mbps = 100;
        link.snapshot.full_duplex = true;
        link.snapshot.counters.record_tx(1514);
        link.snapshot.counters.record_rx(64);
        link.snapshot.counters.record_tx_error();
        link.snapshot.counters.record_rx_error();

        let snap = link.link_snapshot()?;
        snap.sync_to_registry(&mut reg)?;
        Ok(())
    });

    res.unwrap();
    assert_eq!(
        allocs, 0,
        "net-link steady-state paths must allocate nothing"
    );

    let entry = reg.get("eth0").unwrap();
    assert_eq!(entry.health(), DeviceHealth::Healthy);
    assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
    assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(100));
    assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(1));
    assert_eq!(entry.metric(MetricKey::ErrorCount), Some(2));
}

#[test]
fn steady_state_usb_ncm_identity_allocates_nothing() {
    let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
    let mut mac_buf = [0u8; 17];
    let mut host_buf = [0u8; 32];

    let (res, allocs) = allocations(|| -> Result<(usize, usize)> {
        reg.register(
            DeviceDescriptor::new("usb0", DeviceClass::NetworkPhy, "usb-ncm").with_bus_label("usb"),
        )?;

        let id = UsbNcmIdentity::from_efuse_mac([0x10, 0x22, 0x33, 0x0A, 0xBC, 0xDE]);
        let mac_len = MacAddr::format_hex(id.device_mac, &mut mac_buf).len();
        let host_len = id
            .format_hostname(DEFAULT_HOSTNAME_PREFIX, &mut host_buf)?
            .len();

        let snap = id.to_snapshot("usb0", LinkState::Up);
        snap.sync_to_registry(&mut reg)?;
        Ok((mac_len, host_len))
    });

    let (mac_len, host_len) = res.unwrap();
    assert_eq!(
        allocs, 0,
        "USB CDC-NCM identity steady-state paths must allocate nothing"
    );

    assert_eq!(
        core::str::from_utf8(&mac_buf[..mac_len]).unwrap(),
        "12:22:33:0a:bc:de"
    );
    assert_eq!(
        core::str::from_utf8(&host_buf[..host_len]).unwrap(),
        "node-0abcde"
    );

    let entry = reg.get("usb0").unwrap();
    assert_eq!(entry.health(), DeviceHealth::Healthy);
    assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
    assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(0));
    assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(0));
    assert_eq!(entry.metric(MetricKey::ErrorCount), Some(0));
}

#[test]
fn steady_state_dhcpv4_responder_allocates_nothing() {
    let id = UsbNcmIdentity::from_efuse_mac([0x10, 0x22, 0x33, 0x0A, 0xBC, 0xDE]);
    let s = id.device_ip.octets();
    let h = id.host_ip.octets();

    let mut discover_req = [0u8; DHCPV4_MIN_REPLY_LEN];
    discover_req[0] = 1;
    discover_req[1] = 1;
    discover_req[2] = 6;
    discover_req[4..8].copy_from_slice(&0xAABB_CCDDu32.to_be_bytes());
    discover_req[10..12].copy_from_slice(&0x8000u16.to_be_bytes());
    discover_req[28..34].copy_from_slice(&id.host_mac.octets());
    discover_req[236..240].copy_from_slice(&DHCPV4_MAGIC_COOKIE);
    let discover_opts = [53u8, 1, 1, 255];
    let discover_len = DHCPV4_HEADER_LEN + discover_opts.len();
    discover_req[DHCPV4_HEADER_LEN..discover_len].copy_from_slice(&discover_opts);

    let mut request_req = [0u8; DHCPV4_MIN_REPLY_LEN];
    request_req[0] = 1;
    request_req[1] = 1;
    request_req[2] = 6;
    request_req[4..8].copy_from_slice(&0xAABB_CCDEu32.to_be_bytes());
    request_req[10..12].copy_from_slice(&0x0000u16.to_be_bytes());
    request_req[28..34].copy_from_slice(&id.host_mac.octets());
    request_req[236..240].copy_from_slice(&DHCPV4_MAGIC_COOKIE);
    let request_opts = [
        53u8, 1, 3, 54, 4, s[0], s[1], s[2], s[3], 50, 4, h[0], h[1], h[2], h[3], 255,
    ];
    let request_len = DHCPV4_HEADER_LEN + request_opts.len();
    request_req[DHCPV4_HEADER_LEN..request_len].copy_from_slice(&request_opts);

    let mut offer_buf = [0u8; DHCPV4_MIN_REPLY_LEN];
    let mut ack_buf = [0u8; DHCPV4_MIN_REPLY_LEN];

    let (res, allocs) = allocations(|| -> Result<(Dhcpv4ReplyInfo, Dhcpv4ReplyInfo)> {
        let cfg = Dhcpv4OfferConfig::from_usb_ncm(&id);
        let offer = handle_dhcpv4_request(&cfg, &discover_req[..discover_len], &mut offer_buf)?;
        let ack = handle_dhcpv4_request(&cfg, &request_req[..request_len], &mut ack_buf)?;
        Ok((offer, ack))
    });

    let (offer, ack) = res.unwrap();
    assert_eq!(
        allocs, 0,
        "DHCPv4 responder steady-state paths must allocate nothing"
    );

    assert_eq!(offer.request_type, Dhcpv4MessageType::Discover);
    assert_eq!(offer.reply_type, Dhcpv4MessageType::Offer);
    assert_eq!(offer.xid, 0xAABB_CCDD);
    assert_eq!(offer.client_mac, id.host_mac);
    assert!(offer.broadcast);
    assert_eq!(offer.reply_len, DHCPV4_MIN_REPLY_LEN);
    assert_eq!(offer_buf[16..20], h);
    assert_eq!(offer_buf[20..24], s);
    assert_eq!(offer_buf[240..243], [53, 1, 2]);

    assert_eq!(ack.request_type, Dhcpv4MessageType::Request);
    assert_eq!(ack.reply_type, Dhcpv4MessageType::Ack);
    assert_eq!(ack.xid, 0xAABB_CCDE);
    assert_eq!(ack.client_mac, id.host_mac);
    assert!(!ack.broadcast);
    assert_eq!(ack.reply_len, DHCPV4_MIN_REPLY_LEN);
    assert_eq!(ack_buf[16..20], h);
    assert_eq!(ack_buf[20..24], s);
    assert_eq!(ack_buf[240..243], [53, 1, 5]);
}

#[test]
fn steady_state_mdns_responder_allocates_nothing() {
    let id = UsbNcmIdentity::from_efuse_mac([0x10, 0x22, 0x33, 0x0A, 0xBC, 0xDE]);
    let mut host_buf = [0u8; 32];

    // Pre-build a standard A query for "node-0abcde.local."
    let mut a_query = [0u8; 64];
    a_query[5] = 1; // QDCOUNT = 1
    a_query[12] = 11;
    a_query[13..24].copy_from_slice(b"node-0abcde");
    a_query[24] = 5;
    a_query[25..30].copy_from_slice(b"local");
    a_query[30] = 0;
    a_query[31..33].copy_from_slice(&DNS_TYPE_A.to_be_bytes());
    a_query[33..35].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());

    // Pre-build a PTR query for "_http._tcp.local."
    let mut ptr_query = [0u8; 64];
    ptr_query[5] = 1;
    ptr_query[12] = 5;
    ptr_query[13..18].copy_from_slice(b"_http");
    ptr_query[18] = 4;
    ptr_query[19..23].copy_from_slice(b"_tcp");
    ptr_query[23] = 5;
    ptr_query[24..29].copy_from_slice(b"local");
    ptr_query[29] = 0;
    ptr_query[30..32].copy_from_slice(&DNS_TYPE_PTR.to_be_bytes());
    ptr_query[32..34].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());

    let mut resp_a = [0u8; 512];
    let mut resp_ptr = [0u8; 512];
    let mut announce = [0u8; 512];

    let (res, allocs) = allocations(|| -> Result<(Option<usize>, Option<usize>, usize)> {
        let host = id.format_hostname(DEFAULT_HOSTNAME_PREFIX, &mut host_buf)?;
        let cfg = MdnsServiceConfig::new(host, "_http._tcp", 80, id.device_ip)
            .with_txt(&["path=/", "api=v1"]);
        let a_len = handle_mdns_query(&cfg, &a_query[..35], &mut resp_a)?;
        let ptr_len = handle_mdns_query(&cfg, &ptr_query[..34], &mut resp_ptr)?;
        let ann_len = build_mdns_announcement(&cfg, &mut announce)?;
        Ok((a_len, ptr_len, ann_len))
    });

    let (a_len, ptr_len, ann_len) = res.unwrap();
    assert_eq!(
        allocs, 0,
        "mDNS responder steady-state paths must allocate nothing"
    );
    assert!(a_len.unwrap() > 12);
    assert!(ptr_len.unwrap() > 12);
    assert!(ann_len > 12);
    assert_eq!(u16::from_be_bytes([resp_a[6], resp_a[7]]), 1);
    assert_eq!(u16::from_be_bytes([resp_ptr[6], resp_ptr[7]]), 1);
    assert_eq!(u16::from_be_bytes([resp_ptr[10], resp_ptr[11]]), 3);
    assert_eq!(u16::from_be_bytes([announce[6], announce[7]]), 4);
}

#[test]
fn steady_state_link_local_and_arp_allocate_nothing() {
    let local_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);

    let mut probe_buf = [0u8; ARP_PACKET_LEN];
    let mut announce_buf = [0u8; ARP_PACKET_LEN];
    let mut peer_req_buf = [0u8; ARP_PACKET_LEN];
    let mut reply_buf = [0u8; ARP_PACKET_LEN];

    let (res, allocs) = allocations(
        || -> Result<(Ipv4Addr, Ipv4Addr, Ipv4Addr, ArpPacket, ArpPacket, ArpAction)> {
            let mut fb = LinkLocalFallback::from_mac(local_mac);
            let first_ip = fb.current_ip();

            let probe = fb.build_arp_probe(&mut probe_buf);
            let parsed_probe = ArpPacket::parse(&probe_buf)?;
            if parsed_probe != probe {
                return Err(Status::INVALID_ARGUMENT);
            }

            let next_ip = fb.next_candidate_on_conflict();
            let announce = fb.build_arp_announce(&mut announce_buf);
            let parsed_announce = ArpPacket::parse(&announce_buf)?;
            if parsed_announce != announce {
                return Err(Status::INVALID_ARGUMENT);
            }

            let peer_ip = if next_ip == Ipv4Addr::new(169, 254, 1, 2) {
                Ipv4Addr::new(169, 254, 1, 3)
            } else {
                Ipv4Addr::new(169, 254, 1, 2)
            };

            let peer_req = ArpPacket {
                opcode: ArpOpcode::Request,
                sender_mac: peer_mac,
                sender_ip: peer_ip,
                target_mac: MacAddr::ZERO,
                target_ip: next_ip,
            };
            peer_req.encode(&mut peer_req_buf);

            let action = handle_arp_for_ipv4(local_mac, next_ip, &peer_req_buf, &mut reply_buf)?;
            Ok((
                first_ip,
                next_ip,
                peer_ip,
                parsed_probe,
                parsed_announce,
                action,
            ))
        },
    );

    let (first_ip, next_ip, peer_ip, parsed_probe, parsed_announce, action) = res.unwrap();
    assert_eq!(
        allocs, 0,
        "link-local and ARP steady-state paths must allocate nothing"
    );
    assert!(is_ipv4_link_local(first_ip));
    assert!(is_ipv4_link_local(next_ip));
    assert_ne!(first_ip, next_ip);
    assert!(parsed_probe.is_probe());
    assert_eq!(parsed_probe.target_ip, first_ip);
    assert!(parsed_announce.is_announcement());
    assert_eq!(parsed_announce.sender_ip, next_ip);

    let expected_reply = ArpPacket::reply(local_mac, next_ip, peer_mac, peer_ip);
    assert_eq!(action, ArpAction::Reply(expected_reply));
    assert_eq!(ArpPacket::parse(&reply_buf), Ok(expected_reply));
}

#[test]
fn steady_state_sntp_and_icmp_allocate_nothing() {
    let mut sntp_req_buf = [0u8; SNTP_PACKET_LEN];
    let mut sntp_reply_buf = [0u8; SNTP_PACKET_LEN];
    let mut icmp_req_buf = [0u8; 32];
    let mut icmp_reply_buf = [0u8; 32];
    let mut icmp_in_place_buf = [0u8; 32];

    let icmp_len = ICMPV4_HEADER_LEN + 5;
    icmp_req_buf[0] = ICMPV4_TYPE_ECHO_REQUEST;
    icmp_req_buf[1] = 0;
    icmp_req_buf[4..6].copy_from_slice(&0x1357u16.to_be_bytes());
    icmp_req_buf[6..8].copy_from_slice(&0x0007u16.to_be_bytes());
    icmp_req_buf[ICMPV4_HEADER_LEN..icmp_len].copy_from_slice(b"ping!");
    let req_csum = internet_checksum(&icmp_req_buf[..icmp_len]).to_be_bytes();
    icmp_req_buf[2] = req_csum[0];
    icmp_req_buf[3] = req_csum[1];

    let (res, allocs) = allocations(|| -> Result<(SntpSample, Icmpv4EchoInfo, Icmpv4EchoInfo)> {
        let t1 = NtpTimestamp::from_unix_us(1_764_315_142_000_000)?;
        let t2 = NtpTimestamp::from_unix_us(1_764_315_142_002_250)?;
        let t3 = NtpTimestamp::from_unix_us(1_764_315_142_002_350)?;
        let t4 = NtpTimestamp::from_unix_us(1_764_315_142_000_600)?;

        let req = SntpPacket::client_request(t1);
        req.encode(&mut sntp_req_buf);
        let _reply =
            handle_sntp_client_request(&sntp_req_buf, t2, t3, 2, *b"LOCL", &mut sntp_reply_buf)?;
        let sample = parse_sntp_server_reply(&sntp_reply_buf, t1, t4)?;

        let echo_copy = handle_icmpv4_echo_request(&icmp_req_buf[..icmp_len], &mut icmp_reply_buf)?;
        if !verify_internet_checksum(&icmp_reply_buf[..icmp_len]) {
            return Err(Status::INVALID_ARGUMENT);
        }

        icmp_in_place_buf[..icmp_len].copy_from_slice(&icmp_req_buf[..icmp_len]);
        let echo_in_place =
            handle_icmpv4_echo_request_in_place(&mut icmp_in_place_buf[..icmp_len])?;
        if !verify_internet_checksum(&icmp_in_place_buf[..icmp_len]) {
            return Err(Status::INVALID_ARGUMENT);
        }

        Ok((sample, echo_copy, echo_in_place))
    });

    let (sample, echo_copy, echo_in_place) = res.unwrap();
    assert_eq!(
        allocs, 0,
        "SNTP and ICMPv4 steady-state paths must allocate nothing"
    );

    assert_eq!(sample.offset_us, 2_000);
    assert_eq!(sample.rtt_us, 500);
    assert_eq!(sample.stratum, 2);
    assert_eq!(sample.leap, 0);
    assert_eq!(sample.server_time_us, Some(1_764_315_142_002_350));

    let expected_echo = Icmpv4EchoInfo {
        identifier: 0x1357,
        sequence: 0x0007,
        payload_len: 5,
        packet_len: icmp_len,
    };
    assert_eq!(echo_copy, expected_echo);
    assert_eq!(echo_in_place, expected_echo);
    assert_eq!(icmp_reply_buf[0], ICMPV4_TYPE_ECHO_REPLY);
    assert_eq!(&icmp_reply_buf[..icmp_len], &icmp_in_place_buf[..icmp_len]);
    assert_eq!(&icmp_reply_buf[ICMPV4_HEADER_LEN..icmp_len], b"ping!");
}

#[test]
fn steady_state_raw_eth_ipv4_udp_framing_allocates_nothing() {
    let src_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let dst_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
    let src_ip = Ipv4Addr::new(10, 42, 7, 1);
    let dst_ip = Ipv4Addr::new(10, 42, 7, 2);
    let mcast_ip = Ipv4Addr::new(224, 0, 0, 251);

    let mut udp_frame = [0u8; 128];
    let mut arp_frame = [0u8; 64];
    let mut icmp_payload = [0u8; 16];
    let icmp_len = ICMPV4_HEADER_LEN + 4;
    icmp_payload[0] = ICMPV4_TYPE_ECHO_REQUEST;
    icmp_payload[4..6].copy_from_slice(&0x2468u16.to_be_bytes());
    icmp_payload[6..8].copy_from_slice(&0x0003u16.to_be_bytes());
    icmp_payload[ICMPV4_HEADER_LEN..icmp_len].copy_from_slice(b"echo");
    let icmp_csum = internet_checksum(&icmp_payload[..icmp_len]).to_be_bytes();
    icmp_payload[2] = icmp_csum[0];
    icmp_payload[3] = icmp_csum[1];
    let mut icmp_frame = [0u8; 128];

    let (res, allocs) = allocations(|| -> Result<(usize, usize, usize, usize, MacAddr)> {
        let mut params = UdpFrameParams::new(src_mac, dst_mac, src_ip, dst_ip, 5353, 5353);
        params.identification = 0x1234;
        let udp_frame_len = build_eth_ipv4_udp(&params, b"hello-udp", &mut udp_frame)?;
        let parsed = parse_eth_ipv4_udp(&udp_frame[..udp_frame_len])?;
        if parsed.eth.ethertype != ETHERTYPE_IPV4
            || parsed.ipv4.protocol != IP_PROTO_UDP
            || parsed.payload != b"hello-udp"
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        let parsed_payload_len = parsed.payload.len();

        let arp = ArpPacket::probe(src_mac, src_ip);
        let arp_frame_len = build_eth_arp_frame(src_mac, MacAddr::BROADCAST, &arp, &mut arp_frame)?;
        let (arp_eth, arp_body) = EthernetHeader::parse(&arp_frame[..arp_frame_len])?;
        if arp_eth.ethertype != ETHERTYPE_ARP || ArpPacket::parse(arp_body)? != arp {
            return Err(Status::INVALID_ARGUMENT);
        }

        let icmp_frame_len = build_eth_ipv4_packet(
            src_mac,
            dst_mac,
            src_ip,
            dst_ip,
            IP_PROTO_ICMPV4,
            IPV4_DEFAULT_TTL,
            0x5678,
            &icmp_payload[..icmp_len],
            &mut icmp_frame,
        )?;
        let (icmp_eth, icmp_ip_bytes) = EthernetHeader::parse(&icmp_frame[..icmp_frame_len])?;
        let (icmp_ipv4, icmp_inner) = Ipv4Header::parse(icmp_ip_bytes)?;
        if icmp_eth.ethertype != ETHERTYPE_IPV4
            || icmp_ipv4.protocol != IP_PROTO_ICMPV4
            || icmp_inner != &icmp_payload[..icmp_len]
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        let mcast_mac = multicast_mac_for_ipv4(mcast_ip).ok_or(Status::INVALID_ARGUMENT)?;
        Ok((
            udp_frame_len,
            parsed_payload_len,
            arp_frame_len,
            icmp_frame_len,
            mcast_mac,
        ))
    });

    let (udp_frame_len, parsed_payload_len, arp_frame_len, icmp_frame_len, mcast_mac) =
        res.unwrap();
    assert_eq!(
        allocs, 0,
        "raw Ethernet/IPv4/UDP/ARP framing steady-state paths must allocate nothing"
    );
    assert_eq!(udp_frame_len, ETH_IPV4_UDP_HEADER_LEN + 9);
    assert_eq!(parsed_payload_len, 9);
    assert_eq!(arp_frame_len, ETHERNET_HEADER_LEN + ARP_PACKET_LEN);
    assert_eq!(
        icmp_frame_len,
        ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + icmp_len
    );
    assert_eq!(
        mcast_mac,
        MacAddr::new([0x01, 0x00, 0x5E, 0x00, 0x00, 0xFB])
    );
}

#[test]
fn steady_state_static_link_responder_allocates_nothing() {
    let id = UsbNcmIdentity::from_efuse_mac([0x10, 0x22, 0x33, 0x0A, 0xBC, 0xDE]);
    let dev_mac = id.device_mac;
    let peer_mac = id.host_mac;
    let dev_ip = id.device_ip;
    let peer_ip = id.host_ip;
    let bcast_ip = Ipv4Addr::new(255, 255, 255, 255);
    let mcast_mac = multicast_mac_for_ipv4(MDNS_MULTICAST_IPV4).unwrap();

    // 1. Incoming ARP request frame.
    let arp_req = ArpPacket {
        opcode: ArpOpcode::Request,
        sender_mac: peer_mac,
        sender_ip: peer_ip,
        target_mac: MacAddr::ZERO,
        target_ip: dev_ip,
    };
    let mut arp_frame = [0u8; 64];
    let arp_in_len =
        build_eth_arp_frame(peer_mac, MacAddr::BROADCAST, &arp_req, &mut arp_frame).unwrap();

    // 2. Incoming ICMPv4 Echo Request frame.
    let mut icmp_req = [0u8; 32];
    let icmp_req_len = ICMPV4_HEADER_LEN + 4;
    icmp_req[0] = ICMPV4_TYPE_ECHO_REQUEST;
    icmp_req[4..6].copy_from_slice(&0xBEEFu16.to_be_bytes());
    icmp_req[6..8].copy_from_slice(&0x0001u16.to_be_bytes());
    icmp_req[ICMPV4_HEADER_LEN..icmp_req_len].copy_from_slice(b"ping");
    let icmp_csum = internet_checksum(&icmp_req[..icmp_req_len]).to_be_bytes();
    icmp_req[2] = icmp_csum[0];
    icmp_req[3] = icmp_csum[1];
    let mut icmp_frame = [0u8; 128];
    let icmp_in_len = build_eth_ipv4_packet(
        peer_mac,
        dev_mac,
        peer_ip,
        dev_ip,
        IP_PROTO_ICMPV4,
        IPV4_DEFAULT_TTL,
        0x0010,
        &icmp_req[..icmp_req_len],
        &mut icmp_frame,
    )
    .unwrap();

    // 3. Incoming DHCPv4 Discover frame.
    let mut dhcp_req = [0u8; DHCPV4_MIN_REPLY_LEN];
    dhcp_req[0] = 1;
    dhcp_req[1] = 1;
    dhcp_req[2] = 6;
    dhcp_req[4..8].copy_from_slice(&0x1234_5678u32.to_be_bytes());
    dhcp_req[10..12].copy_from_slice(&0x8000u16.to_be_bytes());
    dhcp_req[28..34].copy_from_slice(&peer_mac.octets());
    dhcp_req[236..240].copy_from_slice(&DHCPV4_MAGIC_COOKIE);
    let dhcp_opts = [53u8, 1, 1, 255];
    let dhcp_req_len = DHCPV4_HEADER_LEN + dhcp_opts.len();
    dhcp_req[DHCPV4_HEADER_LEN..dhcp_req_len].copy_from_slice(&dhcp_opts);
    let mut dhcp_frame = [0u8; 512];
    let dhcp_params = UdpFrameParams::new(
        peer_mac,
        MacAddr::BROADCAST,
        Ipv4Addr::UNSPECIFIED,
        bcast_ip,
        DHCPV4_CLIENT_PORT,
        DHCPV4_SERVER_PORT,
    );
    let dhcp_in_len =
        build_eth_ipv4_udp(&dhcp_params, &dhcp_req[..dhcp_req_len], &mut dhcp_frame).unwrap();

    // 4. Incoming mDNS A query frame for "node-0abcde.local.".
    let mut mdns_q = [0u8; 64];
    mdns_q[5] = 1;
    mdns_q[12] = 11;
    mdns_q[13..24].copy_from_slice(b"node-0abcde");
    mdns_q[24] = 5;
    mdns_q[25..30].copy_from_slice(b"local");
    mdns_q[30] = 0;
    mdns_q[31..33].copy_from_slice(&DNS_TYPE_A.to_be_bytes());
    mdns_q[33..35].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());
    let mut mdns_frame = [0u8; 128];
    let mdns_params = UdpFrameParams::new(
        peer_mac,
        mcast_mac,
        peer_ip,
        MDNS_MULTICAST_IPV4,
        MDNS_PORT,
        MDNS_PORT,
    );
    let mdns_in_len = build_eth_ipv4_udp(&mdns_params, &mdns_q[..35], &mut mdns_frame).unwrap();

    // 5. Incoming SNTPv4 client request frame.
    let t1 = NtpTimestamp::from_unix_us(1_764_315_142_000_000).unwrap();
    let now_unix_us = 1_764_315_142_002_500u64;
    let t4 = NtpTimestamp::from_unix_us(1_764_315_142_000_600).unwrap();
    let mut sntp_req = [0u8; SNTP_PACKET_LEN];
    SntpPacket::client_request(t1).encode(&mut sntp_req);
    let mut sntp_frame = [0u8; 128];
    let sntp_params = UdpFrameParams::new(peer_mac, dev_mac, peer_ip, dev_ip, 51000, SNTP_PORT);
    let sntp_in_len = build_eth_ipv4_udp(&sntp_params, &sntp_req, &mut sntp_frame).unwrap();

    // 6. Incoming application UDP datagram frame (port 5800).
    let mut app_frame = [0u8; 128];
    let app_params = UdpFrameParams::new(peer_mac, dev_mac, peer_ip, dev_ip, 42000, 5800);
    let app_in_len = build_eth_ipv4_udp(&app_params, b"app-data", &mut app_frame).unwrap();

    let mut host_buf = [0u8; 32];
    let mut arp_ann_buf = [0u8; 64];
    let mut mdns_ann_buf = [0u8; 512];
    let mut arp_reply_buf = [0u8; 64];
    let mut icmp_reply_buf = [0u8; 128];
    let mut dhcp_reply_buf = [0u8; 512];
    let mut mdns_reply_buf = [0u8; 512];
    let mut sntp_reply_buf = [0u8; 128];
    let mut app_reply_buf = [0u8; 64];

    let (res, allocs) = allocations(|| -> Result<([usize; 7], ResponderAction)> {
        let host = id.format_hostname(DEFAULT_HOSTNAME_PREFIX, &mut host_buf)?;
        let mdns_cfg = MdnsServiceConfig::new(host, "_http._tcp", 80, dev_ip).with_txt(&["path=/"]);
        let mut responder = StaticLinkResponder::from_usb_ncm(&id)
            .with_mdns(mdns_cfg)
            .with_sntp(2, *b"LOCL");

        let arp_ann_len = responder.build_arp_announcement_frame(&mut arp_ann_buf)?;
        let mdns_ann_len = responder.build_mdns_announcement_frame(&mut mdns_ann_buf)?;

        let ResponderAction::Reply(arp_len) = responder.handle_ethernet_frame(
            &arp_frame[..arp_in_len],
            now_unix_us,
            &mut arp_reply_buf,
        ) else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let ResponderAction::Reply(icmp_len) = responder.handle_ethernet_frame(
            &icmp_frame[..icmp_in_len],
            now_unix_us,
            &mut icmp_reply_buf,
        ) else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let ResponderAction::Reply(dhcp_len) = responder.handle_ethernet_frame(
            &dhcp_frame[..dhcp_in_len],
            now_unix_us,
            &mut dhcp_reply_buf,
        ) else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let ResponderAction::Reply(mdns_len) = responder.handle_ethernet_frame(
            &mdns_frame[..mdns_in_len],
            now_unix_us,
            &mut mdns_reply_buf,
        ) else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let ResponderAction::Reply(sntp_len) = responder.handle_ethernet_frame(
            &sntp_frame[..sntp_in_len],
            now_unix_us,
            &mut sntp_reply_buf,
        ) else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let app_action = responder.handle_ethernet_frame(
            &app_frame[..app_in_len],
            now_unix_us,
            &mut app_reply_buf,
        );

        Ok((
            [
                arp_ann_len,
                mdns_ann_len,
                arp_len,
                icmp_len,
                dhcp_len,
                mdns_len,
                sntp_len,
            ],
            app_action,
        ))
    });

    let (
        [
            arp_ann_len,
            mdns_ann_len,
            arp_len,
            icmp_len,
            dhcp_len,
            mdns_len,
            sntp_len,
        ],
        app_action,
    ) = res.unwrap();
    assert_eq!(
        allocs, 0,
        "StaticLinkResponder steady-state paths must allocate nothing"
    );

    assert_eq!(arp_ann_len, 42);
    assert_eq!(arp_len, 42);
    let (_arp_eth, arp_body) = EthernetHeader::parse(&arp_reply_buf[..arp_len]).unwrap();
    assert_eq!(
        ArpPacket::parse(arp_body).unwrap(),
        ArpPacket::reply(dev_mac, dev_ip, peer_mac, peer_ip)
    );

    let parsed_mdns_ann = parse_eth_ipv4_udp(&mdns_ann_buf[..mdns_ann_len]).unwrap();
    assert_eq!(parsed_mdns_ann.ipv4.ttl, 255);
    assert_eq!(parsed_mdns_ann.ipv4.dst_ip, MDNS_MULTICAST_IPV4);

    assert_eq!(
        icmp_len,
        ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + icmp_req_len
    );
    let (_icmp_eth, icmp_ip_bytes) = EthernetHeader::parse(&icmp_reply_buf[..icmp_len]).unwrap();
    let (_icmp_ip, icmp_body) = Ipv4Header::parse(icmp_ip_bytes).unwrap();
    assert_eq!(icmp_body[0], ICMPV4_TYPE_ECHO_REPLY);
    assert!(verify_internet_checksum(icmp_body));
    assert_eq!(&icmp_body[ICMPV4_HEADER_LEN..], b"ping");

    assert_eq!(dhcp_len, ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN);
    let parsed_dhcp = parse_eth_ipv4_udp(&dhcp_reply_buf[..dhcp_len]).unwrap();
    assert_eq!(parsed_dhcp.udp.src_port, DHCPV4_SERVER_PORT);
    assert_eq!(parsed_dhcp.udp.dst_port, DHCPV4_CLIENT_PORT);
    assert_eq!(&parsed_dhcp.payload[240..243], &[53, 1, 2]);
    assert_eq!(&parsed_dhcp.payload[16..20], &peer_ip.octets());

    let parsed_mdns = parse_eth_ipv4_udp(&mdns_reply_buf[..mdns_len]).unwrap();
    assert_eq!(parsed_mdns.ipv4.ttl, 255);
    assert_eq!(parsed_mdns.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
    assert_eq!(
        u16::from_be_bytes([parsed_mdns.payload[6], parsed_mdns.payload[7]]),
        1
    );

    assert_eq!(sntp_len, ETH_IPV4_UDP_HEADER_LEN + SNTP_PACKET_LEN);
    let parsed_sntp = parse_eth_ipv4_udp(&sntp_reply_buf[..sntp_len]).unwrap();
    let sample = parse_sntp_server_reply(parsed_sntp.payload, t1, t4).unwrap();
    assert_eq!(sample.offset_us, 2_200);
    assert_eq!(sample.rtt_us, 600);
    assert_eq!(sample.stratum, 2);

    assert_eq!(
        app_action,
        ResponderAction::ForwardUdp {
            src_mac: peer_mac,
            src_ip: peer_ip,
            src_port: 42000,
            dst_port: 5800,
            payload_range: ETH_IPV4_UDP_HEADER_LEN..ETH_IPV4_UDP_HEADER_LEN + 8,
        }
    );
    if let ResponderAction::ForwardUdp { payload_range, .. } = app_action {
        assert_eq!(&app_frame[payload_range], b"app-data");
    }
}

#[test]
fn steady_state_link_local_state_machine_allocates_nothing() {
    struct Outcome {
        first_ip: Ipv4Addr,
        second_ip: Ipv4Addr,
        third_ip: Ipv4Addr,
        resp_ip: Ipv4Addr,
        mdns_ip: Ipv4Addr,
        tx_frames: u8,
        probe_len: usize,
        final_state: LinkLocalState,
    }

    let local_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
    let mut tx_buf = [0u8; 64];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let mut sm = LinkLocalStateMachine::new(local_mac, 0);
        let first_ip = sm.candidate_ip();
        let mdns_cfg = MdnsServiceConfig::new("node-334455", "_http._tcp", 80, first_ip);
        let mut responder = StaticLinkResponder::new(local_mac, first_ip).with_mdns(mdns_cfg);

        let mut tx_frames: u8 = 0;
        let mut t = sm.next_action_ms();
        for _ in 0..6 {
            if let Some(n) = sm.poll_tx(t, &mut tx_buf) {
                if n != ETHERNET_HEADER_LEN + ARP_PACKET_LEN {
                    return Err(Status::INVALID_ARGUMENT);
                }
                tx_frames = tx_frames.saturating_add(1);
            }
            if sm.is_active() {
                break;
            }
            t = sm.next_action_ms();
        }
        if !sm.is_active() {
            return Err(Status::FAILED_PRECONDITION);
        }
        sm.sync_responder(&mut responder);

        let peer_conflict = ArpPacket::announce(peer_mac, first_ip);
        if !sm.inspect_arp_packet(&peer_conflict, t.saturating_add(100)) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let second_ip = sm.candidate_ip();
        sm.sync_responder(&mut responder);

        let third_ip = sm.on_arp_conflict(t.saturating_add(200));
        sm.sync_responder(&mut responder);

        let probe_len = sm
            .poll_tx(sm.next_action_ms(), &mut tx_buf)
            .ok_or(Status::FAILED_PRECONDITION)?;
        let mdns_ip = responder.mdns.ok_or(Status::NOT_FOUND)?.ipv4;

        Ok(Outcome {
            first_ip,
            second_ip,
            third_ip,
            resp_ip: responder.ipv4,
            mdns_ip,
            tx_frames,
            probe_len,
            final_state: sm.state(),
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "LinkLocalStateMachine steady-state paths must allocate nothing"
    );
    assert!(is_ipv4_link_local(out.first_ip));
    assert!(is_ipv4_link_local(out.second_ip));
    assert!(is_ipv4_link_local(out.third_ip));
    assert_ne!(out.first_ip, out.second_ip);
    assert_ne!(out.second_ip, out.third_ip);
    assert_eq!(out.resp_ip, out.third_ip);
    assert_eq!(out.mdns_ip, out.third_ip);
    assert_eq!(out.tx_frames, 5);
    assert_eq!(out.probe_len, ETHERNET_HEADER_LEN + ARP_PACKET_LEN);
    assert_eq!(out.final_state, LinkLocalState::Probing { probes_sent: 1 });
}

#[test]
fn steady_state_dhcpv4_client_allocates_nothing() {
    struct Outcome {
        disc_len: usize,
        req_len: usize,
        renew_len: usize,
        initial_lease: Dhcpv4Lease,
        renewed_lease: Dhcpv4Lease,
        synced: bool,
        resp_ip: Ipv4Addr,
        mdns_ip: Ipv4Addr,
        final_state: Dhcpv4ClientState,
    }

    let client_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let server_ip = Ipv4Addr::new(192, 168, 50, 1);
    let offered_ip = Ipv4Addr::new(192, 168, 50, 42);
    let subnet_mask = Ipv4Addr::new(255, 255, 255, 0);
    let dns_ip = Ipv4Addr::new(192, 168, 50, 2);
    let server_cfg =
        Dhcpv4OfferConfig::new(server_ip, offered_ip, subnet_mask, Some(server_ip), 60)
            .with_dns(dns_ip);

    let mut tx_frame = [0u8; 512];
    let mut server_reply = [0u8; DHCPV4_MIN_REPLY_LEN];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let mut client = Dhcpv4ClientStateMachine::new(client_mac, 1_000);
        let mdns_cfg =
            MdnsServiceConfig::new("node-334455", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED);
        let mut responder =
            StaticLinkResponder::new(client_mac, Ipv4Addr::UNSPECIFIED).with_mdns(mdns_cfg);

        // DISCOVER -> OFFER
        let disc_len = client
            .poll_tx(1_000, &mut tx_frame)
            .ok_or(Status::FAILED_PRECONDITION)?;
        let disc_parsed = parse_eth_ipv4_udp(&tx_frame[..disc_len])?;
        let offer_info =
            handle_dhcpv4_request(&server_cfg, disc_parsed.payload, &mut server_reply)?;
        client.handle_dhcp_offer_or_ack(1_020, &server_reply[..offer_info.reply_len])?;

        // REQUEST -> ACK -> Bound
        let req_len = client
            .poll_tx(1_020, &mut tx_frame)
            .ok_or(Status::FAILED_PRECONDITION)?;
        let req_parsed = parse_eth_ipv4_udp(&tx_frame[..req_len])?;
        let ack_info = handle_dhcpv4_request(&server_cfg, req_parsed.payload, &mut server_reply)?;
        client.handle_dhcp_offer_or_ack(1_050, &server_reply[..ack_info.reply_len])?;

        let initial_lease = client.active_lease().ok_or(Status::FAILED_PRECONDITION)?;
        let synced = client.sync_responder(&mut responder);

        // T1 Renew -> ACK -> re-Bound
        let renew_len = client
            .poll_tx(initial_lease.t1_renew_ms, &mut tx_frame)
            .ok_or(Status::FAILED_PRECONDITION)?;
        let renew_parsed = parse_eth_ipv4_udp(&tx_frame[..renew_len])?;
        let renew_ack =
            handle_dhcpv4_request(&server_cfg, renew_parsed.payload, &mut server_reply)?;
        let final_state = client.handle_dhcp_offer_or_ack(
            initial_lease.t1_renew_ms + 25,
            &server_reply[..renew_ack.reply_len],
        )?;
        let renewed_lease = client.active_lease().ok_or(Status::FAILED_PRECONDITION)?;
        let mdns_ip = responder.mdns.ok_or(Status::NOT_FOUND)?.ipv4;

        Ok(Outcome {
            disc_len,
            req_len,
            renew_len,
            initial_lease,
            renewed_lease,
            synced,
            resp_ip: responder.ipv4,
            mdns_ip,
            final_state,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "Dhcpv4ClientStateMachine steady-state paths must allocate nothing"
    );
    assert_eq!(out.disc_len, ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN);
    assert_eq!(out.req_len, ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN);
    assert_eq!(
        out.renew_len,
        ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN
    );
    assert!(out.synced);
    assert_eq!(out.resp_ip, offered_ip);
    assert_eq!(out.mdns_ip, offered_ip);
    assert_eq!(out.initial_lease.assigned_ip, offered_ip);
    assert_eq!(out.initial_lease.server_ip, server_ip);
    assert_eq!(out.initial_lease.subnet_mask, subnet_mask);
    assert_eq!(out.initial_lease.router, Some(server_ip));
    assert_eq!(out.initial_lease.dns, Some(dns_ip));
    assert_eq!(out.initial_lease.prefix_len(), 24);
    assert_eq!(out.initial_lease.t1_renew_ms, 31_050);
    assert_eq!(out.initial_lease.t2_rebind_ms, 53_550);
    assert_eq!(out.initial_lease.expires_ms, 61_050);
    assert_eq!(out.renewed_lease.obtained_ms, 31_075);
    assert_eq!(out.renewed_lease.t1_renew_ms, 61_075);
    assert_eq!(out.final_state, Dhcpv4ClientState::Bound(out.renewed_lease));
}

fn assert_mdns_all_rr_ttl(frame: &[u8], expected_ip: Ipv4Addr, expected_ttl: u32) {
    let parsed = parse_eth_ipv4_udp(frame).unwrap();
    assert_eq!(parsed.ipv4.src_ip, expected_ip);
    assert_eq!(parsed.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
    assert_eq!(parsed.ipv4.ttl, 255);
    assert_eq!(parsed.udp.src_port, MDNS_PORT);
    assert_eq!(parsed.udp.dst_port, MDNS_PORT);

    let pkt = parsed.payload;
    assert!(pkt.len() > MDNS_HEADER_LEN);
    let ancount = u16::from_be_bytes([pkt[6], pkt[7]]);
    assert_eq!(ancount, 4);

    let mut off = MDNS_HEADER_LEN;
    for _ in 0..ancount {
        loop {
            let tag = pkt[off];
            if tag == 0 {
                off += 1;
                break;
            }
            if (tag & 0xC0) == 0xC0 {
                off += 2;
                break;
            }
            off += 1 + (tag as usize);
        }
        let ttl = u32::from_be_bytes([pkt[off + 4], pkt[off + 5], pkt[off + 6], pkt[off + 7]]);
        assert_eq!(ttl, expected_ttl);
        let rdlen = u16::from_be_bytes([pkt[off + 8], pkt[off + 9]]) as usize;
        off += 10 + rdlen;
    }
    assert_eq!(off, pkt.len());
}

#[test]
fn steady_state_auto_ip_manager_allocates_nothing() {
    struct Outcome {
        ll_ip: Ipv4Addr,
        ll_mdns_burst4_len: usize,
        ll_arp_reply_len: usize,
        ll_icmp_reply_len: usize,
        bg_disc_len: usize,
        bg_req_len: usize,
        upgrade_goodbye_len: usize,
        dhcp_burst_count: u8,
        dhcp_burst_last_len: usize,
        dhcp_arp_reply_len: usize,
        shutdown_goodbye_len: usize,
        final_mdns_phase: MdnsAnnouncePhase,
        flap_count: u32,
        uptime_ms: u64,
        lease: Dhcpv4Lease,
        resp_ip: Ipv4Addr,
        mdns_ip: Ipv4Addr,
        snap: NetLinkSnapshot,
    }

    let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    let server_ip = Ipv4Addr::new(192, 168, 50, 1);
    let offered_ip = Ipv4Addr::new(192, 168, 50, 42);
    let subnet_mask = Ipv4Addr::new(255, 255, 255, 0);
    let dns_ip = Ipv4Addr::new(192, 168, 50, 2);
    let server_cfg =
        Dhcpv4OfferConfig::new(server_ip, offered_ip, subnet_mask, Some(server_ip), 120)
            .with_dns(dns_ip);

    let mut tx_buf = [0u8; 512];
    let mut rx_buf = [0u8; 512];
    let mut req_buf = [0u8; 512];
    let mut ll_burst_buf = [0u8; 512];
    let mut upgrade_gb_buf = [0u8; 512];
    let mut dhcp_burst_buf = [0u8; 512];
    let mut shut_gb_buf = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];
    let mut arp_in = [0u8; 64];
    let mut icmp_payload = [0u8; 16];
    let icmp_len = ICMPV4_HEADER_LEN + 4;
    icmp_payload[0] = ICMPV4_TYPE_ECHO_REQUEST;
    icmp_payload[4..6].copy_from_slice(&0x4321u16.to_be_bytes());
    icmp_payload[6..8].copy_from_slice(&0x0001u16.to_be_bytes());
    icmp_payload[ICMPV4_HEADER_LEN..icmp_len].copy_from_slice(b"auto");
    let icmp_csum = internet_checksum(&icmp_payload[..icmp_len]).to_be_bytes();
    icmp_payload[2] = icmp_csum[0];
    icmp_payload[3] = icmp_csum[1];
    let mut icmp_in = [0u8; 128];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let mdns_cfg =
            MdnsServiceConfig::new("node-334455", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED);
        let mut mgr = AutoIpManager::new(dev_mac)
            .with_mdns(mdns_cfg)
            .with_mdns_refresh_interval_ms(MDNS_DEFAULT_REFRESH_INTERVAL_MS)
            .with_dhcp_retry_interval_ms(15_000);
        mgr.set_link_up(true, 1_000);

        // Exhaust initial DHCP discovery attempts -> activate Link-Local fallback.
        let mut t = mgr.next_action_ms();
        for _ in 0..DHCPV4_CLIENT_MAX_DISCOVER_ATTEMPTS {
            let _ = mgr
                .poll_tx(t, &mut tx_buf)
                .ok_or(Status::FAILED_PRECONDITION)?;
            t = mgr.next_action_ms();
        }
        // Final timeout activates LinkLocalProbing and emits ARP Probe #1.
        let _ = mgr
            .poll_tx(t, &mut tx_buf)
            .ok_or(Status::FAILED_PRECONDITION)?;

        // Drive Link-Local probing, announcing, and initial mDNS burst frames to LinkLocalActive.
        for _ in 0..16 {
            t = mgr.next_action_ms();
            let _ = mgr.poll_tx(t, &mut tx_buf);
            if mgr.link_local().is_active() {
                break;
            }
        }
        let ll_ip = mgr.active_ip().ok_or(Status::FAILED_PRECONDITION)?;

        // Drain the 4th mDNS startup burst packet so mDNS enters SteadyRefresh.
        let ll_burst4_t = mgr.next_action_ms();
        let ll_mdns_burst4_len = mgr
            .poll_tx(ll_burst4_t, &mut ll_burst_buf)
            .ok_or(Status::FAILED_PRECONDITION)?;
        if mgr
            .mdns_scheduler()
            .ok_or(Status::FAILED_PRECONDITION)?
            .phase()
            != MdnsAnnouncePhase::SteadyRefresh
        {
            return Err(Status::FAILED_PRECONDITION);
        }

        let peer_ll = if ll_ip == Ipv4Addr::new(169, 254, 1, 2) {
            Ipv4Addr::new(169, 254, 1, 3)
        } else {
            Ipv4Addr::new(169, 254, 1, 2)
        };

        // ARP and ICMPv4 Echo replies while LinkLocalActive.
        let ll_arp_req = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: peer_mac,
            sender_ip: peer_ll,
            target_mac: MacAddr::ZERO,
            target_ip: ll_ip,
        };
        let arp_in_len =
            build_eth_arp_frame(peer_mac, MacAddr::BROADCAST, &ll_arp_req, &mut arp_in)?;
        let ResponderAction::Reply(ll_arp_reply_len) =
            mgr.handle_ethernet_frame(&arp_in[..arp_in_len], 0, ll_burst4_t + 10, &mut tx_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };

        let icmp_in_len = build_eth_ipv4_packet(
            peer_mac,
            dev_mac,
            peer_ll,
            ll_ip,
            IP_PROTO_ICMPV4,
            IPV4_DEFAULT_TTL,
            0x0020,
            &icmp_payload[..icmp_len],
            &mut icmp_in,
        )?;
        let ResponderAction::Reply(ll_icmp_reply_len) =
            mgr.handle_ethernet_frame(&icmp_in[..icmp_in_len], 0, ll_burst4_t + 20, &mut tx_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };

        // Background DHCPv4 retry upgrades atomically to DhcpBound.
        let bg_t = mgr.next_action_ms();
        let bg_disc_len = mgr
            .poll_tx(bg_t, &mut tx_buf)
            .ok_or(Status::FAILED_PRECONDITION)?;
        let disc_parsed = parse_eth_ipv4_udp(&tx_buf[..bg_disc_len])?;
        let offer_info = handle_dhcpv4_request(&server_cfg, disc_parsed.payload, &mut dhcp_reply)?;
        let offer_params = UdpFrameParams::new(
            server_mac,
            MacAddr::BROADCAST,
            server_ip,
            Ipv4Addr::new(255, 255, 255, 255),
            DHCPV4_SERVER_PORT,
            DHCPV4_CLIENT_PORT,
        );
        let offer_len = build_eth_ipv4_udp(
            &offer_params,
            &dhcp_reply[..offer_info.reply_len],
            &mut rx_buf,
        )?;
        let ResponderAction::Reply(bg_req_len) =
            mgr.handle_ethernet_frame(&rx_buf[..offer_len], 0, bg_t + 20, &mut req_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };

        let req_parsed = parse_eth_ipv4_udp(&req_buf[..bg_req_len])?;
        let ack_info = handle_dhcpv4_request(&server_cfg, req_parsed.payload, &mut dhcp_reply)?;
        let ack_len = build_eth_ipv4_udp(
            &offer_params,
            &dhcp_reply[..ack_info.reply_len],
            &mut rx_buf,
        )?;
        let ack_ms = bg_t + 40;
        if mgr.handle_ethernet_frame(&rx_buf[..ack_len], 0, ack_ms, &mut tx_buf)
            != ResponderAction::Ignored
        {
            return Err(Status::FAILED_PRECONDITION);
        }

        let AutoIpMode::DhcpBound(lease) = mgr.mode() else {
            return Err(Status::FAILED_PRECONDITION);
        };

        // IP-change TTL=0 goodbye for ll_ip followed by 4-packet startup burst for offered_ip.
        let upgrade_goodbye_len = mgr
            .poll_tx(ack_ms, &mut upgrade_gb_buf)
            .ok_or(Status::FAILED_PRECONDITION)?;
        let mut burst_t = ack_ms;
        let mut dhcp_burst_count = 0u8;
        let mut dhcp_burst_last_len = 0usize;
        for delta in [
            0,
            MDNS_ANNOUNCE_BURST_INTERVALS_MS[0],
            MDNS_ANNOUNCE_BURST_INTERVALS_MS[1],
            MDNS_ANNOUNCE_BURST_INTERVALS_MS[2],
        ] {
            burst_t += delta;
            let len = mgr
                .poll_tx(burst_t, &mut dhcp_burst_buf)
                .ok_or(Status::FAILED_PRECONDITION)?;
            dhcp_burst_count += 1;
            dhcp_burst_last_len = len;
        }

        // ARP reply on newly bound DHCP IP.
        let dhcp_arp_req = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: peer_mac,
            sender_ip: Ipv4Addr::new(192, 168, 50, 99),
            target_mac: MacAddr::ZERO,
            target_ip: offered_ip,
        };
        let dhcp_arp_in_len =
            build_eth_arp_frame(peer_mac, MacAddr::BROADCAST, &dhcp_arp_req, &mut arp_in)?;
        let ResponderAction::Reply(dhcp_arp_reply_len) =
            mgr.handle_ethernet_frame(&arp_in[..dhcp_arp_in_len], 0, burst_t + 50, &mut tx_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };

        // Graceful shutdown TTL=0 goodbye and LinkFlapStats snapshot.
        let shut_ms = burst_t + 100;
        mgr.shutdown(shut_ms);
        let shutdown_goodbye_len = mgr
            .poll_tx(shut_ms, &mut shut_gb_buf)
            .ok_or(Status::FAILED_PRECONDITION)?;
        let final_mdns_phase = mgr
            .mdns_scheduler()
            .ok_or(Status::FAILED_PRECONDITION)?
            .phase();
        let flap_count = mgr.flap_stats().flap_count();
        let uptime_ms = mgr.flap_stats().total_uptime_ms(shut_ms);

        let mdns_ip = mgr.responder().mdns.ok_or(Status::NOT_FOUND)?.ipv4;
        let snap = mgr.to_net_link_snapshot("eth0", LinkTransport::EthernetRmii, 100, true);

        Ok(Outcome {
            ll_ip,
            ll_mdns_burst4_len,
            ll_arp_reply_len,
            ll_icmp_reply_len,
            bg_disc_len,
            bg_req_len,
            upgrade_goodbye_len,
            dhcp_burst_count,
            dhcp_burst_last_len,
            dhcp_arp_reply_len,
            shutdown_goodbye_len,
            final_mdns_phase,
            flap_count,
            uptime_ms,
            lease,
            resp_ip: mgr.responder().ipv4,
            mdns_ip,
            snap,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "AutoIpManager steady-state paths must allocate nothing"
    );
    assert!(is_ipv4_link_local(out.ll_ip));
    assert_mdns_all_rr_ttl(
        &ll_burst_buf[..out.ll_mdns_burst4_len],
        out.ll_ip,
        MDNS_DEFAULT_TTL_SECS,
    );
    assert_eq!(out.ll_arp_reply_len, ETHERNET_HEADER_LEN + ARP_PACKET_LEN);
    assert_eq!(
        out.ll_icmp_reply_len,
        ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + icmp_len
    );
    assert_eq!(
        out.bg_disc_len,
        ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN
    );
    assert_eq!(
        out.bg_req_len,
        ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN
    );
    assert_mdns_all_rr_ttl(&upgrade_gb_buf[..out.upgrade_goodbye_len], out.ll_ip, 0);
    assert_eq!(out.dhcp_burst_count, 4);
    assert_mdns_all_rr_ttl(
        &dhcp_burst_buf[..out.dhcp_burst_last_len],
        offered_ip,
        MDNS_DEFAULT_TTL_SECS,
    );
    assert_eq!(out.dhcp_arp_reply_len, ETHERNET_HEADER_LEN + ARP_PACKET_LEN);
    assert_mdns_all_rr_ttl(&shut_gb_buf[..out.shutdown_goodbye_len], offered_ip, 0);
    assert_eq!(out.final_mdns_phase, MdnsAnnouncePhase::Idle);
    assert_eq!(out.flap_count, 1);
    assert!(out.uptime_ms > 0);
    assert_eq!(out.lease.assigned_ip, offered_ip);
    assert_eq!(out.lease.prefix_len(), 24);
    assert_eq!(out.resp_ip, offered_ip);
    assert_eq!(out.mdns_ip, offered_ip);
    assert_eq!(out.snap.state, LinkState::Up);
    assert_eq!(out.snap.ipv4, Some(offered_ip));
    assert_eq!(out.snap.prefix_len, 24);
    assert_eq!(out.snap.gateway, Some(server_ip));
    assert_eq!(out.snap.config, out.lease.ipv4_config());
    assert_eq!(out.snap.counters.rx_frames, 5);
    assert!(out.snap.counters.tx_frames >= 20);
}

#[test]
fn steady_state_usb_ncm_auto_link_allocates_nothing() {
    struct Outcome {
        arp_ann_len: usize,
        mdns_ann_len: usize,
        offer_len: usize,
        ack_len: usize,
        arp_len: usize,
        icmp_len: usize,
        mdns_len: usize,
        app_action: ResponderAction,
        offered_state: HostLeaseState,
        active_state: HostLeaseState,
        leased_before_expiry: bool,
        leased_at_expiry: bool,
        released_state: HostLeaseState,
        mdns_burst_count: u8,
        mdns_burst_last_len: usize,
        shutdown_goodbye_len: usize,
        final_mdns_phase: MdnsAnnouncePhase,
        flap_count: u32,
        total_uptime_ms: u64,
        snap: NetLinkSnapshot,
        post_snap: NetLinkSnapshot,
    }

    let efuse_mac = [0x10, 0x22, 0x33, 0x0A, 0xBC, 0xDE];
    let id = UsbNcmIdentity::from_efuse_mac(efuse_mac);
    let dev_mac = id.device_mac;
    let host_mac = id.host_mac;
    let dev_ip = id.device_ip;
    let host_ip = id.host_ip;
    let bcast_ip = Ipv4Addr::new(255, 255, 255, 255);
    let mcast_mac = multicast_mac_for_ipv4(MDNS_MULTICAST_IPV4).unwrap();
    let s = dev_ip.octets();
    let h = host_ip.octets();

    // 1. DHCPv4 DISCOVER, REQUEST, and RELEASE frames.
    let bcast_dhcp_params = UdpFrameParams::new(
        host_mac,
        MacAddr::BROADCAST,
        Ipv4Addr::UNSPECIFIED,
        bcast_ip,
        DHCPV4_CLIENT_PORT,
        DHCPV4_SERVER_PORT,
    );
    let mut dhcp_pkt = [0u8; DHCPV4_MIN_REPLY_LEN];
    dhcp_pkt[0] = 1;
    dhcp_pkt[1] = 1;
    dhcp_pkt[2] = 6;
    dhcp_pkt[4..8].copy_from_slice(&0x5566_7788u32.to_be_bytes());
    dhcp_pkt[10..12].copy_from_slice(&0x8000u16.to_be_bytes());
    dhcp_pkt[28..34].copy_from_slice(&host_mac.octets());
    dhcp_pkt[236..240].copy_from_slice(&DHCPV4_MAGIC_COOKIE);
    let disc_opts = [53u8, 1, 1, 255];
    let disc_pkt_len = DHCPV4_HEADER_LEN + disc_opts.len();
    dhcp_pkt[DHCPV4_HEADER_LEN..disc_pkt_len].copy_from_slice(&disc_opts);
    let mut disc_frame = [0u8; 512];
    let disc_in_len = build_eth_ipv4_udp(
        &bcast_dhcp_params,
        &dhcp_pkt[..disc_pkt_len],
        &mut disc_frame,
    )
    .unwrap();

    let req_opts = [
        53u8, 1, 3, 54, 4, s[0], s[1], s[2], s[3], 50, 4, h[0], h[1], h[2], h[3], 255,
    ];
    let req_pkt_len = DHCPV4_HEADER_LEN + req_opts.len();
    dhcp_pkt[DHCPV4_HEADER_LEN..req_pkt_len].copy_from_slice(&req_opts);
    let mut req_frame = [0u8; 512];
    let req_in_len =
        build_eth_ipv4_udp(&bcast_dhcp_params, &dhcp_pkt[..req_pkt_len], &mut req_frame).unwrap();

    dhcp_pkt[10..12].copy_from_slice(&0u16.to_be_bytes());
    dhcp_pkt[12..16].copy_from_slice(&h);
    let rel_opts = [53u8, 1, 7, 54, 4, s[0], s[1], s[2], s[3], 255];
    let rel_pkt_len = DHCPV4_HEADER_LEN + rel_opts.len();
    dhcp_pkt[DHCPV4_HEADER_LEN..rel_pkt_len].copy_from_slice(&rel_opts);
    let unicast_dhcp_params = UdpFrameParams::new(
        host_mac,
        dev_mac,
        host_ip,
        dev_ip,
        DHCPV4_CLIENT_PORT,
        DHCPV4_SERVER_PORT,
    );
    let mut rel_frame = [0u8; 512];
    let rel_in_len = build_eth_ipv4_udp(
        &unicast_dhcp_params,
        &dhcp_pkt[..rel_pkt_len],
        &mut rel_frame,
    )
    .unwrap();

    // 2. ARP Request frame.
    let arp_req = ArpPacket {
        opcode: ArpOpcode::Request,
        sender_mac: host_mac,
        sender_ip: host_ip,
        target_mac: MacAddr::ZERO,
        target_ip: dev_ip,
    };
    let mut arp_frame = [0u8; 64];
    let arp_in_len =
        build_eth_arp_frame(host_mac, MacAddr::BROADCAST, &arp_req, &mut arp_frame).unwrap();

    // 3. ICMPv4 Echo Request frame.
    let mut icmp_req = [0u8; 32];
    let icmp_req_len = ICMPV4_HEADER_LEN + 4;
    icmp_req[0] = ICMPV4_TYPE_ECHO_REQUEST;
    icmp_req[4..6].copy_from_slice(&0x7777u16.to_be_bytes());
    icmp_req[6..8].copy_from_slice(&0x0002u16.to_be_bytes());
    icmp_req[ICMPV4_HEADER_LEN..icmp_req_len].copy_from_slice(b"ncm!");
    let icmp_csum = internet_checksum(&icmp_req[..icmp_req_len]).to_be_bytes();
    icmp_req[2] = icmp_csum[0];
    icmp_req[3] = icmp_csum[1];
    let mut icmp_frame = [0u8; 128];
    let icmp_in_len = build_eth_ipv4_packet(
        host_mac,
        dev_mac,
        host_ip,
        dev_ip,
        IP_PROTO_ICMPV4,
        IPV4_DEFAULT_TTL,
        0x0021,
        &icmp_req[..icmp_req_len],
        &mut icmp_frame,
    )
    .unwrap();

    // 4. mDNS A query frame for "node-0abcde.local.".
    let mut mdns_q = [0u8; 64];
    mdns_q[5] = 1;
    mdns_q[12] = 11;
    mdns_q[13..24].copy_from_slice(b"node-0abcde");
    mdns_q[24] = 5;
    mdns_q[25..30].copy_from_slice(b"local");
    mdns_q[30] = 0;
    mdns_q[31..33].copy_from_slice(&DNS_TYPE_A.to_be_bytes());
    mdns_q[33..35].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());
    let mut mdns_frame = [0u8; 128];
    let mdns_params = UdpFrameParams::new(
        host_mac,
        mcast_mac,
        host_ip,
        MDNS_MULTICAST_IPV4,
        MDNS_PORT,
        MDNS_PORT,
    );
    let mdns_in_len = build_eth_ipv4_udp(&mdns_params, &mdns_q[..35], &mut mdns_frame).unwrap();

    // 5. Application UDP frame (port 5800).
    let mut app_frame = [0u8; 128];
    let app_params = UdpFrameParams::new(host_mac, dev_mac, host_ip, dev_ip, 44000, 5800);
    let app_in_len = build_eth_ipv4_udp(&app_params, b"usb-udp!", &mut app_frame).unwrap();

    let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
    let mut host_buf = [0u8; 32];
    let mut arp_ann_buf = [0u8; 64];
    let mut mdns_ann_buf = [0u8; 512];
    let mut offer_buf = [0u8; 512];
    let mut ack_buf = [0u8; 512];
    let mut arp_reply_buf = [0u8; 64];
    let mut icmp_reply_buf = [0u8; 128];
    let mut mdns_reply_buf = [0u8; 512];
    let mut mdns_burst_buf = [0u8; 512];
    let mut mdns_shut_buf = [0u8; 512];
    let mut scratch_buf = [0u8; 64];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        reg.register(
            DeviceDescriptor::new("usb0", DeviceClass::NetworkPhy, "usb-ncm").with_bus_label("usb"),
        )?;

        let hostname = id.format_hostname(DEFAULT_HOSTNAME_PREFIX, &mut host_buf)?;
        let mut link = UsbNcmAutoLink::from_efuse_mac(efuse_mac)
            .with_mdns_service(hostname, "_http._tcp", 80, &["path=/"])
            .with_mdns_refresh_interval_ms(MDNS_DEFAULT_REFRESH_INTERVAL_MS)
            .with_lease_secs(600);
        link.set_link_up_at(true, 1_000);

        let arp_ann_len = link.build_arp_announcement(&mut arp_ann_buf)?;
        let mdns_ann_len = link.build_mdns_announcement(&mut mdns_ann_buf)?;

        let ResponderAction::Reply(offer_len) =
            link.handle_ethernet_frame(&disc_frame[..disc_in_len], 0, 1_000, &mut offer_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };
        let offered_state = link.lease_state();

        let ResponderAction::Reply(ack_len) =
            link.handle_ethernet_frame(&req_frame[..req_in_len], 0, 1_500, &mut ack_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };
        let active_state = link.lease_state();
        let leased_before_expiry = link.is_host_leased(601_499);
        let leased_at_expiry = link.is_host_leased(601_500);

        let ResponderAction::Reply(arp_len) =
            link.handle_ethernet_frame(&arp_frame[..arp_in_len], 0, 2_000, &mut arp_reply_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };
        let ResponderAction::Reply(icmp_len) =
            link.handle_ethernet_frame(&icmp_frame[..icmp_in_len], 0, 2_100, &mut icmp_reply_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };
        let ResponderAction::Reply(mdns_len) =
            link.handle_ethernet_frame(&mdns_frame[..mdns_in_len], 0, 2_200, &mut mdns_reply_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };
        let app_action =
            link.handle_ethernet_frame(&app_frame[..app_in_len], 0, 2_300, &mut scratch_buf);

        let snap = link.to_net_link_snapshot("usb0");
        snap.sync_to_registry(&mut reg)?;

        if link.handle_ethernet_frame(&rel_frame[..rel_in_len], 0, 3_000, &mut scratch_buf)
            != ResponderAction::Ignored
        {
            return Err(Status::FAILED_PRECONDITION);
        }
        let released_state = link.lease_state();

        // Drain 4-packet mDNS startup burst via poll_tx, then shutdown TTL=0 goodbye and link down.
        let mut burst_t = 3_000u64;
        let mut mdns_burst_count = 0u8;
        let mut mdns_burst_last_len = 0usize;
        for delta in [
            0,
            MDNS_ANNOUNCE_BURST_INTERVALS_MS[0],
            MDNS_ANNOUNCE_BURST_INTERVALS_MS[1],
            MDNS_ANNOUNCE_BURST_INTERVALS_MS[2],
        ] {
            burst_t += delta;
            let len = link
                .poll_tx(burst_t, &mut mdns_burst_buf)
                .ok_or(Status::FAILED_PRECONDITION)?;
            mdns_burst_count += 1;
            mdns_burst_last_len = len;
        }
        if link
            .mdns_scheduler()
            .ok_or(Status::FAILED_PRECONDITION)?
            .phase()
            != MdnsAnnouncePhase::SteadyRefresh
        {
            return Err(Status::FAILED_PRECONDITION);
        }

        let shut_ms = burst_t + 500;
        link.shutdown(shut_ms);
        let shutdown_goodbye_len = link
            .poll_tx(shut_ms, &mut mdns_shut_buf)
            .ok_or(Status::FAILED_PRECONDITION)?;
        let final_mdns_phase = link
            .mdns_scheduler()
            .ok_or(Status::FAILED_PRECONDITION)?
            .phase();

        let down_ms = shut_ms + 500;
        link.set_link_up_at(false, down_ms);
        let flap_count = link.flap_stats().flap_count();
        let total_uptime_ms = link.flap_stats().total_uptime_ms(down_ms + 1_000);
        let post_snap = link.to_net_link_snapshot("usb0");

        Ok(Outcome {
            arp_ann_len,
            mdns_ann_len,
            offer_len,
            ack_len,
            arp_len,
            icmp_len,
            mdns_len,
            app_action,
            offered_state,
            active_state,
            leased_before_expiry,
            leased_at_expiry,
            released_state,
            mdns_burst_count,
            mdns_burst_last_len,
            shutdown_goodbye_len,
            final_mdns_phase,
            flap_count,
            total_uptime_ms,
            snap,
            post_snap,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "UsbNcmAutoLink steady-state paths must allocate nothing"
    );

    assert_eq!(out.arp_ann_len, ETHERNET_HEADER_LEN + ARP_PACKET_LEN);
    assert!(out.mdns_ann_len > ETH_IPV4_UDP_HEADER_LEN);
    assert_eq!(
        out.offer_len,
        ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN
    );
    assert_eq!(out.ack_len, ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN);
    assert_eq!(out.arp_len, ETHERNET_HEADER_LEN + ARP_PACKET_LEN);
    assert_eq!(
        out.icmp_len,
        ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + icmp_req_len
    );
    assert!(out.mdns_len > ETH_IPV4_UDP_HEADER_LEN);

    let parsed_offer = parse_eth_ipv4_udp(&offer_buf[..out.offer_len]).unwrap();
    assert_eq!(&parsed_offer.payload[240..243], &[53, 1, 2]);
    let parsed_ack = parse_eth_ipv4_udp(&ack_buf[..out.ack_len]).unwrap();
    assert_eq!(&parsed_ack.payload[240..243], &[53, 1, 5]);

    assert_eq!(
        out.offered_state,
        HostLeaseState::Offered {
            host_mac,
            offered_at_ms: 1_000,
        }
    );
    assert_eq!(
        out.active_state,
        HostLeaseState::Active {
            host_mac,
            leased_at_ms: 1_500,
            expires_at_ms: 601_500,
        }
    );
    assert!(out.leased_before_expiry);
    assert!(!out.leased_at_expiry);
    assert_eq!(out.released_state, HostLeaseState::Unassigned);

    let (_icmp_eth, icmp_ip_bytes) =
        EthernetHeader::parse(&icmp_reply_buf[..out.icmp_len]).unwrap();
    let (_icmp_ip, icmp_body) = Ipv4Header::parse(icmp_ip_bytes).unwrap();
    assert_eq!(icmp_body[0], ICMPV4_TYPE_ECHO_REPLY);
    assert!(verify_internet_checksum(icmp_body));
    assert_eq!(&icmp_body[ICMPV4_HEADER_LEN..], b"ncm!");

    let parsed_mdns = parse_eth_ipv4_udp(&mdns_reply_buf[..out.mdns_len]).unwrap();
    assert_eq!(parsed_mdns.ipv4.ttl, 255);
    assert_eq!(parsed_mdns.ipv4.dst_ip, MDNS_MULTICAST_IPV4);

    assert_eq!(
        out.app_action,
        ResponderAction::ForwardUdp {
            src_mac: host_mac,
            src_ip: host_ip,
            src_port: 44000,
            dst_port: 5800,
            payload_range: ETH_IPV4_UDP_HEADER_LEN..ETH_IPV4_UDP_HEADER_LEN + 8,
        }
    );
    if let ResponderAction::ForwardUdp { payload_range, .. } = out.app_action {
        assert_eq!(&app_frame[payload_range], b"usb-udp!");
    }

    assert_eq!(out.snap.transport, LinkTransport::UsbCdcNcm);
    assert_eq!(out.snap.state, LinkState::Up);
    assert_eq!(out.snap.speed_mbps, 480);
    assert!(out.snap.full_duplex);
    assert_eq!(out.snap.ipv4, Some(dev_ip));
    assert_eq!(out.snap.prefix_len, id.prefix_len);
    assert_eq!(out.snap.gateway, None);
    assert_eq!(out.snap.counters.rx_frames, 6);
    assert_eq!(out.snap.counters.tx_frames, 7);

    assert_eq!(out.mdns_burst_count, 4);
    assert_mdns_all_rr_ttl(
        &mdns_burst_buf[..out.mdns_burst_last_len],
        dev_ip,
        MDNS_DEFAULT_TTL_SECS,
    );
    assert_mdns_all_rr_ttl(&mdns_shut_buf[..out.shutdown_goodbye_len], dev_ip, 0);
    assert_eq!(out.final_mdns_phase, MdnsAnnouncePhase::Idle);
    assert_eq!(out.flap_count, 2);
    assert_eq!(out.total_uptime_ms, 10_000);
    assert_eq!(out.post_snap.state, LinkState::Down);
    assert_eq!(out.post_snap.counters.rx_frames, 7);
    assert_eq!(out.post_snap.counters.tx_frames, 12);

    let entry = reg.get("usb0").unwrap();
    assert_eq!(entry.health(), DeviceHealth::Healthy);
    assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
    assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(480));
    assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(1));
    assert_eq!(entry.metric(MetricKey::ErrorCount), Some(0));
}

#[test]
fn steady_state_mdns_scheduler_and_flap_stats_allocate_nothing() {
    struct Outcome {
        raw_goodbye_len: usize,
        burst_count: u8,
        steady_len: usize,
        ip_change_goodbye_len: usize,
        reannounce_len: usize,
        shutdown_goodbye_len: usize,
        final_phase: MdnsAnnouncePhase,
        flap_count: u32,
        total_uptime_ms: u64,
        current_uptime_ms: u64,
        post_reset_uptime_ms: u64,
        snap: NetLinkSnapshot,
    }

    let mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let ip1 = Ipv4Addr::new(169, 254, 7, 1);
    let ip2 = Ipv4Addr::new(10, 42, 7, 1);
    let mut raw_goodbye_buf = [0u8; 512];
    let mut tx_buf = [0u8; 512];
    let mut gb_buf = [0u8; 512];
    let mut reann_buf = [0u8; 512];
    let mut shut_buf = [0u8; 512];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let cfg = MdnsServiceConfig::new("node-334455", "_http._tcp", 80, ip1)
            .with_txt(&["path=/", "api=v1"]);
        let raw_goodbye_len = build_mdns_goodbye(&cfg, &mut raw_goodbye_buf)?;

        let mut sched = MdnsAnnounceScheduler::new(mac, cfg)
            .with_refresh_interval_ms(MDNS_DEFAULT_REFRESH_INTERVAL_MS);
        let mut stats = LinkFlapStats::new();
        let mut snap = NetLinkSnapshot::new("eth0", LinkTransport::EthernetRmii);

        // Link up -> startup burst across 0, +1s, +2s, +4s.
        stats.record_state(true, 1_000);
        sched.on_ipv4_ready(ip1, 1_000);

        let mut now_ms = 1_000u64;
        let mut burst_count = 0u8;
        for &interval in &MDNS_ANNOUNCE_BURST_INTERVALS_MS {
            let Some((MdnsTxKind::Announcement, len)) = sched.poll_tx(now_ms, &mut tx_buf) else {
                return Err(Status::FAILED_PRECONDITION);
            };
            stats.record_tx(len as u32);
            burst_count += 1;
            now_ms += interval;
        }
        let Some((MdnsTxKind::Announcement, final_len)) = sched.poll_tx(now_ms, &mut tx_buf) else {
            return Err(Status::FAILED_PRECONDITION);
        };
        stats.record_tx(final_len as u32);
        burst_count += 1;
        if sched.phase() != MdnsAnnouncePhase::SteadyRefresh {
            return Err(Status::FAILED_PRECONDITION);
        }

        // Steady-state refresh.
        now_ms = sched.next_action_ms();
        let Some((MdnsTxKind::Announcement, steady_len)) = sched.poll_tx(now_ms, &mut tx_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };
        stats.record_tx(steady_len as u32);
        stats.record_rx(128);
        stats.record_tx_error();
        stats.record_rx_error();

        // IP address change -> Goodbye for ip1 then immediate StartupBurst for ip2.
        now_ms += MDNS_ANNOUNCE_INITIAL_DELAY_MS;
        sched.on_ipv4_ready(ip2, now_ms);
        let Some((MdnsTxKind::Goodbye, ip_change_goodbye_len)) = sched.poll_tx(now_ms, &mut gb_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };
        stats.record_tx(ip_change_goodbye_len as u32);

        let Some((MdnsTxKind::Announcement, reannounce_len)) =
            sched.poll_tx(now_ms, &mut reann_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };
        stats.record_tx(reannounce_len as u32);

        // Link flap down and up, then graceful shutdown goodbye -> Idle.
        stats.record_state(false, now_ms + 500);
        stats.record_state(true, now_ms + 1_000);
        let current_uptime_ms = stats.current_uptime_ms(now_ms + 1_500);
        let total_uptime_ms = stats.total_uptime_ms(now_ms + 1_500);
        let flap_count = stats.flap_count();

        stats.apply_counters_to_snapshot(&mut snap);
        stats.sync_counters_from_snapshot(&snap);

        sched.on_shutdown(now_ms + 1_500);
        let Some((MdnsTxKind::Goodbye, shutdown_goodbye_len)) =
            sched.poll_tx(now_ms + 1_500, &mut shut_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };
        let final_phase = sched.phase();

        stats.reset(now_ms + 2_000);
        let post_reset_uptime_ms = stats.total_uptime_ms(now_ms + 2_250);

        Ok(Outcome {
            raw_goodbye_len,
            burst_count,
            steady_len,
            ip_change_goodbye_len,
            reannounce_len,
            shutdown_goodbye_len,
            final_phase,
            flap_count,
            total_uptime_ms,
            current_uptime_ms,
            post_reset_uptime_ms,
            snap,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "mDNS scheduler and LinkFlapStats steady-state paths must allocate nothing"
    );

    assert!(out.raw_goodbye_len > 12);
    assert_eq!(out.burst_count, 4);
    assert!(out.steady_len > ETH_IPV4_UDP_HEADER_LEN);
    assert!(out.ip_change_goodbye_len > ETH_IPV4_UDP_HEADER_LEN);
    assert!(out.reannounce_len > ETH_IPV4_UDP_HEADER_LEN);
    assert!(out.shutdown_goodbye_len > ETH_IPV4_UDP_HEADER_LEN);
    assert_eq!(out.final_phase, MdnsAnnouncePhase::Idle);

    let parsed_gb = parse_eth_ipv4_udp(&gb_buf[..out.ip_change_goodbye_len]).unwrap();
    assert_eq!(parsed_gb.ipv4.src_ip, ip1);
    assert_eq!(parsed_gb.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
    assert_eq!(parsed_gb.ipv4.ttl, 255);

    let parsed_reann = parse_eth_ipv4_udp(&reann_buf[..out.reannounce_len]).unwrap();
    assert_eq!(parsed_reann.ipv4.src_ip, ip2);
    assert_eq!(parsed_reann.ipv4.ttl, 255);

    let parsed_shut = parse_eth_ipv4_udp(&shut_buf[..out.shutdown_goodbye_len]).unwrap();
    assert_eq!(parsed_shut.ipv4.src_ip, ip2);
    assert_eq!(parsed_shut.ipv4.ttl, 255);

    assert_eq!(out.flap_count, 3);
    assert_eq!(out.current_uptime_ms, 500);
    assert_eq!(out.total_uptime_ms, 69_000);
    assert_eq!(out.post_reset_uptime_ms, 250);
    assert_eq!(out.snap.counters.tx_frames, 7);
    assert_eq!(out.snap.counters.rx_frames, 1);
    assert_eq!(out.snap.counters.rx_bytes, 128);
    assert_eq!(out.snap.counters.tx_errors, 1);
    assert_eq!(out.snap.counters.rx_errors, 1);
}

#[test]
fn steady_state_mdns_peer_cache_allocates_nothing() {
    struct Outcome {
        ev_add1: PeerCacheEvent,
        ev_add2: PeerCacheEvent,
        ev_update1: PeerCacheEvent,
        iter_count: usize,
        snap_count: usize,
        pruned: usize,
        ev_goodbye1: PeerCacheEvent,
        final_len: usize,
        found_port: u16,
        found_ip: Ipv4Addr,
    }

    let mac1 = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let ip1 = Ipv4Addr::new(10, 42, 7, 1);
    let ip1_new = Ipv4Addr::new(10, 42, 7, 2);
    let ip2 = Ipv4Addr::new(10, 42, 8, 1);

    let mut eth_buf = [0u8; 512];
    let mut raw_buf = [0u8; 512];
    let mut snap = [MdnsPeer::EMPTY; 4];

    let max_host = MDNS_PEER_MAX_HOST_LEN;
    let max_txt = MDNS_PEER_MAX_TXT_SUMMARY_LEN;
    assert_eq!(max_host, 63);
    assert_eq!(max_txt, 96);

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let mut cache = MdnsPeerCache::<4>::new("_http._tcp");

        // 1. Ingest peer 1 from a full L2 Ethernet frame emitted by MdnsAnnounceScheduler.
        let cfg1 = MdnsServiceConfig::new("peer-01", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_txt(&["board=cam", "api=v1"])
            .with_ttl(60);
        let mut sched1 = MdnsAnnounceScheduler::new(mac1, cfg1);
        sched1.on_ipv4_ready(ip1, 1_000);
        let Some((MdnsTxKind::Announcement, eth_len)) = sched1.poll_tx(1_000, &mut eth_buf) else {
            return Err(Status::FAILED_PRECONDITION);
        };
        let ev_add1 = cache.ingest_ethernet_frame(&eth_buf[..eth_len], 1_000);

        // 2. Ingest peer 2 with short TTL (10 s) from raw mDNS announcement payload.
        let cfg2 = MdnsServiceConfig::new("peer-02", "_http._tcp", 8080, ip2)
            .with_txt(&["role=aux"])
            .with_ttl(10);
        let raw_len = build_mdns_announcement(&cfg2, &mut raw_buf)?;
        let ev_add2 = cache.ingest_mdns_payload(&raw_buf[..raw_len], 2_000);

        // 3. Update peer 1 with a new IP, port, and TXT summary.
        let cfg1_upd = MdnsServiceConfig::new("PEER-01", "_http._tcp", 8443, ip1_new)
            .with_txt(&["board=cam", "api=v2"])
            .with_ttl(60);
        let upd_len = build_mdns_announcement(&cfg1_upd, &mut raw_buf)?;
        let ev_update1 = cache.ingest_mdns_payload(&raw_buf[..upd_len], 3_000);

        // 4. Iterate and snapshot active peers.
        let mut iter_count = 0usize;
        for _peer in cache.iter(4_000) {
            iter_count += 1;
        }
        let snap_count = cache.snapshot(4_000, &mut snap);

        let found = cache
            .find_by_hostname("peer-01", 4_000)
            .ok_or(Status::NOT_FOUND)?;
        let found_port = found.port;
        let found_ip = found.ipv4;
        if cache.find_by_ipv4(ip2, 4_000).is_none() {
            return Err(Status::NOT_FOUND);
        }

        // 5. Expire peer 2 at t = 12_000 ms (2_000 + 10_000) and prune it.
        let pruned = cache.prune_expired(12_000);

        // 6. Evict peer 1 immediately via a TTL = 0 Ethernet goodbye frame.
        sched1.on_shutdown(13_000);
        let Some((MdnsTxKind::Goodbye, gb_len)) = sched1.poll_tx(13_000, &mut eth_buf) else {
            return Err(Status::FAILED_PRECONDITION);
        };
        let ev_goodbye1 = cache.ingest_ethernet_frame(&eth_buf[..gb_len], 13_000);
        let final_len = cache.len(13_000);

        Ok(Outcome {
            ev_add1,
            ev_add2,
            ev_update1,
            iter_count,
            snap_count,
            pruned,
            ev_goodbye1,
            final_len,
            found_port,
            found_ip,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "MdnsPeerCache steady-state paths must allocate nothing"
    );

    assert_eq!(out.ev_add1, PeerCacheEvent::Added(0));
    assert_eq!(out.ev_add2, PeerCacheEvent::Added(1));
    assert_eq!(out.ev_update1, PeerCacheEvent::Updated(0));
    assert_eq!(out.iter_count, 2);
    assert_eq!(out.snap_count, 2);
    assert_eq!(snap[0].hostname(), "peer-01");
    assert_eq!(snap[0].ipv4, ip1_new);
    assert_eq!(snap[0].port, 8443);
    assert_eq!(snap[0].txt_summary(), "board=cam,api=v2");
    assert_eq!(snap[1].hostname(), "peer-02");
    assert_eq!(snap[1].ipv4, ip2);
    assert_eq!(snap[1].txt_summary(), "role=aux");
    assert_eq!(out.found_port, 8443);
    assert_eq!(out.found_ip, ip1_new);
    assert_eq!(out.pruned, 1);
    assert_eq!(out.ev_goodbye1, PeerCacheEvent::Evicted(0));
    assert_eq!(out.final_len, 0);
}

#[test]
fn steady_state_mdns_query_scheduler_allocates_nothing() {
    struct Outcome {
        first_query_len: usize,
        reply_len: usize,
        cache_event: PeerCacheEvent,
        ka_query_len: usize,
        raw_query_len: usize,
        next_after_first: u64,
        next_after_second: u64,
        next_after_refresh: u64,
        final_active: bool,
        discovered_port: u16,
        discovered_ip: Ipv4Addr,
    }

    let client_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let client_ip = Ipv4Addr::new(10, 42, 7, 1);
    let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
    let peer_ip = Ipv4Addr::new(10, 42, 7, 2);

    let mut query_buf = [0u8; 512];
    let mut reply_buf = [0u8; 512];
    let mut ka_query_buf = [0u8; 512];
    let mut raw_query_buf = [0u8; 256];
    let mut snap = [MdnsPeer::EMPTY; MDNS_MAX_KNOWN_ANSWERS];

    let base_ms = MDNS_QUERY_BASE_INTERVAL_MS;
    let max_ms = MDNS_QUERY_MAX_INTERVAL_MS;
    let qu_bit = MDNS_CLASS_QU_BIT;
    let max_ka = MDNS_MAX_KNOWN_ANSWERS;
    assert_eq!(base_ms, 1_000);
    assert_eq!(max_ms, 60_000);
    assert_eq!(qu_bit, 0x8000);
    assert_eq!(max_ka, 8);

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let mut sched = MdnsQueryScheduler::new(client_mac, Ipv4Addr::UNSPECIFIED, "_http._tcp")
            .with_unicast_response(true);
        let peer_cfg = MdnsServiceConfig::new("peer-01", "_http._tcp", 8080, peer_ip)
            .with_txt(&["role=node", "api=v1"])
            .with_ttl(120);
        let mut responder = StaticLinkResponder::new(peer_mac, peer_ip).with_mdns(peer_cfg);
        let mut cache = MdnsPeerCache::<4>::new("_http._tcp");

        // 1. Activate and emit initial PTR query.
        sched.set_local_ip(client_ip, 1_000);
        let Some(first_query_len) = sched.poll_tx(1_000, &mut query_buf) else {
            return Err(Status::FAILED_PRECONDITION);
        };
        let next_after_first = sched.next_action_ms();

        // 2. Responder answers the PTR query with PTR + SRV + TXT + A.
        let ResponderAction::Reply(reply_len) = responder.handle_ethernet_frame(
            &query_buf[..first_query_len],
            1_000_000,
            &mut reply_buf,
        ) else {
            return Err(Status::FAILED_PRECONDITION);
        };

        // 3. Peer cache ingests the responder's Ethernet frame.
        let cache_event = cache.ingest_ethernet_frame(&reply_buf[..reply_len], 1_050);
        let peer = cache
            .find_by_hostname("peer-01", 1_050)
            .ok_or(Status::NOT_FOUND)?;
        let discovered_port = peer.port;
        let discovered_ip = peer.ipv4;

        // 4. Emit follow-up PTR query with known-answer suppression from cache.
        let Some(ka_query_len) =
            sched.poll_tx_for_cache(next_after_first, &cache, &mut ka_query_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };
        let next_after_second = sched.next_action_ms();

        // 5. Build raw PTR query directly from stack snapshot.
        let snap_count = cache.snapshot(next_after_first, &mut snap);
        let raw_query_len = build_mdns_ptr_query(
            "_http._tcp.local",
            true,
            &snap[..snap_count],
            next_after_first,
            &mut raw_query_buf,
        )?;

        // 6. Trigger refresh and then stop cleanly.
        sched.trigger_refresh(3_000);
        let next_after_refresh = sched.next_action_ms();
        sched.stop();
        let final_active = sched.is_active();

        Ok(Outcome {
            first_query_len,
            reply_len,
            cache_event,
            ka_query_len,
            raw_query_len,
            next_after_first,
            next_after_second,
            next_after_refresh,
            final_active,
            discovered_port,
            discovered_ip,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "MdnsQueryScheduler steady-state paths must allocate nothing"
    );

    assert_eq!(out.cache_event, PeerCacheEvent::Added(0));
    assert_eq!(out.discovered_ip, peer_ip);
    assert_eq!(out.discovered_port, 8080);
    assert_eq!(snap[0].hostname(), "peer-01");
    assert_eq!(snap[0].txt_summary(), "role=node,api=v1");
    assert_eq!(out.next_after_first, 2_000);
    assert_eq!(out.next_after_second, 4_000);
    assert_eq!(out.next_after_refresh, 3_000);
    assert!(!out.final_active);

    let parsed_first = parse_eth_ipv4_udp(&query_buf[..out.first_query_len]).unwrap();
    assert_eq!(parsed_first.ipv4.src_ip, client_ip);
    assert_eq!(parsed_first.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
    assert_eq!(parsed_first.ipv4.ttl, 255);
    assert_eq!(parsed_first.udp.src_port, MDNS_PORT);
    assert_eq!(parsed_first.udp.dst_port, MDNS_PORT);
    assert_eq!(
        u16::from_be_bytes([parsed_first.payload[4], parsed_first.payload[5]]),
        1
    );
    assert_eq!(
        u16::from_be_bytes([parsed_first.payload[6], parsed_first.payload[7]]),
        0
    );
    assert_eq!(
        u16::from_be_bytes([
            parsed_first.payload[parsed_first.payload.len() - 2],
            parsed_first.payload[parsed_first.payload.len() - 1],
        ]),
        DNS_CLASS_IN | MDNS_CLASS_QU_BIT
    );

    let parsed_ka = parse_eth_ipv4_udp(&ka_query_buf[..out.ka_query_len]).unwrap();
    assert_eq!(parsed_ka.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
    assert_eq!(parsed_ka.ipv4.ttl, 255);
    assert_eq!(
        u16::from_be_bytes([parsed_ka.payload[4], parsed_ka.payload[5]]),
        1
    );
    assert_eq!(
        u16::from_be_bytes([parsed_ka.payload[6], parsed_ka.payload[7]]),
        1
    );
    assert!(out.reply_len > ETH_IPV4_UDP_HEADER_LEN);
    assert_eq!(out.raw_query_len, parsed_ka.payload.len());
    assert_eq!(&raw_query_buf[..out.raw_query_len], parsed_ka.payload);
}

#[test]
fn steady_state_lan_discovery_service_allocates_nothing() {
    struct Outcome {
        a_learns_b: DiscoveryRxEvent,
        reply_len: usize,
        b_learns_a: DiscoveryRxEvent,
        a_ip_on_b_initial: Ipv4Addr,
        b_ip_on_a: Ipv4Addr,
        b_evicts_old_a: DiscoveryRxEvent,
        b_adds_new_a: DiscoveryRxEvent,
        a_ip_on_b_updated: Ipv4Addr,
        ka_query_len: usize,
        a_evicts_b_on_shutdown: DiscoveryRxEvent,
        a_link_down_gb_len: usize,
        final_a_phase: MdnsAnnouncePhase,
        final_b_phase: MdnsAnnouncePhase,
        final_a_peers: usize,
        final_b_peers: usize,
    }

    let mac_a = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x01]);
    let mac_b = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x02]);
    let ip_a1 = Ipv4Addr::new(10, 42, 7, 1);
    let ip_a2 = Ipv4Addr::new(10, 42, 7, 11);
    let ip_b = Ipv4Addr::new(10, 42, 7, 2);

    let mut tx_buf = [0u8; 512];
    let mut reply_buf = [0u8; 512];
    let mut scratch_buf = [0u8; 512];
    let mut ka_query_buf = [0u8; 512];
    let mut link_down_gb_buf = [0u8; 512];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let cfg_a = MdnsServiceConfig::new("node-a", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_txt(&["role=sensor", "api=v1"])
            .with_ttl(120);
        let cfg_b = MdnsServiceConfig::new("node-b", "_http._tcp", 8080, Ipv4Addr::UNSPECIFIED)
            .with_txt(&["role=hub", "api=v1"])
            .with_ttl(120);

        let mut node_a = LanDiscoveryService::<4>::new(mac_a, cfg_a)
            .with_refresh_interval_ms(30_000)
            .with_query_backoff_bounds(1_000, 30_000)
            .with_unicast_queries(false);
        let mut node_b = LanDiscoveryService::<4>::new(mac_b, cfg_b)
            .with_refresh_interval_ms(30_000)
            .with_query_backoff_bounds(1_000, 30_000)
            .with_unicast_queries(false);

        // 1. node_a comes online -> drains initial announcement and browse query.
        node_a.on_ipv4_ready(ip_a1, 1_000);
        let Some((DiscoveryTxKind::Announcement, _)) = node_a.poll_tx(1_000, &mut tx_buf) else {
            return Err(Status::FAILED_PRECONDITION);
        };
        let Some((DiscoveryTxKind::BrowseQuery, _)) = node_a.poll_tx(1_000, &mut tx_buf) else {
            return Err(Status::FAILED_PRECONDITION);
        };

        // 2. node_b comes online -> node_a discovers node_b via announcement, and node_b discovers
        //    node_a via active BrowseQuery -> QueryReply -> Peer(Added).
        node_b.on_ipv4_ready(ip_b, 1_500);
        let Some((DiscoveryTxKind::Announcement, ann_b_len)) = node_b.poll_tx(1_500, &mut tx_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };
        let a_learns_b =
            node_a.handle_ethernet_frame(&tx_buf[..ann_b_len], 1_500, &mut scratch_buf);
        let b_ip_on_a = node_a
            .peers()
            .find_by_hostname("node-b", 1_500)
            .ok_or(Status::NOT_FOUND)?
            .ipv4;

        let Some((DiscoveryTxKind::BrowseQuery, q_b_len)) = node_b.poll_tx(1_500, &mut tx_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };
        let DiscoveryRxEvent::QueryReply(reply_len) =
            node_a.handle_ethernet_frame(&tx_buf[..q_b_len], 1_500, &mut reply_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };
        let b_learns_a =
            node_b.handle_ethernet_frame(&reply_buf[..reply_len], 1_500, &mut scratch_buf);
        let a_ip_on_b_initial = node_b
            .peers()
            .find_by_hostname("node-a", 1_500)
            .ok_or(Status::NOT_FOUND)?
            .ipv4;

        // 3. node_a switches IPv4 -> Goodbye evicts old IP on node_b, Announcement adds new IP,
        //    and BrowseQuery carries node-b as a known answer.
        node_a.on_ipv4_ready(ip_a2, 2_500);
        let Some((DiscoveryTxKind::Goodbye, gb_a1_len)) = node_a.poll_tx(2_500, &mut tx_buf) else {
            return Err(Status::FAILED_PRECONDITION);
        };
        let b_evicts_old_a =
            node_b.handle_ethernet_frame(&tx_buf[..gb_a1_len], 2_500, &mut scratch_buf);

        let Some((DiscoveryTxKind::Announcement, ann_a2_len)) = node_a.poll_tx(2_500, &mut tx_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };
        let b_adds_new_a =
            node_b.handle_ethernet_frame(&tx_buf[..ann_a2_len], 2_500, &mut scratch_buf);
        let a_ip_on_b_updated = node_b
            .peers()
            .find_by_hostname("node-a", 2_500)
            .ok_or(Status::NOT_FOUND)?
            .ipv4;

        let Some((DiscoveryTxKind::BrowseQuery, ka_query_len)) =
            node_a.poll_tx(2_500, &mut ka_query_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };

        // 4. node_b shuts down -> emits TTL=0 Goodbye -> node_a evicts node_b immediately.
        node_b.shutdown(3_000);
        let Some((DiscoveryTxKind::Goodbye, gb_b_len)) = node_b.poll_tx(3_000, &mut tx_buf) else {
            return Err(Status::FAILED_PRECONDITION);
        };
        let a_evicts_b_on_shutdown =
            node_a.handle_ethernet_frame(&tx_buf[..gb_b_len], 3_000, &mut scratch_buf);

        // 5. node_a link down -> clears cache and drains TTL=0 Goodbye for ip_a2.
        node_a.on_link_down(3_500);
        let Some((DiscoveryTxKind::Goodbye, a_link_down_gb_len)) =
            node_a.poll_tx(3_500, &mut link_down_gb_buf)
        else {
            return Err(Status::FAILED_PRECONDITION);
        };

        Ok(Outcome {
            a_learns_b,
            reply_len,
            b_learns_a,
            a_ip_on_b_initial,
            b_ip_on_a,
            b_evicts_old_a,
            b_adds_new_a,
            a_ip_on_b_updated,
            ka_query_len,
            a_evicts_b_on_shutdown,
            a_link_down_gb_len,
            final_a_phase: node_a.announcer().phase(),
            final_b_phase: node_b.announcer().phase(),
            final_a_peers: node_a.peers().len(3_500),
            final_b_peers: node_b.peers().len(3_500),
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "LanDiscoveryService steady-state paths must allocate nothing"
    );

    assert_eq!(
        out.a_learns_b,
        DiscoveryRxEvent::Peer(PeerCacheEvent::Added(0))
    );
    assert_eq!(
        out.b_learns_a,
        DiscoveryRxEvent::Peer(PeerCacheEvent::Added(0))
    );
    assert_eq!(out.b_ip_on_a, ip_b);
    assert_eq!(out.a_ip_on_b_initial, ip_a1);
    assert_eq!(
        out.b_evicts_old_a,
        DiscoveryRxEvent::Peer(PeerCacheEvent::Evicted(0))
    );
    assert_eq!(
        out.b_adds_new_a,
        DiscoveryRxEvent::Peer(PeerCacheEvent::Added(0))
    );
    assert_eq!(out.a_ip_on_b_updated, ip_a2);
    assert_eq!(
        out.a_evicts_b_on_shutdown,
        DiscoveryRxEvent::Peer(PeerCacheEvent::Evicted(0))
    );
    assert_eq!(out.final_a_phase, MdnsAnnouncePhase::Idle);
    assert_eq!(out.final_b_phase, MdnsAnnouncePhase::Idle);
    assert_eq!(out.final_a_peers, 0);
    assert_eq!(out.final_b_peers, 1);

    let parsed_reply = parse_eth_ipv4_udp(&reply_buf[..out.reply_len]).unwrap();
    assert_eq!(parsed_reply.ipv4.src_ip, ip_a1);
    assert_eq!(parsed_reply.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
    assert_eq!(parsed_reply.ipv4.ttl, 255);

    let parsed_ka = parse_eth_ipv4_udp(&ka_query_buf[..out.ka_query_len]).unwrap();
    assert_eq!(parsed_ka.ipv4.src_ip, ip_a2);
    assert_eq!(
        u16::from_be_bytes([parsed_ka.payload[6], parsed_ka.payload[7]]),
        1
    );

    let parsed_gb = parse_eth_ipv4_udp(&link_down_gb_buf[..out.a_link_down_gb_len]).unwrap();
    assert_eq!(parsed_gb.ipv4.src_ip, ip_a2);
    assert_eq!(parsed_gb.ipv4.dst_ip, MDNS_MULTICAST_IPV4);
    assert_eq!(parsed_gb.ipv4.ttl, 255);
}

#[test]
fn steady_state_arp_neighbor_cache_allocates_nothing() {
    struct Outcome {
        req_len: usize,
        ev_req: ArpCacheEvent,
        ev_reply: ArpCacheEvent,
        ev_garp: ArpCacheEvent,
        ev_probe: ArpCacheEvent,
        ev_mac_update: ArpCacheEvent,
        ev_lru_evict: ArpCacheEvent,
        lookup_a: Option<MacAddr>,
        snap_count: usize,
        pruned: usize,
        default_cap: usize,
        default_ttl: u32,
        final_len: usize,
    }

    let mac_a = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x01]);
    let mac_b = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x02]);
    let mac_b2 = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x12]);
    let mac_c = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x03]);
    let mac_d = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x04]);

    let ip_a = Ipv4Addr::new(10, 42, 7, 1);
    let ip_b = Ipv4Addr::new(10, 42, 7, 2);
    let ip_c = Ipv4Addr::new(10, 42, 7, 3);
    let ip_d = Ipv4Addr::new(10, 42, 7, 4);

    let mut req_frame = [0u8; ARP_FRAME_LEN];
    let mut reply_frame = [0u8; ARP_FRAME_LEN];
    let mut garp_frame = [0u8; ARP_FRAME_LEN];
    let mut probe_frame = [0u8; ARP_FRAME_LEN];
    let mut snap = [ArpNeighborEntry::EMPTY; 4];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let default_cache: ArpNeighborCache<DEFAULT_ARP_CACHE_MAX_ENTRIES> =
            ArpNeighborCache::new();
        let default_cap = default_cache.capacity();
        let default_ttl = default_cache.default_ttl_ms();

        let mut cache: ArpNeighborCache<3> = ArpNeighborCache::with_ttl_ms(100);
        let t0 = u32::MAX - 40;

        let req_len = build_arp_request_frame(mac_a, ip_a, ip_b, &mut req_frame)?;
        let ev_req = cache.ingest_ethernet_frame(&req_frame[..req_len], t0);

        let reply_pkt = ArpPacket::reply(mac_b, ip_b, mac_a, ip_a);
        let reply_len = build_eth_arp_frame(mac_b, mac_a, &reply_pkt, &mut reply_frame)?;
        let ev_reply = cache.ingest_ethernet_frame(&reply_frame[..reply_len], t0.wrapping_add(10));

        let garp_pkt = ArpPacket::announce(mac_c, ip_c);
        let garp_len = build_eth_arp_frame(mac_c, MacAddr::BROADCAST, &garp_pkt, &mut garp_frame)?;
        let ev_garp = cache.ingest_ethernet_frame(&garp_frame[..garp_len], t0.wrapping_add(20));

        let probe_pkt = ArpPacket::probe(mac_d, ip_d);
        let probe_len =
            build_eth_arp_frame(mac_d, MacAddr::BROADCAST, &probe_pkt, &mut probe_frame)?;
        let ev_probe = cache.ingest_ethernet_frame(&probe_frame[..probe_len], t0.wrapping_add(25));

        // Refresh IP_A via lookup so IP_C becomes older than IP_A and IP_B after IP_B updates.
        let lookup_a = cache.lookup(ip_a, t0.wrapping_add(30));
        let ev_mac_update = cache.upsert(ip_b, mac_b2, t0.wrapping_add(35), false);

        // Inserting IP_D into full 3-entry cache evicts LRU entry (IP_C, last_used = t0 + 20).
        let ev_lru_evict = cache.upsert(ip_d, mac_d, t0.wrapping_add(45), false);

        let snap_count = cache.snapshot(t0.wrapping_add(50), &mut snap);
        // At t0 + 135 (wrapped past u32::MAX): IP_A (last_seen=t0, ttl=100) and IP_B
        // (last_seen=t0+35, ttl=100) are expired; IP_D (last_seen=t0+45, ttl=100) remains live.
        let pruned = cache.prune_expired(t0.wrapping_add(135));
        let final_len = cache.active_len(t0.wrapping_add(135));

        Ok(Outcome {
            req_len,
            ev_req,
            ev_reply,
            ev_garp,
            ev_probe,
            ev_mac_update,
            ev_lru_evict,
            lookup_a,
            snap_count,
            pruned,
            default_cap,
            default_ttl,
            final_len,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "ArpNeighborCache steady-state paths must allocate nothing"
    );
    assert_eq!(out.default_cap, DEFAULT_ARP_CACHE_MAX_ENTRIES);
    assert_eq!(out.default_ttl, DEFAULT_ARP_CACHE_TTL_MS);
    assert_eq!(out.req_len, ARP_FRAME_LEN);
    assert_eq!(
        out.ev_req,
        ArpCacheEvent::Added {
            ip: ip_a,
            mac: mac_a,
            evicted: None,
        }
    );
    assert_eq!(
        out.ev_reply,
        ArpCacheEvent::Added {
            ip: ip_b,
            mac: mac_b,
            evicted: None,
        }
    );
    assert_eq!(
        out.ev_garp,
        ArpCacheEvent::Added {
            ip: ip_c,
            mac: mac_c,
            evicted: None,
        }
    );
    assert_eq!(out.ev_probe, ArpCacheEvent::Ignored);
    assert_eq!(out.lookup_a, Some(mac_a));
    assert_eq!(
        out.ev_mac_update,
        ArpCacheEvent::Updated {
            ip: ip_b,
            old_mac: mac_b,
            new_mac: mac_b2,
        }
    );
    assert_eq!(
        out.ev_lru_evict,
        ArpCacheEvent::Added {
            ip: ip_d,
            mac: mac_d,
            evicted: Some(ip_c),
        }
    );
    assert_eq!(out.snap_count, 3);
    assert_eq!(snap[0].ip, ip_a);
    assert_eq!(snap[1].ip, ip_b);
    assert_eq!(snap[1].mac, mac_b2);
    assert_eq!(snap[2].ip, ip_d);
    assert_eq!(out.pruned, 2);
    assert_eq!(out.final_len, 1);
}

#[test]
fn steady_state_icmp_ping_client_allocates_nothing() {
    struct Outcome {
        default_cap: usize,
        req1_len: usize,
        req2_seq: u16,
        req2_len: usize,
        snap_count: usize,
        reply1: Option<PingReply>,
        dup_reply: Option<PingReply>,
        expired: u32,
        stats: PingStats,
        final_empty: bool,
    }

    let local_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x01]);
    let peer_a_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    let peer_b_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02]);

    let local_ip = Ipv4Addr::new(10, 42, 7, 1);
    let peer_a_ip = Ipv4Addr::new(10, 42, 7, 2);
    let peer_b_ip = Ipv4Addr::new(10, 42, 7, 3);

    let mut req1_buf = [0u8; PING_ECHO_FRAME_LEN];
    let mut req2_buf = [0u8; PING_ECHO_FRAME_LEN];
    let mut reply1_buf = [0u8; 64];
    let mut snap = [PingInflightEntry::EMPTY; 4];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let default_client: IcmpPingClient<DEFAULT_PING_MAX_INFLIGHT> = IcmpPingClient::new();
        let default_cap = default_client.capacity();

        let mut client: IcmpPingClient<4> = IcmpPingClient::new();
        let mut responder = StaticLinkResponder::new(peer_a_mac, peer_a_ip);

        let t0 = u32::MAX - 250;
        let req1_len = client.build_echo_request_frame(
            local_mac,
            peer_a_mac,
            local_ip,
            peer_a_ip,
            0x2468,
            t0,
            &mut req1_buf,
        )?;
        let (req2_seq, req2_len) = client.build_echo_request_frame_with_seq(
            local_mac,
            peer_b_mac,
            local_ip,
            peer_b_ip,
            0x2468,
            t0.wrapping_add(50),
            &mut req2_buf,
        )?;

        let snap_count = client.snapshot_inflight(&mut snap);

        let ResponderAction::Reply(reply1_len) =
            responder.handle_ethernet_frame(&req1_buf[..req1_len], 0, &mut reply1_buf)
        else {
            return Err(Status::INVALID_ARGUMENT);
        };

        let reply1 = client.ingest_ethernet_frame(&reply1_buf[..reply1_len], t0.wrapping_add(400));
        let dup_reply =
            client.ingest_ethernet_frame(&reply1_buf[..reply1_len], t0.wrapping_add(500));

        let expired = client.expire_timeouts(
            t0.wrapping_add(50).wrapping_add(DEFAULT_PING_TIMEOUT_US),
            DEFAULT_PING_TIMEOUT_US,
        );

        Ok(Outcome {
            default_cap,
            req1_len,
            req2_seq,
            req2_len,
            snap_count,
            reply1,
            dup_reply,
            expired,
            stats: client.stats(),
            final_empty: client.is_empty(),
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "IcmpPingClient steady-state paths must allocate nothing"
    );
    assert_eq!(out.default_cap, DEFAULT_PING_MAX_INFLIGHT);
    assert_eq!(
        out.req1_len,
        ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + ICMPV4_HEADER_LEN + DEFAULT_PING_PAYLOAD_LEN
    );
    assert_eq!(out.req2_seq, 2);
    assert_eq!(out.req2_len, PING_ECHO_FRAME_LEN);
    assert_eq!(out.snap_count, 2);
    assert_eq!(snap[0].peer_ip, peer_a_ip);
    assert_eq!(snap[0].seq, 1);
    assert_eq!(snap[1].peer_ip, peer_b_ip);
    assert_eq!(snap[1].seq, 2);
    assert_eq!(
        out.reply1,
        Some(PingReply {
            peer_ip: peer_a_ip,
            id: 0x2468,
            seq: 1,
            rtt_us: 400,
        })
    );
    assert_eq!(out.dup_reply, None);
    assert_eq!(out.expired, 1);
    assert_eq!(
        out.stats,
        PingStats {
            sent: 2,
            received: 1,
            timed_out: 1,
            last_rtt_us: 400,
            min_rtt_us: 400,
            max_rtt_us: 400,
        }
    );
    assert!(out.final_empty);
}

#[test]
fn steady_state_sntp_clock_client_allocates_nothing() {
    struct Outcome {
        default_port: u16,
        req1_len: usize,
        pending1: Option<SntpPendingRequest>,
        sample1: Option<SntpClockSample>,
        dup_reply: Option<SntpClockSample>,
        sample2: Option<SntpClockSample>,
        kod_reply: Option<SntpClockSample>,
        expired: bool,
        stats: SntpClientStats,
        final_pending: bool,
    }

    let client_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x01]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    let client_ip = Ipv4Addr::new(10, 42, 7, 1);
    let server_ip = Ipv4Addr::new(10, 42, 7, 2);

    let t1_a = 1_764_315_142_000_000u64;
    let server_now_a = 1_764_315_142_002_500u64;
    let t4_a = 1_764_315_142_000_600u64;

    let t1_b = 1_700_000_000_010_000u64;
    let t2_b = 1_700_000_000_006_550u64;
    let t3_b = 1_700_000_000_006_600u64;
    let t4_b = 1_700_000_000_010_650u64;

    let t1_c = 1_764_315_145_000_000u64;

    let mut req1_buf = [0u8; SNTP_FRAME_LEN];
    let mut reply1_buf = [0u8; SNTP_FRAME_LEN];
    let mut req2_buf = [0u8; SNTP_FRAME_LEN];
    let mut sntp2_buf = [0u8; SNTP_PACKET_LEN];
    let mut reply2_buf = [0u8; SNTP_FRAME_LEN];
    let mut req3_buf = [0u8; SNTP_FRAME_LEN];
    let mut kod_sntp_buf = [0u8; SNTP_PACKET_LEN];
    let mut kod_frame_buf = [0u8; SNTP_FRAME_LEN];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let default_client = SntpClockClient::new();
        let default_port = default_client.client_port();

        let mut client = SntpClockClient::with_client_port(51_234);
        let mut responder = StaticLinkResponder::new(server_mac, server_ip).with_sntp(2, *b"LOCL");

        // 1. Positive offset round-trip via StaticLinkResponder.
        let t0_mono = u32::MAX - 300;
        let req1_len = client.build_sntp_request_frame(
            client_mac,
            server_mac,
            client_ip,
            server_ip,
            t1_a,
            t0_mono,
            &mut req1_buf,
        )?;
        let pending1 = client.pending();

        let ResponderAction::Reply(reply1_len) =
            responder.handle_ethernet_frame(&req1_buf[..req1_len], server_now_a, &mut reply1_buf)
        else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let sample1 = client.ingest_ethernet_frame(
            &reply1_buf[..reply1_len],
            t4_a,
            t0_mono.wrapping_add(600),
        );
        let dup_reply = client.ingest_ethernet_frame(
            &reply1_buf[..reply1_len],
            t4_a + 50,
            t0_mono.wrapping_add(650),
        );

        // 2. Negative offset round-trip via handle_sntp_client_request + build_eth_ipv4_udp.
        let req2_len = client.build_sntp_request_frame(
            client_mac,
            server_mac,
            client_ip,
            server_ip,
            t1_b,
            t0_mono.wrapping_add(1_000),
            &mut req2_buf,
        )?;
        let parsed_req2 = parse_eth_ipv4_udp(&req2_buf[..req2_len])?;
        let t2_b_ts = NtpTimestamp::from_unix_us(t2_b)?;
        let t3_b_ts = NtpTimestamp::from_unix_us(t3_b)?;
        let _ = handle_sntp_client_request(
            parsed_req2.payload,
            t2_b_ts,
            t3_b_ts,
            SNTP_MIN_STRATUM,
            *b"PPS\0",
            &mut sntp2_buf,
        )?;
        let reply2_params = UdpFrameParams::new(
            server_mac,
            client_mac,
            server_ip,
            client_ip,
            SNTP_PORT,
            client.client_port(),
        );
        let reply2_len = build_eth_ipv4_udp(&reply2_params, &sntp2_buf, &mut reply2_buf)?;
        let sample2 = client.ingest_ethernet_frame(
            &reply2_buf[..reply2_len],
            t4_b,
            t0_mono.wrapping_add(1_650),
        );

        // 3. Stratum-0 Kiss-o'-Death rejected, then request expired across u32 wraparound.
        let req3_mono = u32::MAX - 500;
        let _req3_len = client.build_sntp_request_frame(
            client_mac,
            server_mac,
            client_ip,
            server_ip,
            t1_c,
            req3_mono,
            &mut req3_buf,
        )?;
        let t1_c_ts = NtpTimestamp::from_unix_us(t1_c)?;
        let kod_pkt = SntpPacket::server_reply(t1_c_ts, t1_c_ts, t1_c_ts, 0, *b"RATE");
        kod_pkt.encode(&mut kod_sntp_buf);
        let kod_len = build_eth_ipv4_udp(&reply2_params, &kod_sntp_buf, &mut kod_frame_buf)?;
        let kod_reply = client.ingest_ethernet_frame(
            &kod_frame_buf[..kod_len],
            t1_c + 200,
            req3_mono.wrapping_add(200),
        );
        let expired = client.expire_timeout(
            req3_mono.wrapping_add(DEFAULT_SNTP_TIMEOUT_US),
            DEFAULT_SNTP_TIMEOUT_US,
        );

        Ok(Outcome {
            default_port,
            req1_len,
            pending1,
            sample1,
            dup_reply,
            sample2,
            kod_reply,
            expired,
            stats: client.stats(),
            final_pending: client.has_pending(),
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "SntpClockClient steady-state paths must allocate nothing"
    );
    assert_eq!(out.default_port, DEFAULT_SNTP_CLIENT_PORT);
    assert_eq!(out.req1_len, SNTP_FRAME_LEN);
    assert_eq!(out.req1_len, ETH_IPV4_UDP_HEADER_LEN + SNTP_PACKET_LEN);
    assert_eq!(
        out.pending1,
        Some(SntpPendingRequest {
            server_ip,
            client_port: 51_234,
            sent_unix_us: t1_a,
            sent_mono_us: u32::MAX - 300,
            originate_ts: NtpTimestamp::from_unix_us(t1_a).unwrap(),
        })
    );
    let s1 = out.sample1.unwrap();
    assert_eq!(
        s1,
        SntpClockSample {
            server_ip,
            stratum: 2,
            reference_id: *b"LOCL",
            offset_us: 2_200,
            rtt_us: 600,
            server_tx_ts: NtpTimestamp::from_unix_us(server_now_a).unwrap(),
        }
    );
    assert!((SNTP_MIN_STRATUM..=SNTP_MAX_STRATUM).contains(&s1.stratum));
    assert_eq!(out.dup_reply, None);
    assert_eq!(
        out.sample2,
        Some(SntpClockSample {
            server_ip,
            stratum: SNTP_MIN_STRATUM,
            reference_id: *b"PPS\0",
            offset_us: -3_750,
            rtt_us: 600,
            server_tx_ts: NtpTimestamp::from_unix_us(t3_b).unwrap(),
        })
    );
    assert_eq!(out.kod_reply, None);
    assert!(out.expired);
    assert!(!out.final_pending);
    assert_eq!(
        out.stats,
        SntpClientStats {
            sent: 3,
            received: 2,
            timed_out: 1,
            rejected: 1,
            last_rtt_us: 600,
            max_rtt_us: 600,
            last_offset_us: -3_750,
            max_abs_offset_us: 3_750,
        }
    );
}

#[test]
fn steady_state_udp_syslog_emitter_allocates_nothing() {
    struct Outcome {
        default_burst: u32,
        default_refill_ms: u32,
        one_shot_len: usize,
        rfc3164_len: usize,
        payload_len: usize,
        emit1_len: usize,
        emit2_len: usize,
        dropped_by_rate_limit: bool,
        emit3_len: usize,
        encode_failed_on_tiny: bool,
        emitter_stats: SyslogEmitterStats,
        limiter_emitted: u32,
        limiter_dropped: u32,
    }

    let src_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x01]);
    let dst_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    let src_ip = Ipv4Addr::new(10, 42, 7, 1);
    let dst_ip = Ipv4Addr::new(10, 42, 7, 2);

    let mut one_shot_buf = [0u8; SYSLOG_MAX_FRAME_LEN];
    let mut rfc3164_buf = [0u8; SYSLOG_MAX_FRAME_LEN];
    let mut payload_buf = [0u8; SYSLOG_MAX_PAYLOAD_LEN];
    let mut emit1_buf = [0u8; SYSLOG_MAX_FRAME_LEN];
    let mut emit2_buf = [0u8; SYSLOG_MAX_FRAME_LEN];
    let mut emit3_buf = [0u8; SYSLOG_MAX_FRAME_LEN];
    let mut tiny_buf = [0u8; 32];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let default_lim = SyslogRateLimiter::default_limiter();
        let default_burst = default_lim.burst();
        let default_refill_ms = default_lim.refill_interval_ms();

        let one_shot_len = build_syslog_frame(
            src_mac,
            dst_mac,
            src_ip,
            dst_ip,
            SyslogSeverity::Error,
            SyslogFacility::Local0,
            "node-0abcde",
            "lemnosd",
            "link down",
            &mut one_shot_buf,
        )
        .ok_or(Status::INVALID_ARGUMENT)?;

        let rfc3164_len = build_syslog_frame_with_format(
            src_mac,
            dst_mac,
            src_ip,
            dst_ip,
            DEFAULT_SYSLOG_SRC_PORT,
            SYSLOG_UDP_PORT,
            9,
            SyslogFormat::Rfc3164,
            SyslogSeverity::Warning,
            SyslogFacility::Daemon,
            "node-0abcde",
            "netd",
            "tx retry",
            &mut rfc3164_buf,
        )
        .ok_or(Status::INVALID_ARGUMENT)?;

        let payload_len = encode_syslog_payload(
            SyslogFormat::Rfc5424,
            SyslogFacility::Local0,
            SyslogSeverity::Notice,
            "node 1",
            "app\n1",
            "ok\r\nnext",
            &mut payload_buf,
        )
        .ok_or(Status::INVALID_ARGUMENT)?;

        let mut emitter =
            UdpSyslogEmitter::new(src_mac, dst_mac, src_ip, dst_ip, "node-0abcde", "lemnosd")
                .with_facility(SyslogFacility::Local0)
                .with_format(SyslogFormat::Rfc5424)
                .with_src_port(DEFAULT_SYSLOG_SRC_PORT)
                .with_dst_port(SYSLOG_UDP_PORT)
                .with_rate_limiter(SyslogRateLimiter::new(2, 250));

        let t0 = u32::MAX - 99;
        let emit1_len = emitter
            .emit(
                SyslogSeverity::Informational,
                "boot complete",
                t0,
                &mut emit1_buf,
            )
            .ok_or(Status::INVALID_ARGUMENT)?;
        let emit2_len = emitter
            .emit(
                SyslogSeverity::Warning,
                "carrier flap detected on rmii0",
                t0,
                &mut emit2_buf,
            )
            .ok_or(Status::INVALID_ARGUMENT)?;
        let dropped_by_rate_limit = emitter
            .emit(SyslogSeverity::Debug, "suppressed", t0, &mut emit3_buf)
            .is_none();

        let emit3_len = emitter
            .emit(SyslogSeverity::Notice, "recovered", 150, &mut emit3_buf)
            .ok_or(Status::INVALID_ARGUMENT)?;

        let encode_failed_on_tiny = emitter
            .emit(SyslogSeverity::Error, "tiny", 400, &mut tiny_buf)
            .is_none();

        let lim = emitter.rate_limiter().ok_or(Status::INVALID_ARGUMENT)?;
        let limiter_emitted = lim.emitted_count();
        let limiter_dropped = lim.dropped_count();
        let emitter_stats = emitter.stats();

        Ok(Outcome {
            default_burst,
            default_refill_ms,
            one_shot_len,
            rfc3164_len,
            payload_len,
            emit1_len,
            emit2_len,
            dropped_by_rate_limit,
            emit3_len,
            encode_failed_on_tiny,
            emitter_stats,
            limiter_emitted,
            limiter_dropped,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "UdpSyslogEmitter steady-state paths must allocate nothing"
    );
    assert_eq!(out.default_burst, DEFAULT_SYSLOG_BURST);
    assert_eq!(out.default_refill_ms, DEFAULT_SYSLOG_REFILL_INTERVAL_MS);

    let parsed_one_shot = parse_eth_ipv4_udp(&one_shot_buf[..out.one_shot_len]).unwrap();
    assert_eq!(parsed_one_shot.udp.src_port, DEFAULT_SYSLOG_SRC_PORT);
    assert_eq!(parsed_one_shot.udp.dst_port, SYSLOG_UDP_PORT);
    assert_eq!(
        core::str::from_utf8(parsed_one_shot.payload).unwrap(),
        "<131>1 - node-0abcde lemnosd - - - link down"
    );

    let parsed_3164 = parse_eth_ipv4_udp(&rfc3164_buf[..out.rfc3164_len]).unwrap();
    assert_eq!(parsed_3164.ipv4.identification, 9);
    assert_eq!(parsed_3164.udp.dst_port, SYSLOG_UDP_PORT);
    assert_eq!(
        core::str::from_utf8(parsed_3164.payload).unwrap(),
        "<28>node-0abcde netd: tx retry"
    );

    assert_eq!(
        core::str::from_utf8(&payload_buf[..out.payload_len]).unwrap(),
        "<133>1 - node_1 app_1 - - - ok  next"
    );

    let parsed_e1 = parse_eth_ipv4_udp(&emit1_buf[..out.emit1_len]).unwrap();
    assert_eq!(parsed_e1.ipv4.identification, 1);
    assert_eq!(
        core::str::from_utf8(parsed_e1.payload).unwrap(),
        "<134>1 - node-0abcde lemnosd - - - boot complete"
    );

    let parsed_e2 = parse_eth_ipv4_udp(&emit2_buf[..out.emit2_len]).unwrap();
    assert_eq!(parsed_e2.ipv4.identification, 2);
    assert_eq!(
        core::str::from_utf8(parsed_e2.payload).unwrap(),
        "<132>1 - node-0abcde lemnosd - - - carrier flap detected on rmii0"
    );

    assert!(out.dropped_by_rate_limit);

    let parsed_e3 = parse_eth_ipv4_udp(&emit3_buf[..out.emit3_len]).unwrap();
    assert_eq!(parsed_e3.ipv4.identification, 3);
    assert_eq!(
        core::str::from_utf8(parsed_e3.payload).unwrap(),
        "<133>1 - node-0abcde lemnosd - - - recovered"
    );

    assert!(out.encode_failed_on_tiny);
    assert_eq!(out.limiter_emitted, 4);
    assert_eq!(out.limiter_dropped, 1);
    assert_eq!(
        out.emitter_stats,
        SyslogEmitterStats {
            emitted: 3,
            rate_limited: 1,
            encode_failed: 1,
            last_frame_len: out.emit3_len as u16,
            max_frame_len: out.emit2_len as u16,
        }
    );
}

#[test]
fn steady_state_udp_telemetry_emitter_allocates_nothing() {
    struct Outcome {
        default_burst: u32,
        default_refill_ms: u32,
        crc_check: u32,
        crc_inc: u32,
        raw_one_shot_len: usize,
        raw_id_len: usize,
        seq_len: usize,
        seq_hdr: UdpTelemetryHeader,
        emit1_len: usize,
        emit2_len: usize,
        throttled: bool,
        emit3_len: usize,
        short_buf_err: bool,
        next_seq_after: u32,
        limiter_emitted: u32,
        limiter_dropped: u32,
        stats: UdpTelemetryStats,
    }

    let src_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x11]);
    let dst_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x11]);
    let src_ip = Ipv4Addr::new(10, 42, 9, 1);
    let dst_ip = Ipv4Addr::new(10, 42, 9, 2);

    let mut raw_one_shot_buf = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
    let mut raw_id_buf = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
    let mut seq_buf = [0u8; TELEMETRY_UDP_MAX_PAYLOAD_LEN];
    let mut emit1_buf = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
    let mut emit2_buf = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
    let mut emit3_buf = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
    let mut tiny_buf = [0u8; 32];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let default_lim = TelemetryRateLimiter::default_limiter();
        let default_burst = default_lim.burst();
        let default_refill_ms = default_lim.refill_interval_ms();

        let crc_check = crc32c(b"123456789");
        let crc_inc = !crc32c_update(crc32c_update(!0u32, b"1234"), b"56789");

        let raw_one_shot_len = build_udp_datagram_frame(
            src_mac,
            dst_mac,
            src_ip,
            dst_ip,
            49_200,
            5_900,
            b"raw-one-shot",
            &mut raw_one_shot_buf,
        )?;
        let raw_id_len = build_udp_datagram_frame_with_id(
            src_mac,
            dst_mac,
            src_ip,
            dst_ip,
            49_200,
            5_900,
            0x002A,
            b"with-id",
            &mut raw_id_buf,
        )?;

        let mut standalone_seq = UdpTelemetrySeq::new(4);
        let seq_len = standalone_seq.encode(12_345, b"seq-body", &mut seq_buf)?;
        let (seq_hdr, _) = UdpTelemetrySeq::parse(&seq_buf[..seq_len])?;

        let mut emitter = UdpTelemetryEmitter::new(src_mac, dst_mac, src_ip, dst_ip, 49_200, 5_900)
            .with_seq(7)
            .with_rate_limiter(TelemetryRateLimiter::new(2, 100));

        let t0 = u32::MAX - 49;
        let emit1_len = emitter.emit(100_000, b"pkt-0", t0, &mut emit1_buf)?;
        let emit2_len = emitter.emit_raw(b"raw-burst-longer-sample", t0, &mut emit2_buf)?;
        let throttled = emitter.emit(100_100, b"busy", t0, &mut emit3_buf) == Err(Status::BUSY);

        // 100 ms across u32::MAX wraparound refills 1 token.
        let emit3_len = emitter.emit(200_000, b"pkt-1-after-wrap", 51, &mut emit3_buf)?;
        let short_buf_err =
            emitter.emit(200_100, b"tiny", 151, &mut tiny_buf) == Err(Status::BUFFER_TOO_SMALL);

        let next_seq_after = emitter.seq().ok_or(Status::INVALID_ARGUMENT)?.next_seq();
        let lim = emitter.rate_limiter().ok_or(Status::INVALID_ARGUMENT)?;
        let limiter_emitted = lim.emitted_count();
        let limiter_dropped = lim.dropped_count();
        let stats = emitter.stats();

        Ok(Outcome {
            default_burst,
            default_refill_ms,
            crc_check,
            crc_inc,
            raw_one_shot_len,
            raw_id_len,
            seq_len,
            seq_hdr,
            emit1_len,
            emit2_len,
            throttled,
            emit3_len,
            short_buf_err,
            next_seq_after,
            limiter_emitted,
            limiter_dropped,
            stats,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "UdpTelemetryEmitter steady-state paths must allocate nothing"
    );
    assert_eq!(out.default_burst, DEFAULT_TELEMETRY_BURST);
    assert_eq!(out.default_refill_ms, DEFAULT_TELEMETRY_REFILL_INTERVAL_MS);
    assert_eq!(out.crc_check, 0xE306_9283);
    assert_eq!(out.crc_inc, 0xE306_9283);

    let parsed_raw = parse_eth_ipv4_udp(&raw_one_shot_buf[..out.raw_one_shot_len]).unwrap();
    assert_eq!(parsed_raw.ipv4.identification, 0);
    assert_eq!(parsed_raw.payload, b"raw-one-shot");

    let parsed_id = parse_eth_ipv4_udp(&raw_id_buf[..out.raw_id_len]).unwrap();
    assert_eq!(parsed_id.ipv4.identification, 0x002A);
    assert_eq!(parsed_id.payload, b"with-id");

    assert_eq!(out.seq_len, TELEMETRY_SEQ_HEADER_LEN + b"seq-body".len());
    assert_eq!(out.seq_hdr.version, TELEMETRY_SEQ_VERSION);
    assert_eq!(out.seq_hdr.stream_id, 4);
    assert_eq!(out.seq_hdr.seq, 0);
    assert_eq!(out.seq_hdr.timestamp_us, 12_345);

    let parsed_e1 = parse_eth_ipv4_udp(&emit1_buf[..out.emit1_len]).unwrap();
    assert_eq!(parsed_e1.ipv4.identification, 1);
    let (hdr1, body1) = UdpTelemetrySeq::parse(parsed_e1.payload).unwrap();
    assert_eq!(hdr1.stream_id, 7);
    assert_eq!(hdr1.seq, 0);
    assert_eq!(hdr1.timestamp_us, 100_000);
    assert_eq!(body1, b"pkt-0");

    let parsed_e2 = parse_eth_ipv4_udp(&emit2_buf[..out.emit2_len]).unwrap();
    assert_eq!(parsed_e2.ipv4.identification, 2);
    assert_eq!(parsed_e2.payload, b"raw-burst-longer-sample");

    assert!(out.throttled);

    let parsed_e3 = parse_eth_ipv4_udp(&emit3_buf[..out.emit3_len]).unwrap();
    assert_eq!(parsed_e3.ipv4.identification, 3);
    let (hdr3, body3) = UdpTelemetrySeq::parse(parsed_e3.payload).unwrap();
    assert_eq!(hdr3.stream_id, 7);
    assert_eq!(hdr3.seq, 1);
    assert_eq!(hdr3.timestamp_us, 200_000);
    assert_eq!(body3, b"pkt-1-after-wrap");

    assert!(out.short_buf_err);
    assert_eq!(out.next_seq_after, 2);
    assert_eq!(out.limiter_emitted, 4);
    assert_eq!(out.limiter_dropped, 1);
    assert_eq!(
        out.stats,
        UdpTelemetryStats {
            emitted: 3,
            rate_limited: 1,
            encode_failed: 1,
            tx_bytes: (out.emit1_len + out.emit2_len + out.emit3_len) as u64,
            last_frame_len: out.emit3_len as u16,
            max_frame_len: out.emit3_len as u16,
        }
    );
}

#[test]
fn steady_state_udp_telemetry_receiver_allocates_nothing() {
    struct Outcome {
        o0: TelemetrySeqOrder,
        o1: TelemetrySeqOrder,
        o1_dup: TelemetrySeqOrder,
        o4_gap: TelemetrySeqOrder,
        o0_ooo: TelemetrySeqOrder,
        p0_src_ip: Ipv4Addr,
        p0_src_port: u16,
        p0_seq: u32,
        p0_body_len: usize,
        p4_seq: u32,
        p4_timestamp_us: u32,
        bad_fmt_rejected: bool,
        bad_crc_rejected: bool,
        stream_count: usize,
        stream_state: TelemetryStreamState,
        snap_count: usize,
        snap_first: TelemetryStreamState,
        stream_loss_permille: u16,
        stats: TelemetryRxStats,
        stats_loss_permille: u16,
    }

    let src_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x22]);
    let dst_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x22]);
    let src_ip = Ipv4Addr::new(10, 42, 12, 1);
    let dst_ip = Ipv4Addr::new(10, 42, 12, 2);
    let src_port = 49_300u16;
    let dst_port = 5_900u16;

    let mut f0 = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
    let mut f1 = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
    let mut f4 = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
    let mut scratch = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
    let mut bad_fmt_frame = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
    let mut bad_crc_frame = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
    let mut bad_crc_dgram = [0u8; TELEMETRY_SEQ_HEADER_LEN + 4];
    let mut snap = [TelemetryStreamState::EMPTY; DEFAULT_TELEMETRY_RX_MAX_STREAMS];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let mut emitter =
            UdpTelemetryEmitter::new(src_mac, dst_mac, src_ip, dst_ip, src_port, dst_port)
                .with_seq(3);
        let mut rx: UdpTelemetryReceiver<DEFAULT_TELEMETRY_RX_MAX_STREAMS> =
            UdpTelemetryReceiver::new(dst_port).with_local_ip(dst_ip);

        let n0 = emitter.emit(10_000, b"sample-0", 0, &mut f0)?;
        let n1 = emitter.emit(20_000, b"sample-1-longer", 0, &mut f1)?;
        let _ = emitter.emit(30_000, b"drop-2", 0, &mut scratch)?;
        let _ = emitter.emit(40_000, b"drop-3", 0, &mut scratch)?;
        let n4 = emitter.emit(50_000, b"s4", 0, &mut f4)?;

        let p0: TelemetryRxPacket<'_> = rx
            .ingest_ethernet_frame(&f0[..n0])
            .ok_or(Status::INVALID_ARGUMENT)?;
        let o0 = p0.order;
        let p0_src_ip = p0.src_ip;
        let p0_src_port = p0.src_port;
        let p0_seq = p0.header.seq;
        let p0_body_len = p0.body.len();

        let p1 = rx
            .ingest_ethernet_frame(&f1[..n1])
            .ok_or(Status::INVALID_ARGUMENT)?;
        let o1 = p1.order;

        let p1_dup = rx
            .ingest_ethernet_frame(&f1[..n1])
            .ok_or(Status::INVALID_ARGUMENT)?;
        let o1_dup = p1_dup.order;

        let p4 = rx
            .ingest_ethernet_frame(&f4[..n4])
            .ok_or(Status::INVALID_ARGUMENT)?;
        let o4_gap = p4.order;
        let p4_seq = p4.header.seq;
        let p4_timestamp_us = p4.header.timestamp_us;

        let p0_ooo = rx
            .ingest_ethernet_frame(&f0[..n0])
            .ok_or(Status::INVALID_ARGUMENT)?;
        let o0_ooo = p0_ooo.order;

        // Invalid format frame (truncated) increments rejected_format.
        let n_bad_fmt = build_udp_datagram_frame(
            src_mac,
            dst_mac,
            src_ip,
            dst_ip,
            src_port,
            dst_port,
            b"bad",
            &mut bad_fmt_frame,
        )?;
        let bad_fmt_rejected = rx
            .ingest_ethernet_frame(&bad_fmt_frame[..n_bad_fmt])
            .is_none();

        // Corrupt CRC-32C frame with valid UDP checksum increments rejected_crc.
        let mut seq_tmp = UdpTelemetrySeq::new(3);
        let d_len = seq_tmp.encode(60_000, b"crc!", &mut bad_crc_dgram)?;
        bad_crc_dgram[TELEMETRY_SEQ_HEADER_LEN] ^= 0x01;
        let n_bad_crc = build_udp_datagram_frame(
            src_mac,
            dst_mac,
            src_ip,
            dst_ip,
            src_port,
            dst_port,
            &bad_crc_dgram[..d_len],
            &mut bad_crc_frame,
        )?;
        let bad_crc_rejected = rx
            .ingest_ethernet_frame(&bad_crc_frame[..n_bad_crc])
            .is_none();

        let stream_count = rx.stream_count();
        let stream_state = rx.stream_state(src_ip, 3).ok_or(Status::NOT_FOUND)?;
        let snap_count = rx.snapshot_streams(&mut snap);
        let snap_first = snap[0];
        let stream_loss_permille = stream_state.loss_permille();
        let stats = rx.stats();
        let stats_loss_permille = stats.loss_permille();

        Ok(Outcome {
            o0,
            o1,
            o1_dup,
            o4_gap,
            o0_ooo,
            p0_src_ip,
            p0_src_port,
            p0_seq,
            p0_body_len,
            p4_seq,
            p4_timestamp_us,
            bad_fmt_rejected,
            bad_crc_rejected,
            stream_count,
            stream_state,
            snap_count,
            snap_first,
            stream_loss_permille,
            stats,
            stats_loss_permille,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "UdpTelemetryReceiver steady-state paths must allocate nothing"
    );
    assert_eq!(out.o0, TelemetrySeqOrder::Initial);
    assert_eq!(out.o1, TelemetrySeqOrder::InOrder);
    assert_eq!(out.o1_dup, TelemetrySeqOrder::Duplicate);
    assert_eq!(out.o4_gap, TelemetrySeqOrder::Gap { missed: 2 });
    assert_eq!(out.o0_ooo, TelemetrySeqOrder::OutOfOrder);
    assert_eq!(out.p0_src_ip, src_ip);
    assert_eq!(out.p0_src_port, src_port);
    assert_eq!(out.p0_seq, 0);
    assert_eq!(out.p0_body_len, b"sample-0".len());
    assert_eq!(out.p4_seq, 4);
    assert_eq!(out.p4_timestamp_us, 50_000);
    assert!(out.bad_fmt_rejected);
    assert!(out.bad_crc_rejected);
    assert_eq!(out.stream_count, 1);
    assert_eq!(out.snap_count, 1);
    assert_eq!(out.snap_first, out.stream_state);
    assert_eq!(
        out.stream_state,
        TelemetryStreamState {
            src_ip,
            stream_id: 3,
            last_seq: 4,
            last_timestamp_us: 50_000,
            received: 3,
            lost_packets: 2,
            duplicates: 1,
            out_of_order: 1,
        }
    );
    assert_eq!(out.stream_loss_permille, 400);
    assert_eq!(out.stats_loss_permille, 400);

    let expected_rx_bytes =
        (b"sample-0".len() * 2 + b"sample-1-longer".len() * 2 + b"s4".len()) as u64;
    assert_eq!(
        out.stats,
        TelemetryRxStats {
            received: 3,
            lost_packets: 2,
            duplicates: 1,
            out_of_order: 1,
            rejected_crc: 1,
            rejected_format: 1,
            dropped_stream_table_full: 0,
            rx_bytes: expected_rx_bytes,
            last_body_len: b"sample-0".len() as u16,
            max_body_len: b"sample-1-longer".len() as u16,
        }
    );
}

#[test]
fn steady_state_net_stack_diagnostics_allocates_nothing() {
    struct Outcome {
        diag: NetStackDiagnostics,
        total_errors: u32,
        health_permille: u16,
        device_health: DeviceHealth,
    }

    let mac_a = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x31]);
    let mac_b = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x32]);
    let ip_a = Ipv4Addr::new(10, 42, 15, 1);
    let ip_b = Ipv4Addr::new(10, 42, 15, 2);

    let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
    let mut mdns_buf = [0u8; 512];
    let mut mdns_reply = [0u8; 512];
    let mut sntp_req = [0u8; SNTP_FRAME_LEN];
    let mut sntp_reply = [0u8; SNTP_FRAME_LEN];
    let mut t_buf0 = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
    let mut t_buf2 = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
    let mut t_scratch = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
    let mut syslog_buf = [0u8; SYSLOG_MAX_FRAME_LEN];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        reg.register(
            DeviceDescriptor::new("eth0", DeviceClass::NetworkPhy, "ip101").with_bus_label("rmii0"),
        )?;

        let mut link = LinkFlapStats::new();
        link.record_state(true, 100);
        link.record_state(false, 200);
        link.record_state(true, 300);
        link.record_tx(128);
        link.record_rx(64);
        link.record_rx_error();

        let mut arp: ArpNeighborCache<4> = ArpNeighborCache::with_ttl_ms(10_000);
        let _ = arp.upsert(ip_b, mac_b, 300, false);

        let cfg_a =
            MdnsServiceConfig::new("node-a", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED).with_ttl(60);
        let cfg_b = MdnsServiceConfig::new("node-b", "_http._tcp", 8080, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut node_a = LanDiscoveryService::<4>::new(mac_a, cfg_a);
        let mut node_b = LanDiscoveryService::<4>::new(mac_b, cfg_b);
        node_a.on_ipv4_ready(ip_a, 300);
        node_b.on_ipv4_ready(ip_b, 300);
        let Some((DiscoveryTxKind::Announcement, mdns_len)) = node_b.poll_tx(300, &mut mdns_buf)
        else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let _ = node_a.handle_ethernet_frame(&mdns_buf[..mdns_len], 300, &mut mdns_reply);

        let mut sntp = SntpClockClient::new();
        let mut responder = StaticLinkResponder::new(mac_b, ip_b).with_sntp(2, *b"LOCL");
        let t1 = 1_764_315_142_000_000u64;
        let req_len =
            sntp.build_sntp_request_frame(mac_a, mac_b, ip_a, ip_b, t1, 1_000, &mut sntp_req)?;
        let ResponderAction::Reply(reply_len) =
            responder.handle_ethernet_frame(&sntp_req[..req_len], t1 + 1_200, &mut sntp_reply)
        else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let _ = sntp
            .ingest_ethernet_frame(&sntp_reply[..reply_len], t1 + 400, 1_400)
            .ok_or(Status::INVALID_ARGUMENT)?;

        let mut telem_tx = UdpTelemetryEmitter::new(mac_a, mac_b, ip_a, ip_b, 49_200, 5_900)
            .with_seq(2)
            .with_rate_limiter(TelemetryRateLimiter::new(2, 100));
        let mut telem_rx: UdpTelemetryReceiver<4> =
            UdpTelemetryReceiver::new(5_900).with_local_ip(ip_b);
        let n0 = telem_tx.emit(10_000, b"a", 100, &mut t_buf0)?;
        let _ = telem_tx.emit(20_000, b"drop-1", 100, &mut t_scratch)?;
        let _ = telem_tx.emit(25_000, b"busy", 100, &mut t_scratch);
        let n2 = telem_tx.emit(30_000, b"c", 200, &mut t_buf2)?;
        let _ = telem_rx
            .ingest_ethernet_frame(&t_buf0[..n0])
            .ok_or(Status::INVALID_ARGUMENT)?;
        let _ = telem_rx
            .ingest_ethernet_frame(&t_buf2[..n2])
            .ok_or(Status::INVALID_ARGUMENT)?;

        let mut syslog = UdpSyslogEmitter::new(mac_a, mac_b, ip_a, ip_b, "node-a", "net")
            .with_rate_limiter(SyslogRateLimiter::new(1, 250));
        let _ = syslog
            .emit(SyslogSeverity::Informational, "ready", 100, &mut syslog_buf)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let _ = syslog.emit(
            SyslogSeverity::Warning,
            "rate-limited",
            100,
            &mut syslog_buf,
        );

        let mut diag = NetStackDiagnostics::zero().with_link(link);
        diag.capture_arp(&arp, 350);
        diag.capture_discovery(&node_a, 350);
        diag.capture_sntp(&sntp);
        diag.capture_telemetry_tx(&telem_tx);
        diag.capture_telemetry_rx(&telem_rx);
        diag.capture_syslog(&syslog);

        let total_errors = diag.total_error_events();
        let health_permille = diag.link_health_permille();
        let device_health = diag.device_health();
        diag.sync_to_registry("eth0", &mut reg)?;

        Ok(Outcome {
            diag,
            total_errors,
            health_permille,
            device_health,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "NetStackDiagnostics steady-state paths must allocate nothing"
    );
    assert!(out.diag.link.link_up);
    assert_eq!(out.diag.link.up_transitions, 2);
    assert_eq!(out.diag.link.down_transitions, 1);
    assert_eq!(out.diag.arp_neighbors, 1);
    assert_eq!(out.diag.discovery_peers, 1);
    assert_eq!(out.diag.sntp.sent, 1);
    assert_eq!(out.diag.sntp.received, 1);
    assert_eq!(out.diag.telemetry_tx.emitted, 3);
    assert_eq!(out.diag.telemetry_tx.rate_limited, 1);
    assert_eq!(out.diag.telemetry_rx.received, 2);
    assert_eq!(out.diag.telemetry_rx.lost_packets, 1);
    assert_eq!(out.diag.syslog.emitted, 1);
    assert_eq!(out.diag.syslog.rate_limited, 1);
    assert_eq!(out.total_errors, 4);
    assert_eq!(out.health_permille, 764);
    assert!(out.health_permille <= NET_HEALTH_MAX_PERMILLE);
    assert!(out.health_permille >= NET_HEALTH_DEGRADED_THRESHOLD_PERMILLE);
    assert_eq!(out.device_health, DeviceHealth::Healthy);

    let entry = reg.get("eth0").unwrap();
    assert_eq!(entry.health(), DeviceHealth::Healthy);
    assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
    assert_eq!(entry.metric(MetricKey::ErrorCount), Some(4));
    assert_eq!(entry.metric(METRIC_LINK_HEALTH_PERMILLE), Some(764));
    assert_eq!(entry.metric(METRIC_LINK_FLAPS), Some(3));
    assert_eq!(entry.metric(METRIC_ARP_NEIGHBORS), Some(1));
    assert_eq!(entry.metric(METRIC_DISCOVERY_PEERS), Some(1));
}

#[test]
fn steady_state_dns_a_query_client_allocates_nothing() {
    struct Outcome {
        standalone_len: usize,
        query_len: usize,
        record: DnsARecord,
        nxdomain_none: bool,
        loop_rejected: bool,
        expired: bool,
        stats: DnsClientStats,
    }

    let client_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x51]);
    let dns_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x53]);
    let client_ip = Ipv4Addr::new(10, 42, 20, 1);
    let dns_ip = Ipv4Addr::new(10, 42, 20, 53);
    let resolved_ip = Ipv4Addr::new(198, 51, 100, 25);

    // Pre-build a valid RFC 1035 DNS reply for `api.example.com` containing a compressed CNAME
    // (`0xC00C`) followed by a compressed IN A record.
    let mut a_reply_pkt = [0u8; 128];
    a_reply_pkt[0..2].copy_from_slice(&0x4242u16.to_be_bytes());
    a_reply_pkt[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
    a_reply_pkt[4..6].copy_from_slice(&1u16.to_be_bytes());
    a_reply_pkt[6..8].copy_from_slice(&2u16.to_be_bytes());
    let mut pos = DNS_HEADER_LEN;
    a_reply_pkt[pos] = 3;
    a_reply_pkt[pos + 1..pos + 4].copy_from_slice(b"api");
    pos += 4;
    let domain_off = pos; // 16
    a_reply_pkt[pos] = 7;
    a_reply_pkt[pos + 1..pos + 8].copy_from_slice(b"example");
    pos += 8;
    a_reply_pkt[pos] = 3;
    a_reply_pkt[pos + 1..pos + 4].copy_from_slice(b"com");
    pos += 4;
    a_reply_pkt[pos] = 0;
    pos += 1;
    a_reply_pkt[pos..pos + 2].copy_from_slice(&DNS_TYPE_A.to_be_bytes());
    a_reply_pkt[pos + 2..pos + 4].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());
    pos += 4;
    // Answer 1: CNAME 0xC00C -> edge.example.com
    a_reply_pkt[pos] = 0xC0;
    a_reply_pkt[pos + 1] = 0x0C;
    pos += 2;
    a_reply_pkt[pos..pos + 2].copy_from_slice(&5u16.to_be_bytes());
    a_reply_pkt[pos + 2..pos + 4].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());
    a_reply_pkt[pos + 4..pos + 8].copy_from_slice(&60u32.to_be_bytes());
    a_reply_pkt[pos + 8..pos + 10].copy_from_slice(&7u16.to_be_bytes());
    pos += 10;
    let cname_off = pos;
    a_reply_pkt[pos] = 4;
    a_reply_pkt[pos + 1..pos + 5].copy_from_slice(b"edge");
    pos += 5;
    a_reply_pkt[pos] = 0xC0;
    a_reply_pkt[pos + 1] = domain_off as u8;
    pos += 2;
    // Answer 2: IN A -> resolved_ip, TTL 300
    a_reply_pkt[pos] = 0xC0;
    a_reply_pkt[pos + 1] = cname_off as u8;
    pos += 2;
    a_reply_pkt[pos..pos + 2].copy_from_slice(&DNS_TYPE_A.to_be_bytes());
    a_reply_pkt[pos + 2..pos + 4].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());
    a_reply_pkt[pos + 4..pos + 8].copy_from_slice(&300u32.to_be_bytes());
    a_reply_pkt[pos + 8..pos + 10].copy_from_slice(&4u16.to_be_bytes());
    pos += 10;
    a_reply_pkt[pos..pos + 4].copy_from_slice(&resolved_ip.octets());
    let a_reply_pkt_len = pos + 4;

    let reply_params = UdpFrameParams::new(
        dns_mac,
        client_mac,
        dns_ip,
        client_ip,
        DNS_UDP_PORT,
        DEFAULT_DNS_CLIENT_PORT,
    );
    let mut a_reply_frame = [0u8; 256];
    let a_reply_frame_len = build_eth_ipv4_udp(
        &reply_params,
        &a_reply_pkt[..a_reply_pkt_len],
        &mut a_reply_frame,
    )
    .unwrap();

    // Malformed self-looping compression pointer reply (`0xC00C` at offset 12).
    let mut loop_pkt = [0u8; 20];
    loop_pkt[0..2].copy_from_slice(&0x4242u16.to_be_bytes());
    loop_pkt[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
    loop_pkt[4..6].copy_from_slice(&1u16.to_be_bytes());
    loop_pkt[12] = 0xC0;
    loop_pkt[13] = 0x0C;
    let mut loop_frame = [0u8; 128];
    let loop_frame_len = build_eth_ipv4_udp(&reply_params, &loop_pkt, &mut loop_frame).unwrap();

    // Valid NXDOMAIN reply (`RCODE = 3`, `QDCOUNT = 0`, `ANCOUNT = 0`) for txid 0x4243.
    let mut nx_pkt = [0u8; DNS_HEADER_LEN];
    nx_pkt[0..2].copy_from_slice(&0x4243u16.to_be_bytes());
    nx_pkt[2..4].copy_from_slice(&0x8183u16.to_be_bytes());
    let mut nx_frame = [0u8; 128];
    let nx_frame_len = build_eth_ipv4_udp(&reply_params, &nx_pkt, &mut nx_frame).unwrap();

    let mut standalone_buf = [0u8; DNS_MAX_QUERY_FRAME_LEN];
    let mut query_buf = [0u8; DNS_MAX_QUERY_FRAME_LEN];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let standalone_len = build_a_query_frame(
            client_mac,
            dns_mac,
            client_ip,
            dns_ip,
            "api.example.com",
            0x4241,
            &mut standalone_buf,
        )?;
        let parsed_standalone = parse_eth_ipv4_udp(&standalone_buf[..standalone_len])?;
        if parsed_standalone.udp.src_port != DEFAULT_DNS_CLIENT_PORT
            || parsed_standalone.udp.dst_port != DNS_UDP_PORT
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        let mut client = DnsAQueryClient::new();
        let query_len = client.start_query_frame(
            client_mac,
            dns_mac,
            client_ip,
            dns_ip,
            "api.example.com",
            0x4242,
            1_000,
            &mut query_buf,
        )?;
        let loop_rejected = client
            .ingest_ethernet_frame(&loop_frame[..loop_frame_len])
            .is_none();
        let record = client
            .ingest_ethernet_frame(&a_reply_frame[..a_reply_frame_len])
            .ok_or(Status::INVALID_ARGUMENT)?;

        let _ = client.start_query_frame(
            client_mac,
            dns_mac,
            client_ip,
            dns_ip,
            "missing.example.com",
            0x4243,
            2_000,
            &mut query_buf,
        )?;
        let nxdomain_none = client
            .ingest_ethernet_frame(&nx_frame[..nx_frame_len])
            .is_none();

        let _ = client.start_query_frame(
            client_mac,
            dns_mac,
            client_ip,
            dns_ip,
            "slow.example.com",
            0x4244,
            u32::MAX - 100,
            &mut query_buf,
        )?;
        let expired = client.expire_timeout(2_899, DEFAULT_DNS_TIMEOUT_MS);

        Ok(Outcome {
            standalone_len,
            query_len,
            record,
            nxdomain_none,
            loop_rejected,
            expired,
            stats: client.stats(),
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "DnsAQueryClient steady-state paths must allocate nothing"
    );
    assert_eq!(out.standalone_len, out.query_len);
    assert!(out.loop_rejected);
    assert!(out.nxdomain_none);
    assert!(out.expired);
    assert_eq!(
        out.record,
        DnsARecord {
            txid: 0x4242,
            server_ip: dns_ip,
            addr: resolved_ip,
            ttl_secs: 300,
            rcode: 0,
        }
    );
    assert_eq!(
        out.stats,
        DnsClientStats {
            sent: 3,
            resolved: 1,
            nxdomain_or_error: 1,
            timed_out: 1,
            rejected: 1,
            last_ttl_secs: 300,
            max_ttl_secs: 300,
        }
    );
}

#[test]
fn steady_state_dns_cache_and_client_allocate_nothing() {
    struct Outcome {
        record: DnsARecord,
        hit_ip: Option<Ipv4Addr>,
        evicted_ip: Option<Ipv4Addr>,
        peek_entry: DnsCacheEntry,
        pruned: usize,
        live_after_prune: usize,
        cache_stats: DnsCacheStats,
    }

    let client_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x61]);
    let dns_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x63]);
    let client_ip = Ipv4Addr::new(10, 42, 21, 1);
    let dns_ip = Ipv4Addr::new(10, 42, 21, 53);
    let resolved_ip = Ipv4Addr::new(198, 51, 100, 51);
    let ip_b = Ipv4Addr::new(198, 51, 100, 52);
    let ip_c = Ipv4Addr::new(198, 51, 100, 53);

    // Pre-build a valid RFC 1035 DNS reply for txid 0x5151 with an IN A record (TTL = 30 s).
    let mut reply_pkt = [0u8; 64];
    reply_pkt[0..2].copy_from_slice(&0x5151u16.to_be_bytes());
    reply_pkt[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
    reply_pkt[4..6].copy_from_slice(&1u16.to_be_bytes());
    reply_pkt[6..8].copy_from_slice(&1u16.to_be_bytes());
    let mut pos = DNS_HEADER_LEN;
    reply_pkt[pos] = 3;
    reply_pkt[pos + 1..pos + 4].copy_from_slice(b"api");
    pos += 4;
    reply_pkt[pos] = 7;
    reply_pkt[pos + 1..pos + 8].copy_from_slice(b"example");
    pos += 8;
    reply_pkt[pos] = 3;
    reply_pkt[pos + 1..pos + 4].copy_from_slice(b"com");
    pos += 4;
    reply_pkt[pos] = 0;
    pos += 1;
    reply_pkt[pos..pos + 2].copy_from_slice(&DNS_TYPE_A.to_be_bytes());
    reply_pkt[pos + 2..pos + 4].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());
    pos += 4;
    reply_pkt[pos] = 0xC0;
    reply_pkt[pos + 1] = 0x0C;
    pos += 2;
    reply_pkt[pos..pos + 2].copy_from_slice(&DNS_TYPE_A.to_be_bytes());
    reply_pkt[pos + 2..pos + 4].copy_from_slice(&DNS_CLASS_IN.to_be_bytes());
    reply_pkt[pos + 4..pos + 8].copy_from_slice(&30u32.to_be_bytes());
    reply_pkt[pos + 8..pos + 10].copy_from_slice(&4u16.to_be_bytes());
    pos += 10;
    reply_pkt[pos..pos + 4].copy_from_slice(&resolved_ip.octets());
    let reply_pkt_len = pos + 4;

    let reply_params = UdpFrameParams::new(
        dns_mac,
        client_mac,
        dns_ip,
        client_ip,
        DNS_UDP_PORT,
        DEFAULT_DNS_CLIENT_PORT,
    );
    let mut reply_frame = [0u8; 256];
    let reply_frame_len =
        build_eth_ipv4_udp(&reply_params, &reply_pkt[..reply_pkt_len], &mut reply_frame).unwrap();

    let mut query_buf = [0u8; DNS_MAX_QUERY_FRAME_LEN];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let mut client = DnsAQueryClient::new();
        let mut cache: DnsCache<2> = DnsCache::new();

        let _ = client.start_query_frame(
            client_mac,
            dns_mac,
            client_ip,
            dns_ip,
            "Api.Example.COM.",
            0x5151,
            1_000,
            &mut query_buf,
        )?;
        if client.pending_hostname() != Some("api.example.com") {
            return Err(Status::INVALID_ARGUMENT);
        }

        let record = client
            .ingest_ethernet_frame_into_cache(&reply_frame[..reply_frame_len], 1_050, &mut cache)
            .ok_or(Status::INVALID_ARGUMENT)?;

        let hit_ip = cache.lookup("API.example.com", 1_500);
        if !cache.insert("node-b.local.", ip_b, 60, 1_200) {
            return Err(Status::INVALID_ARGUMENT);
        }
        // Cache is full (2 slots): api.example.com was touched at 1_500, node-b.local at 1_200,
        // so inserting node-c.local at 2_000 evicts node-b.local via LRU.
        if !cache.insert("node-c.local", ip_c, 10, 2_000) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let evicted_ip = cache.lookup("node-b.local", 2_100);
        let peek_entry = *cache
            .peek("api.example.com", 2_100)
            .ok_or(Status::INVALID_ARGUMENT)?;

        // At 12_000: node-c.local (10 s TTL from 2_000) has expired while api.example.com lives.
        let pruned = cache.prune(12_000);
        let live_after_prune = cache.len(12_000);

        Ok(Outcome {
            record,
            hit_ip,
            evicted_ip,
            peek_entry,
            pruned,
            live_after_prune,
            cache_stats: cache.stats(),
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "DnsCache and DnsAQueryClient::ingest_ethernet_frame_into_cache must allocate nothing"
    );

    let default_cap = DEFAULT_DNS_CACHE_MAX_ENTRIES;
    let max_host = DNS_CACHE_MAX_HOST_LEN;
    let max_ttl = DNS_CACHE_MAX_TTL_SECS;
    assert_eq!(default_cap, 8);
    assert_eq!(max_host, 128);
    assert_eq!(max_ttl, 86_400);
    assert_ne!(out.peek_entry, DnsCacheEntry::EMPTY);

    assert_eq!(out.record.addr, resolved_ip);
    assert_eq!(out.record.ttl_secs, 30);
    assert_eq!(out.hit_ip, Some(resolved_ip));
    assert_eq!(out.evicted_ip, None);
    assert_eq!(out.peek_entry.host(), "api.example.com");
    assert_eq!(out.peek_entry.ip(), resolved_ip);
    assert_eq!(out.peek_entry.remaining_ttl_ms(2_100), 28_950);
    assert_eq!(out.pruned, 1);
    assert_eq!(out.live_after_prune, 1);
    assert_eq!(
        out.cache_stats,
        DnsCacheStats {
            hits: 1,
            misses: 1,
            inserts: 3,
            updates: 0,
            evictions: 1,
            expirations: 1,
            rejected: 0,
        }
    );
}

#[test]
fn steady_state_lan_service_stack_allocates_nothing() {
    struct Outcome {
        discover_len: usize,
        ann_len: usize,
        browse_len: usize,
        arp_action: LanStackAction,
        peer_action: LanStackAction,
        icmp_action: LanStackAction,
        udp_action: LanStackAction,
        arp_mac: Option<MacAddr>,
        peer_ip: Option<Ipv4Addr>,
        diag: NetStackDiagnostics,
        synced: bool,
        goodbye_len: usize,
    }

    let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x71]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x71]);
    let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x72]);
    let server_ip = Ipv4Addr::new(192, 168, 60, 1);
    let offered_ip = Ipv4Addr::new(192, 168, 60, 42);
    let peer_ip = Ipv4Addr::new(192, 168, 60, 77);
    let subnet_mask = Ipv4Addr::new(255, 255, 255, 0);
    let bcast_ip = Ipv4Addr::new(255, 255, 255, 255);
    let mcast_mac = multicast_mac_for_ipv4(MDNS_MULTICAST_IPV4).unwrap();

    let server_cfg =
        Dhcpv4OfferConfig::new(server_ip, offered_ip, subnet_mask, Some(server_ip), 3_600);

    // Pre-build incoming ARP request frame from peer_ip targeting offered_ip.
    let arp_req = ArpPacket {
        opcode: ArpOpcode::Request,
        sender_mac: peer_mac,
        sender_ip: peer_ip,
        target_mac: MacAddr::ZERO,
        target_ip: offered_ip,
    };
    let mut arp_frame = [0u8; 64];
    let arp_in_len =
        build_eth_arp_frame(peer_mac, MacAddr::BROADCAST, &arp_req, &mut arp_frame).unwrap();

    // Pre-build incoming mDNS peer announcement frame for "node-b".
    let peer_mdns_cfg = MdnsServiceConfig::new("node-b", "_http._tcp", 8080, peer_ip)
        .with_txt(&["role=hub"])
        .with_ttl(60);
    let mut peer_dns = [0u8; 256];
    let peer_dns_len = build_mdns_announcement(&peer_mdns_cfg, &mut peer_dns).unwrap();
    let peer_mdns_params = UdpFrameParams::new(
        peer_mac,
        mcast_mac,
        peer_ip,
        MDNS_MULTICAST_IPV4,
        MDNS_PORT,
        MDNS_PORT,
    );
    let mut peer_frame = [0u8; 320];
    let peer_in_len = build_eth_ipv4_udp(
        &peer_mdns_params,
        &peer_dns[..peer_dns_len],
        &mut peer_frame,
    )
    .unwrap();

    // Pre-build incoming ICMPv4 Echo Request frame.
    let mut icmp_req = [0u8; 32];
    let icmp_req_len = ICMPV4_HEADER_LEN + 4;
    icmp_req[0] = ICMPV4_TYPE_ECHO_REQUEST;
    icmp_req[4..6].copy_from_slice(&0x2468u16.to_be_bytes());
    icmp_req[6..8].copy_from_slice(&0x0001u16.to_be_bytes());
    icmp_req[ICMPV4_HEADER_LEN..icmp_req_len].copy_from_slice(b"ping");
    let icmp_csum = internet_checksum(&icmp_req[..icmp_req_len]).to_be_bytes();
    icmp_req[2] = icmp_csum[0];
    icmp_req[3] = icmp_csum[1];
    let mut icmp_frame = [0u8; 128];
    let icmp_in_len = build_eth_ipv4_packet(
        peer_mac,
        dev_mac,
        peer_ip,
        offered_ip,
        IP_PROTO_ICMPV4,
        IPV4_DEFAULT_TTL,
        0x0011,
        &icmp_req[..icmp_req_len],
        &mut icmp_frame,
    )
    .unwrap();

    // Pre-build incoming application UDP datagram frame (port 5800).
    let app_params = UdpFrameParams::new(peer_mac, dev_mac, peer_ip, offered_ip, 41_000, 5_800);
    let mut app_frame = [0u8; 128];
    let app_in_len = build_eth_ipv4_udp(&app_params, b"app-msg", &mut app_frame).unwrap();

    let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
    reg.register(
        DeviceDescriptor::new("eth0", DeviceClass::NetworkPhy, "rmii-phy").with_bus_label("rmii0"),
    )
    .unwrap();

    let mut tx_buf = [0u8; 512];
    let mut server_buf = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];
    let server_udp_params = UdpFrameParams::new(
        server_mac,
        MacAddr::BROADCAST,
        server_ip,
        bcast_ip,
        DHCPV4_SERVER_PORT,
        DHCPV4_CLIENT_PORT,
    );

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let svc = MdnsServiceConfig::new("node-a", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_txt(&["role=sensor"])
            .with_ttl(60);
        let mut stack: LanServiceStack<'_, 4, 8> =
            LanServiceStack::new(dev_mac, svc).with_arp_ttl_ms(10_000);

        let discover_len = stack.on_link_change(true, 1_000, &mut tx_buf)?;
        let discover_parsed = parse_eth_ipv4_udp(&tx_buf[..discover_len])?;
        let offer_info =
            handle_dhcpv4_request(&server_cfg, discover_parsed.payload, &mut dhcp_reply)?;
        let offer_len = build_eth_ipv4_udp(
            &server_udp_params,
            &dhcp_reply[..offer_info.reply_len],
            &mut server_buf,
        )?;
        let LanStackAction::SendFrame(req_len) =
            stack.handle_ethernet_frame(&server_buf[..offer_len], 1_020, 0, &mut tx_buf)
        else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let req_parsed = parse_eth_ipv4_udp(&tx_buf[..req_len])?;
        let ack_info = handle_dhcpv4_request(&server_cfg, req_parsed.payload, &mut dhcp_reply)?;
        let ack_len = build_eth_ipv4_udp(
            &server_udp_params,
            &dhcp_reply[..ack_info.reply_len],
            &mut server_buf,
        )?;
        if stack.handle_ethernet_frame(&server_buf[..ack_len], 1_030, 0, &mut tx_buf)
            != LanStackAction::None
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        let ann_len = stack
            .poll_tx(1_030, &mut tx_buf)?
            .ok_or(Status::INVALID_ARGUMENT)?;
        let browse_len = stack
            .poll_tx(1_030, &mut tx_buf)?
            .ok_or(Status::INVALID_ARGUMENT)?;

        let arp_action =
            stack.handle_ethernet_frame(&arp_frame[..arp_in_len], 1_100, 0, &mut tx_buf);
        let peer_action =
            stack.handle_ethernet_frame(&peer_frame[..peer_in_len], 1_110, 0, &mut tx_buf);
        let icmp_action =
            stack.handle_ethernet_frame(&icmp_frame[..icmp_in_len], 1_120, 0, &mut tx_buf);
        let udp_action =
            stack.handle_ethernet_frame(&app_frame[..app_in_len], 1_130, 0, &mut tx_buf);

        let arp_mac = stack.lookup_arp(peer_ip, 1_140);
        let peer_ip_found = stack.lookup_peer("node-b", 1_140).map(|p| p.ipv4);
        let diag = stack.diagnostics(1_150);
        let synced = stack.sync_to_registry("eth0", 1_150, &mut reg);
        let goodbye_len = stack.on_link_change(false, 2_000, &mut tx_buf)?;

        Ok(Outcome {
            discover_len,
            ann_len,
            browse_len,
            arp_action,
            peer_action,
            icmp_action,
            udp_action,
            arp_mac,
            peer_ip: peer_ip_found,
            diag,
            synced,
            goodbye_len,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "LanServiceStack steady-state paths must allocate nothing"
    );

    let default_peers = DEFAULT_LAN_STACK_MAX_PEERS;
    assert_eq!(default_peers, 8);
    assert_eq!(
        out.discover_len,
        ETH_IPV4_UDP_HEADER_LEN + DHCPV4_MIN_REPLY_LEN
    );
    assert!(out.ann_len > ETH_IPV4_UDP_HEADER_LEN);
    assert!(out.browse_len > ETH_IPV4_UDP_HEADER_LEN);
    assert_eq!(
        out.arp_action,
        LanStackAction::SendFrame(ETHERNET_HEADER_LEN + ARP_PACKET_LEN)
    );
    assert_eq!(out.peer_action, LanStackAction::None);
    assert_eq!(
        out.icmp_action,
        LanStackAction::SendFrame(ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + icmp_req_len)
    );
    assert_eq!(
        out.udp_action,
        LanStackAction::ForwardUdp {
            src_ip: peer_ip,
            src_port: 41_000,
            dst_port: 5_800,
            payload_offset: ETH_IPV4_UDP_HEADER_LEN,
            payload_len: 7,
        }
    );
    assert_eq!(out.arp_mac, Some(peer_mac));
    assert_eq!(out.peer_ip, Some(peer_ip));
    assert!(out.synced);
    assert!(out.goodbye_len > ETH_IPV4_UDP_HEADER_LEN);
    assert_eq!(out.diag.arp_neighbors, 1);
    assert_eq!(out.diag.discovery_peers, 1);
    assert_eq!(out.diag.link_health_permille(), NET_HEALTH_MAX_PERMILLE);
    assert_eq!(out.diag.device_health(), DeviceHealth::Healthy);

    let entry = reg.get("eth0").unwrap();
    assert_eq!(entry.health(), DeviceHealth::Healthy);
    assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
    assert_eq!(entry.metric(METRIC_LINK_HEALTH_PERMILLE), Some(1_000));
    assert_eq!(entry.metric(METRIC_LINK_FLAPS), Some(1));
    assert_eq!(entry.metric(METRIC_ARP_NEIGHBORS), Some(1));
    assert_eq!(entry.metric(METRIC_DISCOVERY_PEERS), Some(1));
}

#[test]
fn steady_state_net_acl_filter_allocates_nothing() {
    struct Outcome {
        arp: AclDecision,
        udp_allow: AclDecision,
        tcp_allow: AclDecision,
        icmp_allow: AclDecision,
        pub_deny_ip: AclDecision,
        rule_deny_ip: AclDecision,
        rule_allow_pub: AclDecision,
        deny_port: AclDecision,
        malformed_short: AclDecision,
        malformed_frag: AclDecision,
        stats: AclStats,
        predicates_ok: bool,
    }

    let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
    let dev_ip = Ipv4Addr::new(192, 168, 10, 1);
    let lan_ip = Ipv4Addr::new(192, 168, 10, 20);
    let blocked_lan_ip = Ipv4Addr::new(192, 168, 10, 99);
    let pub_ip = Ipv4Addr::new(8, 8, 8, 8);
    let allow_pub_ip = Ipv4Addr::new(203, 0, 113, 10);

    // 1. Ethernet ARP frame.
    let arp_req = ArpPacket {
        opcode: ArpOpcode::Request,
        sender_mac: peer_mac,
        sender_ip: lan_ip,
        target_mac: MacAddr::ZERO,
        target_ip: dev_ip,
    };
    let mut arp_frame = [0u8; 64];
    let arp_len =
        build_eth_arp_frame(peer_mac, MacAddr::BROADCAST, &arp_req, &mut arp_frame).unwrap();

    // 2. Allowed LAN IPv4/UDP frame (port 5800).
    let mut udp_allow_frame = [0u8; 96];
    let udp_allow_len = build_eth_ipv4_udp(
        &UdpFrameParams::new(peer_mac, dev_mac, lan_ip, dev_ip, 41_000, 5_800),
        b"telem",
        &mut udp_allow_frame,
    )
    .unwrap();

    // 3. Allowed LAN IPv4/TCP frame (port 80).
    let mut tcp_seg = [0u8; TCP_MIN_HEADER_LEN + 4];
    tcp_seg[0..2].copy_from_slice(&50_000u16.to_be_bytes());
    tcp_seg[2..4].copy_from_slice(&80u16.to_be_bytes());
    tcp_seg[12] = 0x50;
    tcp_seg[13] = 0x02;
    tcp_seg[TCP_MIN_HEADER_LEN..].copy_from_slice(b"http");
    let mut tcp_allow_frame = [0u8; 96];
    let tcp_allow_len = build_eth_ipv4_packet(
        peer_mac,
        dev_mac,
        lan_ip,
        dev_ip,
        IP_PROTO_TCP,
        IPV4_DEFAULT_TTL,
        0x0010,
        &tcp_seg,
        &mut tcp_allow_frame,
    )
    .unwrap();

    // 4. Allowed LAN IPv4/ICMPv4 Echo Request frame.
    let mut icmp_req = [0u8; ICMPV4_HEADER_LEN + 4];
    icmp_req[0] = ICMPV4_TYPE_ECHO_REQUEST;
    icmp_req[4..6].copy_from_slice(&0x1234u16.to_be_bytes());
    icmp_req[6..8].copy_from_slice(&0x0001u16.to_be_bytes());
    icmp_req[ICMPV4_HEADER_LEN..].copy_from_slice(b"ping");
    let icmp_csum = internet_checksum(&icmp_req).to_be_bytes();
    icmp_req[2] = icmp_csum[0];
    icmp_req[3] = icmp_csum[1];
    let mut icmp_frame = [0u8; 96];
    let icmp_len = build_eth_ipv4_packet(
        peer_mac,
        dev_mac,
        lan_ip,
        dev_ip,
        IP_PROTO_ICMPV4,
        IPV4_DEFAULT_TTL,
        0x0011,
        &icmp_req,
        &mut icmp_frame,
    )
    .unwrap();

    // 5. Public IP UDP frame to allowed port (denied by private-LAN gate).
    let mut pub_deny_frame = [0u8; 96];
    let pub_deny_len = build_eth_ipv4_udp(
        &UdpFrameParams::new(peer_mac, dev_mac, pub_ip, dev_ip, 41_001, 5_800),
        b"ext",
        &mut pub_deny_frame,
    )
    .unwrap();

    // 6. Explicitly denied LAN host frame.
    let mut rule_deny_frame = [0u8; 96];
    let rule_deny_len = build_eth_ipv4_udp(
        &UdpFrameParams::new(peer_mac, dev_mac, blocked_lan_ip, dev_ip, 41_002, 5_800),
        b"blk",
        &mut rule_deny_frame,
    )
    .unwrap();

    // 7. Explicitly allowed public host UDP frame (port 53).
    let mut rule_allow_frame = [0u8; 96];
    let rule_allow_len = build_eth_ipv4_udp(
        &UdpFrameParams::new(peer_mac, dev_mac, allow_pub_ip, dev_ip, 53, 53),
        b"dns",
        &mut rule_allow_frame,
    )
    .unwrap();

    // 8. LAN UDP frame to unallowed port (denied by port allowlist).
    let mut deny_port_frame = [0u8; 96];
    let deny_port_len = build_eth_ipv4_udp(
        &UdpFrameParams::new(peer_mac, dev_mac, lan_ip, dev_ip, 41_003, 9_999),
        b"badp",
        &mut deny_port_frame,
    )
    .unwrap();

    // 9. Fragmented IPv4 frame with valid checksum (denied as malformed).
    let mut frag_frame = udp_allow_frame;
    frag_frame[ETHERNET_HEADER_LEN + 6..ETHERNET_HEADER_LEN + 8]
        .copy_from_slice(&0x2000u16.to_be_bytes());
    frag_frame[ETHERNET_HEADER_LEN + 10] = 0;
    frag_frame[ETHERNET_HEADER_LEN + 11] = 0;
    let frag_csum = internet_checksum(
        &frag_frame[ETHERNET_HEADER_LEN..ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN],
    )
    .to_be_bytes();
    frag_frame[ETHERNET_HEADER_LEN + 10] = frag_csum[0];
    frag_frame[ETHERNET_HEADER_LEN + 11] = frag_csum[1];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let mut acl: NetAclFilter = NetAclFilter::lan_only().with_default_action(AclAction::Deny);
        acl.allow_udp_port(5_800)?;
        acl.allow_tcp_port(80)?;
        acl.add_rule(AclRule::deny(
            Ipv4Cidr::host(blocked_lan_ip),
            AclProto::Any,
            None,
        ))?;
        acl.add_rule(AclRule::allow(
            Ipv4Cidr::host(allow_pub_ip),
            AclProto::Udp,
            Some(53),
        ))?;

        let arp = acl.evaluate_ethernet_frame(&arp_frame[..arp_len]);
        let udp_allow = acl.evaluate_ethernet_frame(&udp_allow_frame[..udp_allow_len]);
        let tcp_allow = acl.evaluate_ethernet_frame(&tcp_allow_frame[..tcp_allow_len]);
        let icmp_allow = acl.evaluate_ethernet_frame(&icmp_frame[..icmp_len]);
        let pub_deny_ip = acl.evaluate_ethernet_frame(&pub_deny_frame[..pub_deny_len]);
        let rule_deny_ip = acl.evaluate_ethernet_frame(&rule_deny_frame[..rule_deny_len]);
        let rule_allow_pub = acl.evaluate_ethernet_frame(&rule_allow_frame[..rule_allow_len]);
        let deny_port = acl.evaluate_ethernet_frame(&deny_port_frame[..deny_port_len]);
        let malformed_short = acl.evaluate_ethernet_frame(&[0u8; 8]);
        let malformed_frag = acl.evaluate_ethernet_frame(&frag_frame[..udp_allow_len]);
        let stats = acl.stats();

        let predicates_ok = is_rfc1918(lan_ip)
            && is_link_local_ipv4(Ipv4Addr::new(169, 254, 1, 2))
            && is_loopback_ipv4(Ipv4Addr::LOOPBACK)
            && is_private_or_link_local(lan_ip)
            && !is_private_or_link_local(pub_ip);

        Ok(Outcome {
            arp,
            udp_allow,
            tcp_allow,
            icmp_allow,
            pub_deny_ip,
            rule_deny_ip,
            rule_allow_pub,
            deny_port,
            malformed_short,
            malformed_frag,
            stats,
            predicates_ok,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "NetAclFilter steady-state paths must allocate nothing"
    );
    let max_rules = DEFAULT_ACL_MAX_RULES;
    let max_ports = DEFAULT_ACL_MAX_ALLOWED_PORTS;
    assert_eq!(max_rules, 16);
    assert_eq!(max_ports, 16);
    assert!(out.predicates_ok);
    assert_eq!(out.arp, AclDecision::Allow);
    assert_eq!(out.udp_allow, AclDecision::Allow);
    assert_eq!(out.tcp_allow, AclDecision::Allow);
    assert_eq!(out.icmp_allow, AclDecision::Allow);
    assert_eq!(out.pub_deny_ip, AclDecision::DenyIp);
    assert_eq!(out.rule_deny_ip, AclDecision::DenyIp);
    assert_eq!(out.rule_allow_pub, AclDecision::Allow);
    assert_eq!(out.deny_port, AclDecision::DenyPort);
    assert_eq!(out.malformed_short, AclDecision::DenyMalformed);
    assert_eq!(out.malformed_frag, AclDecision::DenyMalformed);
    assert_eq!(out.stats.inspected, 10);
    assert_eq!(out.stats.allowed, 5);
    assert_eq!(out.stats.denied_ip, 2);
    assert_eq!(out.stats.denied_port, 1);
    assert_eq!(out.stats.denied_malformed, 2);
    assert_eq!(out.stats.total_denied(), 5);
}

#[test]
fn steady_state_lan_service_stack_with_acl_allocates_nothing() {
    struct Outcome {
        arp_action: LanStackAction,
        peer_action: LanStackAction,
        icmp_action: LanStackAction,
        udp_allow_action: LanStackAction,
        pub_deny_action: LanStackAction,
        port_deny_action: LanStackAction,
        malformed_deny_action: LanStackAction,
        after_clear_action: LanStackAction,
        arp_mac: Option<MacAddr>,
        peer_ip: Option<Ipv4Addr>,
        has_acl_before: bool,
        has_acl_after: bool,
        acl_stats: AclStats,
        stats_after_clear: AclStats,
    }

    let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x81]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x81]);
    let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x82]);
    let server_ip = Ipv4Addr::new(192, 168, 70, 1);
    let offered_ip = Ipv4Addr::new(192, 168, 70, 42);
    let peer_ip = Ipv4Addr::new(192, 168, 70, 77);
    let pub_ip = Ipv4Addr::new(198, 51, 100, 20);
    let subnet_mask = Ipv4Addr::new(255, 255, 255, 0);
    let bcast_ip = Ipv4Addr::new(255, 255, 255, 255);
    let mcast_mac = multicast_mac_for_ipv4(MDNS_MULTICAST_IPV4).unwrap();

    let server_cfg =
        Dhcpv4OfferConfig::new(server_ip, offered_ip, subnet_mask, Some(server_ip), 3_600);

    // Pre-build incoming ARP request frame.
    let arp_req = ArpPacket {
        opcode: ArpOpcode::Request,
        sender_mac: peer_mac,
        sender_ip: peer_ip,
        target_mac: MacAddr::ZERO,
        target_ip: offered_ip,
    };
    let mut arp_frame = [0u8; 64];
    let arp_in_len =
        build_eth_arp_frame(peer_mac, MacAddr::BROADCAST, &arp_req, &mut arp_frame).unwrap();

    // Pre-build incoming mDNS peer announcement frame.
    let peer_mdns_cfg = MdnsServiceConfig::new("node-b", "_http._tcp", 8080, peer_ip).with_ttl(60);
    let mut peer_dns = [0u8; 256];
    let peer_dns_len = build_mdns_announcement(&peer_mdns_cfg, &mut peer_dns).unwrap();
    let peer_mdns_params = UdpFrameParams::new(
        peer_mac,
        mcast_mac,
        peer_ip,
        MDNS_MULTICAST_IPV4,
        MDNS_PORT,
        MDNS_PORT,
    );
    let mut peer_frame = [0u8; 320];
    let peer_in_len = build_eth_ipv4_udp(
        &peer_mdns_params,
        &peer_dns[..peer_dns_len],
        &mut peer_frame,
    )
    .unwrap();

    // Pre-build incoming LAN ICMPv4 Echo Request frame.
    let mut icmp_req = [0u8; 32];
    let icmp_req_len = ICMPV4_HEADER_LEN + 4;
    icmp_req[0] = ICMPV4_TYPE_ECHO_REQUEST;
    icmp_req[4..6].copy_from_slice(&0x2468u16.to_be_bytes());
    icmp_req[6..8].copy_from_slice(&0x0001u16.to_be_bytes());
    icmp_req[ICMPV4_HEADER_LEN..icmp_req_len].copy_from_slice(b"ping");
    let icmp_csum = internet_checksum(&icmp_req[..icmp_req_len]).to_be_bytes();
    icmp_req[2] = icmp_csum[0];
    icmp_req[3] = icmp_csum[1];
    let mut icmp_frame = [0u8; 128];
    let icmp_in_len = build_eth_ipv4_packet(
        peer_mac,
        dev_mac,
        peer_ip,
        offered_ip,
        IP_PROTO_ICMPV4,
        IPV4_DEFAULT_TTL,
        0x0012,
        &icmp_req[..icmp_req_len],
        &mut icmp_frame,
    )
    .unwrap();

    // Pre-build allowed LAN app UDP frame (port 5800).
    let mut app_allow_frame = [0u8; 128];
    let app_allow_len = build_eth_ipv4_udp(
        &UdpFrameParams::new(peer_mac, dev_mac, peer_ip, offered_ip, 41_000, 5_800),
        b"app-msg",
        &mut app_allow_frame,
    )
    .unwrap();

    // Pre-build denied public-IP UDP frame (port 5800).
    let mut pub_deny_frame = [0u8; 128];
    let pub_deny_len = build_eth_ipv4_udp(
        &UdpFrameParams::new(peer_mac, dev_mac, pub_ip, offered_ip, 41_001, 5_800),
        b"ext-msg",
        &mut pub_deny_frame,
    )
    .unwrap();

    // Pre-build denied LAN blocked-port UDP frame (port 9999).
    let mut port_deny_frame = [0u8; 128];
    let port_deny_len = build_eth_ipv4_udp(
        &UdpFrameParams::new(peer_mac, dev_mac, peer_ip, offered_ip, 41_002, 9_999),
        b"bad-prt",
        &mut port_deny_frame,
    )
    .unwrap();

    let mut tx_buf = [0u8; 512];
    let mut server_buf = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];
    let server_udp_params = UdpFrameParams::new(
        server_mac,
        MacAddr::BROADCAST,
        server_ip,
        bcast_ip,
        DHCPV4_SERVER_PORT,
        DHCPV4_CLIENT_PORT,
    );

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let svc =
            MdnsServiceConfig::new("node-a", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED).with_ttl(60);
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DHCPV4_CLIENT_PORT)?;
        acl.allow_udp_port(MDNS_PORT)?;
        acl.allow_udp_port(5_800)?;

        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(dev_mac, svc)
            .with_arp_ttl_ms(10_000)
            .with_acl(acl);

        let discover_len = stack.on_link_change(true, 1_000, &mut tx_buf)?;
        let discover_parsed = parse_eth_ipv4_udp(&tx_buf[..discover_len])?;
        let offer_info =
            handle_dhcpv4_request(&server_cfg, discover_parsed.payload, &mut dhcp_reply)?;
        let offer_len = build_eth_ipv4_udp(
            &server_udp_params,
            &dhcp_reply[..offer_info.reply_len],
            &mut server_buf,
        )?;
        let LanStackAction::SendFrame(req_len) =
            stack.handle_ethernet_frame(&server_buf[..offer_len], 1_020, 0, &mut tx_buf)
        else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let req_parsed = parse_eth_ipv4_udp(&tx_buf[..req_len])?;
        let ack_info = handle_dhcpv4_request(&server_cfg, req_parsed.payload, &mut dhcp_reply)?;
        let ack_len = build_eth_ipv4_udp(
            &server_udp_params,
            &dhcp_reply[..ack_info.reply_len],
            &mut server_buf,
        )?;
        if stack.handle_ethernet_frame(&server_buf[..ack_len], 1_030, 0, &mut tx_buf)
            != LanStackAction::None
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        let arp_action =
            stack.handle_ethernet_frame(&arp_frame[..arp_in_len], 1_100, 0, &mut tx_buf);
        let peer_action =
            stack.handle_ethernet_frame(&peer_frame[..peer_in_len], 1_110, 0, &mut tx_buf);
        let icmp_action =
            stack.handle_ethernet_frame(&icmp_frame[..icmp_in_len], 1_120, 0, &mut tx_buf);
        let udp_allow_action =
            stack.handle_ethernet_frame(&app_allow_frame[..app_allow_len], 1_130, 0, &mut tx_buf);
        let pub_deny_action =
            stack.handle_ethernet_frame(&pub_deny_frame[..pub_deny_len], 1_140, 0, &mut tx_buf);
        let port_deny_action =
            stack.handle_ethernet_frame(&port_deny_frame[..port_deny_len], 1_150, 0, &mut tx_buf);
        let malformed_deny_action = stack.handle_ethernet_frame(&[0u8; 8], 1_160, 0, &mut tx_buf);

        let arp_mac = stack.lookup_arp(peer_ip, 1_170);
        let peer_ip_found = stack.lookup_peer("node-b", 1_170).map(|p| p.ipv4);
        let has_acl_before = stack.has_acl();
        let acl_stats = stack.acl_stats();

        stack.clear_acl();
        let has_acl_after = stack.has_acl();
        let stats_after_clear = stack.acl_stats();
        let after_clear_action =
            stack.handle_ethernet_frame(&port_deny_frame[..port_deny_len], 1_180, 0, &mut tx_buf);

        Ok(Outcome {
            arp_action,
            peer_action,
            icmp_action,
            udp_allow_action,
            pub_deny_action,
            port_deny_action,
            malformed_deny_action,
            after_clear_action,
            arp_mac,
            peer_ip: peer_ip_found,
            has_acl_before,
            has_acl_after,
            acl_stats,
            stats_after_clear,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "LanServiceStack with active NetAclFilter must allocate nothing"
    );
    assert_eq!(
        out.arp_action,
        LanStackAction::SendFrame(ETHERNET_HEADER_LEN + ARP_PACKET_LEN)
    );
    assert_eq!(out.peer_action, LanStackAction::None);
    assert_eq!(
        out.icmp_action,
        LanStackAction::SendFrame(ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN + icmp_req_len)
    );
    assert_eq!(
        out.udp_allow_action,
        LanStackAction::ForwardUdp {
            src_ip: peer_ip,
            src_port: 41_000,
            dst_port: 5_800,
            payload_offset: ETH_IPV4_UDP_HEADER_LEN,
            payload_len: 7,
        }
    );
    assert_eq!(out.pub_deny_action, LanStackAction::None);
    assert_eq!(out.port_deny_action, LanStackAction::None);
    assert_eq!(out.malformed_deny_action, LanStackAction::None);
    assert_eq!(
        out.after_clear_action,
        LanStackAction::ForwardUdp {
            src_ip: peer_ip,
            src_port: 41_002,
            dst_port: 9_999,
            payload_offset: ETH_IPV4_UDP_HEADER_LEN,
            payload_len: 7,
        }
    );
    assert_eq!(out.arp_mac, Some(peer_mac));
    assert_eq!(out.peer_ip, Some(peer_ip));
    assert!(out.has_acl_before);
    assert!(!out.has_acl_after);
    assert_eq!(
        out.acl_stats,
        AclStats {
            inspected: 9,
            allowed: 6,
            denied_ip: 1,
            denied_port: 1,
            denied_malformed: 1,
        }
    );
    assert_eq!(out.stats_after_clear, AclStats::zero());
}

#[test]
fn steady_state_udp_broadcast_beacon_allocates_nothing() {
    struct Outcome {
        bcast_len: usize,
        mcast_len: usize,
        subnet_len: usize,
        bcast_stats: BeaconTxStats,
        mcast_stats: BeaconTxStats,
        next_due_after_wrap: Option<u32>,
    }

    let src_mac = MacAddr::new([0x02, 0x22, 0x33, 0x44, 0x55, 0x66]);
    let src_ip = Ipv4Addr::new(192, 168, 20, 15);
    let netmask = Ipv4Addr::new(255, 255, 255, 0);
    let mcast_ip = Ipv4Addr::new(239, 255, 42, 99);

    let mut health_payload = [0u8; 64];
    for (idx, byte) in health_payload.iter_mut().enumerate() {
        *byte = (idx as u8).wrapping_mul(3).wrapping_add(7);
    }

    let mut bcast_buf = [0u8; 160];
    let mut mcast_buf = [0u8; 160];
    let mut subnet_buf = [0u8; 160];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        if !is_ipv4_multicast(mcast_ip) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let expected_mcast_mac = ipv4_multicast_mac(mcast_ip).ok_or(Status::INVALID_ARGUMENT)?;
        let subnet_ip = subnet_broadcast_ipv4(src_ip, netmask);

        // 1. Limited broadcast beacon with jitter-free ticks and u32::MAX rollover.
        let mut bcast: UdpBroadcastBeacon =
            UdpBroadcastBeacon::broadcast(src_mac, src_ip, 5_800, DEFAULT_BEACON_INTERVAL_MS);
        bcast.set_payload(b"disc-v1")?;
        let Some(first_len) = bcast.poll_tx(u32::MAX - 500, &mut bcast_buf)? else {
            return Err(Status::INVALID_ARGUMENT);
        };
        if bcast.poll_tx(u32::MAX, &mut bcast_buf)?.is_some() {
            return Err(Status::INVALID_ARGUMENT);
        }
        if bcast.poll_tx(498, &mut bcast_buf)?.is_some() {
            return Err(Status::INVALID_ARGUMENT);
        }
        // Poll 4 ms late after rollover: cadence must stay anchored at 499 + 1000 = 1499.
        let Some(bcast_len) = bcast.poll_tx(503, &mut bcast_buf)? else {
            return Err(Status::INVALID_ARGUMENT);
        };
        if first_len != bcast_len {
            return Err(Status::INVALID_ARGUMENT);
        }
        let next_due_after_wrap = bcast.next_due_ms();
        let parsed_bcast = parse_eth_ipv4_udp(&bcast_buf[..bcast_len])?;
        if parsed_bcast.eth.dst_mac != MacAddr::BROADCAST
            || parsed_bcast.ipv4.dst_ip != Ipv4Addr::BROADCAST
            || parsed_bcast.ipv4.ttl != DEFAULT_BEACON_TTL
            || parsed_bcast.payload != b"disc-v1"
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        // 2. Multicast compact 64-byte binary health beacon via emit_payload_if_due.
        let mut mcast: UdpBroadcastBeacon<64> =
            UdpBroadcastBeacon::multicast(src_mac, src_ip, mcast_ip, 5_801, 250);
        let Some(mcast_len) = mcast.emit_payload_if_due(&health_payload, 1_000, &mut mcast_buf)?
        else {
            return Err(Status::INVALID_ARGUMENT);
        };
        if mcast
            .emit_payload_if_due(&health_payload, 1_100, &mut mcast_buf)?
            .is_some()
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        let parsed_mcast = parse_eth_ipv4_udp(&mcast_buf[..mcast_len])?;
        if parsed_mcast.eth.dst_mac != expected_mcast_mac
            || parsed_mcast.ipv4.dst_ip != mcast_ip
            || parsed_mcast.payload != &health_payload[..]
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        // 3. Standalone subnet-broadcast beacon frame helper.
        let subnet_len = build_udp_beacon_frame(
            src_mac,
            src_ip,
            5_802,
            5_802,
            BeaconTarget::SubnetBroadcast {
                broadcast_ip: subnet_ip,
            },
            DEFAULT_BEACON_TTL,
            7,
            b"subnet-ok",
            &mut subnet_buf,
        )?;
        let parsed_subnet = parse_eth_ipv4_udp(&subnet_buf[..subnet_len])?;
        if parsed_subnet.eth.dst_mac != MacAddr::BROADCAST
            || parsed_subnet.ipv4.dst_ip != subnet_ip
            || parsed_subnet.payload != b"subnet-ok"
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        Ok(Outcome {
            bcast_len,
            mcast_len,
            subnet_len,
            bcast_stats: bcast.stats(),
            mcast_stats: mcast.stats(),
            next_due_after_wrap,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "UdpBroadcastBeacon steady-state paths must allocate nothing"
    );
    assert_eq!(out.bcast_len, ETH_IPV4_UDP_HEADER_LEN + 7);
    assert_eq!(out.mcast_len, ETH_IPV4_UDP_HEADER_LEN + 64);
    assert_eq!(out.subnet_len, ETH_IPV4_UDP_HEADER_LEN + 9);
    assert_eq!(out.next_due_after_wrap, Some(1_499));
    assert_eq!(
        out.bcast_stats,
        BeaconTxStats {
            frames_sent: 2,
            bytes_sent: (ETH_IPV4_UDP_HEADER_LEN as u32 + 7) * 2,
            payload_bytes_sent: 14,
            skipped_not_ready: 0,
            buffer_too_small: 0,
            last_sent_ms: 503,
            last_payload_len: 7,
        }
    );
    assert_eq!(
        out.mcast_stats,
        BeaconTxStats {
            frames_sent: 1,
            bytes_sent: ETH_IPV4_UDP_HEADER_LEN as u32 + 64,
            payload_bytes_sent: 64,
            skipped_not_ready: 0,
            buffer_too_small: 0,
            last_sent_ms: 1_000,
            last_payload_len: 64,
        }
    );
}

#[test]
fn steady_state_udp_beacon_rx_and_lan_stack_allocate_nothing() {
    struct Outcome {
        standalone_stats: BeaconRxStats,
        direct_payload_offset: usize,
        direct_payload_len: usize,
        emitted_len: usize,
        loopback_action: LanStackAction,
        acl_denied_action: LanStackAction,
        stack_tx_stats: BeaconTxStats,
        stack_rx_stats: BeaconRxStats,
        acl_stats: AclStats,
    }

    const MAGIC: [u8; 4] = *b"DHB1";
    const BEACON_PORT: u16 = 5_850;

    let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02]);
    let server_ip = Ipv4Addr::new(192, 168, 50, 1);
    let offered_ip = Ipv4Addr::new(192, 168, 50, 42);
    let subnet_mask = Ipv4Addr::new(255, 255, 255, 0);
    let mcast_ip = Ipv4Addr::new(239, 255, 42, 99);
    let pub_ip = Ipv4Addr::new(198, 51, 100, 9);
    let server_cfg =
        Dhcpv4OfferConfig::new(server_ip, offered_ip, subnet_mask, Some(server_ip), 3_600);

    // Pre-build a multicast beacon, wrong-magic beacon, and public-IP beacon.
    let mut mcast_frame = [0u8; 160];
    let mcast_len = build_udp_beacon_frame(
        peer_mac,
        Ipv4Addr::new(192, 168, 50, 77),
        BEACON_PORT,
        BEACON_PORT,
        BeaconTarget::Multicast { group_ip: mcast_ip },
        DEFAULT_BEACON_TTL,
        1,
        b"DHB1-mcast",
        &mut mcast_frame,
    )
    .unwrap();

    let mut bad_magic_frame = [0u8; 160];
    let bad_magic_len = build_udp_beacon_frame(
        peer_mac,
        Ipv4Addr::new(192, 168, 50, 77),
        BEACON_PORT,
        BEACON_PORT,
        BeaconTarget::LimitedBroadcast,
        DEFAULT_BEACON_TTL,
        2,
        b"NOPE-mcast",
        &mut bad_magic_frame,
    )
    .unwrap();

    let mut pub_beacon_frame = [0u8; 160];
    let pub_beacon_len = build_udp_beacon_frame(
        peer_mac,
        pub_ip,
        BEACON_PORT,
        BEACON_PORT,
        BeaconTarget::LimitedBroadcast,
        DEFAULT_BEACON_TTL,
        3,
        b"DHB1-public",
        &mut pub_beacon_frame,
    )
    .unwrap();

    let mut tx_buf = [0u8; 512];
    let mut beacon_buf = [0u8; 256];
    let mut server_buf = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];
    let server_udp_params = UdpFrameParams::new(
        server_mac,
        MacAddr::BROADCAST,
        server_ip,
        Ipv4Addr::BROADCAST,
        DHCPV4_SERVER_PORT,
        DHCPV4_CLIENT_PORT,
    );

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        // 1. Standalone parse_udp_beacon_frame + UdpBroadcastBeaconRx.
        let direct: ReceivedBeacon<'_> = parse_udp_beacon_frame(
            &mcast_frame[..mcast_len],
            BEACON_PORT,
            Some(BeaconTarget::Multicast { group_ip: mcast_ip }),
            Some(MAGIC),
        )
        .ok_or(Status::INVALID_ARGUMENT)?;
        if direct.payload != b"DHB1-mcast" {
            return Err(Status::INVALID_ARGUMENT);
        }

        let mut rx = UdpBroadcastBeaconRx::new(BEACON_PORT).with_magic_prefix(MAGIC);
        if rx
            .ingest_ethernet_frame(&mcast_frame[..mcast_len], 100)
            .is_none()
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        if rx
            .ingest_ethernet_frame(&bad_magic_frame[..bad_magic_len], 110)
            .is_some()
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        if rx.ingest_ethernet_frame(&[0u8; 8], 120).is_some() {
            return Err(Status::INVALID_ARGUMENT);
        }

        // 2. LanServiceStack with ACL + beacon_tx + beacon_rx end-to-end loopback.
        let svc = MdnsServiceConfig::new("node-bcn", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DHCPV4_CLIENT_PORT)?;
        acl.allow_udp_port(BEACON_PORT)?;

        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(dev_mac, svc)
            .with_acl(acl)
            .with_beacon_tx(UdpBroadcastBeacon::broadcast(
                dev_mac,
                Ipv4Addr::UNSPECIFIED,
                BEACON_PORT,
                500,
            ))
            .with_beacon_rx(UdpBroadcastBeaconRx::new(BEACON_PORT).with_magic_prefix(MAGIC));
        stack
            .beacon_tx_mut()
            .ok_or(Status::NOT_FOUND)?
            .set_payload(b"DHB1-loop01")?;

        let discover_len = stack.on_link_change(true, 1_000, &mut tx_buf)?;
        let discover_parsed = parse_eth_ipv4_udp(&tx_buf[..discover_len])?;
        let offer_info =
            handle_dhcpv4_request(&server_cfg, discover_parsed.payload, &mut dhcp_reply)?;
        let offer_len = build_eth_ipv4_udp(
            &server_udp_params,
            &dhcp_reply[..offer_info.reply_len],
            &mut server_buf,
        )?;
        let LanStackAction::SendFrame(req_len) =
            stack.handle_ethernet_frame(&server_buf[..offer_len], 1_020, 0, &mut tx_buf)
        else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let req_parsed = parse_eth_ipv4_udp(&tx_buf[..req_len])?;
        let ack_info = handle_dhcpv4_request(&server_cfg, req_parsed.payload, &mut dhcp_reply)?;
        let ack_len = build_eth_ipv4_udp(
            &server_udp_params,
            &dhcp_reply[..ack_info.reply_len],
            &mut server_buf,
        )?;
        if stack.handle_ethernet_frame(&server_buf[..ack_len], 1_030, 0, &mut tx_buf)
            != LanStackAction::None
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        // Drain mDNS announcement + PTR query, then emit the periodic UDP beacon.
        let _ = stack.poll_tx(1_050, &mut tx_buf)?;
        let _ = stack.poll_tx(1_050, &mut tx_buf)?;
        let Some(emitted_len) = stack.poll_tx(1_050, &mut beacon_buf)? else {
            return Err(Status::FAILED_PRECONDITION);
        };

        let loopback_action =
            stack.handle_ethernet_frame(&beacon_buf[..emitted_len], 1_060, 0, &mut tx_buf);
        let acl_denied_action =
            stack.handle_ethernet_frame(&pub_beacon_frame[..pub_beacon_len], 1_070, 0, &mut tx_buf);

        Ok(Outcome {
            standalone_stats: rx.stats(),
            direct_payload_offset: direct.payload_offset,
            direct_payload_len: direct.payload.len(),
            emitted_len,
            loopback_action,
            acl_denied_action,
            stack_tx_stats: stack.beacon_tx_stats(),
            stack_rx_stats: stack.beacon_rx_stats(),
            acl_stats: stack.acl_stats(),
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "UdpBroadcastBeaconRx and LanServiceStack beacon TX/RX must allocate nothing"
    );
    assert_eq!(out.direct_payload_offset, ETH_IPV4_UDP_HEADER_LEN);
    assert_eq!(out.direct_payload_len, 10);
    assert_eq!(
        out.standalone_stats,
        BeaconRxStats {
            frames_accepted: 1,
            bytes_received: 10,
            rejected_port_or_dest: 0,
            rejected_magic: 1,
            rejected_malformed: 1,
            last_rx_ms: 100,
            last_payload_len: 10,
            last_src_ip: Ipv4Addr::new(192, 168, 50, 77),
        }
    );
    assert_eq!(out.emitted_len, ETH_IPV4_UDP_HEADER_LEN + 11);
    assert_eq!(
        out.loopback_action,
        LanStackAction::ReceivedBeacon {
            src_ip: offered_ip,
            src_port: BEACON_PORT,
            dst_port: BEACON_PORT,
            payload_offset: ETH_IPV4_UDP_HEADER_LEN,
            payload_len: 11,
        }
    );
    assert_eq!(
        &beacon_buf[ETH_IPV4_UDP_HEADER_LEN..ETH_IPV4_UDP_HEADER_LEN + 11],
        b"DHB1-loop01"
    );
    assert_eq!(out.acl_denied_action, LanStackAction::None);
    assert_eq!(out.stack_tx_stats.frames_sent, 1);
    assert_eq!(out.stack_tx_stats.payload_bytes_sent, 11);
    assert_eq!(out.stack_tx_stats.last_sent_ms, 1_050);
    assert_eq!(out.stack_rx_stats.frames_accepted, 1);
    assert_eq!(out.stack_rx_stats.bytes_received, 11);
    assert_eq!(out.stack_rx_stats.last_rx_ms, 1_060);
    assert_eq!(out.stack_rx_stats.last_src_ip, offered_ip);
    assert_eq!(out.acl_stats.denied_ip, 1);
}

#[test]
fn steady_state_igmpv2_and_lan_stack_allocate_nothing() {
    struct Outcome {
        direct_report: IgmpV2Message,
        direct_leave: IgmpV2Message,
        direct_query: IgmpV2Message,
        client_stats: IgmpStats,
        suppressed_event: IgmpRxEvent,
        stack_igmp_stats: IgmpStats,
        stack_beacon_stats: BeaconTxStats,
    }

    let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let router_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02]);
    let router_ip = Ipv4Addr::new(192, 168, 50, 1);
    let offered_ip = Ipv4Addr::new(192, 168, 50, 42);
    let peer_ip = Ipv4Addr::new(192, 168, 50, 77);
    let subnet_mask = Ipv4Addr::new(255, 255, 255, 0);
    let mcast_group = Ipv4Addr::new(239, 255, 42, 99);
    let server_cfg =
        Dhcpv4OfferConfig::new(router_ip, offered_ip, subnet_mask, Some(router_ip), 3_600);
    let server_udp_params = UdpFrameParams::new(
        router_mac,
        MacAddr::BROADCAST,
        router_ip,
        Ipv4Addr::BROADCAST,
        DHCPV4_SERVER_PORT,
        DHCPV4_CLIENT_PORT,
    );

    let mut report_buf = [0u8; 64];
    let mut leave_buf = [0u8; 64];
    let mut query_buf = [0u8; 64];
    let mut peer_report_buf = [0u8; 64];
    let mut tx_buf = [0u8; 512];
    let mut server_buf = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        if !is_joinable_multicast_group(mcast_group)
            || is_joinable_multicast_group(IGMP_ALL_SYSTEMS_GROUP)
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        // 1. Standalone wire codecs (Report, Leave, General Query).
        let rpt_len =
            build_igmpv2_report_frame(dev_mac, offered_ip, mcast_group, 1, &mut report_buf)?;
        if rpt_len != IGMP_FRAME_LEN
            || rpt_len != ETHERNET_HEADER_LEN + IGMP_IPV4_HEADER_LEN + IGMP_PACKET_LEN
            || report_buf[23] != IP_PROTO_IGMP
            || report_buf[34..38] != IPV4_ROUTER_ALERT_OPTION
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        let direct_report = parse_igmpv2_frame(&report_buf[..rpt_len])?;

        let leave_len =
            build_igmpv2_leave_frame(dev_mac, offered_ip, mcast_group, 2, &mut leave_buf)?;
        let direct_leave = parse_igmpv2_frame(&leave_buf[..leave_len])?;

        let query_len = build_igmpv2_query_frame(
            router_mac,
            router_ip,
            Ipv4Addr::UNSPECIFIED,
            4,
            3,
            &mut query_buf,
        )?;
        let direct_query = parse_igmpv2_frame(&query_buf[..query_len])?;

        let peer_rpt_len =
            build_igmpv2_report_frame(peer_mac, peer_ip, mcast_group, 4, &mut peer_report_buf)?;

        // 2. Standalone IgmpV2Client join, unsolicited reports, General Query, peer suppression, Leave.
        let mut client: IgmpV2Client<DEFAULT_IGMP_MAX_GROUPS> =
            IgmpV2Client::new().with_unsolicited_delay_ms(DEFAULT_IGMP_UNSOLICITED_DELAY_MS);
        let _ = client.join_group(mcast_group, 1_000)?;
        let _ = client
            .poll_tx(dev_mac, offered_ip, 1_000, &mut tx_buf)?
            .ok_or(Status::FAILED_PRECONDITION)?;
        let _ = client
            .poll_tx(dev_mac, offered_ip, 2_000, &mut tx_buf)?
            .ok_or(Status::FAILED_PRECONDITION)?;
        let _ = client.handle_ethernet_frame(&query_buf[..query_len], Some(offered_ip), 3_000);
        let suppressed_event =
            client.handle_ethernet_frame(&peer_report_buf[..peer_rpt_len], Some(offered_ip), 3_010);
        if !client.leave_group(mcast_group) {
            return Err(Status::NOT_FOUND);
        }
        let _ = client
            .poll_tx(dev_mac, offered_ip, 3_020, &mut tx_buf)?
            .ok_or(Status::FAILED_PRECONDITION)?;

        // 3. LanServiceStack end-to-end: DHCP -> IGMP report before multicast beacon -> query -> Leave.
        let svc = MdnsServiceConfig::new("node-igmp", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DHCPV4_CLIENT_PORT)?;

        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(dev_mac, svc)
            .with_acl(acl)
            .with_igmp(IgmpV2Client::new().with_unsolicited_delay_ms(500))
            .with_beacon_tx(UdpBroadcastBeacon::multicast(
                dev_mac,
                Ipv4Addr::UNSPECIFIED,
                mcast_group,
                5_851,
                1_000,
            ));
        stack
            .beacon_tx_mut()
            .ok_or(Status::NOT_FOUND)?
            .set_payload(b"BCN1-zero")?;
        let _ = stack.join_multicast_group(mcast_group, 100)?;

        let discover_len = stack.on_link_change(true, 1_000, &mut tx_buf)?;
        let discover_parsed = parse_eth_ipv4_udp(&tx_buf[..discover_len])?;
        let offer_info =
            handle_dhcpv4_request(&server_cfg, discover_parsed.payload, &mut dhcp_reply)?;
        let offer_len = build_eth_ipv4_udp(
            &server_udp_params,
            &dhcp_reply[..offer_info.reply_len],
            &mut server_buf,
        )?;
        let LanStackAction::SendFrame(req_len) =
            stack.handle_ethernet_frame(&server_buf[..offer_len], 1_020, 0, &mut tx_buf)
        else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let req_parsed = parse_eth_ipv4_udp(&tx_buf[..req_len])?;
        let ack_info = handle_dhcpv4_request(&server_cfg, req_parsed.payload, &mut dhcp_reply)?;
        let ack_len = build_eth_ipv4_udp(
            &server_udp_params,
            &dhcp_reply[..ack_info.reply_len],
            &mut server_buf,
        )?;
        if stack.handle_ethernet_frame(&server_buf[..ack_len], 1_030, 0, &mut tx_buf)
            != LanStackAction::None
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        // Drain mDNS announcement + PTR query.
        let _ = stack.poll_tx(1_050, &mut tx_buf)?;
        let _ = stack.poll_tx(1_050, &mut tx_buf)?;

        // IGMPv2 Membership Report emits before the multicast UDP beacon.
        let igmp1_len = stack
            .poll_tx(1_050, &mut tx_buf)?
            .ok_or(Status::FAILED_PRECONDITION)?;
        if parse_igmpv2_frame(&tx_buf[..igmp1_len])?.msg_type != IGMP_MSG_V2_REPORT {
            return Err(Status::INVALID_ARGUMENT);
        }
        let bcn_len = stack
            .poll_tx(1_050, &mut tx_buf)?
            .ok_or(Status::FAILED_PRECONDITION)?;
        if parse_eth_ipv4_udp(&tx_buf[..bcn_len])?.ipv4.dst_ip != mcast_group {
            return Err(Status::INVALID_ARGUMENT);
        }

        // Second unsolicited IGMPv2 report at 1_550.
        let igmp2_len = stack
            .poll_tx(1_550, &mut tx_buf)?
            .ok_or(Status::FAILED_PRECONDITION)?;
        if parse_igmpv2_frame(&tx_buf[..igmp2_len])?.msg_type != IGMP_MSG_V2_REPORT {
            return Err(Status::INVALID_ARGUMENT);
        }

        // Switch General Query -> report response -> Leave Group.
        if stack.handle_ethernet_frame(&query_buf[..query_len], 1_600, 0, &mut tx_buf)
            != LanStackAction::None
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        let igmp3_len = stack
            .poll_tx(1_850, &mut tx_buf)?
            .ok_or(Status::FAILED_PRECONDITION)?;
        if parse_igmpv2_frame(&tx_buf[..igmp3_len])?.msg_type != IGMP_MSG_V2_REPORT {
            return Err(Status::INVALID_ARGUMENT);
        }
        if !stack.leave_multicast_group(mcast_group) {
            return Err(Status::NOT_FOUND);
        }
        let leave_tx_len = stack
            .poll_tx(1_860, &mut tx_buf)?
            .ok_or(Status::FAILED_PRECONDITION)?;
        let leave_tx = parse_igmpv2_frame(&tx_buf[..leave_tx_len])?;
        if leave_tx.msg_type != IGMP_MSG_LEAVE || leave_tx.dst_ip != IGMP_ALL_ROUTERS_GROUP {
            return Err(Status::INVALID_ARGUMENT);
        }

        Ok(Outcome {
            direct_report,
            direct_leave,
            direct_query,
            client_stats: client.stats(),
            suppressed_event,
            stack_igmp_stats: stack.igmp_stats(),
            stack_beacon_stats: stack.beacon_tx_stats(),
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "IGMPv2 and LanServiceStack IGMPv2 paths must allocate nothing"
    );
    assert_eq!(out.direct_report.msg_type, IGMP_MSG_V2_REPORT);
    assert_eq!(out.direct_report.group_ip, mcast_group);
    assert_eq!(out.direct_leave.msg_type, IGMP_MSG_LEAVE);
    assert_eq!(out.direct_leave.dst_ip, IGMP_ALL_ROUTERS_GROUP);
    assert_eq!(out.direct_query.msg_type, IGMP_MSG_QUERY);
    assert_eq!(out.direct_query.dst_ip, IGMP_ALL_SYSTEMS_GROUP);
    assert_eq!(
        out.suppressed_event,
        IgmpRxEvent::ReportSuppressed {
            group_ip: mcast_group,
        }
    );
    assert_eq!(
        out.client_stats,
        IgmpStats {
            reports_sent: 2,
            leaves_sent: 1,
            queries_received: 1,
            reports_suppressed: 1,
            rejected_malformed: 0,
            active_groups: 0,
        }
    );
    assert_eq!(
        out.stack_igmp_stats,
        IgmpStats {
            reports_sent: 3,
            leaves_sent: 1,
            queries_received: 1,
            reports_suppressed: 0,
            rejected_malformed: 0,
            active_groups: 0,
        }
    );
    assert_eq!(out.stack_beacon_stats.frames_sent, 1);
}

#[test]
fn steady_state_lldp_and_lan_stack_allocate_nothing() {
    let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    let server_ip = Ipv4Addr::new(192, 168, 50, 1);
    let offered_ip = Ipv4Addr::new(192, 168, 50, 42);
    let netmask = Ipv4Addr::new(255, 255, 255, 0);
    let server_cfg = Dhcpv4OfferConfig::new(server_ip, offered_ip, netmask, Some(server_ip), 3_600);
    let server_udp_params = UdpFrameParams::new(
        server_mac,
        MacAddr::BROADCAST,
        server_ip,
        Ipv4Addr::BROADCAST,
        DHCPV4_SERVER_PORT,
        DHCPV4_CLIENT_PORT,
    );

    let mut direct_buf = [0u8; 256];
    let mut tx_buf = [0u8; 512];
    let mut discover_buf = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];
    let mut server_buf = [0u8; 512];

    struct Outcome {
        direct_len: usize,
        direct_ttl: u16,
        direct_mgmt_ip: Option<Ipv4Addr>,
        adv_stats: LldpStats,
        stack_stats: LldpStats,
    }

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        // 1. Direct LLDP encode & parse.
        let direct_len = build_lldp_frame(
            dev_mac,
            Some("eth0"),
            DEFAULT_LLDP_TTL_SECS,
            Some("node-01"),
            Some("lemnos-mcu"),
            Some(offered_ip),
            1,
            &mut direct_buf,
        )?;
        let (eth, _) = EthernetHeader::parse(&direct_buf[..direct_len])?;
        if eth.ethertype != ETHERTYPE_LLDP || direct_len < LLDP_MIN_FRAME_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        let parsed_direct = parse_lldp_frame(&direct_buf[..direct_len])?;
        if parsed_direct.dst_mac != LLDP_NEAREST_BRIDGE_MAC
            || parsed_direct.chassis_id_subtype != LLDP_CHASSIS_SUBTYPE_MAC
            || parsed_direct.port_id_subtype != LLDP_PORT_SUBTYPE_IF_NAME
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        // 2. Standalone LldpAdvertiser initial emit, IP refresh, periodic cadence, and shutdown.
        let default_adv = LldpAdvertiser::new(dev_mac);
        if default_adv.tx_interval_ms() != DEFAULT_LLDP_TX_INTERVAL_MS {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mut adv = default_adv
            .with_port_name("eth0")
            .with_system_name("node-01")
            .with_system_desc("lemnos-mcu")
            .with_tx_interval_ms(MIN_LLDP_TX_INTERVAL_MS)
            .with_ttl_secs(DEFAULT_LLDP_TTL_SECS);
        if adv.system_desc().map_or(0, str::len) > LLDP_MAX_STR_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        let l1 = adv
            .poll_tx(1_000, &mut tx_buf)?
            .ok_or(Status::FAILED_PRECONDITION)?;
        if parse_lldp_frame(&tx_buf[..l1])?.mgmt_ipv4.is_some() {
            return Err(Status::INVALID_ARGUMENT);
        }
        adv.set_mgmt_ipv4(Some(offered_ip), 1_200);
        let l2 = adv
            .poll_tx(1_200, &mut tx_buf)?
            .ok_or(Status::FAILED_PRECONDITION)?;
        if parse_lldp_frame(&tx_buf[..l2])?.mgmt_ipv4 != Some(offered_ip) {
            return Err(Status::INVALID_ARGUMENT);
        }
        adv.schedule_shutdown();
        let l3 = adv
            .poll_tx(1_500, &mut tx_buf)?
            .ok_or(Status::FAILED_PRECONDITION)?;
        if !parse_lldp_frame(&tx_buf[..l3])?.is_shutdown() {
            return Err(Status::INVALID_ARGUMENT);
        }

        // 3. LanServiceStack end-to-end: link-up -> pre-DHCP LLDP -> DHCP -> IPv4 LLDP -> shutdown.
        let svc = MdnsServiceConfig::new("node-lldp", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(dev_mac, svc).with_lldp(
            LldpAdvertiser::new(dev_mac)
                .with_port_name("eth0")
                .with_system_name("node-lldp")
                .with_system_desc("lemnos-mcu")
                .with_tx_interval_ms(5_000)
                .with_ttl_secs(DEFAULT_LLDP_TTL_SECS),
        );

        let discover_len = stack.on_link_change(true, 1_000, &mut tx_buf)?;
        discover_buf[..discover_len].copy_from_slice(&tx_buf[..discover_len]);

        // Pre-DHCP LLDP advertisement without Management IPv4 TLV.
        let pre_len = stack
            .poll_tx(1_000, &mut tx_buf)?
            .ok_or(Status::FAILED_PRECONDITION)?;
        if parse_lldp_frame(&tx_buf[..pre_len])?.mgmt_ipv4.is_some() {
            return Err(Status::INVALID_ARGUMENT);
        }

        // Complete DHCPv4 handshake.
        let discover_parsed = parse_eth_ipv4_udp(&discover_buf[..discover_len])?;
        let offer_info =
            handle_dhcpv4_request(&server_cfg, discover_parsed.payload, &mut dhcp_reply)?;
        let offer_len = build_eth_ipv4_udp(
            &server_udp_params,
            &dhcp_reply[..offer_info.reply_len],
            &mut server_buf,
        )?;
        let LanStackAction::SendFrame(req_len) =
            stack.handle_ethernet_frame(&server_buf[..offer_len], 1_020, 0, &mut tx_buf)
        else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let req_parsed = parse_eth_ipv4_udp(&tx_buf[..req_len])?;
        let ack_info = handle_dhcpv4_request(&server_cfg, req_parsed.payload, &mut dhcp_reply)?;
        let ack_len = build_eth_ipv4_udp(
            &server_udp_params,
            &dhcp_reply[..ack_info.reply_len],
            &mut server_buf,
        )?;
        if stack.handle_ethernet_frame(&server_buf[..ack_len], 1_030, 0, &mut tx_buf)
            != LanStackAction::None
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        // Drain mDNS announcement + PTR query, then updated LLDP frame with Management IPv4 TLV.
        let _ = stack.poll_tx(1_050, &mut tx_buf)?;
        let _ = stack.poll_tx(1_050, &mut tx_buf)?;
        let post_len = stack
            .poll_tx(1_050, &mut tx_buf)?
            .ok_or(Status::FAILED_PRECONDITION)?;
        if parse_lldp_frame(&tx_buf[..post_len])?.mgmt_ipv4 != Some(offered_ip) {
            return Err(Status::INVALID_ARGUMENT);
        }

        // Graceful shutdown emits mDNS goodbye then LLDP TTL=0 shutdown frame.
        stack.shutdown(2_000);
        let _ = stack.poll_tx(2_000, &mut tx_buf)?;
        let sd_len = stack
            .poll_tx(2_000, &mut tx_buf)?
            .ok_or(Status::FAILED_PRECONDITION)?;
        let sd = parse_lldp_frame(&tx_buf[..sd_len])?;
        if !sd.is_shutdown() || sd.mgmt_ipv4 != Some(offered_ip) {
            return Err(Status::INVALID_ARGUMENT);
        }

        Ok(Outcome {
            direct_len,
            direct_ttl: parsed_direct.ttl_secs,
            direct_mgmt_ip: parsed_direct.mgmt_ipv4,
            adv_stats: adv.stats(),
            stack_stats: stack.lldp_stats(),
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "LLDP and LanServiceStack LLDP paths must allocate nothing"
    );
    assert!(out.direct_len >= LLDP_MIN_FRAME_LEN);
    assert_eq!(out.direct_ttl, DEFAULT_LLDP_TTL_SECS);
    assert_eq!(out.direct_mgmt_ip, Some(offered_ip));
    assert_eq!(out.adv_stats.frames_sent, 3);
    assert_eq!(out.adv_stats.shutdown_frames_sent, 1);
    assert_eq!(out.stack_stats.frames_sent, 3);
    assert_eq!(out.stack_stats.shutdown_frames_sent, 1);
}

#[test]
fn steady_state_lldp_neighbor_table_and_lan_stack_allocate_nothing() {
    let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let sw1_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    let sw2_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02]);
    let sw3_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x03]);
    let sw1_ip = Ipv4Addr::new(192, 168, 50, 1);
    let sw2_ip = Ipv4Addr::new(192, 168, 50, 2);

    let mut sw1_buf = [0u8; 256];
    let mut sw2_buf = [0u8; 256];
    let mut sw3_buf = [0u8; 256];
    let mut sd_buf = [0u8; 256];
    let mut echo_buf = [0u8; 256];
    let mut tx_buf = [0u8; 512];

    let mut bad_lldp = [0u8; 32];
    bad_lldp[12..14].copy_from_slice(&ETHERTYPE_LLDP.to_be_bytes());

    struct Outcome {
        table_stats: LldpNeighborStats,
        table_snap_count: usize,
        stack_stats: LldpNeighborStats,
        stack_snap_count: usize,
        acl_stats: AclStats,
        default_cap: usize,
    }

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let sw1_len = build_lldp_frame(
            sw1_mac,
            Some("Gi0/1"),
            60,
            Some("sw-poe-01"),
            Some("managed-poe-switch"),
            Some(sw1_ip),
            5,
            &mut sw1_buf,
        )?;
        let sw2_len = build_lldp_frame(
            sw2_mac,
            Some("Gi0/2"),
            60,
            Some("sw-poe-02"),
            None,
            Some(sw2_ip),
            6,
            &mut sw2_buf,
        )?;
        let sw3_len = build_lldp_frame(
            sw3_mac,
            Some("Gi0/3"),
            60,
            Some("sw-poe-03"),
            None,
            None,
            1,
            &mut sw3_buf,
        )?;
        let sd_len = build_lldp_frame(sw1_mac, Some("Gi0/1"), 0, None, None, None, 1, &mut sd_buf)?;
        let echo_len = build_lldp_frame(
            dev_mac,
            Some("eth0"),
            120,
            Some("node-01"),
            None,
            None,
            1,
            &mut echo_buf,
        )?;

        // 1. Standalone LldpNeighborTable add, update, lookup, snapshot, iter, eviction, and expiry.
        let default_tbl: LldpNeighborTable = LldpNeighborTable::new();
        let default_cap = default_tbl.capacity();
        let mut tbl: LldpNeighborTable<2> = LldpNeighborTable::new();
        if tbl.handle_ethernet_frame(&sw1_buf[..sw1_len], Some(dev_mac), 1_000)
            != LldpNeighborEvent::Added(0)
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        if tbl.handle_ethernet_frame(&sw1_buf[..sw1_len], Some(dev_mac), 2_000)
            != LldpNeighborEvent::Updated(0)
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        if tbl.handle_ethernet_frame(&echo_buf[..echo_len], Some(dev_mac), 2_100)
            != LldpNeighborEvent::Ignored
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        if tbl.handle_ethernet_frame(&bad_lldp, Some(dev_mac), 2_200) != LldpNeighborEvent::Ignored
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        if tbl.handle_ethernet_frame(&sw2_buf[..sw2_len], Some(dev_mac), 3_000)
            != LldpNeighborEvent::Added(1)
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        if tbl.find_by_chassis_mac(sw1_mac, 3_000).is_none()
            || tbl.find_by_mgmt_ipv4(sw2_ip, 3_000).is_none()
            || tbl.find_by_system_name("sw-poe-01", 3_000).is_none()
        {
            return Err(Status::NOT_FOUND);
        }
        if tbl.iter(3_000).count() != 2 {
            return Err(Status::INVALID_ARGUMENT);
        }
        // Capacity eviction replaces oldest (slot 0 = sw1 at t=2_000).
        if tbl.handle_ethernet_frame(&sw3_buf[..sw3_len], Some(dev_mac), 4_000)
            != LldpNeighborEvent::Added(0)
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mut snap = [LldpNeighbor::EMPTY; 4];
        let table_snap_count = tbl.snapshot(4_000, &mut snap);
        let _ = tbl.prune_expired(70_000);

        // 2. LanServiceStack end-to-end with NetAclFilter::lan_only() + LldpNeighborTable.
        let svc =
            MdnsServiceConfig::new("node-01", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED).with_ttl(60);
        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(dev_mac, svc)
            .with_acl(NetAclFilter::lan_only())
            .with_lldp_neighbors(LldpNeighborTable::new());
        stack.set_link_up(true, 1_000);

        if stack.handle_ethernet_frame(&sw1_buf[..sw1_len], 1_100, 0, &mut tx_buf)
            != LanStackAction::None
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        if stack.handle_ethernet_frame(&echo_buf[..echo_len], 1_150, 0, &mut tx_buf)
            != LanStackAction::None
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        let stack_snap_count = stack.snapshot_lldp_neighbors(1_200, &mut snap);
        if stack_snap_count != 1 || snap[0].system_name() != Some("sw-poe-01") {
            return Err(Status::INVALID_ARGUMENT);
        }
        if stack.handle_ethernet_frame(&sd_buf[..sd_len], 1_300, 0, &mut tx_buf)
            != LanStackAction::None
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        let _ = stack.prune_lldp_neighbors(1_400);
        stack.set_link_up(false, 1_500);

        Ok(Outcome {
            table_stats: tbl.stats(),
            table_snap_count,
            stack_stats: stack.lldp_neighbor_stats(),
            stack_snap_count,
            acl_stats: stack.acl_stats(),
            default_cap,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "LLDP neighbor table and LanServiceStack LLDP RX paths must allocate nothing"
    );
    assert_eq!(out.default_cap, DEFAULT_LLDP_MAX_NEIGHBORS);
    assert_eq!(out.table_snap_count, 2);
    assert_eq!(out.table_stats.frames_accepted, 4);
    assert_eq!(out.table_stats.frames_rejected, 1);
    assert_eq!(out.table_stats.neighbors_added, 3);
    assert_eq!(out.table_stats.neighbors_updated, 1);
    assert_eq!(out.table_stats.neighbors_evicted_capacity, 1);
    assert_eq!(out.table_stats.neighbors_expired, 2);
    assert_eq!(out.table_stats.active_neighbors, 0);
    assert_eq!(out.stack_snap_count, 1);
    assert_eq!(out.stack_stats.frames_accepted, 2);
    assert_eq!(out.stack_stats.neighbors_added, 1);
    assert_eq!(out.stack_stats.neighbors_evicted_shutdown, 1);
    assert_eq!(out.stack_stats.active_neighbors, 0);
    assert_eq!(out.acl_stats.allowed, 3);
}

#[test]
fn steady_state_wol_and_lan_stack_allocate_nothing() {
    let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let other_mac = MacAddr::new([0x02, 0x99, 0x88, 0x77, 0x66, 0x55]);
    let host_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    let host_ip = Ipv4Addr::new(192, 168, 50, 10);
    let dev_ip = Ipv4Addr::new(192, 168, 50, 42);
    let bcast_ip = Ipv4Addr::new(192, 168, 50, 255);
    let pw4 = WolPassword::Len4([0x11, 0x22, 0x33, 0x44]);
    let pw6 = WolPassword::Len6([0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6]);
    let bad_pw6 = WolPassword::Len6([0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF7]);

    let mut payload_buf = [0u8; WOL_MAGIC_LEN + WOL_SECUREON_LEN_6];
    let mut l2_buf = [0u8; WOL_L2_MAX_FRAME_LEN];
    let mut udp9_buf = [0u8; WOL_UDP_MAX_FRAME_LEN];
    let mut udp7_buf = [0u8; WOL_UDP_MAX_FRAME_LEN];
    let mut custom_buf = [0u8; WOL_UDP_MAX_FRAME_LEN];
    let mut wrong_mac_buf = [0u8; WOL_L2_MAX_FRAME_LEN];
    let mut bad_pw_buf = [0u8; WOL_UDP_MAX_FRAME_LEN];
    let mut bad_udp_buf = [0u8; 128];
    let mut pub_udp_buf = [0u8; WOL_UDP_MAX_FRAME_LEN];
    let mut tx_buf = [0u8; 256];

    struct Outcome {
        parsed_l2: WolMagicPacket,
        parsed_udp9: WolMagicPacket,
        parsed_udp7: WolMagicPacket,
        parsed_custom: WolMagicPacket,
        det_stats: WolStats,
        stack_l2_action: LanStackAction,
        stack_udp_action: LanStackAction,
        stack_bad_pw_action: LanStackAction,
        stack_acl_deny_action: LanStackAction,
        stack_wol_stats: WolStats,
        stack_acl_stats: AclStats,
        ct_eq_ok: bool,
    }

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let p_len = build_wol_magic_payload(dev_mac, pw4, &mut payload_buf)?;
        if p_len != WOL_SYNC_LEN + WOL_MAC_REPETITIONS * 6 + WOL_SECUREON_LEN_4 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let (p_mac, p_pw) = parse_wol_magic_payload(&payload_buf[..p_len])?;
        if p_mac != dev_mac || !p_pw.ct_eq(pw4) {
            return Err(Status::INVALID_ARGUMENT);
        }

        let l2_len = build_wol_l2_frame(host_mac, dev_mac, pw6, &mut l2_buf)?;
        if l2_len != WOL_L2_MAX_FRAME_LEN || l2_len < WOL_L2_FRAME_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        let (l2_eth, _) = EthernetHeader::parse(&l2_buf[..l2_len])?;
        if l2_eth.ethertype != ETHERTYPE_WOL {
            return Err(Status::INVALID_ARGUMENT);
        }
        let parsed_l2 = parse_wol_magic_packet(&l2_buf[..l2_len])?;

        let udp9_len = build_wol_udp_frame(
            host_mac,
            MacAddr::BROADCAST,
            host_ip,
            bcast_ip,
            WOL_UDP_PORT,
            dev_mac,
            pw6,
            &mut udp9_buf,
        )?;
        if udp9_len != WOL_UDP_MAX_FRAME_LEN || udp9_len < WOL_UDP_FRAME_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }
        let parsed_udp9 = parse_wol_magic_packet(&udp9_buf[..udp9_len])?;

        let udp7_len = build_wol_udp_frame(
            host_mac,
            MacAddr::BROADCAST,
            host_ip,
            bcast_ip,
            WOL_ALT_UDP_PORT,
            dev_mac,
            WolPassword::None,
            &mut udp7_buf,
        )?;
        let parsed_udp7 = parse_wol_magic_packet(&udp7_buf[..udp7_len])?;

        let custom_len = build_wol_udp_frame(
            host_mac,
            MacAddr::BROADCAST,
            host_ip,
            bcast_ip,
            40_009,
            dev_mac,
            pw4,
            &mut custom_buf,
        )?;
        let parsed_custom = parse_wol_magic_packet_with_port(&custom_buf[..custom_len], 40_009)?;

        let wrong_mac_len = build_wol_l2_frame(host_mac, other_mac, pw6, &mut wrong_mac_buf)?;
        let bad_pw_len = build_wol_udp_frame(
            host_mac,
            dev_mac,
            host_ip,
            dev_ip,
            WOL_UDP_PORT,
            dev_mac,
            bad_pw6,
            &mut bad_pw_buf,
        )?;
        let bad_udp_len = build_eth_ipv4_udp(
            &UdpFrameParams::new(host_mac, dev_mac, host_ip, dev_ip, 41_000, WOL_UDP_PORT),
            b"bad-wol",
            &mut bad_udp_buf,
        )?;
        let pub_udp_len = build_wol_udp_frame(
            host_mac,
            dev_mac,
            Ipv4Addr::new(198, 51, 100, 9),
            dev_ip,
            WOL_UDP_PORT,
            dev_mac,
            pw6,
            &mut pub_udp_buf,
        )?;

        // 1. Standalone WolDetector.
        let mut det = WolDetector::new(dev_mac).with_password(pw6);
        if det.handle_ethernet_frame(&l2_buf[..l2_len]).is_none() {
            return Err(Status::INVALID_ARGUMENT);
        }
        if det.handle_ethernet_frame(&udp9_buf[..udp9_len]).is_none() {
            return Err(Status::INVALID_ARGUMENT);
        }
        if det
            .handle_ethernet_frame(&wrong_mac_buf[..wrong_mac_len])
            .is_some()
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        if det
            .handle_ethernet_frame(&bad_pw_buf[..bad_pw_len])
            .is_some()
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        if det
            .handle_ethernet_frame(&bad_udp_buf[..bad_udp_len])
            .is_some()
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        // Unrelated port 7 UDP packet ignored silently when listening on port 9.
        if det.handle_ethernet_frame(&udp7_buf[..udp7_len]).is_some() {
            return Err(Status::INVALID_ARGUMENT);
        }

        // 2. LanServiceStack with NetAclFilter::lan_only() + WolDetector.
        let svc = MdnsServiceConfig::new("node-wol", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(WOL_UDP_PORT)?;
        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(dev_mac, svc)
            .with_acl(acl)
            .with_wol(WolDetector::new(dev_mac).with_password(pw6));
        stack.set_link_up(true, 1_000);

        let stack_l2_action = stack.handle_ethernet_frame(&l2_buf[..l2_len], 1_100, 0, &mut tx_buf);
        let stack_udp_action =
            stack.handle_ethernet_frame(&udp9_buf[..udp9_len], 1_110, 0, &mut tx_buf);
        let stack_bad_pw_action =
            stack.handle_ethernet_frame(&bad_pw_buf[..bad_pw_len], 1_120, 0, &mut tx_buf);
        let stack_acl_deny_action =
            stack.handle_ethernet_frame(&pub_udp_buf[..pub_udp_len], 1_130, 0, &mut tx_buf);

        Ok(Outcome {
            parsed_l2,
            parsed_udp9,
            parsed_udp7,
            parsed_custom,
            det_stats: det.stats(),
            stack_l2_action,
            stack_udp_action,
            stack_bad_pw_action,
            stack_acl_deny_action,
            stack_wol_stats: stack.wol_stats(),
            stack_acl_stats: stack.acl_stats(),
            ct_eq_ok: pw6.ct_eq(pw6) && !pw6.ct_eq(bad_pw6),
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "Wake-on-LAN codec, WolDetector, and LanServiceStack WoL paths must allocate nothing"
    );
    assert!(out.ct_eq_ok);
    assert_eq!(out.parsed_l2.target_mac, dev_mac);
    assert_eq!(out.parsed_l2.password, pw6);
    assert_eq!(out.parsed_l2.transport, WolTransport::EtherType);
    assert_eq!(out.parsed_l2.src_ip, None);
    assert_eq!(
        out.parsed_udp9.transport,
        WolTransport::Udp {
            dst_port: WOL_UDP_PORT,
        }
    );
    assert_eq!(out.parsed_udp9.src_ip, Some(host_ip));
    assert_eq!(
        out.parsed_udp7.transport,
        WolTransport::Udp {
            dst_port: WOL_ALT_UDP_PORT,
        }
    );
    assert_eq!(
        out.parsed_custom.transport,
        WolTransport::Udp { dst_port: 40_009 }
    );
    assert_eq!(
        out.det_stats,
        WolStats {
            wakes_matched: 2,
            l2_wakes_matched: 1,
            udp_wakes_matched: 1,
            rejected_target_mismatch: 1,
            rejected_bad_password: 1,
            rejected_malformed: 1,
        }
    );
    assert_eq!(
        out.stack_l2_action,
        LanStackAction::WakeOnLan {
            src_mac: host_mac,
            src_ip: None,
            transport: WolTransport::EtherType,
        }
    );
    assert_eq!(
        out.stack_udp_action,
        LanStackAction::WakeOnLan {
            src_mac: host_mac,
            src_ip: Some(host_ip),
            transport: WolTransport::Udp {
                dst_port: WOL_UDP_PORT,
            },
        }
    );
    assert_eq!(out.stack_bad_pw_action, LanStackAction::None);
    assert_eq!(out.stack_acl_deny_action, LanStackAction::None);
    assert_eq!(
        out.stack_wol_stats,
        WolStats {
            wakes_matched: 2,
            l2_wakes_matched: 1,
            udp_wakes_matched: 1,
            rejected_target_mismatch: 0,
            rejected_bad_password: 1,
            rejected_malformed: 0,
        }
    );
    assert_eq!(out.stack_acl_stats.allowed, 3);
    assert_eq!(out.stack_acl_stats.denied_ip, 1);
}

#[test]
fn steady_state_acd_and_lan_stack_allocate_nothing() {
    let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02]);
    let server_ip = Ipv4Addr::new(192, 168, 50, 1);
    let offered_ip = Ipv4Addr::new(192, 168, 50, 42);
    let mask = Ipv4Addr::new(255, 255, 255, 0);

    let mut probe_buf = [0u8; ACD_FRAME_LEN];
    let mut ann_buf = [0u8; ACD_FRAME_LEN];
    let mut conflict_buf = [0u8; ACD_FRAME_LEN];
    let mut out_buf = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];
    let mut server_frame = [0u8; 512];
    let mut req_frame = [0u8; 512];

    struct Outcome {
        probe_len: usize,
        ann_len: usize,
        standalone_stats: AcdStats,
        standalone_state: AcdState,
        always_stats: AcdStats,
        stack_defend1: LanStackAction,
        stack_defend2: LanStackAction,
        stack_retreat: LanStackAction,
        stack_stats: AcdStats,
        stack_post_down_state: AcdState,
    }

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        // 1. Direct RFC 5227 probe and announcement wire builders.
        let probe_len = build_acd_probe_frame(dev_mac, offered_ip, &mut probe_buf)?;
        let ann_len = build_acd_announcement_frame(dev_mac, offered_ip, &mut ann_buf)?;
        let conflict_len = build_acd_announcement_frame(peer_mac, offered_ip, &mut conflict_buf)?;
        if probe_len != ACD_FRAME_LEN || ann_len != ACD_FRAME_LEN || conflict_len != ACD_FRAME_LEN {
            return Err(Status::INVALID_ARGUMENT);
        }

        // 2. Standalone AcdMonitor: full probing -> announcing -> active -> defend -> retreat.
        let mut mon = AcdMonitor::new(dev_mac);
        let mut now = ACD_PROBE_WAIT_MS;
        mon.start_probing(offered_ip, now)?;
        for i in 0..ACD_PROBE_NUM {
            if mon.poll_tx(now, &mut out_buf)? != Some(ACD_FRAME_LEN) {
                return Err(Status::INVALID_ARGUMENT);
            }
            if i + 1 < ACD_PROBE_NUM {
                now = now.wrapping_add(ACD_PROBE_INTERVAL_MS);
            } else {
                now = now.wrapping_add(ACD_ANNOUNCE_WAIT_MS);
            }
        }
        for i in 0..ACD_ANNOUNCE_NUM {
            if mon.poll_tx(now, &mut out_buf)? != Some(ACD_FRAME_LEN) {
                return Err(Status::INVALID_ARGUMENT);
            }
            if i + 1 < ACD_ANNOUNCE_NUM {
                now = now.wrapping_add(ACD_ANNOUNCE_INTERVAL_MS);
            }
        }
        if mon.state() != AcdState::Active {
            return Err(Status::INVALID_ARGUMENT);
        }
        if mon.handle_ethernet_frame(&conflict_buf[..conflict_len], now, &mut out_buf)?
            != AcdRxEvent::Defend(ACD_FRAME_LEN)
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        if mon.handle_ethernet_frame(
            &conflict_buf[..conflict_len],
            now.wrapping_add(1_000),
            &mut out_buf,
        )? != (AcdRxEvent::Retreat {
            conflict_ip: offered_ip,
            peer_mac,
        }) {
            return Err(Status::INVALID_ARGUMENT);
        }

        // 3. Standalone AcdMonitor under DefendAlways suppresses repeat defenses inside interval.
        let mut always = AcdMonitor::new(dev_mac).with_policy(AcdDefensePolicy::DefendAlways);
        always.start_active(offered_ip, 1_000)?;
        if always.handle_ethernet_frame(&conflict_buf[..conflict_len], 1_000, &mut out_buf)?
            != AcdRxEvent::Defend(ACD_FRAME_LEN)
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        if always.handle_ethernet_frame(&conflict_buf[..conflict_len], 2_000, &mut out_buf)?
            != AcdRxEvent::DefenseSuppressed
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        // 4. LanServiceStack end-to-end with NetAclFilter::lan_only() + AcdMonitor.
        let svc = MdnsServiceConfig::new("node-acd", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DHCPV4_CLIENT_PORT)?;
        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(dev_mac, svc)
            .with_acl(acl)
            .with_acd(AcdMonitor::new(dev_mac));
        let server_cfg = Dhcpv4OfferConfig::new(server_ip, offered_ip, mask, Some(server_ip), 3600);

        let discover_len = stack.on_link_change(true, 1_000, &mut out_buf)?;
        let parsed_disc = parse_eth_ipv4_udp(&out_buf[..discover_len])?;
        let offer_info = handle_dhcpv4_request(&server_cfg, parsed_disc.payload, &mut dhcp_reply)?;
        let srv_params = UdpFrameParams::new(
            server_mac,
            MacAddr::BROADCAST,
            server_ip,
            Ipv4Addr::BROADCAST,
            DHCPV4_SERVER_PORT,
            DHCPV4_CLIENT_PORT,
        );
        let offer_len = build_eth_ipv4_udp(
            &srv_params,
            &dhcp_reply[..offer_info.reply_len],
            &mut server_frame,
        )?;
        let LanStackAction::SendFrame(req_len) =
            stack.handle_ethernet_frame(&server_frame[..offer_len], 1_020, 0, &mut req_frame)
        else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let parsed_req = parse_eth_ipv4_udp(&req_frame[..req_len])?;
        let ack_info = handle_dhcpv4_request(&server_cfg, parsed_req.payload, &mut dhcp_reply)?;
        let ack_len = build_eth_ipv4_udp(
            &srv_params,
            &dhcp_reply[..ack_info.reply_len],
            &mut server_frame,
        )?;
        if stack.handle_ethernet_frame(&server_frame[..ack_len], 1_030, 0, &mut out_buf)
            != LanStackAction::None
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        let stack_defend1 =
            stack.handle_ethernet_frame(&conflict_buf[..conflict_len], 2_000, 0, &mut out_buf);
        let after_ms = 2_000 + u64::from(ACD_DEFEND_INTERVAL_MS);
        let stack_defend2 =
            stack.handle_ethernet_frame(&conflict_buf[..conflict_len], after_ms, 0, &mut out_buf);
        let stack_retreat = stack.handle_ethernet_frame(
            &conflict_buf[..conflict_len],
            after_ms + 1_000,
            0,
            &mut out_buf,
        );
        let stack_stats = stack.acd_stats();
        stack.set_link_up(false, after_ms + 2_000);
        let stack_post_down_state = match stack.acd() {
            Some(acd) => acd.state(),
            None => return Err(Status::NOT_FOUND),
        };

        Ok(Outcome {
            probe_len,
            ann_len,
            standalone_stats: mon.stats(),
            standalone_state: mon.state(),
            always_stats: always.stats(),
            stack_defend1,
            stack_defend2,
            stack_retreat,
            stack_stats,
            stack_post_down_state,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "RFC 5227 ACD and LanServiceStack ACD paths must allocate nothing"
    );
    assert_eq!(out.probe_len, ACD_FRAME_LEN);
    assert_eq!(out.ann_len, ACD_FRAME_LEN);
    assert_eq!(out.standalone_state, AcdState::Conflicted { peer_mac });
    assert_eq!(
        out.standalone_stats,
        AcdStats {
            probes_sent: 3,
            announcements_sent: 3,
            conflicts_detected: 2,
            defenses_sent: 1,
            retreats: 1,
        }
    );
    assert_eq!(
        out.always_stats,
        AcdStats {
            probes_sent: 0,
            announcements_sent: 1,
            conflicts_detected: 2,
            defenses_sent: 1,
            retreats: 0,
        }
    );
    assert_eq!(out.stack_defend1, LanStackAction::SendFrame(ACD_FRAME_LEN));
    assert_eq!(out.stack_defend2, LanStackAction::SendFrame(ACD_FRAME_LEN));
    assert_eq!(
        out.stack_retreat,
        LanStackAction::AddressConflict {
            conflict_ip: offered_ip,
            peer_mac,
        }
    );
    assert_eq!(
        out.stack_stats,
        AcdStats {
            probes_sent: 0,
            announcements_sent: 2,
            conflicts_detected: 3,
            defenses_sent: 2,
            retreats: 1,
        }
    );
    assert_eq!(out.stack_post_down_state, AcdState::Idle);
}

#[test]
fn steady_state_ptp_and_lan_stack_allocate_nothing() {
    let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let master_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    let master_ip = Ipv4Addr::new(192, 168, 50, 1);
    let offered_ip = Ipv4Addr::new(192, 168, 50, 42);
    let mask = Ipv4Addr::new(255, 255, 255, 0);
    let master_port = PtpPortIdentity::from_mac(master_mac, 1);
    let slave_port = PtpPortIdentity::from_mac(dev_mac, 1);

    let mut l2_frame = [0u8; 128];
    let mut udp_frame = [0u8; 128];
    let mut out_buf = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];
    let mut server_frame = [0u8; 512];
    let mut req_frame = [0u8; 512];

    struct Outcome {
        l2_sync_len: usize,
        l2_resp_len: usize,
        udp_sync_len: usize,
        udp_resp_len: usize,
        standalone_sample: PtpClockSample,
        standalone_stats: PtpStats,
        l2_stack_sample: PtpClockSample,
        udp_stack_sample: PtpClockSample,
        stack_stats: PtpStats,
        post_down_sample: Option<PtpClockSample>,
    }

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        // 1. Direct Layer 2 and IPv4 UDP PTPv2 frame encode + decode roundtrips.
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

        let l2_sync_len =
            build_ptp_l2_frame(master_mac, PTP_L2_MULTICAST_MAC, &sync_msg, &mut l2_frame)?;
        if u16::from_be_bytes([l2_frame[12], l2_frame[13]]) != ETHERTYPE_PTP {
            return Err(Status::INVALID_ARGUMENT);
        }
        let parsed_l2 = parse_ptp_ethernet_frame(&l2_frame[..l2_sync_len])?;
        if parsed_l2.transport != PtpTransport::Layer2 || parsed_l2.message != sync_msg {
            return Err(Status::INVALID_ARGUMENT);
        }

        let udp_sync_len = build_ptp_udp_frame(
            master_mac,
            master_ip,
            PTP_IPV4_MULTICAST_MAC,
            PTP_IPV4_MULTICAST_IP,
            &sync_msg,
            &mut udp_frame,
        )?;
        let parsed_udp = parse_ptp_ethernet_frame(&udp_frame[..udp_sync_len])?;
        if parsed_udp.transport != PtpTransport::UdpIpv4 || parsed_udp.message != sync_msg {
            return Err(Status::INVALID_ARGUMENT);
        }

        // 2. Standalone PtpV2Client two-step L2 Sync + Follow_Up + Delay_Req + Delay_Resp.
        let mut client = PtpV2Client::new(dev_mac).with_filter_shift(0);
        if client.handle_ethernet_frame(&l2_frame[..l2_sync_len], 1_000, 2_000_050_000)?
            != PtpRxEvent::Ignored
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        let l2_fup_len =
            build_ptp_l2_frame(master_mac, PTP_L2_MULTICAST_MAC, &fup_msg, &mut l2_frame)?;
        let PtpRxEvent::ClockUpdated(_) =
            client.handle_ethernet_frame(&l2_frame[..l2_fup_len], 1_000, 2_000_055_000)?
        else {
            return Err(Status::INVALID_ARGUMENT);
        };
        if client.poll_tx(1_000, 2_001_000_000, &mut out_buf)? != Some(PTP_L2_EVENT_FRAME_LEN) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let l2_resp_len =
            build_ptp_l2_frame(master_mac, PTP_L2_MULTICAST_MAC, &resp_msg, &mut l2_frame)?;
        let PtpRxEvent::ClockUpdated(standalone_sample) =
            client.handle_ethernet_frame(&l2_frame[..l2_resp_len], 1_005, 2_001_050_000)?
        else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let standalone_stats = client.stats();

        // 3. LanServiceStack end-to-end with NetAclFilter::lan_only() + L2 and UDPv4 PTPv2.
        let svc = MdnsServiceConfig::new("node-ptp", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DHCPV4_CLIENT_PORT)?;
        acl.allow_udp_port(PTP_UDP_EVENT_PORT)?;
        acl.allow_udp_port(PTP_UDP_GENERAL_PORT)?;
        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(dev_mac, svc)
            .with_acl(acl)
            .with_ptp(PtpV2Client::new(dev_mac).with_filter_shift(0));
        let server_cfg = Dhcpv4OfferConfig::new(master_ip, offered_ip, mask, Some(master_ip), 3600);

        let discover_len = stack.on_link_change(true, 1_000, &mut out_buf)?;
        let parsed_disc = parse_eth_ipv4_udp(&out_buf[..discover_len])?;
        let offer_info = handle_dhcpv4_request(&server_cfg, parsed_disc.payload, &mut dhcp_reply)?;
        let srv_params = UdpFrameParams::new(
            master_mac,
            MacAddr::BROADCAST,
            master_ip,
            Ipv4Addr::BROADCAST,
            DHCPV4_SERVER_PORT,
            DHCPV4_CLIENT_PORT,
        );
        let offer_len = build_eth_ipv4_udp(
            &srv_params,
            &dhcp_reply[..offer_info.reply_len],
            &mut server_frame,
        )?;
        let LanStackAction::SendFrame(req_len) =
            stack.handle_ethernet_frame(&server_frame[..offer_len], 1_020, 0, &mut req_frame)
        else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let parsed_req = parse_eth_ipv4_udp(&req_frame[..req_len])?;
        let ack_info = handle_dhcpv4_request(&server_cfg, parsed_req.payload, &mut dhcp_reply)?;
        let ack_len = build_eth_ipv4_udp(
            &srv_params,
            &dhcp_reply[..ack_info.reply_len],
            &mut server_frame,
        )?;
        if stack.handle_ethernet_frame(&server_frame[..ack_len], 1_030, 0, &mut out_buf)
            != LanStackAction::None
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        // L2 2-step cycle through LanServiceStack.
        let l2_sync_len =
            build_ptp_l2_frame(master_mac, PTP_L2_MULTICAST_MAC, &sync_msg, &mut l2_frame)?;
        if stack.handle_ethernet_frame(&l2_frame[..l2_sync_len], 1_100, 2_000_050, &mut out_buf)
            != LanStackAction::None
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        let l2_fup_len =
            build_ptp_l2_frame(master_mac, PTP_L2_MULTICAST_MAC, &fup_msg, &mut l2_frame)?;
        let LanStackAction::PtpUpdated(_) =
            stack.handle_ethernet_frame(&l2_frame[..l2_fup_len], 1_100, 2_000_055, &mut out_buf)
        else {
            return Err(Status::INVALID_ARGUMENT);
        };
        if stack.poll_ptp_tx(1_100, 2_001_000_000, &mut out_buf)? != Some(PTP_L2_EVENT_FRAME_LEN) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let l2_resp_len =
            build_ptp_l2_frame(master_mac, PTP_L2_MULTICAST_MAC, &resp_msg, &mut l2_frame)?;
        let LanStackAction::PtpUpdated(l2_stack_sample) =
            stack.handle_ethernet_frame(&l2_frame[..l2_resp_len], 1_105, 2_001_050, &mut out_buf)
        else {
            return Err(Status::INVALID_ARGUMENT);
        };

        // Switch stack to UDPv4 PTPv2 transport and run a UDP 2-step cycle.
        stack.set_ptp(Some(
            PtpV2Client::new(dev_mac)
                .with_transport(PtpTransport::UdpIpv4)
                .with_filter_shift(0),
        ));
        if stack.handle_ethernet_frame(&udp_frame[..udp_sync_len], 1_200, 2_000_050, &mut out_buf)
            != LanStackAction::None
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        let udp_fup_len = build_ptp_udp_frame(
            master_mac,
            master_ip,
            PTP_IPV4_MULTICAST_MAC,
            PTP_IPV4_MULTICAST_IP,
            &fup_msg,
            &mut udp_frame,
        )?;
        let LanStackAction::PtpUpdated(_) =
            stack.handle_ethernet_frame(&udp_frame[..udp_fup_len], 1_200, 2_000_055, &mut out_buf)
        else {
            return Err(Status::INVALID_ARGUMENT);
        };
        if stack.poll_ptp_tx(1_200, 2_001_000_000, &mut out_buf)? != Some(PTP_UDP_EVENT_FRAME_LEN) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let udp_resp_len = build_ptp_udp_frame(
            master_mac,
            master_ip,
            PTP_IPV4_MULTICAST_MAC,
            PTP_IPV4_MULTICAST_IP,
            &resp_msg,
            &mut udp_frame,
        )?;
        let LanStackAction::PtpUpdated(udp_stack_sample) =
            stack.handle_ethernet_frame(&udp_frame[..udp_resp_len], 1_205, 2_001_050, &mut out_buf)
        else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let stack_stats = stack.ptp_stats();
        stack.set_link_up(false, 1_300);
        let post_down_sample = stack.ptp_sample();

        Ok(Outcome {
            l2_sync_len,
            l2_resp_len,
            udp_sync_len,
            udp_resp_len,
            standalone_sample,
            standalone_stats,
            l2_stack_sample,
            udp_stack_sample,
            stack_stats,
            post_down_sample,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "IEEE 1588v2 PTPv2 and LanServiceStack PTP paths must allocate nothing"
    );
    assert_eq!(out.l2_sync_len, PTP_L2_EVENT_FRAME_LEN);
    assert_eq!(out.l2_resp_len, PTP_L2_DELAY_RESP_FRAME_LEN);
    assert_eq!(out.udp_sync_len, PTP_UDP_EVENT_FRAME_LEN);
    assert_eq!(out.udp_resp_len, PTP_UDP_DELAY_RESP_FRAME_LEN);
    assert_eq!(out.standalone_sample.offset_ns, 40_000);
    assert_eq!(out.standalone_sample.mean_path_delay_ns, 10_000);
    assert_eq!(out.l2_stack_sample.offset_ns, 40_000);
    assert_eq!(out.l2_stack_sample.mean_path_delay_ns, 10_000);
    assert_eq!(out.udp_stack_sample.offset_ns, 40_000);
    assert_eq!(out.udp_stack_sample.mean_path_delay_ns, 10_000);
    assert_eq!(
        out.standalone_stats,
        PtpStats {
            sync_received: 1,
            follow_up_received: 1,
            delay_req_sent: 1,
            delay_resp_received: 1,
            clock_updates: 2,
            domain_mismatches: 0,
            malformed_frames: 0,
            max_abs_offset_ns: 50_000,
        }
    );
    assert_eq!(out.stack_stats, out.standalone_stats);
    assert_eq!(out.post_down_sample, None);
}

#[test]
fn steady_state_health_snapshot_allocates_nothing() {
    let dev_mac = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    let peer_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02]);
    let server_ip = Ipv4Addr::new(192, 168, 50, 1);
    let offered_ip = Ipv4Addr::new(192, 168, 50, 42);
    let peer_ip = Ipv4Addr::new(192, 168, 50, 77);
    let mask = Ipv4Addr::new(255, 255, 255, 0);
    let master_port = PtpPortIdentity::from_mac(server_mac, 1);
    let slave_port = PtpPortIdentity::from_mac(dev_mac, 1);

    let mut out_buf = [0u8; 512];
    let mut rx_buf = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];
    let mut server_frame = [0u8; 512];
    let mut req_frame = [0u8; 512];
    let mut dns_buf = [0u8; 256];
    let mut icmp_buf = [0u8; 32];
    let mut sntp_buf = [0u8; SNTP_PACKET_LEN];

    struct Outcome {
        down_snap: LanHealthSnapshot,
        unlocked_ptp_snap: LanHealthSnapshot,
        ready_snap: LanHealthSnapshot,
        acl_denied_snap: LanHealthSnapshot,
        acd_defend_snap: LanHealthSnapshot,
        acd_retreat_snap: LanHealthSnapshot,
        shutdown_snap: LanHealthSnapshot,
        resp_stats: ResponderStats,
    }

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let svc = MdnsServiceConfig::new("node-health", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DHCPV4_CLIENT_PORT)?;
        acl.allow_udp_port(MDNS_PORT)?;
        acl.allow_udp_port(SNTP_PORT)?;
        acl.allow_udp_port(5_901)?;

        let mut bcn_tx =
            UdpBroadcastBeacon::broadcast(dev_mac, Ipv4Addr::UNSPECIFIED, 5_900, 1_000);
        bcn_tx.set_payload(b"BCN1ok")?;

        let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(dev_mac, svc)
            .with_sntp(2, *b"LOCL")
            .with_ptp(PtpV2Client::new(dev_mac).with_filter_shift(0))
            .with_igmp(IgmpV2Client::new())
            .with_lldp(LldpAdvertiser::new(dev_mac).with_system_name("node-health"))
            .with_lldp_neighbors(LldpNeighborTable::new())
            .with_acd(AcdMonitor::new(dev_mac))
            .with_acl(acl)
            .with_beacon_tx(bcn_tx)
            .with_beacon_rx(UdpBroadcastBeaconRx::new(5_901).with_magic_prefix(*b"RXOK"))
            .with_wol(WolDetector::new(dev_mac));

        let down_snap = stack.health_snapshot(500);

        // Link up + DHCPv4 bind.
        let server_cfg = Dhcpv4OfferConfig::new(server_ip, offered_ip, mask, Some(server_ip), 3600);
        let discover_len = stack.on_link_change(true, 1_000, &mut out_buf)?;
        let parsed_disc = parse_eth_ipv4_udp(&out_buf[..discover_len])?;
        let offer_info = handle_dhcpv4_request(&server_cfg, parsed_disc.payload, &mut dhcp_reply)?;
        let srv_params = UdpFrameParams::new(
            server_mac,
            MacAddr::BROADCAST,
            server_ip,
            Ipv4Addr::BROADCAST,
            DHCPV4_SERVER_PORT,
            DHCPV4_CLIENT_PORT,
        );
        let offer_len = build_eth_ipv4_udp(
            &srv_params,
            &dhcp_reply[..offer_info.reply_len],
            &mut server_frame,
        )?;
        let LanStackAction::SendFrame(req_len) =
            stack.handle_ethernet_frame(&server_frame[..offer_len], 1_020, 0, &mut req_frame)
        else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let parsed_req = parse_eth_ipv4_udp(&req_frame[..req_len])?;
        let ack_info = handle_dhcpv4_request(&server_cfg, parsed_req.payload, &mut dhcp_reply)?;
        let ack_len = build_eth_ipv4_udp(
            &srv_params,
            &dhcp_reply[..ack_info.reply_len],
            &mut server_frame,
        )?;
        if stack.handle_ethernet_frame(&server_frame[..ack_len], 1_030, 0, &mut out_buf)
            != LanStackAction::None
        {
            return Err(Status::INVALID_ARGUMENT);
        }

        // Join one multicast group and drain initial TX (mDNS, IGMP, Beacon TX, LLDP TX).
        let _ = stack.join_multicast_group(Ipv4Addr::new(239, 10, 0, 1), 1_040)?;
        for _ in 0..10 {
            if stack.poll_tx(1_050, &mut out_buf)?.is_none() {
                break;
            }
        }
        let unlocked_ptp_snap = stack.health_snapshot(1_060);

        // ARP request -> ARP reply + neighbor learned.
        let arp_req = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: peer_mac,
            sender_ip: peer_ip,
            target_mac: MacAddr::ZERO,
            target_ip: offered_ip,
        };
        let arp_len = build_eth_arp_frame(peer_mac, MacAddr::BROADCAST, &arp_req, &mut rx_buf)?;
        if !matches!(
            stack.handle_ethernet_frame(&rx_buf[..arp_len], 1_100, 0, &mut out_buf),
            LanStackAction::SendFrame(_)
        ) {
            return Err(Status::INVALID_ARGUMENT);
        }

        // ICMPv4 Echo Request -> Echo Reply.
        let icmp_len = ICMPV4_HEADER_LEN + 4;
        icmp_buf[..icmp_len].fill(0);
        icmp_buf[0] = ICMPV4_TYPE_ECHO_REQUEST;
        icmp_buf[4..6].copy_from_slice(&0x1111u16.to_be_bytes());
        icmp_buf[6..8].copy_from_slice(&0x0001u16.to_be_bytes());
        icmp_buf[ICMPV4_HEADER_LEN..icmp_len].copy_from_slice(b"ping");
        let icmp_csum = internet_checksum(&icmp_buf[..icmp_len]).to_be_bytes();
        icmp_buf[2] = icmp_csum[0];
        icmp_buf[3] = icmp_csum[1];
        let icmp_frame_len = build_eth_ipv4_packet(
            peer_mac,
            dev_mac,
            peer_ip,
            offered_ip,
            IP_PROTO_ICMPV4,
            IPV4_DEFAULT_TTL,
            0x0020,
            &icmp_buf[..icmp_len],
            &mut rx_buf,
        )?;
        if !matches!(
            stack.handle_ethernet_frame(&rx_buf[..icmp_frame_len], 1_110, 0, &mut out_buf),
            LanStackAction::SendFrame(_)
        ) {
            return Err(Status::INVALID_ARGUMENT);
        }

        // SNTPv4 client request -> SNTP reply.
        let t1 = NtpTimestamp::from_unix_us(1_764_315_142_000_000)?;
        SntpPacket::client_request(t1).encode(&mut sntp_buf);
        let sntp_params =
            UdpFrameParams::new(peer_mac, dev_mac, peer_ip, offered_ip, 51_234, SNTP_PORT);
        let sntp_len = build_eth_ipv4_udp(&sntp_params, &sntp_buf, &mut rx_buf)?;
        if !matches!(
            stack.handle_ethernet_frame(
                &rx_buf[..sntp_len],
                1_120,
                1_764_315_142_002_500,
                &mut out_buf
            ),
            LanStackAction::SendFrame(_)
        ) {
            return Err(Status::INVALID_ARGUMENT);
        }

        // mDNS peer announcement -> 1 peer.
        let peer_cfg =
            MdnsServiceConfig::new("node-peer", "_http._tcp", 8080, peer_ip).with_ttl(60);
        let dns_len = build_mdns_announcement(&peer_cfg, &mut dns_buf)?;
        let mcast_mac =
            multicast_mac_for_ipv4(MDNS_MULTICAST_IPV4).ok_or(Status::INVALID_ARGUMENT)?;
        let mdns_params = UdpFrameParams::new(
            peer_mac,
            mcast_mac,
            peer_ip,
            MDNS_MULTICAST_IPV4,
            MDNS_PORT,
            MDNS_PORT,
        );
        let mdns_len = build_eth_ipv4_udp(&mdns_params, &dns_buf[..dns_len], &mut rx_buf)?;
        let _ = stack.handle_ethernet_frame(&rx_buf[..mdns_len], 1_130, 0, &mut out_buf);

        // LLDP neighbor frame -> 1 neighbor.
        let lldp_len = build_lldp_frame(
            peer_mac,
            Some("eth1"),
            120,
            Some("sw0"),
            None,
            Some(peer_ip),
            1,
            &mut rx_buf,
        )?;
        let _ = stack.handle_ethernet_frame(&rx_buf[..lldp_len], 1_140, 0, &mut out_buf);

        // Beacon RX frame -> 1 accepted beacon.
        let bcn_rx_len = build_udp_beacon_frame(
            peer_mac,
            peer_ip,
            5_901,
            5_901,
            BeaconTarget::LimitedBroadcast,
            1,
            0x0021,
            b"RXOKbody",
            &mut rx_buf,
        )?;
        if !matches!(
            stack.handle_ethernet_frame(&rx_buf[..bcn_rx_len], 1_150, 0, &mut out_buf),
            LanStackAction::ReceivedBeacon { .. }
        ) {
            return Err(Status::INVALID_ARGUMENT);
        }

        // Wake-on-LAN L2 frame -> 1 wake matched.
        let wol_len = build_wol_l2_frame(peer_mac, dev_mac, WolPassword::None, &mut rx_buf)?;
        if !matches!(
            stack.handle_ethernet_frame(&rx_buf[..wol_len], 1_160, 0, &mut out_buf),
            LanStackAction::WakeOnLan { .. }
        ) {
            return Err(Status::INVALID_ARGUMENT);
        }

        // PTPv2 L2 two-step Sync + Follow_Up + Delay_Req + Delay_Resp -> locked.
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
            build_ptp_l2_frame(server_mac, PTP_L2_MULTICAST_MAC, &sync_msg, &mut rx_buf)?;
        let _ = stack.handle_ethernet_frame(&rx_buf[..sync_len], 1_200, 2_000_050, &mut out_buf);
        let fup_len = build_ptp_l2_frame(server_mac, PTP_L2_MULTICAST_MAC, &fup_msg, &mut rx_buf)?;
        let _ = stack.handle_ethernet_frame(&rx_buf[..fup_len], 1_200, 2_000_055, &mut out_buf);
        if stack.poll_ptp_tx(1_200, 2_001_000_000, &mut out_buf)? != Some(PTP_L2_EVENT_FRAME_LEN) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let resp_len =
            build_ptp_l2_frame(server_mac, PTP_L2_MULTICAST_MAC, &resp_msg, &mut rx_buf)?;
        let _ = stack.handle_ethernet_frame(&rx_buf[..resp_len], 1_205, 2_001_050, &mut out_buf);

        let ready_snap = stack.health_snapshot(1_210);

        // Public-IP ICMP frame denied by ACL -> Degraded.
        let ext_icmp_len = build_eth_ipv4_packet(
            peer_mac,
            dev_mac,
            Ipv4Addr::new(198, 51, 100, 9),
            offered_ip,
            IP_PROTO_ICMPV4,
            IPV4_DEFAULT_TTL,
            0x0022,
            &icmp_buf[..icmp_len],
            &mut rx_buf,
        )?;
        let _ = stack.handle_ethernet_frame(&rx_buf[..ext_icmp_len], 1_220, 0, &mut out_buf);
        let acl_denied_snap = stack.health_snapshot(1_220);

        // ACD conflict defense (Degraded) -> second conflict within DEFEND_INTERVAL -> retreat (Faulted).
        let conflict_len = build_acd_announcement_frame(peer_mac, offered_ip, &mut rx_buf)?;
        let _ = stack.handle_ethernet_frame(&rx_buf[..conflict_len], 1_300, 0, &mut out_buf);
        let acd_defend_snap = stack.health_snapshot(1_300);
        let _ = stack.handle_ethernet_frame(&rx_buf[..conflict_len], 1_400, 0, &mut out_buf);
        let acd_retreat_snap = stack.health_snapshot(1_400);

        // Graceful shutdown -> Faulted with shutting_down == true.
        stack.shutdown(1_500);
        let shutdown_snap = stack.health_snapshot(1_500);
        let resp_stats = stack.auto_ip().responder_stats();

        Ok(Outcome {
            down_snap,
            unlocked_ptp_snap,
            ready_snap,
            acl_denied_snap,
            acd_defend_snap,
            acd_retreat_snap,
            shutdown_snap,
            resp_stats,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "LanServiceStack::health_snapshot steady-state path must allocate nothing"
    );

    let all_mask = LAN_SUBSYSTEM_AUTO_IP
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
        | LAN_SUBSYSTEM_WOL;
    assert_eq!(out.down_snap.verdict, LanHealthVerdict::Faulted);
    assert_eq!(out.down_snap.active_subsystems, all_mask);
    assert_eq!(out.down_snap.active_subsystem_count(), 14);
    assert_eq!(
        out.down_snap.verdict.to_device_health(),
        DeviceHealth::Faulted
    );

    assert_eq!(out.unlocked_ptp_snap.verdict, LanHealthVerdict::Degraded);
    assert!(!out.unlocked_ptp_snap.ptp_locked);
    assert_eq!(
        out.unlocked_ptp_snap.verdict.to_device_health(),
        DeviceHealth::Degraded
    );

    assert_eq!(out.ready_snap.verdict, LanHealthVerdict::Ready);
    assert!(out.ready_snap.is_ready());
    assert_eq!(
        out.ready_snap.verdict.to_device_health(),
        DeviceHealth::Healthy
    );
    assert_eq!(out.ready_snap.active_ip, Some(offered_ip));
    assert_eq!(out.ready_snap.arp_neighbors, 1);
    assert_eq!(out.ready_snap.mdns_peers, 1);
    assert_eq!(out.ready_snap.lldp_neighbors, 1);
    assert_eq!(out.ready_snap.igmp_groups, 1);
    assert_eq!(out.ready_snap.acd_state, Some(AcdState::Active));
    assert_eq!(out.ready_snap.acd_conflicts, 0);
    assert_eq!(out.ready_snap.acd_retreats, 0);
    assert_eq!(out.ready_snap.acl_denied, 0);
    assert_eq!(out.ready_snap.malformed_frames, 0);
    assert_eq!(out.ready_snap.arp_replies_sent, 1);
    assert_eq!(out.ready_snap.icmp_echo_replies_sent, 1);
    assert_eq!(out.ready_snap.sntp_replies_sent, 1);
    assert_eq!(out.ready_snap.beacon_tx_frames, 1);
    assert_eq!(out.ready_snap.beacon_rx_accepted, 1);
    assert_eq!(out.ready_snap.wol_wakes_matched, 1);
    assert!(out.ready_snap.ptp_locked);
    assert_eq!(out.ready_snap.ptp_offset_ns, Some(40_000));
    assert_eq!(out.ready_snap.ptp_mean_path_delay_ns, Some(10_000));
    assert_eq!(out.ready_snap.ptp_smoothed_offset_ns, Some(40_000));
    assert_eq!(out.ready_snap.ptp_clock_updates, 2);

    assert_eq!(out.acl_denied_snap.verdict, LanHealthVerdict::Degraded);
    assert_eq!(out.acl_denied_snap.acl_denied, 1);

    assert_eq!(out.acd_defend_snap.verdict, LanHealthVerdict::Degraded);
    assert_eq!(out.acd_defend_snap.acd_conflicts, 1);
    assert_eq!(out.acd_defend_snap.acd_retreats, 0);

    assert_eq!(out.acd_retreat_snap.verdict, LanHealthVerdict::Faulted);
    assert_eq!(
        out.acd_retreat_snap.acd_state,
        Some(AcdState::Conflicted { peer_mac })
    );
    assert_eq!(out.acd_retreat_snap.acd_conflicts, 2);
    assert_eq!(out.acd_retreat_snap.acd_retreats, 1);

    assert_eq!(out.shutdown_snap.verdict, LanHealthVerdict::Faulted);
    assert!(out.shutdown_snap.shutting_down);

    assert_eq!(
        out.resp_stats,
        ResponderStats {
            arp_replies_sent: 1,
            icmp_echo_replies_sent: 1,
            sntp_replies_sent: 1,
            malformed_frames: 0,
        }
    );
}

#[test]
fn steady_state_health_beacon_and_json_allocate_nothing() {
    struct Outcome {
        snap: LanHealthSnapshot,
        direct_beacon_len: usize,
        updated_len: usize,
        json_len: usize,
        max_json_len: usize,
        direct_decoded: LanHealthBeacon,
        wire_decoded: LanHealthBeacon,
        rx_stats: BeaconRxStats,
    }

    let dev_mac = MacAddr::new([0x02, 0x22, 0x33, 0x44, 0x55, 0x66]);
    let server_mac = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
    let server_ip = Ipv4Addr::new(192, 168, 88, 1);
    let offered_ip = Ipv4Addr::new(192, 168, 88, 25);
    let mask = Ipv4Addr::new(255, 255, 255, 0);
    let beacon_port = 5_920u16;

    let master_port = PtpPortIdentity::from_mac(server_mac, 1);
    let slave_port = PtpPortIdentity::from_mac(dev_mac, 1);

    let svc = MdnsServiceConfig::new("node-health-bcn", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED);
    let bcn_tx = UdpBroadcastBeacon::broadcast(dev_mac, Ipv4Addr::UNSPECIFIED, beacon_port, 1_000);
    let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(dev_mac, svc)
        .with_sntp(2, *b"LOCL")
        .with_ptp(PtpV2Client::new(dev_mac).with_filter_shift(0))
        .with_acd(AcdMonitor::new(dev_mac))
        .with_beacon_tx(bcn_tx);

    let mut out_buf = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];
    let mut server_frame = [0u8; 512];
    let mut req_frame = [0u8; 512];
    let mut rx_buf = [0u8; 512];

    // Bring link up and bind DHCPv4 before measuring steady-state zero-alloc path.
    let server_cfg = Dhcpv4OfferConfig::new(server_ip, offered_ip, mask, Some(server_ip), 3_600);
    let discover_len = stack.on_link_change(true, 1_000, &mut out_buf).unwrap();
    let parsed_disc = parse_eth_ipv4_udp(&out_buf[..discover_len]).unwrap();
    let offer_info =
        handle_dhcpv4_request(&server_cfg, parsed_disc.payload, &mut dhcp_reply).unwrap();
    let srv_params = UdpFrameParams::new(
        server_mac,
        MacAddr::BROADCAST,
        server_ip,
        Ipv4Addr::BROADCAST,
        DHCPV4_SERVER_PORT,
        DHCPV4_CLIENT_PORT,
    );
    let offer_len = build_eth_ipv4_udp(
        &srv_params,
        &dhcp_reply[..offer_info.reply_len],
        &mut server_frame,
    )
    .unwrap();
    let LanStackAction::SendFrame(req_len) =
        stack.handle_ethernet_frame(&server_frame[..offer_len], 1_020, 0, &mut req_frame)
    else {
        panic!("expected DHCPREQUEST frame");
    };
    let parsed_req = parse_eth_ipv4_udp(&req_frame[..req_len]).unwrap();
    let ack_info = handle_dhcpv4_request(&server_cfg, parsed_req.payload, &mut dhcp_reply).unwrap();
    let ack_len = build_eth_ipv4_udp(
        &srv_params,
        &dhcp_reply[..ack_info.reply_len],
        &mut server_frame,
    )
    .unwrap();
    assert_eq!(
        stack.handle_ethernet_frame(&server_frame[..ack_len], 1_030, 0, &mut out_buf),
        LanStackAction::None
    );

    for _ in 0..8 {
        if stack.poll_tx(1_050, &mut out_buf).unwrap().is_none() {
            break;
        }
    }

    // Lock PTPv2 slave clock so the stack reaches LanHealthVerdict::Ready.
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
        build_ptp_l2_frame(server_mac, PTP_L2_MULTICAST_MAC, &sync_msg, &mut rx_buf).unwrap();
    let _ = stack.handle_ethernet_frame(&rx_buf[..sync_len], 1_200, 2_000_050, &mut out_buf);
    let fup_len =
        build_ptp_l2_frame(server_mac, PTP_L2_MULTICAST_MAC, &fup_msg, &mut rx_buf).unwrap();
    let _ = stack.handle_ethernet_frame(&rx_buf[..fup_len], 1_200, 2_000_055, &mut out_buf);
    assert_eq!(
        stack
            .poll_ptp_tx(1_200, 2_001_000_000, &mut out_buf)
            .unwrap(),
        Some(PTP_L2_EVENT_FRAME_LEN)
    );
    let resp_len =
        build_ptp_l2_frame(server_mac, PTP_L2_MULTICAST_MAC, &resp_msg, &mut rx_buf).unwrap();
    let _ = stack.handle_ethernet_frame(&rx_buf[..resp_len], 1_205, 2_001_050, &mut out_buf);

    let mut direct_beacon_buf = [0u8; LAN_HEALTH_BEACON_LEN];
    let mut json_buf = [0u8; LAN_HEALTH_JSON_MAX_LEN];
    let mut max_json_buf = [0u8; LAN_HEALTH_JSON_MAX_LEN];
    let mut tx_frame = [0u8; 512];
    let mut beacon_rx =
        UdpBroadcastBeaconRx::new(beacon_port).with_magic_prefix(LAN_HEALTH_BEACON_MAGIC);

    let mut max_snap = LanHealthSnapshot::zero();
    max_snap.captured_ms = u64::MAX;
    max_snap.active_ip = Some(Ipv4Addr::new(255, 255, 255, 255));
    max_snap.ptp_offset_ns = Some(i64::MIN);
    max_snap.ptp_mean_path_delay_ns = Some(i64::MIN);
    max_snap.ptp_smoothed_offset_ns = Some(i64::MIN);

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let snap = stack.health_snapshot(1_210);
        let direct_beacon_len = encode_lan_health_beacon(&snap, &mut direct_beacon_buf)?;
        let direct_decoded = decode_lan_health_beacon(&direct_beacon_buf[..direct_beacon_len])?;
        let json_len = write_lan_health_json(&snap, &mut json_buf)?;
        let max_json_len = write_lan_health_json(&max_snap, &mut max_json_buf)?;

        let updated_len = stack.update_health_beacon(1_210)?;
        let mut wire_decoded = None;
        for _ in 0..8 {
            let Some(frame_len) = stack.poll_tx(1_210, &mut tx_frame)? else {
                break;
            };
            if let Some(received) = beacon_rx.ingest_ethernet_frame(&tx_frame[..frame_len], 1_211) {
                wire_decoded = Some(decode_lan_health_beacon(received.payload)?);
                break;
            }
        }
        let wire_decoded = wire_decoded.ok_or(Status::NOT_FOUND)?;

        Ok(Outcome {
            snap,
            direct_beacon_len,
            updated_len,
            json_len,
            max_json_len,
            direct_decoded,
            wire_decoded,
            rx_stats: beacon_rx.stats(),
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "health beacon codec, JSON writer, and update_health_beacon steady-state paths must allocate nothing"
    );

    assert_eq!(out.direct_beacon_len, LAN_HEALTH_BEACON_LEN);
    assert_eq!(out.updated_len, LAN_HEALTH_BEACON_LEN);
    assert_eq!(&direct_beacon_buf[0..4], &LAN_HEALTH_BEACON_MAGIC);
    assert_eq!(direct_beacon_buf[4], LAN_HEALTH_BEACON_VERSION);
    let expected_flags = LAN_HEALTH_FLAG_LINK_UP
        | LAN_HEALTH_FLAG_PTP_LOCKED
        | LAN_HEALTH_FLAG_HAS_ACTIVE_IP
        | LAN_HEALTH_FLAG_HAS_PTP_OFFSET
        | LAN_HEALTH_FLAG_HAS_PTP_DELAY;
    assert_eq!(direct_beacon_buf[6], expected_flags);
    assert_eq!(
        direct_beacon_buf[6] & (LAN_HEALTH_FLAG_SHUTTING_DOWN | LAN_HEALTH_FLAG_ACD_CONFLICTED),
        0
    );

    assert_eq!(
        out.direct_decoded,
        LanHealthBeacon::from_snapshot(&out.snap)
    );
    assert_eq!(out.wire_decoded, out.direct_decoded);
    assert_eq!(out.wire_decoded.verdict, LanHealthVerdict::Ready);
    assert_eq!(out.wire_decoded.active_ip, Some(offered_ip));
    assert!(out.wire_decoded.ptp_locked);
    assert_eq!(out.wire_decoded.ptp_offset_ns, Some(40_000));
    assert_eq!(out.wire_decoded.ptp_mean_path_delay_ns, Some(10_000));
    assert_eq!(out.rx_stats.frames_accepted, 1);

    assert!(out.json_len <= LAN_HEALTH_JSON_MAX_LEN);
    assert!(out.max_json_len <= LAN_HEALTH_JSON_MAX_LEN);
    let json = core::str::from_utf8(&json_buf[..out.json_len]).unwrap();
    assert!(json.contains("\"verdict\":\"ready\""));
    assert!(json.contains("\"captured_ms\":1210"));
    assert!(json.contains("\"active_ip\":\"192.168.88.25\""));
    assert!(json.contains("\"ptp_locked\":true"));
    assert!(json.contains("\"ptp_offset_ns\":40000"));
    assert!(json.contains("\"ptp_mean_path_delay_ns\":10000"));
    assert!(!json.contains("\"min\""));
    assert!(!json.contains("\"min_"));

    let max_json = core::str::from_utf8(&max_json_buf[..out.max_json_len]).unwrap();
    assert!(max_json.contains("\"captured_ms\":18446744073709551615"));
    assert!(max_json.contains("\"ptp_offset_ns\":-9223372036854775808"));
}

#[test]
fn steady_state_health_peer_table_and_peers_json_allocate_nothing() {
    struct Outcome {
        u1: LanHealthPeerUpdate,
        u1_refresh: LanHealthPeerUpdate,
        u2: LanHealthPeerUpdate,
        u3: LanHealthPeerUpdate,
        u4_evict: LanHealthPeerUpdate,
        peer1: LanHealthPeerEntry,
        summary: LanHealthFleetSummary,
        table_stats: LanHealthPeerTableStats,
        rx_stats: BeaconRxStats,
        json_len: usize,
    }

    assert_eq!(DEFAULT_LAN_HEALTH_MAX_PEERS, 8);
    assert_eq!(DEFAULT_LAN_HEALTH_PEER_STALE_MS, 5_000);
    assert_eq!(DEFAULT_LAN_HEALTH_PEER_EXPIRE_MS, 15_000);

    let beacon_port = 5_940u16;
    let mac1 = MacAddr::new([0x02, 0x10, 0x00, 0x00, 0x00, 0x01]);
    let mac2 = MacAddr::new([0x02, 0x10, 0x00, 0x00, 0x00, 0x02]);
    let mac3 = MacAddr::new([0x02, 0x10, 0x00, 0x00, 0x00, 0x03]);
    let mac4 = MacAddr::new([0x02, 0x10, 0x00, 0x00, 0x00, 0x04]);
    let ip1 = Ipv4Addr::new(192, 168, 90, 11);
    let ip2 = Ipv4Addr::new(192, 168, 90, 12);
    let ip3 = Ipv4Addr::new(192, 168, 90, 13);
    let ip4 = Ipv4Addr::new(192, 168, 90, 14);

    let make_lease = |ip: Ipv4Addr| Dhcpv4Lease {
        assigned_ip: ip,
        server_ip: Ipv4Addr::new(192, 168, 90, 1),
        subnet_mask: Ipv4Addr::new(255, 255, 255, 0),
        router: Some(Ipv4Addr::new(192, 168, 90, 1)),
        dns: None,
        lease_secs: 3_600,
        obtained_ms: 0,
        t1_renew_ms: 0,
        t2_rebind_ms: 0,
        expires_ms: 0,
    };

    let mut snap1 = LanHealthSnapshot::zero();
    snap1.captured_ms = 1_000;
    snap1.active_subsystems = LAN_SUBSYSTEM_AUTO_IP | LAN_SUBSYSTEM_PTP;
    snap1.link_up = true;
    snap1.active_ip = Some(ip1);
    snap1.auto_ip_mode = AutoIpMode::DhcpBound(make_lease(ip1));
    snap1.ptp_locked = true;
    snap1.ptp_offset_ns = Some(-25_400);
    snap1.ptp_mean_path_delay_ns = Some(8_000);
    snap1.verdict = snap1.classify_verdict();

    let mut snap1_v2 = snap1;
    snap1_v2.captured_ms = 1_500;

    let mut snap2 = LanHealthSnapshot::zero();
    snap2.captured_ms = 1_100;
    snap2.link_up = true;
    snap2.active_ip = Some(ip2);
    snap2.auto_ip_mode = AutoIpMode::LinkLocalActive(ip2);
    snap2.acd_conflicts = 2;
    snap2.acl_denied = 1;
    snap2.malformed_frames = 3;
    snap2.ptp_offset_ns = Some(60_000);
    snap2.verdict = snap2.classify_verdict();

    let mut snap3 = LanHealthSnapshot::zero();
    snap3.captured_ms = 3_000;
    snap3.shutting_down = true;
    snap3.verdict = snap3.classify_verdict();

    let mut snap4 = LanHealthSnapshot::zero();
    snap4.captured_ms = 7_000;
    snap4.link_up = true;
    snap4.active_ip = Some(ip4);
    snap4.auto_ip_mode = AutoIpMode::DhcpBound(make_lease(ip4));
    snap4.acl_denied = 4;
    snap4.ptp_offset_ns = Some(i64::MIN);
    snap4.ptp_mean_path_delay_ns = Some(i64::MIN);
    snap4.verdict = snap4.classify_verdict();

    let mut tx1: UdpBroadcastBeacon<LAN_HEALTH_BEACON_LEN> =
        UdpBroadcastBeacon::broadcast(mac1, ip1, beacon_port, 500);
    let mut tx2: UdpBroadcastBeacon<LAN_HEALTH_BEACON_LEN> =
        UdpBroadcastBeacon::broadcast(mac2, ip2, beacon_port, 1_000);
    let mut tx3: UdpBroadcastBeacon<LAN_HEALTH_BEACON_LEN> =
        UdpBroadcastBeacon::broadcast(mac3, ip3, beacon_port, 1_000);
    let mut tx4: UdpBroadcastBeacon<LAN_HEALTH_BEACON_LEN> =
        UdpBroadcastBeacon::broadcast(mac4, ip4, beacon_port, 1_000);

    let mut beacon_rx =
        UdpBroadcastBeaconRx::new(beacon_port).with_magic_prefix(LAN_HEALTH_BEACON_MAGIC);
    let mut table: LanHealthPeerTable<3> = LanHealthPeerTable::new()
        .with_stale_timeout_ms(DEFAULT_LAN_HEALTH_PEER_STALE_MS)
        .with_expire_timeout_ms(DEFAULT_LAN_HEALTH_PEER_EXPIRE_MS);

    let mut payload_buf = [0u8; LAN_HEALTH_BEACON_LEN];
    let mut eth_buf = [0u8; 256];
    let mut json_buf =
        [0u8; LAN_HEALTH_PEERS_JSON_HEADER_MAX_LEN + 3 * LAN_HEALTH_PEER_JSON_ENTRY_MAX_LEN];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        // Peer 1 initial insert at t=1_000.
        let p_len = encode_lan_health_beacon(&snap1, &mut payload_buf)?;
        tx1.set_payload(&payload_buf[..p_len])?;
        let f_len = tx1.poll_tx(1_000, &mut eth_buf)?.ok_or(Status::NOT_FOUND)?;
        let u1 = table.ingest_ethernet_frame(&mut beacon_rx, &eth_buf[..f_len], 1_000)?;

        // Peer 2 insert at t=1_100 (will become oldest after peer 1 refreshes).
        let p_len = encode_lan_health_beacon(&snap2, &mut payload_buf)?;
        tx2.set_payload(&payload_buf[..p_len])?;
        let f_len = tx2.poll_tx(1_100, &mut eth_buf)?.ok_or(Status::NOT_FOUND)?;
        let u2 = table.ingest_ethernet_frame(&mut beacon_rx, &eth_buf[..f_len], 1_100)?;

        // Peer 1 in-place refresh at t=1_500.
        let p_len = encode_lan_health_beacon(&snap1_v2, &mut payload_buf)?;
        tx1.set_payload(&payload_buf[..p_len])?;
        let f_len = tx1.poll_tx(1_500, &mut eth_buf)?.ok_or(Status::NOT_FOUND)?;
        let u1_refresh = table.ingest_ethernet_frame(&mut beacon_rx, &eth_buf[..f_len], 1_500)?;

        // Peer 3 insert at t=3_000 (table now full).
        let p_len = encode_lan_health_beacon(&snap3, &mut payload_buf)?;
        tx3.set_payload(&payload_buf[..p_len])?;
        let f_len = tx3.poll_tx(3_000, &mut eth_buf)?.ok_or(Status::NOT_FOUND)?;
        let u3 = table.ingest_ethernet_frame(&mut beacon_rx, &eth_buf[..f_len], 3_000)?;

        // Peer 4 insert at t=7_000 deterministically evicts oldest peer (slot 1 -> mac2).
        let p_len = encode_lan_health_beacon(&snap4, &mut payload_buf)?;
        tx4.set_payload(&payload_buf[..p_len])?;
        let f_len = tx4.poll_tx(7_000, &mut eth_buf)?.ok_or(Status::NOT_FOUND)?;
        let u4_evict = table.ingest_ethernet_frame(&mut beacon_rx, &eth_buf[..f_len], 7_000)?;

        let peer1 = *table.get_by_mac(mac1, 7_000).ok_or(Status::NOT_FOUND)?;
        let summary = table.fleet_summary(7_000);
        let json_len = write_lan_health_peers_json(&table, 7_000, &mut json_buf)?;

        Ok(Outcome {
            u1,
            u1_refresh,
            u2,
            u3,
            u4_evict,
            peer1,
            summary,
            table_stats: table.stats(),
            rx_stats: beacon_rx.stats(),
            json_len,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "LanHealthPeerTable ingest, eviction, fleet_summary, and /v1/net/peers JSON must allocate nothing"
    );

    assert_eq!(out.u1, LanHealthPeerUpdate::Inserted(0));
    assert_eq!(out.u2, LanHealthPeerUpdate::Inserted(1));
    assert_eq!(out.u1_refresh, LanHealthPeerUpdate::Updated(0));
    assert_eq!(out.u3, LanHealthPeerUpdate::Inserted(2));
    assert_eq!(
        out.u4_evict,
        LanHealthPeerUpdate::Evicted {
            slot: 1,
            evicted_mac: mac2,
        }
    );
    assert_eq!(out.peer1.beacons_received, 2);
    assert_eq!(out.peer1.ptp_offset_us, Some(-25));
    assert_eq!(out.peer1.ptp_mean_path_delay_us, Some(8));
    assert_eq!(
        out.summary,
        LanHealthFleetSummary {
            total_peers: 3,
            ready_peers: 0,
            degraded_peers: 1,
            faulted_peers: 1,
            stale_peers: 1,
            ptp_locked_peers: 1,
            total_acd_conflicts: 0,
            total_acl_denied: 4,
            total_malformed_frames: 0,
            max_abs_ptp_offset_us: 9_223_372_036_854_775,
        }
    );
    assert_eq!(
        out.table_stats,
        LanHealthPeerTableStats {
            beacons_ingested: 5,
            malformed_beacons: 0,
            peers_evicted: 1,
            peers_expired: 0,
        }
    );
    assert_eq!(out.rx_stats.frames_accepted, 5);
    assert!(
        out.json_len
            <= LAN_HEALTH_PEERS_JSON_HEADER_MAX_LEN + 3 * LAN_HEALTH_PEER_JSON_ENTRY_MAX_LEN
    );

    let json = core::str::from_utf8(&json_buf[..out.json_len]).unwrap();
    assert!(json.contains("\"now_ms\":7000"));
    assert!(json.contains("\"total\":3"));
    assert!(json.contains("\"stale\":1"));
    assert!(json.contains("\"max_abs_ptp_offset_us\":9223372036854775"));
    assert!(json.contains("\"mac\":\"02:10:00:00:00:01\""));
    assert!(json.contains("\"ptp_offset_us\":-25"));
    assert!(json.contains("\"mac\":\"02:10:00:00:00:04\""));
    assert!(json.contains("\"ptp_offset_us\":-9223372036854775"));
    assert!(json.contains("\"mac\":\"02:10:00:00:00:03\""));
    assert!(!json.contains("02:10:00:00:00:02"));
    assert!(!json.contains("\"min\""));
    assert!(!json.contains("\"min_"));
}

#[test]
fn steady_state_lan_stack_health_peers_wiring_allocates_nothing() {
    struct Outcome {
        rx_action: LanStackAction,
        peer_ip: Ipv4Addr,
        peer_verdict: LanHealthVerdict,
        summary: LanHealthFleetSummary,
        json_len: usize,
        pruned: usize,
        snap: LanHealthSnapshot,
        peer_stats: LanHealthPeerTableStats,
    }

    let beacon_port = 5_955u16;
    let local_mac = MacAddr::new([0x02, 0x33, 0x44, 0x55, 0x66, 0x01]);
    let peer_mac = MacAddr::new([0x02, 0x33, 0x44, 0x55, 0x66, 0x02]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    let server_ip = Ipv4Addr::new(192, 168, 91, 1);
    let local_ip = Ipv4Addr::new(192, 168, 91, 10);
    let peer_ip = Ipv4Addr::new(192, 168, 91, 20);
    let netmask = Ipv4Addr::new(255, 255, 255, 0);

    let local_svc =
        MdnsServiceConfig::new("node-local", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED).with_ttl(60);
    let peer_svc =
        MdnsServiceConfig::new("node-peer", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED).with_ttl(60);

    let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(local_mac, local_svc)
        .with_beacon_rx(
            UdpBroadcastBeaconRx::new(beacon_port).with_magic_prefix(LAN_HEALTH_BEACON_MAGIC),
        )
        .with_health_peers(
            LanHealthPeerTable::new()
                .with_stale_timeout_ms(2_000)
                .with_expire_timeout_ms(5_000),
        );
    let mut peer: LanServiceStack<'_, 4, 8> = LanServiceStack::new(peer_mac, peer_svc)
        .with_beacon_tx(UdpBroadcastBeacon::broadcast(
            peer_mac,
            Ipv4Addr::UNSPECIFIED,
            beacon_port,
            1_000,
        ));

    // Bring both stacks up and bind DHCP outside the steady-state allocation check.
    let bind_node = |node: &mut LanServiceStack<'_, 4, 8>, offered_ip: Ipv4Addr| {
        let server_cfg =
            Dhcpv4OfferConfig::new(server_ip, offered_ip, netmask, Some(server_ip), 3_600);
        let srv_params = UdpFrameParams::new(
            server_mac,
            MacAddr::BROADCAST,
            server_ip,
            Ipv4Addr::BROADCAST,
            DHCPV4_SERVER_PORT,
            DHCPV4_CLIENT_PORT,
        );
        let mut disc_frame = [0u8; 512];
        let mut srv_frame = [0u8; 512];
        let mut req_frame = [0u8; 512];
        let mut out_buf = [0u8; 512];
        let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];

        let disc_len = node.on_link_change(true, 1_000, &mut disc_frame).unwrap();
        let parsed_disc = parse_eth_ipv4_udp(&disc_frame[..disc_len]).unwrap();
        let offer =
            handle_dhcpv4_request(&server_cfg, parsed_disc.payload, &mut dhcp_reply).unwrap();
        let offer_len =
            build_eth_ipv4_udp(&srv_params, &dhcp_reply[..offer.reply_len], &mut srv_frame)
                .unwrap();
        let LanStackAction::SendFrame(req_len) =
            node.handle_ethernet_frame(&srv_frame[..offer_len], 1_010, 0, &mut req_frame)
        else {
            panic!("expected DHCPREQUEST frame");
        };
        let parsed_req = parse_eth_ipv4_udp(&req_frame[..req_len]).unwrap();
        let ack = handle_dhcpv4_request(&server_cfg, parsed_req.payload, &mut dhcp_reply).unwrap();
        let ack_len =
            build_eth_ipv4_udp(&srv_params, &dhcp_reply[..ack.reply_len], &mut srv_frame).unwrap();
        assert_eq!(
            node.handle_ethernet_frame(&srv_frame[..ack_len], 1_020, 0, &mut out_buf),
            LanStackAction::None
        );
    };
    bind_node(&mut stack, local_ip);
    bind_node(&mut peer, peer_ip);

    // Build peer's "NLH1" Ethernet frame once before steady-state measurement.
    assert_eq!(peer.update_health_beacon(1_200), Ok(LAN_HEALTH_BEACON_LEN));
    let mut tx_buf = [0u8; 512];
    let mut beacon_frame = [0u8; 512];
    let mut beacon_len = None;
    for _ in 0..8 {
        let Some(len) = peer.poll_tx(1_200, &mut tx_buf).unwrap() else {
            break;
        };
        if let Ok(parsed) = parse_eth_ipv4_udp(&tx_buf[..len])
            && parsed.udp.dst_port == beacon_port
        {
            beacon_frame[..len].copy_from_slice(&tx_buf[..len]);
            beacon_len = Some(len);
            break;
        }
    }
    let beacon_len = beacon_len.unwrap();

    let mut out_buf = [0u8; 512];
    let mut json_buf = [0u8; LAN_HEALTH_PEERS_JSON_HEADER_MAX_LEN
        + DEFAULT_LAN_HEALTH_MAX_PEERS * LAN_HEALTH_PEER_JSON_ENTRY_MAX_LEN];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let rx_action =
            stack.handle_ethernet_frame(&beacon_frame[..beacon_len], 1_210, 0, &mut out_buf);
        let entry = *stack
            .health_peers()
            .ok_or(Status::NOT_FOUND)?
            .get_by_mac(peer_mac, 1_210)
            .ok_or(Status::NOT_FOUND)?;
        let summary = stack.health_fleet_summary(1_210);
        let json_len = stack.write_health_peers_json(1_210, &mut json_buf)?;
        let snap = stack.health_snapshot(1_210);
        let pruned = stack.prune_health_peers(6_500);
        let peer_stats = stack.health_peer_stats();

        Ok(Outcome {
            rx_action,
            peer_ip: entry.ip,
            peer_verdict: entry.verdict,
            summary,
            json_len,
            pruned,
            snap,
            peer_stats,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "LanServiceStack health_peers RX auto-population, fleet summary, JSON writer, and prune must allocate nothing"
    );

    assert!(matches!(
        out.rx_action,
        LanStackAction::ReceivedBeacon {
            src_ip,
            dst_port,
            payload_len: LAN_HEALTH_BEACON_LEN,
            ..
        } if src_ip == peer_ip && dst_port == beacon_port
    ));
    assert_eq!(out.peer_ip, peer_ip);
    assert_eq!(out.peer_verdict, LanHealthVerdict::Ready);
    assert_eq!(out.summary.total_peers, 1);
    assert_eq!(out.summary.ready_peers, 1);
    assert!(out.snap.has_subsystem(LAN_SUBSYSTEM_HEALTH_PEERS));
    assert_eq!(out.snap.verdict, LanHealthVerdict::Ready);
    assert_eq!(out.pruned, 1);
    assert_eq!(out.peer_stats.beacons_ingested, 1);
    assert_eq!(out.peer_stats.peers_expired, 1);
    assert_eq!(out.peer_stats.malformed_beacons, 0);

    let json = core::str::from_utf8(&json_buf[..out.json_len]).unwrap();
    assert!(json.contains("\"now_ms\":1210"));
    assert!(json.contains("\"total\":1"));
    assert!(json.contains("\"ready\":1"));
    assert!(json.contains("\"mac\":\"02:33:44:55:66:02\""));
    assert!(json.contains("\"ip\":\"192.168.91.20\""));
    assert!(!json.contains("\"min\""));
    assert!(!json.contains("\"min_"));
}

#[test]
fn steady_state_lan_stack_udp_diag_ping_and_health_allocate_nothing() {
    struct Outcome {
        direct_ping_ev: UdpDiagRxEvent,
        direct_peer_ev: UdpDiagRxEvent,
        direct_stat_ev: UdpDiagRxEvent,
        direct_lldp_ev: UdpDiagRxEvent,
        stack_ping_action: LanStackAction,
        stack_hlth_action: LanStackAction,
        stack_peer_action: LanStackAction,
        stack_stat_action: LanStackAction,
        stack_lldp_action: LanStackAction,
        decoded_health: LanHealthBeacon,
        decoded_peers: LanFleetPeersWire,
        decoded_stat: LanStackCountersSnapshot,
        decoded_lldp: LanLldpSummarySnapshot,
        wire_roundtrip: LanFleetPeersWire,
        stat_wire_roundtrip: LanStackCountersSnapshot,
        lldp_wire_roundtrip: LanLldpSummarySnapshot,
        stats: UdpDiagStats,
    }

    const BEACON_PORT: u16 = 5_966;
    let local_mac = MacAddr::new([0x02, 0x44, 0x55, 0x66, 0x77, 0x01]);
    let peer_mac = MacAddr::new([0x02, 0x44, 0x55, 0x66, 0x77, 0x02]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    let server_ip = Ipv4Addr::new(192, 168, 92, 1);
    let local_ip = Ipv4Addr::new(192, 168, 92, 10);
    let peer_ip = Ipv4Addr::new(192, 168, 92, 20);
    let netmask = Ipv4Addr::new(255, 255, 255, 0);

    let svc = MdnsServiceConfig::new("node-diag-alloc", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
        .with_ttl(60);
    let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(local_mac, svc)
        .with_beacon_rx(
            UdpBroadcastBeaconRx::new(BEACON_PORT).with_magic_prefix(LAN_HEALTH_BEACON_MAGIC),
        )
        .with_health_peers(LanHealthPeerTable::new())
        .with_lldp_neighbors(LldpNeighborTable::new())
        .with_udp_diag(UdpDiagResponder::with_default_port());

    // Bind DHCP outside the steady-state allocation measurement.
    let server_cfg = Dhcpv4OfferConfig::new(server_ip, local_ip, netmask, Some(server_ip), 3_600);
    let srv_params = UdpFrameParams::new(
        server_mac,
        MacAddr::BROADCAST,
        server_ip,
        Ipv4Addr::BROADCAST,
        DHCPV4_SERVER_PORT,
        DHCPV4_CLIENT_PORT,
    );
    let mut disc_frame = [0u8; 512];
    let mut srv_frame = [0u8; 512];
    let mut req_frame = [0u8; 512];
    let mut tmp_out = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];

    let disc_len = stack.on_link_change(true, 1_000, &mut disc_frame).unwrap();
    let parsed_disc = parse_eth_ipv4_udp(&disc_frame[..disc_len]).unwrap();
    let offer = handle_dhcpv4_request(&server_cfg, parsed_disc.payload, &mut dhcp_reply).unwrap();
    let offer_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..offer.reply_len], &mut srv_frame).unwrap();
    let LanStackAction::SendFrame(req_len) =
        stack.handle_ethernet_frame(&srv_frame[..offer_len], 1_010, 0, &mut req_frame)
    else {
        panic!("expected DHCPREQUEST frame");
    };
    let parsed_req = parse_eth_ipv4_udp(&req_frame[..req_len]).unwrap();
    let ack = handle_dhcpv4_request(&server_cfg, parsed_req.payload, &mut dhcp_reply).unwrap();
    let ack_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..ack.reply_len], &mut srv_frame).unwrap();
    assert_eq!(
        stack.handle_ethernet_frame(&srv_frame[..ack_len], 1_020, 0, &mut tmp_out),
        LanStackAction::None
    );

    // Seed one tracked remote peer before steady-state measurement.
    let mut peer_snap = LanHealthSnapshot::zero();
    peer_snap.captured_ms = 1_400;
    peer_snap.link_up = true;
    peer_snap.active_ip = Some(peer_ip);
    peer_snap.verdict = LanHealthVerdict::Ready;
    peer_snap.ptp_locked = true;
    peer_snap.ptp_offset_ns = Some(-75_000);
    peer_snap.acd_conflicts = 1;
    let mut peer_beacon_payload = [0u8; LAN_HEALTH_BEACON_LEN];
    encode_lan_health_beacon(&peer_snap, &mut peer_beacon_payload).unwrap();
    let mut peer_beacon_frame = [0u8; 256];
    let peer_beacon_len = build_udp_beacon_frame(
        peer_mac,
        peer_ip,
        BEACON_PORT,
        BEACON_PORT,
        BeaconTarget::LimitedBroadcast,
        1,
        0x0042,
        &peer_beacon_payload,
        &mut peer_beacon_frame,
    )
    .unwrap();
    assert!(matches!(
        stack.handle_ethernet_frame(
            &peer_beacon_frame[..peer_beacon_len],
            1_450,
            0,
            &mut tmp_out
        ),
        LanStackAction::ReceivedBeacon { .. }
    ));

    // Seed one active LLDP neighbor before steady-state measurement.
    let mut lldp_seed_frame = [0u8; 256];
    let lldp_seed_len = build_lldp_frame(
        peer_mac,
        Some("ge-0/1"),
        120,
        Some("sw-alloc"),
        None,
        Some(peer_ip),
        1,
        &mut lldp_seed_frame,
    )
    .unwrap();
    assert_eq!(
        stack.handle_ethernet_frame(&lldp_seed_frame[..lldp_seed_len], 1_460, 0, &mut tmp_out),
        LanStackAction::None
    );

    let mut ping_req = [0u8; 128];
    let ping_params = UdpFrameParams::new(
        peer_mac,
        local_mac,
        peer_ip,
        local_ip,
        48_001,
        DEFAULT_UDP_DIAG_PORT,
    );
    let ping_len = build_eth_ipv4_udp(&ping_params, &UDP_DIAG_CMD_PING, &mut ping_req).unwrap();

    let mut hlth_req = [0u8; 128];
    let hlth_params = UdpFrameParams::new(
        peer_mac,
        MacAddr::BROADCAST,
        peer_ip,
        Ipv4Addr::BROADCAST,
        48_002,
        DEFAULT_UDP_DIAG_PORT,
    );
    let hlth_len = build_eth_ipv4_udp(&hlth_params, &UDP_DIAG_CMD_HEALTH, &mut hlth_req).unwrap();

    let mut peer_req = [0u8; 128];
    let peer_params = UdpFrameParams::new(
        peer_mac,
        local_mac,
        peer_ip,
        local_ip,
        48_003,
        DEFAULT_UDP_DIAG_PORT,
    );
    let peer_len = build_eth_ipv4_udp(&peer_params, &UDP_DIAG_CMD_PEER, &mut peer_req).unwrap();

    let mut stat_req = [0u8; 128];
    let stat_params = UdpFrameParams::new(
        peer_mac,
        local_mac,
        peer_ip,
        local_ip,
        48_004,
        DEFAULT_UDP_DIAG_PORT,
    );
    let stat_len = build_eth_ipv4_udp(&stat_params, &UDP_DIAG_CMD_STAT, &mut stat_req).unwrap();

    let mut lldp_req = [0u8; 128];
    let lldp_params = UdpFrameParams::new(
        peer_mac,
        local_mac,
        peer_ip,
        local_ip,
        48_005,
        DEFAULT_UDP_DIAG_PORT,
    );
    let lldp_len = build_eth_ipv4_udp(&lldp_params, &UDP_DIAG_CMD_LLDP, &mut lldp_req).unwrap();

    let mut direct_diag = UdpDiagResponder::with_default_port();
    let mut direct_out = [0u8; 256];
    let mut direct_peer_out = [0u8; 256];
    let mut direct_stat_out = [0u8; 256];
    let mut direct_lldp_out = [0u8; 256];
    let mut pong_out = [0u8; 256];
    let mut hlth_out = [0u8; 256];
    let mut peer_out = [0u8; 256];
    let mut stat_out = [0u8; 256];
    let mut lldp_out = [0u8; 256];
    let mut nlp1_buf = [0u8; LAN_FLEET_PEERS_WIRE_LEN];
    let mut nls1_buf = [0u8; LAN_STACK_COUNTERS_WIRE_LEN];
    let mut nll1_buf = [0u8; LAN_LLDP_SUMMARY_WIRE_LEN];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let snap = stack.health_snapshot(1_500);
        let fleet = stack.health_fleet_summary(1_500);
        let counters = stack.stack_counters_snapshot(1_500);
        let lldp_sum = stack.lldp_summary_snapshot(1_500);
        let direct_ping_ev = direct_diag.handle_ethernet_frame(
            &ping_req[..ping_len],
            local_mac,
            local_ip,
            &snap,
            &mut direct_out,
        )?;
        let direct_peer_ev = direct_diag.handle_ethernet_frame_with_peers(
            &peer_req[..peer_len],
            local_mac,
            local_ip,
            1_500,
            &snap,
            Some(&fleet),
            &mut direct_peer_out,
        )?;
        let direct_stat_ev = direct_diag.handle_ethernet_frame_with_context(
            &stat_req[..stat_len],
            local_mac,
            local_ip,
            1_500,
            &snap,
            Some(&fleet),
            Some(&counters),
            &mut direct_stat_out,
        )?;
        let direct_lldp_ev = direct_diag.handle_ethernet_frame_full(
            &lldp_req[..lldp_len],
            local_mac,
            local_ip,
            1_500,
            &snap,
            Some(&fleet),
            Some(&counters),
            Some(&lldp_sum),
            &mut direct_lldp_out,
        )?;

        let n = encode_lan_fleet_peers(&fleet, 1_500, true, &mut nlp1_buf)?;
        let wire_roundtrip = decode_lan_fleet_peers(&nlp1_buf[..n])?;

        let sn = encode_lan_stack_counters(&counters, &mut nls1_buf)?;
        let stat_wire_roundtrip = decode_lan_stack_counters(&nls1_buf[..sn])?;

        let ln = encode_lan_lldp_summary(&lldp_sum, &mut nll1_buf)?;
        let lldp_wire_roundtrip = decode_lan_lldp_summary(&nll1_buf[..ln])?;

        let stack_ping_action =
            stack.handle_ethernet_frame(&ping_req[..ping_len], 1_510, 0, &mut pong_out);
        let stack_hlth_action =
            stack.handle_ethernet_frame(&hlth_req[..hlth_len], 1_520, 0, &mut hlth_out);
        let stack_peer_action =
            stack.handle_ethernet_frame(&peer_req[..peer_len], 1_530, 0, &mut peer_out);
        let stack_stat_action =
            stack.handle_ethernet_frame(&stat_req[..stat_len], 1_540, 0, &mut stat_out);
        let stack_lldp_action =
            stack.handle_ethernet_frame(&lldp_req[..lldp_len], 1_550, 0, &mut lldp_out);

        let LanStackAction::SendFrame(hlth_reply_len) = stack_hlth_action else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let parsed_hlth = parse_eth_ipv4_udp(&hlth_out[..hlth_reply_len])?;
        let decoded_health = decode_lan_health_beacon(parsed_hlth.payload)?;

        let LanStackAction::SendFrame(peer_reply_len) = stack_peer_action else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let parsed_peer = parse_eth_ipv4_udp(&peer_out[..peer_reply_len])?;
        let decoded_peers = decode_lan_fleet_peers(parsed_peer.payload)?;

        let LanStackAction::SendFrame(stat_reply_len) = stack_stat_action else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let parsed_stat = parse_eth_ipv4_udp(&stat_out[..stat_reply_len])?;
        let decoded_stat = decode_lan_stack_counters(parsed_stat.payload)?;

        let LanStackAction::SendFrame(lldp_reply_len) = stack_lldp_action else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let parsed_lldp = parse_eth_ipv4_udp(&lldp_out[..lldp_reply_len])?;
        let decoded_lldp = decode_lan_lldp_summary(parsed_lldp.payload)?;
        let stats = stack.udp_diag_stats();

        Ok(Outcome {
            direct_ping_ev,
            direct_peer_ev,
            direct_stat_ev,
            direct_lldp_ev,
            stack_ping_action,
            stack_hlth_action,
            stack_peer_action,
            stack_stat_action,
            stack_lldp_action,
            decoded_health,
            decoded_peers,
            decoded_stat,
            decoded_lldp,
            wire_roundtrip,
            stat_wire_roundtrip,
            lldp_wire_roundtrip,
            stats,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "LanServiceStack UDP diagnostic PING, HLTH, PEER, STAT, and LLDP replies must allocate nothing"
    );
    assert_eq!(
        out.direct_ping_ev,
        UdpDiagRxEvent::PingReply(UDP_DIAG_PING_REPLY_FRAME_LEN)
    );
    assert_eq!(
        out.direct_peer_ev,
        UdpDiagRxEvent::PeerReply(UDP_DIAG_PEER_REPLY_FRAME_LEN)
    );
    assert_eq!(
        out.direct_stat_ev,
        UdpDiagRxEvent::StatReply(UDP_DIAG_STAT_REPLY_FRAME_LEN)
    );
    assert_eq!(
        out.direct_lldp_ev,
        UdpDiagRxEvent::LldpReply(UDP_DIAG_LLDP_REPLY_FRAME_LEN)
    );
    assert_eq!(
        out.stack_ping_action,
        LanStackAction::SendFrame(UDP_DIAG_PING_REPLY_FRAME_LEN)
    );
    assert_eq!(
        out.stack_hlth_action,
        LanStackAction::SendFrame(UDP_DIAG_HEALTH_REPLY_FRAME_LEN)
    );
    assert_eq!(
        out.stack_peer_action,
        LanStackAction::SendFrame(UDP_DIAG_PEER_REPLY_FRAME_LEN)
    );
    assert_eq!(
        out.stack_stat_action,
        LanStackAction::SendFrame(UDP_DIAG_STAT_REPLY_FRAME_LEN)
    );
    assert_eq!(
        out.stack_lldp_action,
        LanStackAction::SendFrame(UDP_DIAG_LLDP_REPLY_FRAME_LEN)
    );
    let parsed_pong = parse_eth_ipv4_udp(&pong_out[..UDP_DIAG_PING_REPLY_FRAME_LEN]).unwrap();
    assert_eq!(parsed_pong.payload, &UDP_DIAG_REPLY_PONG);
    assert_eq!(parsed_pong.ipv4.dst_ip, peer_ip);
    assert_eq!(parsed_pong.udp.dst_port, 48_001);

    assert_eq!(out.decoded_health.verdict, LanHealthVerdict::Ready);
    assert_eq!(out.decoded_health.captured_ms, 1_520);
    assert_eq!(out.decoded_health.active_ip, Some(local_ip));
    assert_ne!(
        out.decoded_health.active_subsystems & LAN_SUBSYSTEM_UDP_DIAG,
        0
    );

    assert_eq!(&nlp1_buf[..4], &LAN_FLEET_PEERS_MAGIC);
    assert_eq!(nlp1_buf[4], LAN_FLEET_PEERS_VERSION);
    assert_eq!(nlp1_buf[5], LAN_FLEET_PEERS_FLAG_TRACKER_ENABLED);
    assert!(out.wire_roundtrip.tracker_enabled);
    assert_eq!(out.wire_roundtrip.now_ms, 1_500);

    assert_eq!(&nls1_buf[..4], &LAN_STACK_COUNTERS_MAGIC);
    assert_eq!(nls1_buf[4], LAN_STACK_COUNTERS_VERSION);
    assert_eq!(nls1_buf[5], 0);
    assert_eq!(out.stat_wire_roundtrip.now_ms, 1_500);
    assert_eq!(out.stat_wire_roundtrip.link_flaps, 1);
    assert_eq!(out.stat_wire_roundtrip.beacon_rx_accepted, 1);
    assert_eq!(out.stat_wire_roundtrip.lldp_frames_accepted, 1);

    assert_eq!(&nll1_buf[..4], &LAN_LLDP_SUMMARY_MAGIC);
    assert_eq!(nll1_buf[4], LAN_LLDP_SUMMARY_VERSION);
    assert_eq!(
        nll1_buf[5],
        LAN_LLDP_SUMMARY_FLAG_TABLE_ENABLED
            | LAN_LLDP_SUMMARY_FLAG_HAS_LATEST
            | LAN_LLDP_SUMMARY_FLAG_HAS_MGMT_IPV4
    );
    assert_eq!(LAN_LLDP_SUMMARY_ID_MAX_LEN, 32);
    assert!(out.lldp_wire_roundtrip.table_enabled);
    assert!(out.lldp_wire_roundtrip.has_latest);
    assert_eq!(out.lldp_wire_roundtrip.now_ms, 1_500);
    assert_eq!(out.lldp_wire_roundtrip.active_neighbors, 1);
    assert_eq!(out.lldp_wire_roundtrip.latest_port_id_bytes(), b"ge-0/1");

    assert!(out.decoded_peers.tracker_enabled);
    assert_eq!(out.decoded_peers.now_ms, 1_530);
    assert_eq!(out.decoded_peers.summary.total_peers, 1);
    assert_eq!(out.decoded_peers.summary.ready_peers, 1);
    assert_eq!(out.decoded_peers.summary.ptp_locked_peers, 1);
    assert_eq!(out.decoded_peers.summary.total_acd_conflicts, 1);
    assert_eq!(out.decoded_peers.summary.max_abs_ptp_offset_us, 75);

    assert_eq!(out.decoded_stat.now_ms, 1_540);
    assert_eq!(out.decoded_stat.link_flaps, 1);
    assert_eq!(out.decoded_stat.beacon_rx_accepted, 1);
    assert_eq!(out.decoded_stat.lldp_frames_accepted, 1);
    assert_eq!(out.decoded_stat.diag_replies_sent, 3);
    assert_eq!(out.decoded_stat.malformed_frames, 0);
    assert_ne!(
        out.decoded_stat.active_subsystems & LAN_SUBSYSTEM_UDP_DIAG,
        0
    );

    assert!(out.decoded_lldp.table_enabled);
    assert!(out.decoded_lldp.has_latest);
    assert_eq!(out.decoded_lldp.now_ms, 1_550);
    assert_eq!(out.decoded_lldp.active_neighbors, 1);
    assert_eq!(
        out.decoded_lldp.table_capacity,
        DEFAULT_LLDP_MAX_NEIGHBORS as u16
    );
    assert_eq!(out.decoded_lldp.frames_accepted, 1);
    assert_eq!(out.decoded_lldp.neighbors_added, 1);
    assert_eq!(out.decoded_lldp.latest_src_mac, peer_mac);
    assert_eq!(out.decoded_lldp.latest_mgmt_ipv4, Some(peer_ip));
    assert_eq!(
        out.decoded_lldp.latest_chassis_subtype,
        LLDP_CHASSIS_SUBTYPE_MAC
    );
    assert_eq!(
        out.decoded_lldp.latest_chassis_id_bytes(),
        &peer_mac.octets()
    );
    assert_eq!(
        out.decoded_lldp.latest_port_subtype,
        LLDP_PORT_SUBTYPE_IF_NAME
    );
    assert_eq!(out.decoded_lldp.latest_port_id_bytes(), b"ge-0/1");
    assert_eq!(out.decoded_lldp.latest_ttl_secs, 120);
    assert_eq!(out.decoded_lldp.latest_remaining_ttl_ms, 119_910);
    assert_eq!(out.decoded_lldp.latest_last_seen_ms, 1_460);

    assert_eq!(out.stats.ping_replies_sent, 1);
    assert_eq!(out.stats.health_replies_sent, 1);
    assert_eq!(out.stats.peer_replies_sent, 1);
    assert_eq!(out.stats.stat_replies_sent, 1);
    assert_eq!(out.stats.lldp_replies_sent, 1);
    assert_eq!(out.stats.time_replies_sent, 0);
    assert_eq!(out.stats.total_replies_sent(), 5);
    assert_eq!(out.stats.unknown_commands, 0);
    assert_eq!(out.stats.malformed_requests, 0);
    assert_eq!(out.stats.buffer_too_small, 0);
}

#[test]
fn steady_state_time_sync_summary_and_udp_diag_time_allocate_nothing() {
    struct Outcome {
        direct_time_ev: UdpDiagRxEvent,
        stack_time_action: LanStackAction,
        wire_roundtrip: LanTimeSyncSummarySnapshot,
        decoded_time: LanTimeSyncSummarySnapshot,
        stats: UdpDiagStats,
    }

    let local_mac = MacAddr::new([0x02, 0x55, 0x66, 0x77, 0x88, 0x01]);
    let peer_mac = MacAddr::new([0x02, 0x55, 0x66, 0x77, 0x88, 0x02]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    let server_ip = Ipv4Addr::new(192, 168, 93, 1);
    let local_ip = Ipv4Addr::new(192, 168, 93, 10);
    let peer_ip = Ipv4Addr::new(192, 168, 93, 20);
    let netmask = Ipv4Addr::new(255, 255, 255, 0);

    let svc = MdnsServiceConfig::new("node-time-alloc", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
        .with_ttl(60);
    let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(local_mac, svc)
        .with_sntp(2, *b"LOCL")
        .with_ptp(
            PtpV2Client::new(local_mac)
                .with_domain(5)
                .with_transport(PtpTransport::UdpIpv4),
        )
        .with_udp_diag(UdpDiagResponder::with_default_port());

    // Bind DHCP outside the steady-state allocation measurement.
    let server_cfg = Dhcpv4OfferConfig::new(server_ip, local_ip, netmask, Some(server_ip), 3_600);
    let srv_params = UdpFrameParams::new(
        server_mac,
        MacAddr::BROADCAST,
        server_ip,
        Ipv4Addr::BROADCAST,
        DHCPV4_SERVER_PORT,
        DHCPV4_CLIENT_PORT,
    );
    let mut disc_frame = [0u8; 512];
    let mut srv_frame = [0u8; 512];
    let mut req_frame = [0u8; 512];
    let mut tmp_out = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];

    let disc_len = stack.on_link_change(true, 1_000, &mut disc_frame).unwrap();
    let parsed_disc = parse_eth_ipv4_udp(&disc_frame[..disc_len]).unwrap();
    let offer = handle_dhcpv4_request(&server_cfg, parsed_disc.payload, &mut dhcp_reply).unwrap();
    let offer_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..offer.reply_len], &mut srv_frame).unwrap();
    let LanStackAction::SendFrame(req_len) =
        stack.handle_ethernet_frame(&srv_frame[..offer_len], 1_010, 0, &mut req_frame)
    else {
        panic!("expected DHCPREQUEST frame");
    };
    let parsed_req = parse_eth_ipv4_udp(&req_frame[..req_len]).unwrap();
    let ack = handle_dhcpv4_request(&server_cfg, parsed_req.payload, &mut dhcp_reply).unwrap();
    let ack_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..ack.reply_len], &mut srv_frame).unwrap();
    assert_eq!(
        stack.handle_ethernet_frame(&srv_frame[..ack_len], 1_020, 0, &mut tmp_out),
        LanStackAction::None
    );

    // Seed one PTPv2 Sync + Follow_Up before steady-state measurement.
    let master_port = PtpPortIdentity::from_mac(server_mac, 1);
    let mut sync_hdr = PtpHeader::new(PtpMessageType::Sync, 5, master_port, 1);
    sync_hdr.flags = PTP_FLAG_TWO_STEP;
    let sync_msg = PtpMessage::Sync {
        header: sync_hdr,
        origin_timestamp: PtpTimestamp::ZERO,
    };
    let fup_msg = PtpMessage::FollowUp {
        header: PtpHeader::new(PtpMessageType::FollowUp, 5, master_port, 1),
        precise_origin_timestamp: PtpTimestamp::from_total_ns(2_000_000_000),
    };
    let mut ptp_buf = [0u8; 128];
    let sync_len =
        build_ptp_l2_frame(server_mac, PTP_L2_MULTICAST_MAC, &sync_msg, &mut ptp_buf).unwrap();
    let _ = stack.handle_ethernet_frame(&ptp_buf[..sync_len], 1_200, 2_000_040, &mut tmp_out);
    let fup_len =
        build_ptp_l2_frame(server_mac, PTP_L2_MULTICAST_MAC, &fup_msg, &mut ptp_buf).unwrap();
    assert!(matches!(
        stack.handle_ethernet_frame(&ptp_buf[..fup_len], 1_200, 2_000_045, &mut tmp_out),
        LanStackAction::PtpUpdated(_)
    ));

    let sntp_sample = SntpClockSample {
        server_ip,
        stratum: 1,
        reference_id: *b"GPS\0",
        offset_us: -1_250,
        rtt_us: 340,
        server_tx_ts: NtpTimestamp::ZERO,
    };

    let mut time_req = [0u8; 128];
    let time_params = UdpFrameParams::new(
        peer_mac,
        local_mac,
        peer_ip,
        local_ip,
        48_100,
        DEFAULT_UDP_DIAG_PORT,
    );
    let time_len = build_eth_ipv4_udp(&time_params, &UDP_DIAG_CMD_TIME, &mut time_req).unwrap();

    let mut direct_diag = UdpDiagResponder::with_default_port();
    let mut direct_out = [0u8; 256];
    let mut stack_out = [0u8; 256];
    let mut nlt1_buf = [0u8; LAN_TIME_SYNC_SUMMARY_WIRE_LEN];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        stack.record_sntp_sync(sntp_sample, 1_300);
        let health = stack.health_snapshot(1_500);
        let time_snap = stack.time_sync_summary_snapshot(1_500);

        let n = encode_lan_time_sync_summary(&time_snap, &mut nlt1_buf)?;
        let wire_roundtrip = decode_lan_time_sync_summary(&nlt1_buf[..n])?;

        let ctx = UdpDiagContext::new(&health).with_time_sync(&time_snap);
        let direct_time_ev = direct_diag.handle_ethernet_frame_with_diag_context(
            &time_req[..time_len],
            local_mac,
            local_ip,
            1_500,
            &ctx,
            &mut direct_out,
        )?;

        let stack_time_action =
            stack.handle_ethernet_frame(&time_req[..time_len], 1_550, 0, &mut stack_out);
        let LanStackAction::SendFrame(reply_len) = stack_time_action else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let parsed = parse_eth_ipv4_udp(&stack_out[..reply_len])?;
        let decoded_time = decode_lan_time_sync_summary(parsed.payload)?;
        let stats = stack.udp_diag_stats();

        Ok(Outcome {
            direct_time_ev,
            stack_time_action,
            wire_roundtrip,
            decoded_time,
            stats,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "TIME / NLT1 encode, decode, UdpDiagResponder, and LanServiceStack handling must allocate nothing"
    );
    assert_eq!(
        out.direct_time_ev,
        UdpDiagRxEvent::TimeReply(UDP_DIAG_TIME_REPLY_FRAME_LEN)
    );
    assert_eq!(
        out.stack_time_action,
        LanStackAction::SendFrame(UDP_DIAG_TIME_REPLY_FRAME_LEN)
    );
    assert_eq!(&nlt1_buf[..4], &LAN_TIME_SYNC_SUMMARY_MAGIC);
    assert_eq!(nlt1_buf[4], LAN_TIME_SYNC_SUMMARY_VERSION);
    assert_eq!(
        nlt1_buf[5],
        LAN_TIME_SYNC_FLAG_PTP_ENABLED
            | LAN_TIME_SYNC_FLAG_PTP_LOCKED
            | LAN_TIME_SYNC_FLAG_PTP_HAS_SAMPLE
            | LAN_TIME_SYNC_FLAG_PTP_TRANSPORT_UDP
            | LAN_TIME_SYNC_FLAG_SNTP_SERVER_ENABLED
            | LAN_TIME_SYNC_FLAG_SNTP_SYNCED
    );
    assert_eq!(out.wire_roundtrip.ptp_state, PtpSyncState::Locked);
    assert_eq!(out.wire_roundtrip.ptp_domain, 5);
    assert_eq!(out.wire_roundtrip.sntp_stratum, 1);
    assert_eq!(out.wire_roundtrip.sntp_offset_us, -1_250);
    assert_eq!(out.wire_roundtrip.sntp_rtt_us, 340);

    assert_eq!(out.decoded_time.now_ms, 1_550);
    assert_eq!(out.decoded_time.ptp_state, PtpSyncState::Locked);
    assert_eq!(out.decoded_time.ptp_gm_clock_id, master_port.clock_id);
    assert_eq!(out.decoded_time.sntp_server_ip, server_ip);
    assert_eq!(out.decoded_time.sntp_last_sync_ms, 1_300);
    assert_eq!(out.stats.time_replies_sent, 1);
    assert_eq!(out.stats.total_replies_sent(), 1);
}

#[test]
fn steady_state_mdns_summary_and_udp_diag_mdns_allocate_nothing() {
    struct Outcome {
        direct_mdns_ev: UdpDiagRxEvent,
        stack_mdns_action: LanStackAction,
        wire_roundtrip: LanMdnsSummarySnapshot,
        decoded_mdns: LanMdnsSummarySnapshot,
        stats: UdpDiagStats,
    }

    let local_mac = MacAddr::new([0x02, 0x66, 0x77, 0x88, 0x99, 0x01]);
    let peer_mac = MacAddr::new([0x02, 0x66, 0x77, 0x88, 0x99, 0x02]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02]);
    let server_ip = Ipv4Addr::new(192, 168, 94, 1);
    let local_ip = Ipv4Addr::new(192, 168, 94, 10);
    let peer_ip = Ipv4Addr::new(192, 168, 94, 20);
    let stale_ip = Ipv4Addr::new(192, 168, 94, 21);
    let fresh_ip = Ipv4Addr::new(192, 168, 94, 22);
    let netmask = Ipv4Addr::new(255, 255, 255, 0);

    let svc = MdnsServiceConfig::new("node-mdns-alloc", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
        .with_ttl(60);
    let mut stack: LanServiceStack<'_, 4, 8> =
        LanServiceStack::new(local_mac, svc).with_udp_diag(UdpDiagResponder::with_default_port());

    // Bind DHCP outside the steady-state allocation measurement.
    let server_cfg = Dhcpv4OfferConfig::new(server_ip, local_ip, netmask, Some(server_ip), 3_600);
    let srv_params = UdpFrameParams::new(
        server_mac,
        MacAddr::BROADCAST,
        server_ip,
        Ipv4Addr::BROADCAST,
        DHCPV4_SERVER_PORT,
        DHCPV4_CLIENT_PORT,
    );
    let mut disc_frame = [0u8; 512];
    let mut srv_frame = [0u8; 512];
    let mut req_frame = [0u8; 512];
    let mut tmp_out = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];

    let disc_len = stack.on_link_change(true, 1_000, &mut disc_frame).unwrap();
    let parsed_disc = parse_eth_ipv4_udp(&disc_frame[..disc_len]).unwrap();
    let offer = handle_dhcpv4_request(&server_cfg, parsed_disc.payload, &mut dhcp_reply).unwrap();
    let offer_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..offer.reply_len], &mut srv_frame).unwrap();
    let LanStackAction::SendFrame(req_len) =
        stack.handle_ethernet_frame(&srv_frame[..offer_len], 1_010, 0, &mut req_frame)
    else {
        panic!("expected DHCPREQUEST frame");
    };
    let parsed_req = parse_eth_ipv4_udp(&req_frame[..req_len]).unwrap();
    let ack = handle_dhcpv4_request(&server_cfg, parsed_req.payload, &mut dhcp_reply).unwrap();
    let ack_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..ack.reply_len], &mut srv_frame).unwrap();
    assert_eq!(
        stack.handle_ethernet_frame(&srv_frame[..ack_len], 1_020, 0, &mut tmp_out),
        LanStackAction::None
    );

    // Seed two mDNS peer announcements (one stale, one fresh at t=95_000) before measurement.
    let mdns_mcast_mac = multicast_mac_for_ipv4(MDNS_MULTICAST_IPV4).unwrap();
    let mut mdns_pkt = [0u8; 512];
    let mut mdns_frame = [0u8; 512];

    let cfg_stale = MdnsServiceConfig::new("cam-stale", "_http._tcp", 8080, stale_ip).with_ttl(120);
    let pkt_len = build_mdns_announcement(&cfg_stale, &mut mdns_pkt).unwrap();
    let frame_len = build_eth_ipv4_udp(
        &UdpFrameParams::new(
            peer_mac,
            mdns_mcast_mac,
            stale_ip,
            MDNS_MULTICAST_IPV4,
            MDNS_PORT,
            MDNS_PORT,
        ),
        &mdns_pkt[..pkt_len],
        &mut mdns_frame,
    )
    .unwrap();
    assert_eq!(
        stack.handle_ethernet_frame(&mdns_frame[..frame_len], 1_500, 0, &mut tmp_out),
        LanStackAction::None
    );

    let cfg_fresh = MdnsServiceConfig::new("cam-fresh", "_http._tcp", 8443, fresh_ip).with_ttl(200);
    let pkt_len = build_mdns_announcement(&cfg_fresh, &mut mdns_pkt).unwrap();
    let frame_len = build_eth_ipv4_udp(
        &UdpFrameParams::new(
            peer_mac,
            mdns_mcast_mac,
            fresh_ip,
            MDNS_MULTICAST_IPV4,
            MDNS_PORT,
            MDNS_PORT,
        ),
        &mdns_pkt[..pkt_len],
        &mut mdns_frame,
    )
    .unwrap();
    assert_eq!(
        stack.handle_ethernet_frame(&mdns_frame[..frame_len], 5_000, 0, &mut tmp_out),
        LanStackAction::None
    );

    let mut mdns_req = [0u8; 128];
    let mdns_params = UdpFrameParams::new(
        peer_mac,
        local_mac,
        peer_ip,
        local_ip,
        48_200,
        DEFAULT_UDP_DIAG_PORT,
    );
    let mdns_len = build_eth_ipv4_udp(&mdns_params, &UDP_DIAG_CMD_MDNS, &mut mdns_req).unwrap();

    let mut direct_diag = UdpDiagResponder::with_default_port();
    let mut direct_out = [0u8; 256];
    let mut stack_out = [0u8; 256];
    let mut nlm1_buf = [0u8; LAN_MDNS_SUMMARY_WIRE_LEN];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let health = stack.health_snapshot(95_000);
        let mdns_snap = stack.mdns_summary_snapshot(95_000);

        let n = encode_lan_mdns_summary(&mdns_snap, &mut nlm1_buf)?;
        let wire_roundtrip = decode_lan_mdns_summary(&nlm1_buf[..n])?;

        let ctx = UdpDiagContext::new(&health).with_mdns(&mdns_snap);
        let direct_mdns_ev = direct_diag.handle_ethernet_frame_with_diag_context(
            &mdns_req[..mdns_len],
            local_mac,
            local_ip,
            95_000,
            &ctx,
            &mut direct_out,
        )?;

        let stack_mdns_action =
            stack.handle_ethernet_frame(&mdns_req[..mdns_len], 95_000, 0, &mut stack_out);
        let LanStackAction::SendFrame(reply_len) = stack_mdns_action else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let parsed = parse_eth_ipv4_udp(&stack_out[..reply_len])?;
        let decoded_mdns = decode_lan_mdns_summary(parsed.payload)?;
        let stats = stack.udp_diag_stats();

        Ok(Outcome {
            direct_mdns_ev,
            stack_mdns_action,
            wire_roundtrip,
            decoded_mdns,
            stats,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "MDNS / NLM1 encode, decode, UdpDiagResponder, and LanServiceStack handling must allocate nothing"
    );
    assert_eq!(
        out.direct_mdns_ev,
        UdpDiagRxEvent::MdnsReply(UDP_DIAG_MDNS_REPLY_FRAME_LEN)
    );
    assert_eq!(
        out.stack_mdns_action,
        LanStackAction::SendFrame(UDP_DIAG_MDNS_REPLY_FRAME_LEN)
    );
    assert_eq!(LAN_MDNS_SUMMARY_SERVICE_MAX_LEN, 32);
    assert_eq!(LAN_MDNS_SUMMARY_HOST_MAX_LEN, 48);
    assert_eq!(&nlm1_buf[..4], &LAN_MDNS_SUMMARY_MAGIC);
    assert_eq!(nlm1_buf[4], LAN_MDNS_SUMMARY_VERSION);
    assert_eq!(
        nlm1_buf[5],
        LAN_MDNS_SUMMARY_FLAG_DISCOVERY_ENABLED | LAN_MDNS_SUMMARY_FLAG_HAS_LATEST
    );
    assert_eq!(out.wire_roundtrip.active_peers, 2);
    assert_eq!(out.wire_roundtrip.stale_peers, 1);
    assert_eq!(out.wire_roundtrip.expired_peers, 0);
    assert_eq!(out.wire_roundtrip.capacity, 4);
    assert_eq!(out.wire_roundtrip.service_type_str(), "_http._tcp");
    assert_eq!(out.wire_roundtrip.latest_hostname_str(), "cam-fresh");
    assert_eq!(out.wire_roundtrip.latest_ipv4, fresh_ip);
    assert_eq!(out.wire_roundtrip.latest_port, 8443);
    assert_eq!(out.wire_roundtrip.latest_ttl_secs, 200);
    assert_eq!(out.wire_roundtrip.latest_remaining_ttl_secs, 110);
    assert_eq!(out.wire_roundtrip.latest_last_seen_ms, 5_000);

    assert_eq!(out.decoded_mdns, out.wire_roundtrip);
    assert_eq!(out.stats.mdns_replies_sent, 1);
    assert_eq!(out.stats.total_replies_sent(), 1);
}

#[test]
fn steady_state_arp_summary_and_udp_diag_arps_allocate_nothing() {
    struct Outcome {
        direct_arps_ev: UdpDiagRxEvent,
        stack_arps_action: LanStackAction,
        wire_roundtrip: LanArpSummarySnapshot,
        decoded_arps: LanArpSummarySnapshot,
        stats: UdpDiagStats,
    }

    let local_mac = MacAddr::new([0x02, 0x77, 0x88, 0x99, 0xAA, 0x01]);
    let peer_mac = MacAddr::new([0x02, 0x77, 0x88, 0x99, 0xAA, 0x02]);
    let stale_mac = MacAddr::new([0x02, 0x77, 0x88, 0x99, 0xAA, 0x03]);
    let fresh_mac = MacAddr::new([0x02, 0x77, 0x88, 0x99, 0xAA, 0x04]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x03]);
    let server_ip = Ipv4Addr::new(192, 168, 95, 1);
    let local_ip = Ipv4Addr::new(192, 168, 95, 10);
    let peer_ip = Ipv4Addr::new(192, 168, 95, 20);
    let stale_ip = Ipv4Addr::new(192, 168, 95, 21);
    let fresh_ip = Ipv4Addr::new(192, 168, 95, 22);
    let netmask = Ipv4Addr::new(255, 255, 255, 0);

    let svc = MdnsServiceConfig::new("node-arps-alloc", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
        .with_ttl(60);
    let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(local_mac, svc)
        .with_arp_ttl_ms(10_000)
        .with_udp_diag(UdpDiagResponder::with_default_port());

    // Bind DHCP outside the steady-state allocation measurement.
    let server_cfg = Dhcpv4OfferConfig::new(server_ip, local_ip, netmask, Some(server_ip), 3_600);
    let srv_params = UdpFrameParams::new(
        server_mac,
        MacAddr::BROADCAST,
        server_ip,
        Ipv4Addr::BROADCAST,
        DHCPV4_SERVER_PORT,
        DHCPV4_CLIENT_PORT,
    );
    let mut disc_frame = [0u8; 512];
    let mut srv_frame = [0u8; 512];
    let mut req_frame = [0u8; 512];
    let mut tmp_out = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];

    let disc_len = stack.on_link_change(true, 1_000, &mut disc_frame).unwrap();
    let parsed_disc = parse_eth_ipv4_udp(&disc_frame[..disc_len]).unwrap();
    let offer = handle_dhcpv4_request(&server_cfg, parsed_disc.payload, &mut dhcp_reply).unwrap();
    let offer_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..offer.reply_len], &mut srv_frame).unwrap();
    let LanStackAction::SendFrame(req_len) =
        stack.handle_ethernet_frame(&srv_frame[..offer_len], 1_010, 0, &mut req_frame)
    else {
        panic!("expected DHCPREQUEST frame");
    };
    let parsed_req = parse_eth_ipv4_udp(&req_frame[..req_len]).unwrap();
    let ack = handle_dhcpv4_request(&server_cfg, parsed_req.payload, &mut dhcp_reply).unwrap();
    let ack_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..ack.reply_len], &mut srv_frame).unwrap();
    assert_eq!(
        stack.handle_ethernet_frame(&srv_frame[..ack_len], 1_020, 0, &mut tmp_out),
        LanStackAction::None
    );

    // Seed two ARP frames (one stale, one fresh gratuitous at t=10_000) before measurement.
    let mut arp_frame = [0u8; ARP_FRAME_LEN];
    let stale_pkt = ArpPacket {
        opcode: ArpOpcode::Request,
        sender_mac: stale_mac,
        sender_ip: stale_ip,
        target_mac: MacAddr::ZERO,
        target_ip: Ipv4Addr::new(192, 168, 95, 250),
    };
    let stale_len =
        build_eth_arp_frame(stale_mac, MacAddr::BROADCAST, &stale_pkt, &mut arp_frame).unwrap();
    assert_eq!(
        stack.handle_ethernet_frame(&arp_frame[..stale_len], 2_000, 0, &mut tmp_out),
        LanStackAction::None
    );

    let fresh_pkt = ArpPacket::announce(fresh_mac, fresh_ip);
    let fresh_len =
        build_eth_arp_frame(fresh_mac, MacAddr::BROADCAST, &fresh_pkt, &mut arp_frame).unwrap();
    assert_eq!(
        stack.handle_ethernet_frame(&arp_frame[..fresh_len], 9_200, 0, &mut tmp_out),
        LanStackAction::None
    );

    let mut arps_req = [0u8; 128];
    let arps_params = UdpFrameParams::new(
        peer_mac,
        local_mac,
        peer_ip,
        local_ip,
        48_300,
        DEFAULT_UDP_DIAG_PORT,
    );
    let arps_len = build_eth_ipv4_udp(&arps_params, &UDP_DIAG_CMD_ARPS, &mut arps_req).unwrap();

    let mut direct_diag = UdpDiagResponder::with_default_port();
    let mut direct_out = [0u8; 256];
    let mut stack_out = [0u8; 256];
    let mut nla1_buf = [0u8; LAN_ARP_SUMMARY_WIRE_LEN];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let health = stack.health_snapshot(10_000);
        let arp_snap = stack.arp_summary_snapshot(10_000);

        let n = encode_lan_arp_summary(&arp_snap, &mut nla1_buf)?;
        let wire_roundtrip = decode_lan_arp_summary(&nla1_buf[..n])?;

        let ctx = UdpDiagContext::new(&health).with_arp(&arp_snap);
        let direct_arps_ev = direct_diag.handle_ethernet_frame_with_diag_context(
            &arps_req[..arps_len],
            local_mac,
            local_ip,
            10_000,
            &ctx,
            &mut direct_out,
        )?;

        let stack_arps_action =
            stack.handle_ethernet_frame(&arps_req[..arps_len], 10_000, 0, &mut stack_out);
        let LanStackAction::SendFrame(reply_len) = stack_arps_action else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let parsed = parse_eth_ipv4_udp(&stack_out[..reply_len])?;
        let decoded_arps = decode_lan_arp_summary(parsed.payload)?;
        let stats = stack.udp_diag_stats();

        Ok(Outcome {
            direct_arps_ev,
            stack_arps_action,
            wire_roundtrip,
            decoded_arps,
            stats,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "ARPS / NLA1 encode, decode, UdpDiagResponder, and LanServiceStack handling must allocate nothing"
    );
    assert_eq!(
        out.direct_arps_ev,
        UdpDiagRxEvent::ArpsReply(UDP_DIAG_ARPS_REPLY_FRAME_LEN)
    );
    assert_eq!(
        out.stack_arps_action,
        LanStackAction::SendFrame(UDP_DIAG_ARPS_REPLY_FRAME_LEN)
    );
    assert_eq!(&nla1_buf[..4], &LAN_ARP_SUMMARY_MAGIC);
    assert_eq!(nla1_buf[4], LAN_ARP_SUMMARY_VERSION);
    assert_eq!(
        nla1_buf[5],
        LAN_ARP_SUMMARY_FLAG_CACHE_ENABLED
            | LAN_ARP_SUMMARY_FLAG_HAS_LATEST
            | LAN_ARP_SUMMARY_FLAG_LATEST_GRATUITOUS
    );
    assert_eq!(out.wire_roundtrip.active_neighbors, 2);
    assert_eq!(out.wire_roundtrip.stale_neighbors, 1);
    assert_eq!(out.wire_roundtrip.expired_neighbors, 0);
    assert_eq!(out.wire_roundtrip.capacity, 8);
    assert_eq!(out.wire_roundtrip.latest_ipv4, fresh_ip);
    assert_eq!(out.wire_roundtrip.latest_mac, fresh_mac);
    assert_eq!(out.wire_roundtrip.latest_age_ms, 800);
    assert_eq!(out.wire_roundtrip.latest_remaining_ttl_ms, 9_200);
    assert_eq!(out.wire_roundtrip.default_ttl_ms, 10_000);

    assert_eq!(out.decoded_arps, out.wire_roundtrip);
    assert_eq!(out.stats.arps_replies_sent, 1);
    assert_eq!(out.stats.total_replies_sent(), 1);
}

#[test]
fn steady_state_igmp_summary_and_udp_diag_igmp_allocate_nothing() {
    struct Outcome {
        direct_igmp_ev: UdpDiagRxEvent,
        stack_igmp_action: LanStackAction,
        wire_roundtrip: LanIgmpSummarySnapshot,
        trunc_roundtrip: LanIgmpSummarySnapshot,
        decoded_igmp: LanIgmpSummarySnapshot,
        stats: UdpDiagStats,
    }

    let local_mac = MacAddr::new([0x02, 0x88, 0x99, 0xAA, 0xBB, 0x01]);
    let peer_mac = MacAddr::new([0x02, 0x88, 0x99, 0xAA, 0xBB, 0x02]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x04]);
    let server_ip = Ipv4Addr::new(192, 168, 96, 1);
    let local_ip = Ipv4Addr::new(192, 168, 96, 10);
    let peer_ip = Ipv4Addr::new(192, 168, 96, 20);
    let netmask = Ipv4Addr::new(255, 255, 255, 0);

    let g1 = Ipv4Addr::new(239, 255, 60, 1);
    let g2 = Ipv4Addr::new(239, 255, 60, 2);
    let g3 = Ipv4Addr::new(239, 255, 60, 3);
    let g4 = Ipv4Addr::new(239, 255, 60, 4);
    let g5 = Ipv4Addr::new(239, 255, 60, 5);

    let svc = MdnsServiceConfig::new("node-igmp-alloc", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
        .with_ttl(60);
    let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(local_mac, svc)
        .with_igmp(IgmpV2Client::new())
        .with_udp_diag(UdpDiagResponder::with_default_port());

    // Bind DHCP outside the steady-state allocation measurement.
    let server_cfg = Dhcpv4OfferConfig::new(server_ip, local_ip, netmask, Some(server_ip), 3_600);
    let srv_params = UdpFrameParams::new(
        server_mac,
        MacAddr::BROADCAST,
        server_ip,
        Ipv4Addr::BROADCAST,
        DHCPV4_SERVER_PORT,
        DHCPV4_CLIENT_PORT,
    );
    let mut disc_frame = [0u8; 512];
    let mut srv_frame = [0u8; 512];
    let mut req_frame = [0u8; 512];
    let mut tmp_out = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];

    let disc_len = stack.on_link_change(true, 1_000, &mut disc_frame).unwrap();
    let parsed_disc = parse_eth_ipv4_udp(&disc_frame[..disc_len]).unwrap();
    let offer = handle_dhcpv4_request(&server_cfg, parsed_disc.payload, &mut dhcp_reply).unwrap();
    let offer_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..offer.reply_len], &mut srv_frame).unwrap();
    let LanStackAction::SendFrame(req_len) =
        stack.handle_ethernet_frame(&srv_frame[..offer_len], 1_010, 0, &mut req_frame)
    else {
        panic!("expected DHCPREQUEST frame");
    };
    let parsed_req = parse_eth_ipv4_udp(&req_frame[..req_len]).unwrap();
    let ack = handle_dhcpv4_request(&server_cfg, parsed_req.payload, &mut dhcp_reply).unwrap();
    let ack_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..ack.reply_len], &mut srv_frame).unwrap();
    assert_eq!(
        stack.handle_ethernet_frame(&srv_frame[..ack_len], 1_020, 0, &mut tmp_out),
        LanStackAction::None
    );

    // Seed IGMPv2 state on the stack before measurement.
    assert_eq!(stack.join_multicast_group(g1, 1_200), Ok(true));
    assert_eq!(stack.join_multicast_group(g2, 1_200), Ok(true));
    assert_eq!(stack.join_multicast_group(g3, 1_200), Ok(true));
    assert!(stack.leave_multicast_group(g2));

    // Also prepare a 6-slot client with 5 active groups to exercise the truncated path.
    let mut big_client: IgmpV2Client<6> = IgmpV2Client::new();
    for g in [g1, g2, g3, g4, g5] {
        big_client.join_group(g, 1_200).unwrap();
    }

    let mut igmp_req = [0u8; 128];
    let igmp_params = UdpFrameParams::new(
        peer_mac,
        local_mac,
        peer_ip,
        local_ip,
        48_400,
        DEFAULT_UDP_DIAG_PORT,
    );
    let igmp_len = build_eth_ipv4_udp(&igmp_params, &UDP_DIAG_CMD_IGMP, &mut igmp_req).unwrap();

    let mut direct_diag = UdpDiagResponder::with_default_port();
    let mut direct_out = [0u8; 256];
    let mut stack_out = [0u8; 256];
    let mut nli1_buf = [0u8; LAN_IGMP_SUMMARY_WIRE_LEN];
    let mut trunc_buf = [0u8; LAN_IGMP_SUMMARY_WIRE_LEN];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let health = stack.health_snapshot(5_000);
        let igmp_snap = stack.igmp_summary_snapshot(5_000);

        let n = encode_lan_igmp_summary(&igmp_snap, &mut nli1_buf)?;
        let wire_roundtrip = decode_lan_igmp_summary(&nli1_buf[..n])?;

        let trunc_snap = LanIgmpSummarySnapshot::from_client(&big_client, 5_000);
        let tn = encode_lan_igmp_summary(&trunc_snap, &mut trunc_buf)?;
        let trunc_roundtrip = decode_lan_igmp_summary(&trunc_buf[..tn])?;

        let ctx = UdpDiagContext::new(&health).with_igmp(&igmp_snap);
        let direct_igmp_ev = direct_diag.handle_ethernet_frame_with_diag_context(
            &igmp_req[..igmp_len],
            local_mac,
            local_ip,
            5_000,
            &ctx,
            &mut direct_out,
        )?;

        let stack_igmp_action =
            stack.handle_ethernet_frame(&igmp_req[..igmp_len], 5_000, 0, &mut stack_out);
        let LanStackAction::SendFrame(reply_len) = stack_igmp_action else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let parsed = parse_eth_ipv4_udp(&stack_out[..reply_len])?;
        let decoded_igmp = decode_lan_igmp_summary(parsed.payload)?;
        let stats = stack.udp_diag_stats();

        Ok(Outcome {
            direct_igmp_ev,
            stack_igmp_action,
            wire_roundtrip,
            trunc_roundtrip,
            decoded_igmp,
            stats,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "IGMP / NLI1 encode, decode, UdpDiagResponder, and LanServiceStack handling must allocate nothing"
    );
    assert_eq!(
        out.direct_igmp_ev,
        UdpDiagRxEvent::IgmpReply(UDP_DIAG_IGMP_REPLY_FRAME_LEN)
    );
    assert_eq!(
        out.stack_igmp_action,
        LanStackAction::SendFrame(UDP_DIAG_IGMP_REPLY_FRAME_LEN)
    );
    assert_eq!(LAN_IGMP_SUMMARY_MAX_GROUPS, 4);
    assert_eq!(&nli1_buf[..4], &LAN_IGMP_SUMMARY_MAGIC);
    assert_eq!(nli1_buf[4], LAN_IGMP_SUMMARY_VERSION);
    assert_eq!(nli1_buf[5], LAN_IGMP_SUMMARY_FLAG_CLIENT_ENABLED);
    assert_eq!(
        trunc_buf[5],
        LAN_IGMP_SUMMARY_FLAG_CLIENT_ENABLED | LAN_IGMP_SUMMARY_FLAG_TRUNCATED
    );
    assert_eq!(out.wire_roundtrip.active_groups, 2);
    assert_eq!(out.wire_roundtrip.capacity, DEFAULT_IGMP_MAX_GROUPS as u16);
    assert_eq!(out.wire_roundtrip.pending_leaves, 1);
    assert_eq!(out.wire_roundtrip.listed_groups, 2);
    assert_eq!(out.wire_roundtrip.listed_group_slice(), &[g1, g3]);
    assert!(!out.wire_roundtrip.truncated);

    assert!(out.trunc_roundtrip.truncated);
    assert_eq!(out.trunc_roundtrip.active_groups, 5);
    assert_eq!(out.trunc_roundtrip.capacity, 6);
    assert_eq!(out.trunc_roundtrip.listed_groups, 4);
    assert_eq!(out.trunc_roundtrip.listed_group_slice(), &[g1, g2, g3, g4]);

    assert_eq!(out.decoded_igmp, out.wire_roundtrip);
    assert_eq!(out.stats.igmp_replies_sent, 1);
    assert_eq!(out.stats.total_replies_sent(), 1);
}

#[test]
fn steady_state_secu_summary_and_udp_diag_secu_allocate_nothing() {
    struct Outcome {
        direct_secu_ev: UdpDiagRxEvent,
        stack_secu_action: LanStackAction,
        wire_roundtrip: LanSecuSummarySnapshot,
        decoded_secu: LanSecuSummarySnapshot,
        stats: UdpDiagStats,
    }

    let local_mac = MacAddr::new([0x02, 0x99, 0xAA, 0xBB, 0xCC, 0x01]);
    let peer_mac = MacAddr::new([0x02, 0x99, 0xAA, 0xBB, 0xCC, 0x02]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x05]);
    let server_ip = Ipv4Addr::new(192, 168, 97, 1);
    let local_ip = Ipv4Addr::new(192, 168, 97, 10);
    let peer_ip = Ipv4Addr::new(192, 168, 97, 20);
    let netmask = Ipv4Addr::new(255, 255, 255, 0);
    let pw = WolPassword::Len4([0xAB, 0xCD, 0xEF, 0x01]);

    let svc = MdnsServiceConfig::new("node-secu-alloc", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
        .with_ttl(60);
    let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(local_mac, svc)
        .with_wol(WolDetector::new(local_mac).with_password(pw))
        .with_acd(AcdMonitor::new(local_mac).with_policy(AcdDefensePolicy::DefendOnce))
        .with_udp_diag(UdpDiagResponder::with_default_port());

    // Bind DHCP outside the steady-state allocation measurement.
    let server_cfg = Dhcpv4OfferConfig::new(server_ip, local_ip, netmask, Some(server_ip), 3_600);
    let srv_params = UdpFrameParams::new(
        server_mac,
        MacAddr::BROADCAST,
        server_ip,
        Ipv4Addr::BROADCAST,
        DHCPV4_SERVER_PORT,
        DHCPV4_CLIENT_PORT,
    );
    let mut disc_frame = [0u8; 512];
    let mut srv_frame = [0u8; 512];
    let mut req_frame = [0u8; 512];
    let mut tmp_out = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];

    let disc_len = stack.on_link_change(true, 1_000, &mut disc_frame).unwrap();
    let parsed_disc = parse_eth_ipv4_udp(&disc_frame[..disc_len]).unwrap();
    let offer = handle_dhcpv4_request(&server_cfg, parsed_disc.payload, &mut dhcp_reply).unwrap();
    let offer_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..offer.reply_len], &mut srv_frame).unwrap();
    let LanStackAction::SendFrame(req_len) =
        stack.handle_ethernet_frame(&srv_frame[..offer_len], 1_010, 0, &mut req_frame)
    else {
        panic!("expected DHCPREQUEST frame");
    };
    let parsed_req = parse_eth_ipv4_udp(&req_frame[..req_len]).unwrap();
    let ack = handle_dhcpv4_request(&server_cfg, parsed_req.payload, &mut dhcp_reply).unwrap();
    let ack_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..ack.reply_len], &mut srv_frame).unwrap();
    assert_eq!(
        stack.handle_ethernet_frame(&srv_frame[..ack_len], 1_020, 0, &mut tmp_out),
        LanStackAction::None
    );

    // Install fail-closed ACL and seed WoL, ACD, and ACL counters before measurement.
    let mut acl = NetAclFilter::lan_only();
    acl.allow_udp_port(DEFAULT_UDP_DIAG_PORT).unwrap();
    acl.allow_udp_port(WOL_UDP_PORT).unwrap();
    stack.set_acl(Some(acl));

    let mut rx_buf = [0u8; 256];
    let l2_wol_len = build_wol_l2_frame(peer_mac, local_mac, pw, &mut rx_buf).unwrap();
    assert!(matches!(
        stack.handle_ethernet_frame(&rx_buf[..l2_wol_len], 1_100, 0, &mut tmp_out),
        LanStackAction::WakeOnLan { .. }
    ));

    let conflict_len = build_acd_announcement_frame(peer_mac, local_ip, &mut rx_buf).unwrap();
    assert_eq!(
        stack.handle_ethernet_frame(&rx_buf[..conflict_len], 1_200, 0, &mut tmp_out),
        LanStackAction::SendFrame(ACD_FRAME_LEN)
    );

    let ext_params = UdpFrameParams::new(
        peer_mac,
        local_mac,
        Ipv4Addr::new(198, 51, 100, 99),
        local_ip,
        48_501,
        DEFAULT_UDP_DIAG_PORT,
    );
    let ext_len = build_eth_ipv4_udp(&ext_params, &UDP_DIAG_CMD_SECU, &mut rx_buf).unwrap();
    assert_eq!(
        stack.handle_ethernet_frame(&rx_buf[..ext_len], 1_300, 0, &mut tmp_out),
        LanStackAction::None
    );

    let mut secu_req = [0u8; 128];
    let secu_params = UdpFrameParams::new(
        peer_mac,
        local_mac,
        peer_ip,
        local_ip,
        48_500,
        DEFAULT_UDP_DIAG_PORT,
    );
    let secu_len = build_eth_ipv4_udp(&secu_params, &UDP_DIAG_CMD_SECU, &mut secu_req).unwrap();

    let mut direct_diag = UdpDiagResponder::with_default_port();
    let mut direct_out = [0u8; 256];
    let mut stack_out = [0u8; 256];
    let mut nlw1_buf = [0u8; LAN_SECU_SUMMARY_WIRE_LEN];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let health = stack.health_snapshot(5_000);
        let secu_snap = stack.secu_summary_snapshot(5_000);

        let n = encode_lan_secu_summary(&secu_snap, &mut nlw1_buf)?;
        let wire_roundtrip = decode_lan_secu_summary(&nlw1_buf[..n])?;

        let ctx = UdpDiagContext::new(&health).with_secu(&secu_snap);
        let direct_secu_ev = direct_diag.handle_ethernet_frame_with_diag_context(
            &secu_req[..secu_len],
            local_mac,
            local_ip,
            5_000,
            &ctx,
            &mut direct_out,
        )?;

        let stack_secu_action =
            stack.handle_ethernet_frame(&secu_req[..secu_len], 5_000, 0, &mut stack_out);
        let LanStackAction::SendFrame(reply_len) = stack_secu_action else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let parsed = parse_eth_ipv4_udp(&stack_out[..reply_len])?;
        let decoded_secu = decode_lan_secu_summary(parsed.payload)?;
        let stats = stack.udp_diag_stats();

        Ok(Outcome {
            direct_secu_ev,
            stack_secu_action,
            wire_roundtrip,
            decoded_secu,
            stats,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "SECU / NLW1 encode, decode, UdpDiagResponder, and LanServiceStack handling must allocate nothing"
    );
    assert_eq!(
        out.direct_secu_ev,
        UdpDiagRxEvent::SecuReply(UDP_DIAG_SECU_REPLY_FRAME_LEN)
    );
    assert_eq!(
        out.stack_secu_action,
        LanStackAction::SendFrame(UDP_DIAG_SECU_REPLY_FRAME_LEN)
    );
    assert_eq!(&nlw1_buf[..4], &LAN_SECU_SUMMARY_MAGIC);
    assert_eq!(nlw1_buf[4], LAN_SECU_SUMMARY_VERSION);
    assert_eq!(
        nlw1_buf[5],
        LAN_SECU_SUMMARY_FLAG_WOL_ENABLED
            | LAN_SECU_SUMMARY_FLAG_ACD_ENABLED
            | LAN_SECU_SUMMARY_FLAG_ACL_ENABLED
            | LAN_SECU_SUMMARY_FLAG_ACD_HAS_CANDIDATE_IP
    );
    assert_eq!(out.wire_roundtrip.acd_state, AcdStateCode::Active);
    assert_eq!(out.wire_roundtrip.wol_wakes_matched, 1);
    assert_eq!(out.wire_roundtrip.wol_l2_wakes_matched, 1);
    assert_eq!(out.wire_roundtrip.acd_conflicts_detected, 1);
    assert_eq!(out.wire_roundtrip.acd_defenses_sent, 1);
    assert_eq!(out.wire_roundtrip.acl_inspected, 3);
    assert_eq!(out.wire_roundtrip.acl_denied_ip, 1);
    assert_eq!(out.wire_roundtrip.acl_total_denied(), 1);
    assert_eq!(out.wire_roundtrip.acd_candidate_ip, Some(local_ip));

    // The stack SECU reply reflects the ACL inspection of the SECU request frame itself (+1).
    let mut expected_stack_secu = out.wire_roundtrip;
    expected_stack_secu.acl_inspected = 4;
    assert_eq!(out.decoded_secu, expected_stack_secu);
    assert_eq!(out.stats.secu_replies_sent, 1);
    assert_eq!(out.stats.total_replies_sent(), 1);
}

#[test]
fn steady_state_beacon_summary_and_udp_diag_beac_allocate_nothing() {
    struct Outcome {
        direct_beac_ev: UdpDiagRxEvent,
        stack_beac_action: LanStackAction,
        wire_roundtrip: LanBeaconSummarySnapshot,
        decoded_beac: LanBeaconSummarySnapshot,
        stats: UdpDiagStats,
    }

    let local_mac = MacAddr::new([0x02, 0x99, 0xAA, 0xBB, 0xDD, 0x01]);
    let peer_mac = MacAddr::new([0x02, 0x99, 0xAA, 0xBB, 0xDD, 0x02]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x06]);
    let server_ip = Ipv4Addr::new(192, 168, 98, 1);
    let local_ip = Ipv4Addr::new(192, 168, 98, 10);
    let peer_ip = Ipv4Addr::new(192, 168, 98, 20);
    let netmask = Ipv4Addr::new(255, 255, 255, 0);

    let svc = MdnsServiceConfig::new("node-beac-alloc", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
        .with_ttl(60);
    let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(local_mac, svc)
        .with_beacon_tx(UdpBroadcastBeacon::broadcast(
            local_mac,
            Ipv4Addr::UNSPECIFIED,
            5_820,
            1_000,
        ))
        .with_beacon_rx(UdpBroadcastBeaconRx::new(5_820).with_magic_prefix(*b"NLH1"))
        .with_udp_diag(UdpDiagResponder::with_default_port());

    // Bind DHCP outside the steady-state allocation measurement.
    let server_cfg = Dhcpv4OfferConfig::new(server_ip, local_ip, netmask, Some(server_ip), 3_600);
    let srv_params = UdpFrameParams::new(
        server_mac,
        MacAddr::BROADCAST,
        server_ip,
        Ipv4Addr::BROADCAST,
        DHCPV4_SERVER_PORT,
        DHCPV4_CLIENT_PORT,
    );
    let mut disc_frame = [0u8; 512];
    let mut srv_frame = [0u8; 512];
    let mut req_frame = [0u8; 512];
    let mut tmp_out = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];

    let disc_len = stack.on_link_change(true, 1_000, &mut disc_frame).unwrap();
    let parsed_disc = parse_eth_ipv4_udp(&disc_frame[..disc_len]).unwrap();
    let offer = handle_dhcpv4_request(&server_cfg, parsed_disc.payload, &mut dhcp_reply).unwrap();
    let offer_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..offer.reply_len], &mut srv_frame).unwrap();
    let LanStackAction::SendFrame(req_len) =
        stack.handle_ethernet_frame(&srv_frame[..offer_len], 1_010, 0, &mut req_frame)
    else {
        panic!("expected DHCPREQUEST frame");
    };
    let parsed_req = parse_eth_ipv4_udp(&req_frame[..req_len]).unwrap();
    let ack = handle_dhcpv4_request(&server_cfg, parsed_req.payload, &mut dhcp_reply).unwrap();
    let ack_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..ack.reply_len], &mut srv_frame).unwrap();
    assert_eq!(
        stack.handle_ethernet_frame(&srv_frame[..ack_len], 1_020, 0, &mut tmp_out),
        LanStackAction::None
    );

    // Seed beacon TX and RX state before measurement.
    assert_eq!(stack.update_health_beacon(1_200), Ok(LAN_HEALTH_BEACON_LEN));
    assert!(
        stack
            .beacon_tx_mut()
            .unwrap()
            .poll_tx(1_200, &mut tmp_out)
            .unwrap()
            .is_some()
    );

    let mut rx_buf = [0u8; 256];
    let peer_beacon_len = build_udp_beacon_frame(
        peer_mac,
        peer_ip,
        5_820,
        5_820,
        BeaconTarget::LimitedBroadcast,
        1,
        1,
        b"NLH1-steady-state-beacon",
        &mut rx_buf,
    )
    .unwrap();
    assert!(matches!(
        stack.handle_ethernet_frame(&rx_buf[..peer_beacon_len], 1_300, 0, &mut tmp_out),
        LanStackAction::ReceivedBeacon { .. }
    ));

    let mut beac_req = [0u8; 128];
    let beac_params = UdpFrameParams::new(
        peer_mac,
        local_mac,
        peer_ip,
        local_ip,
        48_600,
        DEFAULT_UDP_DIAG_PORT,
    );
    let beac_len = build_eth_ipv4_udp(&beac_params, &UDP_DIAG_CMD_BEAC, &mut beac_req).unwrap();

    let mut direct_diag = UdpDiagResponder::with_default_port();
    let mut direct_out = [0u8; 256];
    let mut stack_out = [0u8; 256];
    let mut nlb1_buf = [0u8; LAN_BEACON_SUMMARY_WIRE_LEN];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let health = stack.health_snapshot(5_000);
        let beac_snap = stack.beacon_summary_snapshot(5_000);

        let n = encode_lan_beacon_summary(&beac_snap, &mut nlb1_buf)?;
        let wire_roundtrip = decode_lan_beacon_summary(&nlb1_buf[..n])?;

        let ctx = UdpDiagContext::new(&health).with_beacon(&beac_snap);
        let direct_beac_ev = direct_diag.handle_ethernet_frame_with_diag_context(
            &beac_req[..beac_len],
            local_mac,
            local_ip,
            5_000,
            &ctx,
            &mut direct_out,
        )?;

        let stack_beac_action =
            stack.handle_ethernet_frame(&beac_req[..beac_len], 5_000, 0, &mut stack_out);
        let LanStackAction::SendFrame(reply_len) = stack_beac_action else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let parsed = parse_eth_ipv4_udp(&stack_out[..reply_len])?;
        let decoded_beac = decode_lan_beacon_summary(parsed.payload)?;
        let stats = stack.udp_diag_stats();

        Ok(Outcome {
            direct_beac_ev,
            stack_beac_action,
            wire_roundtrip,
            decoded_beac,
            stats,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "BEAC / NLB1 encode, decode, UdpDiagResponder, and LanServiceStack handling must allocate nothing"
    );
    assert_eq!(
        out.direct_beac_ev,
        UdpDiagRxEvent::BeacReply(UDP_DIAG_BEAC_REPLY_FRAME_LEN)
    );
    assert_eq!(
        out.stack_beac_action,
        LanStackAction::SendFrame(UDP_DIAG_BEAC_REPLY_FRAME_LEN)
    );
    assert_eq!(&nlb1_buf[..4], &LAN_BEACON_SUMMARY_MAGIC);
    assert_eq!(nlb1_buf[4], LAN_BEACON_SUMMARY_VERSION);
    assert_eq!(
        nlb1_buf[5],
        LAN_BEACON_SUMMARY_FLAG_TX_ENABLED
            | LAN_BEACON_SUMMARY_FLAG_RX_ENABLED
            | LAN_BEACON_SUMMARY_FLAG_HAS_LAST_PEER
    );
    assert!(out.wire_roundtrip.tx_enabled);
    assert!(out.wire_roundtrip.rx_enabled);
    assert!(out.wire_roundtrip.has_last_peer);
    assert_eq!(out.wire_roundtrip.tx_dst_port, 5_820);
    assert_eq!(out.wire_roundtrip.tx_interval_ms, 1_000);
    assert_eq!(out.wire_roundtrip.tx_frames_sent, 1);
    assert_eq!(out.wire_roundtrip.tx_last_sent_ms, 1_200);
    assert_eq!(
        out.wire_roundtrip.tx_last_payload_len,
        LAN_HEALTH_BEACON_LEN as u16
    );
    assert_eq!(out.wire_roundtrip.rx_dst_port, 5_820);
    assert_eq!(out.wire_roundtrip.rx_frames_accepted, 1);
    assert_eq!(out.wire_roundtrip.rx_bytes_received, 24);
    assert_eq!(out.wire_roundtrip.rx_last_rx_ms, 1_300);
    assert_eq!(out.wire_roundtrip.rx_last_payload_len, 24);
    assert_eq!(out.wire_roundtrip.rx_last_src_ip, peer_ip);
    assert_eq!(out.decoded_beac, out.wire_roundtrip);
    assert_eq!(out.stats.beac_replies_sent, 1);
    assert_eq!(out.stats.total_replies_sent(), 1);
}

#[test]
fn steady_state_dhcp_summary_and_udp_diag_dhcp_allocate_nothing() {
    struct Outcome {
        direct_dhcp_ev: UdpDiagRxEvent,
        stack_dhcp_action: LanStackAction,
        wire_roundtrip: LanDhcpSummarySnapshot,
        decoded_dhcp: LanDhcpSummarySnapshot,
        client_stats: Dhcpv4ClientStats,
        stats: UdpDiagStats,
    }

    let local_mac = MacAddr::new([0x02, 0x99, 0xAA, 0xBB, 0xEE, 0x01]);
    let peer_mac = MacAddr::new([0x02, 0x99, 0xAA, 0xBB, 0xEE, 0x02]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x07]);
    let server_ip = Ipv4Addr::new(192, 168, 99, 1);
    let dns_ip = Ipv4Addr::new(192, 168, 99, 2);
    let local_ip = Ipv4Addr::new(192, 168, 99, 10);
    let peer_ip = Ipv4Addr::new(192, 168, 99, 20);
    let netmask = Ipv4Addr::new(255, 255, 255, 0);

    let svc = MdnsServiceConfig::new("node-dhcp-alloc", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
        .with_ttl(60);
    let mut stack: LanServiceStack<'_, 4, 8> =
        LanServiceStack::new(local_mac, svc).with_udp_diag(UdpDiagResponder::with_default_port());

    // Bind DHCP lease outside the steady-state allocation measurement.
    let server_cfg = Dhcpv4OfferConfig::new(server_ip, local_ip, netmask, Some(server_ip), 3_600)
        .with_dns(dns_ip);
    let srv_params = UdpFrameParams::new(
        server_mac,
        MacAddr::BROADCAST,
        server_ip,
        Ipv4Addr::BROADCAST,
        DHCPV4_SERVER_PORT,
        DHCPV4_CLIENT_PORT,
    );
    let mut disc_frame = [0u8; 512];
    let mut srv_frame = [0u8; 512];
    let mut req_frame = [0u8; 512];
    let mut tmp_out = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];

    let disc_len = stack.on_link_change(true, 1_000, &mut disc_frame).unwrap();
    let parsed_disc = parse_eth_ipv4_udp(&disc_frame[..disc_len]).unwrap();
    let offer = handle_dhcpv4_request(&server_cfg, parsed_disc.payload, &mut dhcp_reply).unwrap();
    let offer_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..offer.reply_len], &mut srv_frame).unwrap();
    let LanStackAction::SendFrame(req_len) =
        stack.handle_ethernet_frame(&srv_frame[..offer_len], 1_010, 0, &mut req_frame)
    else {
        panic!("expected DHCPREQUEST frame");
    };
    let parsed_req = parse_eth_ipv4_udp(&req_frame[..req_len]).unwrap();
    let ack = handle_dhcpv4_request(&server_cfg, parsed_req.payload, &mut dhcp_reply).unwrap();
    let ack_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..ack.reply_len], &mut srv_frame).unwrap();
    assert_eq!(
        stack.handle_ethernet_frame(&srv_frame[..ack_len], 1_020, 0, &mut tmp_out),
        LanStackAction::None
    );

    let mut dhcp_req = [0u8; 128];
    let dhcp_params = UdpFrameParams::new(
        peer_mac,
        local_mac,
        peer_ip,
        local_ip,
        48_700,
        DEFAULT_UDP_DIAG_PORT,
    );
    let dhcp_len = build_eth_ipv4_udp(&dhcp_params, &UDP_DIAG_CMD_DHCP, &mut dhcp_req).unwrap();

    let mut direct_diag = UdpDiagResponder::with_default_port();
    let mut direct_out = [0u8; 256];
    let mut stack_out = [0u8; 256];
    let mut nld1_buf = [0u8; LAN_DHCP_SUMMARY_WIRE_LEN];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let health = stack.health_snapshot(11_020);
        let dhcp_snap = stack.dhcp_summary_snapshot(11_020);
        let client_stats = stack.auto_ip().dhcp_client().stats();

        let n = encode_lan_dhcp_summary(&dhcp_snap, &mut nld1_buf)?;
        let wire_roundtrip = decode_lan_dhcp_summary(&nld1_buf[..n])?;

        let ctx = UdpDiagContext::new(&health).with_dhcp(&dhcp_snap);
        let direct_dhcp_ev = direct_diag.handle_ethernet_frame_with_diag_context(
            &dhcp_req[..dhcp_len],
            local_mac,
            local_ip,
            11_020,
            &ctx,
            &mut direct_out,
        )?;

        let stack_dhcp_action =
            stack.handle_ethernet_frame(&dhcp_req[..dhcp_len], 11_020, 0, &mut stack_out);
        let LanStackAction::SendFrame(reply_len) = stack_dhcp_action else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let parsed = parse_eth_ipv4_udp(&stack_out[..reply_len])?;
        let decoded_dhcp = decode_lan_dhcp_summary(parsed.payload)?;
        let stats = stack.udp_diag_stats();

        Ok(Outcome {
            direct_dhcp_ev,
            stack_dhcp_action,
            wire_roundtrip,
            decoded_dhcp,
            client_stats,
            stats,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "DHCP / NLD1 encode, decode, UdpDiagResponder, and LanServiceStack handling must allocate nothing"
    );
    assert_eq!(
        out.direct_dhcp_ev,
        UdpDiagRxEvent::DhcpReply(UDP_DIAG_DHCP_REPLY_FRAME_LEN)
    );
    assert_eq!(
        out.stack_dhcp_action,
        LanStackAction::SendFrame(UDP_DIAG_DHCP_REPLY_FRAME_LEN)
    );
    assert_eq!(&nld1_buf[..4], &LAN_DHCP_SUMMARY_MAGIC);
    assert_eq!(nld1_buf[4], LAN_DHCP_SUMMARY_VERSION);
    assert_eq!(
        nld1_buf[5],
        LAN_DHCP_SUMMARY_FLAG_LINK_UP
            | LAN_DHCP_SUMMARY_FLAG_HAS_ACTIVE_IP
            | LAN_DHCP_SUMMARY_FLAG_HAS_GATEWAY
            | LAN_DHCP_SUMMARY_FLAG_HAS_DNS
            | LAN_DHCP_SUMMARY_FLAG_HAS_LEASE
    );
    assert!(out.wire_roundtrip.link_up);
    assert_eq!(out.wire_roundtrip.ip_mode, LanIpModeCode::DhcpBound);
    assert_eq!(out.wire_roundtrip.dhcp_state, DhcpClientStateCode::Bound);
    assert_eq!(out.wire_roundtrip.now_ms, 11_020);
    assert_eq!(out.wire_roundtrip.active_ip, Some(local_ip));
    assert_eq!(out.wire_roundtrip.subnet_mask, netmask);
    assert_eq!(out.wire_roundtrip.gateway, Some(server_ip));
    assert_eq!(out.wire_roundtrip.dns, Some(dns_ip));
    assert_eq!(out.wire_roundtrip.server_ip, server_ip);
    assert_eq!(out.wire_roundtrip.lease_secs, 3_600);
    assert_eq!(out.wire_roundtrip.lease_remaining_secs, 3_590);
    assert_eq!(out.wire_roundtrip.leases_obtained, 1);
    assert_eq!(out.wire_roundtrip.renew_attempts, 0);
    assert_eq!(out.wire_roundtrip.rebind_attempts, 0);
    assert_eq!(out.wire_roundtrip.fallback_count, 0);
    assert_eq!(out.client_stats.leases_obtained, 1);
    assert_eq!(out.decoded_dhcp, out.wire_roundtrip);
    assert_eq!(out.stats.dhcp_replies_sent, 1);
    assert_eq!(out.stats.total_replies_sent(), 1);
}

#[test]
fn steady_state_full_summary_and_udp_diag_summ_allocate_nothing() {
    struct Outcome {
        direct_summ_ev: UdpDiagRxEvent,
        stack_summ_action: LanStackAction,
        wire_roundtrip: LanFullSummarySnapshot,
        decoded_summ: LanFullSummarySnapshot,
        stats: UdpDiagStats,
    }

    let local_mac = MacAddr::new([0x02, 0x99, 0xAA, 0xBB, 0xFF, 0x01]);
    let peer_mac = MacAddr::new([0x02, 0x99, 0xAA, 0xBB, 0xFF, 0x02]);
    let server_mac = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x08]);
    let server_ip = Ipv4Addr::new(192, 168, 100, 1);
    let local_ip = Ipv4Addr::new(192, 168, 100, 10);
    let peer_ip = Ipv4Addr::new(192, 168, 100, 20);
    let netmask = Ipv4Addr::new(255, 255, 255, 0);

    let svc = MdnsServiceConfig::new("node-summ-alloc", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED)
        .with_ttl(60);
    let mut stack: LanServiceStack<'_, 4, 8> = LanServiceStack::new(local_mac, svc)
        .with_sntp(2, *b"LOCL")
        .with_igmp(IgmpV2Client::new())
        .with_lldp(LldpAdvertiser::new(local_mac))
        .with_lldp_neighbors(LldpNeighborTable::new())
        .with_wol(WolDetector::new(local_mac))
        .with_acd(AcdMonitor::new(local_mac))
        .with_beacon_tx(UdpBroadcastBeacon::broadcast(
            local_mac,
            Ipv4Addr::UNSPECIFIED,
            5_820,
            1_000,
        ))
        .with_beacon_rx(UdpBroadcastBeaconRx::new(5_820).with_magic_prefix(*b"NLH1"))
        .with_health_peers(LanHealthPeerTable::new())
        .with_udp_diag(UdpDiagResponder::with_default_port());

    // Bind DHCP lease outside the steady-state allocation measurement.
    let server_cfg = Dhcpv4OfferConfig::new(server_ip, local_ip, netmask, Some(server_ip), 3_600);
    let srv_params = UdpFrameParams::new(
        server_mac,
        MacAddr::BROADCAST,
        server_ip,
        Ipv4Addr::BROADCAST,
        DHCPV4_SERVER_PORT,
        DHCPV4_CLIENT_PORT,
    );
    let mut disc_frame = [0u8; 512];
    let mut srv_frame = [0u8; 512];
    let mut req_frame = [0u8; 512];
    let mut tmp_out = [0u8; 512];
    let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];

    let disc_len = stack.on_link_change(true, 1_000, &mut disc_frame).unwrap();
    let parsed_disc = parse_eth_ipv4_udp(&disc_frame[..disc_len]).unwrap();
    let offer = handle_dhcpv4_request(&server_cfg, parsed_disc.payload, &mut dhcp_reply).unwrap();
    let offer_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..offer.reply_len], &mut srv_frame).unwrap();
    let LanStackAction::SendFrame(req_len) =
        stack.handle_ethernet_frame(&srv_frame[..offer_len], 1_010, 0, &mut req_frame)
    else {
        panic!("expected DHCPREQUEST frame");
    };
    let parsed_req = parse_eth_ipv4_udp(&req_frame[..req_len]).unwrap();
    let ack = handle_dhcpv4_request(&server_cfg, parsed_req.payload, &mut dhcp_reply).unwrap();
    let ack_len =
        build_eth_ipv4_udp(&srv_params, &dhcp_reply[..ack.reply_len], &mut srv_frame).unwrap();
    assert_eq!(
        stack.handle_ethernet_frame(&srv_frame[..ack_len], 1_020, 0, &mut tmp_out),
        LanStackAction::None
    );

    let mut summ_req = [0u8; 128];
    let summ_params = UdpFrameParams::new(
        peer_mac,
        local_mac,
        peer_ip,
        local_ip,
        48_800,
        DEFAULT_UDP_DIAG_PORT,
    );
    let summ_len = build_eth_ipv4_udp(&summ_params, &UDP_DIAG_CMD_SUMM, &mut summ_req).unwrap();

    let mut direct_diag = UdpDiagResponder::with_default_port();
    let mut direct_out = [0u8; 256];
    let mut stack_out = [0u8; 256];
    let mut nlsu_buf = [0u8; LAN_FULL_SUMMARY_WIRE_LEN];

    let (res, allocs) = allocations(|| -> Result<Outcome> {
        let health = stack.health_snapshot(31_000);
        let summ_snap = stack.full_summary_snapshot(31_000);

        let n = encode_lan_full_summary(&summ_snap, &mut nlsu_buf)?;
        let wire_roundtrip = decode_lan_full_summary(&nlsu_buf[..n])?;

        let ctx = UdpDiagContext::new(&health).with_full_summary(&summ_snap);
        let direct_summ_ev = direct_diag.handle_ethernet_frame_with_diag_context(
            &summ_req[..summ_len],
            local_mac,
            local_ip,
            31_000,
            &ctx,
            &mut direct_out,
        )?;

        let stack_summ_action =
            stack.handle_ethernet_frame(&summ_req[..summ_len], 31_000, 0, &mut stack_out);
        let LanStackAction::SendFrame(reply_len) = stack_summ_action else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let parsed = parse_eth_ipv4_udp(&stack_out[..reply_len])?;
        let decoded_summ = decode_lan_full_summary(parsed.payload)?;
        let stats = stack.udp_diag_stats();

        Ok(Outcome {
            direct_summ_ev,
            stack_summ_action,
            wire_roundtrip,
            decoded_summ,
            stats,
        })
    });

    let out = res.unwrap();
    assert_eq!(
        allocs, 0,
        "SUMM / NLSU encode, decode, UdpDiagResponder, and LanServiceStack handling must allocate nothing"
    );
    assert_eq!(
        out.direct_summ_ev,
        UdpDiagRxEvent::SummReply(UDP_DIAG_SUMM_REPLY_FRAME_LEN)
    );
    assert_eq!(
        out.stack_summ_action,
        LanStackAction::SendFrame(UDP_DIAG_SUMM_REPLY_FRAME_LEN)
    );
    assert_eq!(&nlsu_buf[..4], &LAN_FULL_SUMMARY_MAGIC);
    assert_eq!(nlsu_buf[4], LAN_FULL_SUMMARY_VERSION);
    assert_eq!(nlsu_buf[5], 0); // Ready
    assert_eq!(nlsu_buf[6], LanIpModeCode::DhcpBound.to_u8());
    assert_eq!(
        nlsu_buf[7],
        LAN_FULL_SUMMARY_FLAG_LINK_UP | LAN_FULL_SUMMARY_FLAG_HAS_ACTIVE_IP
    );
    assert_eq!(
        nlsu_buf[7]
            & (LAN_FULL_SUMMARY_FLAG_SHUTTING_DOWN
                | LAN_FULL_SUMMARY_FLAG_PTP_LOCKED
                | LAN_FULL_SUMMARY_FLAG_ACD_CONFLICTED),
        0
    );
    assert_eq!(out.wire_roundtrip.verdict, LanHealthVerdict::Ready);
    assert_eq!(out.wire_roundtrip.ip_mode, LanIpModeCode::DhcpBound);
    assert!(out.wire_roundtrip.link_up);
    assert_eq!(out.wire_roundtrip.active_ip, Some(local_ip));
    assert_eq!(out.wire_roundtrip.uptime_secs, 30);
    assert_eq!(out.wire_roundtrip.link_flaps, 1);
    let expected_mask = LAN_FULL_HEALTH_LINK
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
    assert_eq!(out.wire_roundtrip.subsystem_health_mask, expected_mask);
    assert_eq!(out.decoded_summ, out.wire_roundtrip);
    assert_eq!(out.stats.summ_replies_sent, 1);
    assert_eq!(out.stats.total_replies_sent(), 1);
}
